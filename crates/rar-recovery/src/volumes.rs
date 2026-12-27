//! .rev files carry a complete RAR5 volume table. Names alone cannot
//! establish group membership, nor can a set that replaces every input.
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use crate::regular;
use anyhow::{ensure, Result};
use unrar_rs::{
    assess_volume_set, restore_volume_set, DataVolumeStatus, RestoreSet, StreamRestoreOptions,
    VolumeRestoreError, VolumeSource,
};
use wdeck_storage::{recovery_space, Limits, RECOVERY_MAX_VOLUMES as MAX};

#[derive(Debug, Eq, PartialEq)]
struct Table {
    expected: Vec<(u64, u32)>,
    recovery: usize,
}

fn short(b: &[u8]) -> usize {
    u16::from_le_bytes([b[0], b[1]]) as usize
}
fn word(b: &[u8]) -> u32 {
    u32::from_le_bytes(b[..4].try_into().unwrap())
}

// Bound the slot vectors before calling the streaming decoder, including
// volumes after the last surviving file. It rechecks every recovery payload.
fn header(file: &mut File) -> io::Result<Option<(Table, usize)>> {
    let mut prefix = [0; 16];
    file.read_exact(&mut prefix)?;
    let len = word(&prefix[12..]) as usize;
    if &prefix[..8] != b"Rar!\x1aRev" || !(23..=11 + 12 * MAX).contains(&len) {
        return Ok(None);
    }
    let mut bytes = vec![0; len];
    file.read_exact(&mut bytes)?;
    let mut checksum = crc32fast::Hasher::new();
    checksum.update(&prefix[12..]);
    checksum.update(&bytes);
    if checksum.finalize() != word(&prefix[8..]) || bytes[0] != 1 {
        return Ok(None);
    }
    let data = short(&bytes[1..]);
    let recovery = short(&bytes[3..]);
    let number = short(&bytes[5..]);
    if data == 0
        || data + recovery > MAX
        || !(data..data + recovery).contains(&number)
        || len != 11 + 12 * data
    {
        return Ok(None);
    }
    let expected = bytes[11..]
        .as_chunks::<12>()
        .0
        .iter()
        .map(|part| {
            (
                u64::from_le_bytes(part[..8].try_into().unwrap()),
                word(&part[8..]),
            )
        })
        .collect();
    Ok(Some((Table { expected, recovery }, number - data)))
}

struct Sources {
    volumes: Vec<PathBuf>,
    parity: Vec<Option<PathBuf>>,
}

