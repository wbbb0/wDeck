//! Fixed-sized, bounded durability records for one task. Slots are double
//! buffered so an interrupted update can leave the previous checkpoint intact.
use super::*;
use std::os::{fd::BorrowedFd, unix::fs::FileExt};

const INDEX: &str = "received.index";
const MAGIC: &[u8; 8] = b"WDRECV01";
const HEADER: usize = 48;
const BODY: usize = 81;
const SLOT: usize = BODY + 32;

pub(super) struct Checkpoints {
    file: File,
    count: usize,
}

pub(super) enum Index {
    Found(Checkpoints),
    Missing,
    Changed,
    Damaged,
}

#[derive(Clone, Copy)]
pub(super) struct Saved {
    pub(super) bytes: u64,
    pub(super) version: [u8; 32],
    pub(super) digest: [u8; 32],
    pub(super) complete: bool,
}

impl Checkpoints {
    pub(super) fn open(room: &Dir, key: &[u8; 32], count: usize) -> Result<Index> {
        let name = OsStr::new(INDEX);
        let Some(file) = reopen(room, name)? else {
            return Ok(Index::Missing);
        };
        let mut header = [0; HEADER];
        match file.read_exact_at(&mut header, 0) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
                return Ok(Index::Damaged)
            }
            Err(error) => return Err(error.into()),
        }
        if &header[..8] != MAGIC {
            return Ok(Index::Damaged);
        }
        if &header[8..40] != key || header[40..] != (count as u64).to_le_bytes() {
            return Ok(Index::Changed);
        }
        let limit = HEADER + count * SLOT * 2;
        if file.metadata()?.len() > limit as u64 {
            return Ok(Index::Damaged);
        }
        Ok(Index::Found(Self { file, count }))
    }

    pub(super) fn exists(room: &Dir) -> Result<bool> {
        Ok(room.has_name(OsStr::new(INDEX))?)
    }

    pub(super) fn create(room: &Dir, key: &[u8; 32], count: usize) -> Result<Self> {
        let name = OsStr::new(INDEX);
        let mut start = room.create_file(name, 0o600)?;
        start.write_all(MAGIC)?;
        start.write_all(key)?;
        start.write_all(&(count as u64).to_le_bytes())?;
        start.sync_all()?;
        room.sync()?;
        let file = reopen(room, name)?
            .ok_or_else(|| problem(Issue::SourceChanged, "resume index disappeared"))?;
        Ok(Self { file, count })
    }

    pub(super) fn remove(room: &Dir) -> Result<()> {
        if Self::exists(room)? {
            room.unlink(OsStr::new(INDEX), false)?;
            room.sync()?;
        }
        Ok(())
    }

    fn offset(&self, index: usize, slot: usize) -> Result<u64> {
        if index >= self.count {
            return Err(problem(Issue::Limit, "resume index out of bounds"));
        }
        Ok((HEADER + (index * 2 + slot) * SLOT) as u64)
    }

    fn slot(&self, index: usize, slot: usize) -> Result<Option<([u8; BODY], u64)>> {
        let mut raw = [0; SLOT];
        match self.file.read_exact_at(&mut raw, self.offset(index, slot)?) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(error) => return Err(error.into()),
        }
        let (body, digest) = raw.split_at(BODY);
        if Sha256::digest(body).as_slice() != digest {
            return Ok(None);
        }
        let sequence = u64::from_le_bytes(body[..8].try_into().unwrap());
        if sequence == 0 || sequence as usize % 2 != slot {
            return Ok(None);
        }
        Ok(Some((body.try_into().unwrap(), sequence)))
    }

    pub(super) fn read(&self, index: usize) -> Result<(u64, Option<Saved>)> {
        let head = [self.slot(index, 0)?, self.slot(index, 1)?]
            .into_iter()
            .flatten()
            .max_by_key(|(_, sequence)| *sequence);
        let Some((raw, sequence)) = head else {
            return Ok((0, None));
        };
        if !matches!(raw[8], 1 | 2) {
            return Ok((sequence, None));
        }
        Ok((
            sequence,
            Some(Saved {
                bytes: u64::from_le_bytes(raw[9..17].try_into().unwrap()),
                version: raw[17..49].try_into().unwrap(),
                digest: raw[49..BODY].try_into().unwrap(),
                complete: raw[8] == 2,
            }),
        ))
    }

    pub(super) fn record(&self, index: usize, sequence: u64, saved: Option<Saved>) -> Result<u64> {
        let sequence = sequence
            .checked_add(1)
            .ok_or_else(|| problem(Issue::Limit, "resume sequence out of bounds"))?;
        let mut raw = [0; SLOT];
        raw[..8].copy_from_slice(&sequence.to_le_bytes());
        if let Some(saved) = saved {
            raw[8] = if saved.complete { 2 } else { 1 };
            raw[9..17].copy_from_slice(&saved.bytes.to_le_bytes());
            raw[17..49].copy_from_slice(&saved.version);
            raw[49..BODY].copy_from_slice(&saved.digest);
        }
        let digest = Sha256::digest(&raw[..BODY]);
        raw[BODY..].copy_from_slice(&digest);
        self.file
            .write_all_at(&raw, self.offset(index, sequence as usize % 2)?)?;
        Ok(sequence)
    }

    pub(super) fn sync(&self) -> Result<()> {
        Ok(self.file.sync_data()?)
    }
}

pub(super) fn reopen(dir: &Dir, name: &OsStr) -> Result<Option<File>> {
    let probe = match dir.probe_child(name) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let before = probe.metadata()?;
    validate_file(&before)?;
    let file = crate::fs::open_component(
        unsafe { BorrowedFd::borrow_raw(dir.raw_fd()) },
        name,
        libc::O_RDWR | libc::O_NONBLOCK,
        0,
        true,
    )?;
    if Stamp::of(&file.metadata()?) != Stamp::of(&before) {
        return Err(problem(Issue::SourceChanged, "temporary download replaced"));
    }
    Ok(Some(file))
}

pub(super) fn validate_file(meta: &std::fs::Metadata) -> Result<()> {
    if !meta.is_file() || meta.nlink() != 1 || meta.mode() & 0o111 != 0 {
        return Err(problem(Issue::UnsafePath, "unsafe downloaded file"));
    }
    Ok(())
}

#[test]
fn torn_slot_keeps_the_previous_prefix_and_tombstone_revokes_it() -> Result<()> {
    let path = tempfile::tempdir()?;
    let room = Dir::open(path.path())?;
    let index = Checkpoints::create(&room, &[1; 32], 1)?;
    let saved = Saved {
        bytes: 80,
        version: [2; 32],
        digest: [3; 32],
        complete: false,
    };
    let seq = index.record(0, 0, Some(saved))?;
    index.sync()?;
    index.file.write_all_at(&[1, 2, 3], index.offset(0, 0)?)?;
    let head = index.read(0)?;
    assert_eq!(head.0, seq);
    assert_eq!(head.1.unwrap().bytes, 80);
    let next = index.record(0, seq, None)?;
    index.sync()?;
    assert_eq!(index.read(0)?.0, next);
    assert!(index.read(0)?.1.is_none());
    assert!(matches!(
        Checkpoints::open(&room, &[2; 32], 1)?,
        Index::Changed
    ));
    Ok(())
}
