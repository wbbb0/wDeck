//! Read-only content evidence from a completed import. A proof identifies
//! original bytes, not a current installation or permission to share a path.
use crate::{
    fs::{Dir, Stamp},
    names::{path_key, validate_game_destination},
    relocation::{owned, reject_steam_tree},
    work::need_prepared,
    Cancellation, Job, JobState, Limits, Result, RootIdentity,
};
use anyhow::{ensure, Context};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    os::unix::fs::{FileExt, MetadataExt},
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Proof {
    path: PathBuf,
    bytes: u64,
    digest: [u8; 32],
}

/// Source stamps in a copy job describe the input, not the installed files.
/// Index-only moves and legacy records without a digest confer no content proof.
pub fn files(job: Job, cancel: &Cancellation) -> Result<Vec<Proof>> {
    cancel.check()?;
    let published = job.published.as_ref().context("publication missing")?;
    let destination = job
        .plan
        .destination
        .as_deref()
        .context("destination missing")?;
    validate_game_destination(destination)?;
    let prepared = need_prepared(&job)?;
    ensure!(
        job.state == JobState::Published
            && job.id == published.job_id
            && prepared.job_id == job.id
            && job.generation == prepared.generation
            && prepared.origin == published.origin
            && published.origin != RootIdentity::default()
            && published.path == job.plan.library_root.join(destination)
            && job
                .target_root
                .as_ref()
                .is_some_and(|r| *r != RootIdentity::default())
            && prepared.bytes == prepared.tree.bytes
            && prepared.entries == published.entries,
        "publication evidence changed"
    );
    reject_steam_tree(&prepared.tree)?;
    let limits = Limits::default();
    ensure!(
        prepared.tree.items.len() <= limits.entries && prepared.bytes <= limits.bytes,
        "publication exceeds limits"
    );
    let mut paths = 0_usize;
    let mut result = Vec::new();
    for item in job.prepared.context("manifest missing")?.tree.items {
        cancel.check()?;
        let Some(digest) = item.digest else { continue };
        if !item.is_file() || item.bytes == 0 {
            continue;
        }
        paths += item.path.as_os_str().len();
        ensure!(
            paths <= 16 * 1024 * 1024 && item.bytes <= limits.bytes,
            "publication exceeds limits"
        );
        path_key(&item.path, limits.depth)?;
        result.push(Proof {
            path: item.path,
            bytes: item.bytes,
            digest,
        });
    }
    Ok(result)
}

// 32 bytes per MiB, at most 16 MiB for the largest supported file.
const BLOCK: usize = 1024 * 1024;

impl Proof {
    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    pub fn open(&self, root: &Dir) -> Result<(File, Stamp)> {
        let file = root.read_path(&self.path)?;
        let metadata = file.metadata()?;
        owned(&metadata)?;
        ensure!(
            metadata.is_file() && metadata.nlink() == 1 && metadata.len() == self.bytes,
            "published file changed"
        );
        Ok((file, Stamp::of(&metadata)))
    }

    /// First authenticate the complete file against the publication. Subsequent
    /// range reads verify each block into a private buffer before releasing any
    /// bytes. No lock on the installation or full-size temporary copy is needed.
    pub fn verify(&self, root: &Dir, expected: Stamp, cancel: &Cancellation) -> Result<Verified> {
        cancel.check()?;
        let (mut file, before) = self.open(root)?;
        ensure!(before == expected, "file version changed");
        let mut bytes = vec![0; self.bytes.min(BLOCK as u64) as usize];
        let mut digest = Sha256::new();
        let mut blocks = Vec::with_capacity(self.bytes.div_ceil(BLOCK as u64) as usize);
        let mut remaining = self.bytes;
        while remaining > 0 {
            cancel.check()?;
            let n = remaining.min(BLOCK as u64) as usize;
            file.read_exact(&mut bytes[..n])?;
            digest.update(&bytes[..n]);
            blocks.push(Sha256::digest(&bytes[..n]).into());
            remaining -= n as u64;
        }
        cancel.check()?;
        let actual: [u8; 32] = digest.finalize().into();
        ensure!(
            actual == self.digest
                && expected == Stamp::of(&file.metadata()?)
                && self.open(root)?.1 == expected,
            "file no longer matches publication"
        );
        Ok(Verified {
            file,
            expected,
            blocks,
            bytes,
            loaded: None,
            offset: 0,
            length: self.bytes,
            cancel: cancel.clone(),
        })
    }
}

