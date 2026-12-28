use crate::{read_file_bounded, regular_file};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{self, BufReader, Read, Seek, SeekFrom},
    path::Path,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Kind {
    Game,
    Demo,
    Other,
}

pub(crate) struct AppInfo {
    pub(crate) name: Option<String>,
    pub(crate) kind: Kind,
}

pub(crate) fn read_info(root: &Path, wanted: &BTreeSet<u32>) -> BTreeMap<u32, AppInfo> {
    read_info_inner(
        wanted,
        u64::MAX,
        &|| false,
        || root.join("appcache/appinfo").is_dir(),
        |name| Ok(regular_file(&root.join(name)).ok()),
    )
    .unwrap_or_default()
}

pub(crate) fn read_info_limited(
    root: &Path,
    wanted: &BTreeSet<u32>,
    cancelled: &dyn Fn() -> bool,
) -> BTreeMap<u32, AppInfo> {
    read_info_limited_with(
        wanted,
        cancelled,
        || root.join("appcache/appinfo").is_dir(),
        |name| Ok(regular_file(&root.join(name)).ok()),
    )
    .unwrap_or_default()
}

/// A strict caller can observe the exact descriptors consumed by the parser.
/// None means absent. Ordinary discovery also tolerates inaccessible files.
pub(crate) fn read_info_limited_with(
    wanted: &BTreeSet<u32>,
    cancelled: &dyn Fn() -> bool,
    try_shards: impl FnOnce() -> bool,
    open: impl FnMut(&Path) -> io::Result<Option<File>>,
) -> io::Result<BTreeMap<u32, AppInfo>> {
    let deadline = Instant::now() + Duration::from_millis(750);
    let stop = || cancelled() || Instant::now() >= deadline;
    read_info_inner(wanted, 96 * 1024 * 1024, &stop, try_shards, open)
}

fn read_info_inner(
    wanted: &BTreeSet<u32>,
    mut budget: u64,
    stop: &dyn Fn() -> bool,
    try_shards: impl FnOnce() -> bool,
    mut open: impl FnMut(&Path) -> io::Result<Option<File>>,
) -> io::Result<BTreeMap<u32, AppInfo>> {
    if wanted.is_empty() || stop() {
        return Ok(BTreeMap::new());
    }
    let mut result = BTreeMap::new();
    let cache = Path::new("appcache");
    if try_shards() {
        let mut shards = BTreeMap::<u8, BTreeSet<u32>>::new();
        for &id in wanted {
            shards.entry(shard_for(id)).or_default().insert(id);
        }
        for (index, apps) in shards {
            if stop() || budget == 0 {
                break;
            }
            let path = cache
                .join("appinfo")
                .join(format!("appinfo_{index:02x}.vdf"));
            let limit = budget.min(32 * 1024 * 1024);
            let Some(file) = open(&path)? else { continue };
            if let Ok(bytes) = read_file_bounded(file, limit as usize) {
                budget -= bytes.len() as u64;
                read_shard(index, &bytes, &apps, &mut result, stop);
            }
        }
    }
    if result.len() < wanted.len() && !stop() {
        if let Some(file) = open(&cache.join("appinfo.vdf"))? {
            let remaining = wanted
                .iter()
                .filter(|id| !result.contains_key(id))
                .copied()
                .collect();
            let _ = read_monolithic(file, &remaining, &mut result, budget, stop);
        }
    }
    Ok(result)
}

fn shard_for(mut id: u32) -> u8 {
    id ^= id >> 16;
    id = id.wrapping_mul(0x85EBCA6B);
    id ^= id >> 13;
    id = id.wrapping_mul(0xC2B2AE35);
    (id ^ (id >> 16)) as u8
}

