//! The libarchive pathname API is NUL-terminated. Check the length-delimited
//! names in both ZIP headers before accepting its strings, and independently
//! bind the decoder's EOF to the declared single-disk central directory.
use super::{catalog::PATH_BYTES, invalid};
use crate::{names::archive_path, problem, Issue, Limits, Result};
use std::{collections::HashSet, fs::File, os::unix::fs::FileExt, path::PathBuf};

fn short(bytes: &[u8]) -> u16 {
    u16::from_le_bytes(bytes[..2].try_into().unwrap())
}

fn word(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes[..4].try_into().unwrap())
}

fn long(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes[..8].try_into().unwrap())
}

fn read<const N: usize>(file: &File, offset: u64) -> Result<[u8; N]> {
    let mut bytes = [0; N];
    file.read_exact_at(&mut bytes, offset)
        .map_err(|_| invalid())?;
    Ok(bytes)
}

fn directory(file: &File) -> Result<(u64, u64, u64)> {
    let length = file.metadata()?.len();
    let mut tail = vec![0; length.min(22 + u64::from(u16::MAX)) as usize];
    let base = length - tail.len() as u64;
    file.read_exact_at(&mut tail, base)?;
    let mut ends = tail.windows(22).enumerate().filter(|(i, end)| {
        end.starts_with(b"PK\x05\x06") && i + 22 + short(&end[20..]) as usize == tail.len()
    });
    let (at, end) = ends.next().ok_or_else(invalid)?;
    let offset = base + at as u64;
    if ends.next().is_some() || word(&end[4..]) != 0 || short(&end[8..]) != short(&end[10..]) {
        return Err(invalid());
    }
    let count = short(&end[10..]);
    let size = word(&end[12..]);
    let start = word(&end[16..]);
    let locator = offset
        .checked_sub(20)
        .map(|at| read::<20>(file, at))
        .transpose()?;
    if let Some(locator) = locator.filter(|v| v.starts_with(b"PK\x06\x07")) {
        let at = long(&locator[8..]);
        let record = read::<56>(file, at)?;
        if word(&locator[4..]) != 0
            || word(&locator[16..]) != 1
            || !record.starts_with(b"PK\x06\x06")
            || long(&record[4..]) < 44
            || at
                .checked_add(12)
                .and_then(|v| v.checked_add(long(&record[4..])))
                != Some(offset - 20)
            || long(&record[16..]) != 0
            || long(&record[24..]) != long(&record[32..])
        {
            return Err(invalid());
        }
        let entries = long(&record[32..]);
        let bytes = long(&record[40..]);
        let begin = long(&record[48..]);
        if count != u16::MAX && u64::from(count) != entries
            || size != u32::MAX && u64::from(size) != bytes
            || start != u32::MAX && u64::from(start) != begin
            || begin.checked_add(bytes) != Some(at)
        {
            return Err(invalid());
        }
        return Ok((entries, begin, at));
    }
    if u64::from(start) + u64::from(size) != offset {
        return Err(invalid());
    }
    Ok((u64::from(count), u64::from(start), offset))
}

fn local_offset(file: &File, header: &[u8], extra: u64) -> Result<u64> {
    let offset = word(&header[42..]);
    if offset != u32::MAX {
        return Ok(u64::from(offset));
    }
    // ZIP64 extended information fields occur only for saturated values,
    // in order of uncompressed size, compressed size and local header offset.
    let skip = 8
        * (usize::from(word(&header[24..]) == u32::MAX)
            + usize::from(word(&header[20..]) == u32::MAX));
    let mut bytes = vec![0; short(&header[30..]) as usize];
    file.read_exact_at(&mut bytes, extra)
        .map_err(|_| invalid())?;
    let mut block = bytes.as_slice();
    while block.len() >= 4 {
        let len = short(&block[2..]) as usize;
        if block.len() < len + 4 {
            return Err(invalid());
        }
        if short(block) == 1 && len >= skip + 8 {
            return Ok(long(&block[4 + skip..]));
        }
        block = &block[len + 4..];
    }
    Err(invalid())
}

pub(super) fn names(limits: Limits) -> Result<HashSet<PathBuf>> {
    let file = File::open("/input/archive.zip")?;
    let (count, start, end) = directory(&file)?;
    if count > limits.entries as u64 {
        return Err(problem(Issue::Limit, "too many ZIP members"));
    }
    let mut names = HashSet::new();
    let mut cursor = start;
    let mut budget = PATH_BYTES;
    for _ in 0..count {
        let header = read::<46>(&file, cursor)?;
        let len = short(&header[28..]) as usize;
        if !header.starts_with(b"PK\x01\x02")
            || short(&header[34..]) != 0
            || !(1..=4096).contains(&len)
        {
            return Err(invalid());
        }
        let mut raw = vec![0; len];
        file.read_exact_at(&mut raw, cursor + 46)
            .map_err(|_| invalid())?;
        let extra = cursor + 46 + len as u64;
        cursor = extra + u64::from(short(&header[30..])) + u64::from(short(&header[32..]));
        if cursor > end || raw.contains(&0) || !raw.is_ascii() && short(&header[8..]) & 0x800 == 0 {
            return Err(invalid());
        }
        let offset = local_offset(&file, &header, extra)?;
        let local = read::<30>(&file, offset)?;
        if !local.starts_with(b"PK\x03\x04")
            || short(&local[26..]) as usize != len
            || local[6..10] != header[8..12]
            || offset + 30 + len as u64 + u64::from(short(&local[28..])) > start
        {
            return Err(invalid());
        }
        let mut other = vec![0; len];
        file.read_exact_at(&mut other, offset + 30)
            .map_err(|_| invalid())?;
        if raw != other {
            return Err(invalid());
        }
        let name = std::str::from_utf8(&raw).map_err(|_| invalid())?;
        let path = archive_path(name, name.ends_with(['/', '\\']), limits.depth)?;
        budget = budget
            .checked_sub(path.as_os_str().len())
            .ok_or_else(|| problem(Issue::Limit, "ZIP names exceed budget"))?;
        if !names.insert(path) {
            return Err(problem(Issue::Conflict, "duplicate ZIP member"));
        }
    }
    if cursor != end {
        return Err(invalid());
    }
    Ok(names)
}
