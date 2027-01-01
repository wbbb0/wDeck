use crate::{headers::strong, Cancellation, Error};
use sha2::{Digest, Sha256};
use std::{fs::File, ops::Range, os::unix::fs::FileExt};
use url::Url;

const MAGIC: &[u8; 4] = b"HDE1";
const SEGMENTS: u64 = 4096;
const BLOCK: u64 = 8 << 20;
pub(super) const THRESHOLD: u64 = 2 * BLOCK;

#[derive(Clone)]
pub(super) struct Prefix {
    pub bytes: u64,
    pub digest: [u8; 32],
}

/// Opaque, versioned and bounded. Protect as private data. The checksum
/// detects accidental corruption, it does not authenticate the caller.
#[derive(Clone)]
pub struct Checkpoint {
    pub(super) source: [u8; 32],
    pub(super) resource: [u8; 32],
    pub(super) tag: String,
    total: u64,
    block: u64,
    pub(super) sequence: u64,
    pub(super) prefixes: Vec<Prefix>,
}

pub(super) fn identity(url: &Url) -> [u8; 32] {
    Sha256::digest(url.as_str()).into()
}

impl Checkpoint {
    pub(super) fn new(source: &Url, resource: &Url, tag: String, total: u64) -> Self {
        let block = BLOCK.max(total.div_ceil(SEGMENTS));
        Self {
            source: identity(source),
            resource: identity(resource),
            tag,
            total,
            block,
            sequence: 0,
            prefixes: vec![
                Prefix {
                    bytes: 0,
                    digest: Sha256::digest([]).into()
                };
                total.div_ceil(block) as usize
            ],
        }
    }

    pub fn bytes(&self) -> u64 {
        self.prefixes.iter().map(|p| p.bytes).sum()
    }
    pub fn total(&self) -> u64 {
        self.total
    }
    pub fn sequence(&self) -> u64 {
        self.sequence
    }

    pub fn ranges(&self) -> impl Iterator<Item = (Range<u64>, u64)> + '_ {
        self.prefixes.iter().enumerate().map(|(i, prefix)| {
            let start = i as u64 * self.block;
            (start..(start + self.block).min(self.total), prefix.bytes)
        })
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(128 + self.tag.len() + 40 * self.prefixes.len());
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&self.source);
        out.extend_from_slice(&self.resource);
        for n in [self.total, self.block, self.sequence, self.tag.len() as u64] {
            out.extend(n.to_le_bytes());
        }
        out.extend(self.tag.as_bytes());
        for prefix in &self.prefixes {
            out.extend(prefix.bytes.to_le_bytes());
            out.extend(prefix.digest);
        }
        let digest = Sha256::digest(&out);
        out.extend(digest);
        out
    }

    pub fn decode(data: &[u8]) -> Result<Self, Error> {
        use Error::InvalidCheckpoint as Bad;
        if !(132..=164_228).contains(&data.len()) {
            return Err(Bad);
        }
        let (mut body, checksum) = data.split_at(data.len() - 32);
        if Sha256::digest(body)[..] != *checksum || take::<4>(&mut body)? != *MAGIC {
            return Err(Bad);
        }
        let source = take(&mut body)?;
        let resource = take(&mut body)?;
        let total = number(&mut body)?;
        let block = number(&mut body)?;
        let sequence = number(&mut body)?;
        let len = number(&mut body)?;
        if !(THRESHOLD..=i64::MAX as u64).contains(&total)
            || !(BLOCK..=total).contains(&block)
            || total.div_ceil(block) > SEGMENTS
            || sequence == 0
            || sequence == u64::MAX
            || len > 256
        {
            return Err(Bad);
        }
        let count = total.div_ceil(block) as usize;
        if body.len() != count * 40 + len as usize {
            return Err(Bad);
        }
        let (raw, rest) = body.split_at(len as usize);
        body = rest;
        let tag = std::str::from_utf8(raw).map_err(|_| Bad)?;
        if !strong(tag) {
            return Err(Bad);
        }
        let mut prefixes = Vec::with_capacity(count);
        for i in 0..count {
            let bytes = number(&mut body)?;
            let digest = take(&mut body)?;
            if bytes > block.min(total - i as u64 * block)
                || (bytes == 0 && digest != <[u8; 32]>::from(Sha256::digest([])))
            {
                return Err(Bad);
            }
            prefixes.push(Prefix { bytes, digest });
        }
        Ok(Self {
            source,
            resource,
            tag: tag.to_owned(),
            total,
            block,
            sequence,
            prefixes,
        })
    }

    /// Read each persisted byte once on reopen and keep hash state only for
    /// unfinished segments. No checkpoint flush needs to reread the file.
    pub(super) fn verify(
        &self,
        file: &File,
        source: &Url,
        cancel: &Cancellation,
    ) -> Result<Vec<(usize, Sha256)>, Error> {
        if self.source != identity(source) {
            return Err(Error::Changed);
        }
        let mut work = Vec::new();
        let mut buf = vec![0; 128 * 1024];
        for (i, (range, bytes)) in self.ranges().enumerate() {
            let mut hash = Sha256::new();
            let mut offset = range.start;
            while offset < range.start + bytes {
                if cancel.is_cancelled() {
                    return Err(Error::Cancelled);
                }
                let size = (range.start + bytes - offset).min(buf.len() as u64) as usize;
                match file.read_exact_at(&mut buf[..size], offset) {
                    Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                        return Err(Error::InvalidCheckpoint)
                    }
                    result => result?,
                }
                hash.update(&buf[..size]);
                offset += size as u64;
            }
            if <[u8; 32]>::from(hash.clone().finalize()) != self.prefixes[i].digest {
                return Err(Error::InvalidCheckpoint);
            }
            if offset < range.end {
                work.push((i, hash));
            }
        }
        Ok(work)
    }
}

fn take<const N: usize>(input: &mut &[u8]) -> Result<[u8; N], Error> {
    let (bytes, rest) = input.split_first_chunk().ok_or(Error::InvalidCheckpoint)?;
    *input = rest;
    Ok(*bytes)
}

fn number(input: &mut &[u8]) -> Result<u64, Error> {
    Ok(u64::from_le_bytes(take(input)?))
}