pub struct Verified {
    file: File,
    expected: Stamp,
    blocks: Vec<[u8; 32]>,
    bytes: Vec<u8>,
    loaded: Option<usize>,
    offset: u64,
    length: u64,
    cancel: Cancellation,
}

impl Verified {
    fn check(&self) -> io::Result<()> {
        if self.cancel.is_cancelled() {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        if Stamp::of(&self.file.metadata()?) != self.expected {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }
}
impl Read for Verified {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.check()?;
        if self.offset >= self.length || buf.is_empty() {
            return Ok(0);
        }
        let index = (self.offset / BLOCK as u64) as usize;
        let start = index as u64 * BLOCK as u64;
        let length = (self.length - start).min(BLOCK as u64) as usize;
        if self.loaded != Some(index) {
            self.loaded = None;
            self.file.read_exact_at(&mut self.bytes[..length], start)?;
            let actual: [u8; 32] = Sha256::digest(&self.bytes[..length]).into();
            if self.blocks[index] != actual {
                return Err(io::ErrorKind::InvalidData.into());
            }
            self.check()?;
            self.loaded = Some(index);
        }
        let at = (self.offset - start) as usize;
        let n = (length - at).min(buf.len());
        buf[..n].copy_from_slice(&self.bytes[at..at + n]);
        self.offset += n as u64;
        Ok(n)
    }
}
impl Seek for Verified {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.check()?;
        self.offset = match to {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::Current(offset) => self.offset.checked_add_signed(offset),
            SeekFrom::End(offset) => self.length.checked_add_signed(offset),
        }
        .ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ImportMode, ImportPlan, WorkOptions};
    use std::fs;

    #[test]
    fn only_published_hashes_are_proofs_and_range_reads_verify_each_block() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let src = temp.path().join("source");
        let library = temp.path().join("library");
        fs::create_dir(&src)?;
        fs::create_dir(&library)?;
        let mut data = vec![1; BLOCK * 2 + 17];
        data[BLOCK..BLOCK + 10].fill(2);
        fs::write(src.join("play.exe"), &data)?;
        let db = rusqlite::Connection::open_in_memory()?;
        crate::install_schema(&db)?;
        let plan = ImportPlan {
            source: src,
            library_root: library,
            destination: Some("OTHER/Example".into()),
            mode: ImportMode::Copy,
        };
        let job = crate::create(&db, &plan)?;
        let cancel = Cancellation::default();
        let prep = crate::prepare(&job, &WorkOptions::default(), &cancel)?;
        let ready = crate::record_prepared(&db, job.id, &prep)?;
        assert!(files(ready, &cancel).is_err());
        let published = crate::publish(&db, job.id, |_, _| Ok(()))?;
        let job = crate::load(&db, job.id)?.unwrap();
        let mut no_hash = job.clone();
        no_hash.prepared.as_mut().unwrap().tree.items[0].digest = None;
        assert!(files(no_hash, &cancel)?.is_empty());
        let mut stale = job.clone();
        stale.generation += 1;
        assert!(files(stale, &cancel).is_err());
        let proof = files(job, &cancel)?.pop().unwrap();
        let root = published.origin.open_verified(&published.path)?;
        let (_, stamp) = proof.open(&root)?;
        let mut file = proof.verify(&root, stamp, &cancel)?;
        file.seek(SeekFrom::Start(BLOCK as u64 - 3))?;
        let mut block = [0; 12];
        file.read_exact(&mut block)?;
        assert_eq!(&block, data[BLOCK - 3..BLOCK + 9].as_ref());
        file.seek(SeekFrom::End(-12))?;
        file.read_exact(&mut block)?;
        assert_eq!(block, [1; 12]);
        let mut changed = proof.verify(&root, stamp, &cancel)?;
        data[BLOCK + 9] = 4;
        fs::write(published.path.join("play.exe"), &data)?;
        let updated = proof.open(&root)?.1;
        assert!(proof.verify(&root, updated, &cancel).is_err());
        // Simulate coarse metadata: the changed block is still never emitted.
        changed.expected = updated;
        changed.seek(SeekFrom::Start(BLOCK as u64))?;
        assert!(changed.read_exact(&mut block).is_err());
        assert_eq!(block, [1; 12]);
        cancel.cancel();
        assert!(changed.seek(SeekFrom::Start(0)).is_err());
        Ok(())
    }
}