fn read(path: &Path, mut offset: u64, mut out: &mut [u8]) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;
    let file = regular(path, false)?;
    let original = out.len();
    while !out.is_empty() {
        match file.read_at(out, offset) {
            Ok(0) => break,
            Ok(n) => {
                offset += n as u64;
                out = &mut out[n..];
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(original - out.len())
}

impl VolumeSource for Sources {
    fn read_data(&mut self, index: usize, offset: u64, into: &mut [u8]) -> io::Result<usize> {
        read(
            self.volumes.get(index).ok_or(io::ErrorKind::InvalidData)?,
            offset,
            into,
        )
    }
    fn read_recovery(&mut self, index: usize, offset: u64, into: &mut [u8]) -> io::Result<usize> {
        read(
            self.parity
                .get(index)
                .and_then(Option::as_deref)
                .ok_or(io::ErrorKind::InvalidData)?,
            offset,
            into,
        )
    }
}

fn verified(file: &mut File, (length, crc): (u64, u32)) -> io::Result<bool> {
    if file.metadata()?.len() != length {
        return Ok(false);
    }
    let mut hash = crc32fast::Hasher::new();
    let mut buffer = vec![0; 256 * 1024];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    Ok(hash.finalize() == crc)
}

fn decoder<T>(result: std::result::Result<T, VolumeRestoreError>) -> Result<Option<T>> {
    match result {
        Ok(v) => Ok(Some(v)),
        Err(VolumeRestoreError::Io { source, .. }) => Err(source.into()),
        Err(_) => Ok(None),
    }
}

struct Output {
    path: PathBuf,
    written: u64,
    length: u64,
}
impl Output {
    fn append(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        if offset != self.written
            || bytes.is_empty()
            || self.length - self.written < bytes.len() as u64
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut file = OpenOptions::new()
            .append(true)
            .create_new(offset == 0)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&self.path)?;
        file.write_all(bytes)?;
        self.written += bytes.len() as u64;
        Ok(())
    }
}

pub fn repair(root: &Path, first: &str, limits: Limits) -> Result<bool> {
    let Some(width) = first
        .strip_prefix("archive.part")
        .and_then(|s| s.strip_suffix(".rar"))
        .map(str::len)
    else {
        return Ok(false);
    };
    ensure!((1..=6).contains(&width));
    let mut table = None;
    let mut pieces = Vec::new();
    let mut count = 0;
    let mut data_files = 0;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        count += 1;
        ensure!(count <= MAX.min(limits.entries));
        if path.extension().is_none_or(|s| s != "rev") {
            data_files += 1;
            continue;
        }
        let mut file = regular(&path, false)?;
        let (current, slot) = match header(&mut file) {
            Ok(Some(data)) => data,
            Ok(None) => continue,
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => continue,
            Err(error) => return Err(error.into()),
        };
        if path != root.join(format!("archive.part{:0width$}.rev", slot + 1))
            || table.as_ref().is_some_and(|t| t != &current)
        {
            return Ok(false);
        }
        table = Some(current);
        pieces.push((slot, path, file.metadata()?.len()));
    }
    let Some(table) = table else { return Ok(false) };
    let Some(total) = table
        .expected
        .iter()
        .try_fold(0u64, |sum, v| sum.checked_add(v.0))
    else {
        return Ok(false);
    };
    if total > limits.bytes
        || table.expected.iter().any(|v| v.0 < 8)
        || table.expected.len() > limits.entries
    {
        return Ok(false);
    }
    let mut source = Sources {
        volumes: (1..=table.expected.len())
            .map(|i| root.join(format!("archive.part{i:0width$}.rar")))
            .collect(),
        parity: vec![None; table.recovery],
    };
    let mut lens = vec![None; table.recovery];
    for (slot, path, len) in pieces {
        if lens[slot].replace(len).is_some() {
            return Ok(false);
        }
        source.parity[slot] = Some(path);
    }
    let mut data = Vec::new();
    for path in &source.volumes {
        data.push(match regular(path, false) {
            Ok(file) => Some(file.metadata()?.len()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        });
    }
    // No present input, including the selected volume, may sit outside the
    // corroborated table even if decoding a shorter prefix would succeed.
    if data.iter().flatten().count() != data_files {
        return Ok(false);
    }
    let set = RestoreSet::new(data, lens);
    let mut options = StreamRestoreOptions::default();
    options.workers = 2;
    options.memory_bytes = 32 * 1024 * 1024;
    let Some(check) = decoder(assess_volume_set(&set, &mut source, &[], &options))? else {
        return Ok(false);
    };
    if !check.is_sufficient() || check.data.len() != table.expected.len() {
        return Ok(false);
    }
    let mut corroborated = false;
    let mut needed = 0;
    let mut outputs = Vec::new();
    for (i, state) in check.data.iter().enumerate() {
        let (length, crc) = table.expected[i];
        if state.index != i || state.expected_len != Some(length) {
            return Ok(false);
        }
        if state.status == DataVolumeStatus::Valid {
            if !corroborated {
                let original = Path::new("/input").join(source.volumes[i].file_name().unwrap());
                match regular(&original, false) {
                    Ok(mut file) => corroborated = verified(&mut file, (length, crc))?,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                    Err(e) => return Err(e.into()),
                }
            }
            outputs.push(None);
        } else {
            needed += length;
            outputs.push(Some(Output {
                path: root.join(format!("restored-{i}")),
                length,
                written: 0,
            }));
        }
    }
    if !corroborated {
        return Ok(false);
    }
    if check.is_complete() {
        return Ok(true);
    }
    recovery_space(needed, limits)?;
    let Some(report) = decoder(restore_volume_set(
        &set,
        &mut source,
        &[],
        &options,
        &mut |index, offset, bytes| {
            outputs
                .get_mut(index)
                .and_then(Option::as_mut)
                .ok_or(io::ErrorKind::InvalidData)?
                .append(offset, bytes)
        },
    ))?
    else {
        return Ok(false);
    };
    if report.restored.len() != check.missing || report.restored.iter().any(|r| !r.verified) {
        return Ok(false);
    }
    for (index, output) in outputs.into_iter().enumerate() {
        let Some(output) = output else { continue };
        let mut file = regular(&output.path, false)?;
        if output.written != output.length || !verified(&mut file, table.expected[index])? {
            return Ok(false);
        }
        file.sync_all()?;
        fs::rename(output.path, &source.volumes[index])?;
    }
    File::open(root)?.sync_all()?;
    Ok(true)
}