fn read_monolithic(
    file: File,
    wanted: &BTreeSet<u32>,
    result: &mut BTreeMap<u32, AppInfo>,
    budget: u64,
    stop: &dyn Fn() -> bool,
) -> Option<()> {
    if stop() {
        return None;
    }
    let length = file.metadata().ok()?.len();
    if length > budget.min(512 * 1024 * 1024) {
        return None;
    }
    let mut reader = BufReader::new(file);
    let mut header = [0; 8];
    reader.read_exact(&mut header).ok()?;
    let magic = u32_at(&header, 0)?;
    let version = match magic {
        0x07564427..=0x07564429 => magic as u8,
        _ => return None,
    };
    let keys_data;
    let (keys, limit, mut position) = if version == 41 {
        reader.read_exact(&mut header).ok()?;
        let offset = u64::from_le_bytes(header);
        let size = length.checked_sub(offset)?;
        if offset < 16 || !(4..=16 * 1024 * 1024).contains(&size) {
            return None;
        }
        reader.seek(SeekFrom::Start(offset)).ok()?;
        let mut bytes = vec![0; size as usize];
        reader.read_exact(&mut bytes).ok()?;
        keys_data = bytes;
        let keys = string_table(keys_data.get(4..)?, u32_at(&keys_data, 0)? as usize)?;
        reader.seek(SeekFrom::Start(16)).ok()?;
        (Some(keys), offset, 16)
    } else {
        (None, length, 8)
    };
    let record_prefix = if version == 39 { 40 } else { 60 };
    let mut found = 0;
    while position + 8 <= limit && found < wanted.len() {
        if stop() {
            break;
        }
        reader.read_exact(&mut header).ok()?;
        let id = u32_at(&header, 0)?;
        if id == 0 {
            break;
        }
        let size = u32_at(&header, 4)? as usize;
        let next = position + 8 + size as u64;
        if size < record_prefix || next > limit {
            return None;
        }
        if wanted.contains(&id) && size <= 4 * 1024 * 1024 {
            let mut bytes = vec![0; size];
            reader.read_exact(&mut bytes).ok()?;
            if let Some(info) = common_info(bytes.get(record_prefix..)?, keys.as_deref()) {
                result.insert(id, info);
                found += 1;
            }
        } else {
            reader.seek_relative(size as i64).ok()?;
        }
        position = next;
    }
    Some(())
}

fn read_shard(
    index: u8,
    bytes: &[u8],
    wanted: &BTreeSet<u32>,
    result: &mut BTreeMap<u32, AppInfo>,
    stop: &dyn Fn() -> bool,
) -> Option<()> {
    if u32_at(bytes, 0)? != 0x0756442A
        || u32_at(bytes, 8)? != u32::from(index)
        || u32_at(bytes, 12)? != 256
    {
        return None;
    }
    let count = u32_at(bytes, 16)? as usize;
    if count > 100_000 {
        return None;
    }
    let table_start = 44_usize.checked_add(u32_at(bytes, 20)? as usize)?;
    let data_start = table_start.checked_add(u32_at(bytes, 28)? as usize)?;
    let data_end = data_start.checked_add(u32_at(bytes, 32)? as usize)?;
    let names = string_table(
        bytes.get(table_start..data_start)?,
        u32_at(bytes, 24)? as usize,
    )?;
    let mut entries = bytes.get(44..table_start)?;
    let data = bytes.get(data_start..data_end)?;
    for entry in 0..count {
        if entry % 256 == 0 && stop() {
            return None;
        }
        let id = u32_at(entries, 0)?;
        let offset = u32_at(entries, 4)? as usize;
        let length = u32_at(entries, 8)? as usize;
        let size = u32_at(entries, 12)? as usize;
        let summary = entries.get(16..16_usize.checked_add(size)?)?;
        entries = entries.get(16 + size..)?;
        if !wanted.contains(&id) {
            continue;
        }
        let flags = u32_at(summary, 37)?;
        let kind = match flags {
            1 => Kind::Game,
            8 => Kind::Demo,
            0 => continue,
            _ => Kind::Other,
        };
        if kind == Kind::Other {
            result.insert(id, AppInfo { name: None, kind });
            continue;
        }
        if !(20..=4 * 1024 * 1024).contains(&length) {
            continue;
        }
        let blob = data.get(offset.checked_add(20)?..offset.checked_add(length)?)?;
        if let Some(info) = common_info(blob, Some(&names)).filter(|info| info.kind == kind) {
            result.insert(id, info);
        }
    }
    Some(())
}

fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?,
    ))
}

fn string_table(bytes: &[u8], count: usize) -> Option<Vec<&str>> {
    if count > 260_000 {
        return None;
    }
    let mut fields = bytes.split(|byte| *byte == 0);
    (0..count)
        .map(|_| std::str::from_utf8(fields.next()?).ok())
        .collect()
}

struct BinaryKv<'a> {
    data: &'a [u8],
    keys: Option<&'a [&'a str]>,
    budget: usize,
}

impl<'a> BinaryKv<'a> {
    fn byte(&mut self) -> Option<u8> {
        let (&byte, remainder) = self.data.split_first()?;
        self.data = remainder;
        Some(byte)
    }

    fn key(&mut self) -> Option<&'a str> {
        if let Some(keys) = self.keys {
            let index = u32_at(self.data, 0)? as usize;
            self.data = self.data.get(4..)?;
            keys.get(index).copied()
        } else {
            std::str::from_utf8(self.string()?).ok()
        }
    }

    fn string(&mut self) -> Option<&'a [u8]> {
        let end = self.data.iter().position(|byte| *byte == 0)?;
        let value = self.data.get(..end)?;
        self.data = self.data.get(end + 1..)?;
        Some(value)
    }

    fn skip_value(&mut self, ty: u8, depth: usize) -> Option<()> {
        match ty {
            0 if depth < 24 => loop {
                let (ty, _) = self.next()?;
                if ty == 8 {
                    break;
                }
                self.skip_value(ty, depth + 1)?;
            },
            1 => {
                self.string()?;
            }
            2 | 3 | 4 | 6 => {
                self.data = self.data.get(4..)?;
            }
            5 => {
                let length = self
                    .data
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .position(|unit| *unit == [0, 0])?;
                self.data = self.data.get(length * 2 + 2..)?;
            }
            7 | 10 => {
                self.data = self.data.get(8..)?;
            }
            _ => return None,
        }
        Some(())
    }

    fn next(&mut self) -> Option<(u8, &'a str)> {
        self.budget = self.budget.checked_sub(1)?;
        let ty = self.byte()?;
        if ty == 8 {
            Some((ty, ""))
        } else {
            Some((ty, self.key()?))
        }
    }
}

fn common_info<'a>(bytes: &'a [u8], keys: Option<&'a [&'a str]>) -> Option<AppInfo> {
    let mut reader = BinaryKv {
        data: bytes,
        keys,
        budget: 100_000,
    };
    if !matches!(reader.next()?, (0, "appinfo")) {
        return None;
    }
    loop {
        let (ty, key) = reader.next()?;
        if ty == 8 {
            return None;
        }
        if ty == 0 && key.eq_ignore_ascii_case("common") {
            break;
        }
        reader.skip_value(ty, 0)?;
    }
    let mut name = None;
    let mut kind = None;
    loop {
        let (ty, key) = reader.next()?;
        if ty == 8 {
            break;
        }
        if ty == 1 && key.eq_ignore_ascii_case("name") {
            name = clean_name(&String::from_utf8_lossy(reader.string()?));
        } else if ty == 1 && key.eq_ignore_ascii_case("type") {
            let value = reader.string()?;
            kind = Some(if value.eq_ignore_ascii_case(b"game") {
                Kind::Game
            } else if value.eq_ignore_ascii_case(b"demo") {
                Kind::Demo
            } else {
                Kind::Other
            });
        } else {
            reader.skip_value(ty, 0)?;
        }
    }
    Some(AppInfo { name, kind: kind? })
}

pub(crate) fn clean_name(raw: &str) -> Option<String> {
    let name = raw
        .chars()
        .filter(|ch| {
            !ch.is_control() && !matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .take(240)
        .collect::<String>();
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_current_sharded_metadata_from_its_common_section() {
        let id = 42;
        let index = shard_for(id);
        let table = b"appinfo\0common\0name\0type\0";
        let mut blob = vec![0; 20];
        blob.extend_from_slice(&[0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 2, 0, 0, 0]);
        blob.extend_from_slice(b"Sharded game\0\x01\x03\x00\x00\x00Game\0\x08\x08\x08");
        let summary_size = 41_u32;
        let index_size = 16 + summary_size;
        let mut shard = Vec::new();
        for value in [
            0x0756442A,
            1,
            u32::from(index),
            256,
            1,
            index_size,
            4,
            table.len() as u32,
            blob.len() as u32,
            0,
            0,
            id,
            0,
            blob.len() as u32,
            summary_size,
        ] {
            shard.extend_from_slice(&value.to_le_bytes());
        }
        shard.resize(shard.len() + 37, 0);
        shard.extend_from_slice(&1_u32.to_le_bytes());
        shard.extend_from_slice(table);
        shard.extend_from_slice(&blob);
        let mut metadata = BTreeMap::new();
        let wanted = BTreeSet::from([id]);
        assert!(read_shard(index, &shard, &wanted, &mut metadata, &|| true).is_none());
        assert!(metadata.is_empty());
        read_shard(index, &shard, &wanted, &mut metadata, &|| false).unwrap();
        assert_eq!(metadata[&id].name.as_deref(), Some("Sharded game"));
        assert_eq!(metadata[&id].kind, Kind::Game);
    }
}
