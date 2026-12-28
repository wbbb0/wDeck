//! NUP v1 is a container shared by two platforms. Read the base record, not
//! the filename, and never infer platform compatibility from an opaque ID.
//! Do not unpack, decompress, follow names or read any game payload here.
use crate::artwork::{cache_icon_image, decode_image};
use crate::{display_text, CachedImage, ImageSource, MetadataError, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{fs::File, os::unix::fs::FileExt, path::Path};

const MAX_TOC: u64 = 64 * 1024 * 1024;
const MAX_METADATA: u64 = 8 * 1024 * 1024;
const MAX_PACKAGES: usize = 512;
const INVALID: MetadataError = MetadataError::InvalidNup;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct NupEvidence {
    pub native_id: u64,
    pub title: Option<String>,
    pub aliases: Vec<String>,
    pub publisher: Option<String>,
    pub icon: Option<CachedImage>,
}

struct Base {
    id: u64,
    meta: u64,
    len: u64,
}

// Field offsets below are constants into already size-checked records.
fn u32_at(record: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(record[offset..offset + 4].try_into().unwrap())
}

fn u64_at(record: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(record[offset..offset + 8].try_into().unwrap())
}

fn require(ok: bool) -> Result<()> {
    ok.then_some(()).ok_or(INVALID)
}

fn block(file: &File, offset: u64, size: u64, limit: u64) -> Result<Vec<u8>> {
    if size > limit {
        return Err(MetadataError::TooLarge);
    }
    let mut bytes = vec![0; size as usize];
    file.read_exact_at(&mut bytes, offset)
        .map_err(|_| INVALID)?;
    Ok(bytes)
}

fn read_base(file: &File) -> Result<Base> {
    let info = file
        .metadata()
        .map_err(|_| MetadataError::LocalFileUnavailable)?;
    let header = block(file, 0, 128, 128)?;
    let toc_len = u64_at(&header, 0x10);
    let toc_end = toc_len.checked_add(128).ok_or(INVALID)?;
    let blob = u64_at(&header, 0x38);
    let packages = u32_at(&header, 0x48) as usize;
    require(
        info.is_file()
            && &header[..8] == b"NUP\x01\x80\0\x01\0"
            && u64_at(&header, 8) == 128
            && toc_len >= 48
            && toc_end <= blob
            && blob.is_multiple_of(16)
            && blob <= info.len()
            && u64_at(&header, 0x40) == info.len()
            && packages > 0
            && u32_at(&header, 0x4c) == 0,
    )?;
    if packages > MAX_PACKAGES {
        return Err(MetadataError::TooLarge);
    }
    let toc = block(file, 128, toc_len, MAX_TOC)?;
    require(
        Sha256::digest(&toc)[..] == header[0x18..0x38]
            && &toc[..4] == b"TOC\x01"
            && u32_at(&toc, 4) as usize == packages,
    )?;
    let dirs = u64_at(&toc, 8);
    let files = u64_at(&toc, 16);
    let pool = u64_at(&toc, 24);
    let strings = u64_at(&toc, 32);
    let pool_end = pool.checked_add(strings).ok_or(INVALID)?;
    // Bound every count before narrowing or multiplying. There is one tree
    // per package. Its root is not the child of another directory.
    require(
        dirs >= packages as u64
            && dirs <= toc_len / 24
            && files <= toc_len / 80
            // Producers may include zero alignment bytes in the hashed TOC.
            && (pool_end == toc_len || pool_end.checked_next_multiple_of(16) == Some(toc_len))
            && toc[pool_end as usize..].iter().all(|&byte| byte == 0),
    )?;
    let (dirs, files, pool) = (dirs as usize, files as usize, pool as usize);
    let dir_start = 48 + 64 * packages;
    let file_start = dir_start + 24 * dirs;
    let child_start = file_start + 80 * files;
    let slots = dirs + files - packages;
    require(child_start + 4 * slots == pool)?;
    let mut base = None;
    let mut standalone_update = false;
    let mut occupied = Vec::with_capacity(files + packages);
    let mut roots = Vec::with_capacity(packages);
    for record in toc[48..dir_start].as_chunks::<64>().0 {
        let id = u64_at(record, 0);
        let root = u32_at(record, 8) as usize;
        let meta = u64_at(record, 32);
        let len = u64::from(u32_at(record, 40));
        require(
            id != 0
                && root < dirs
                && record[25] <= 1
                && [12, 16].iter().all(|&off| {
                    let index = u32_at(record, off);
                    index == u32::MAX || (index as usize) < dirs
                }),
        )?;
        roots.push(root);
        if len > 0 {
            let end = meta.checked_add(len).ok_or(INVALID)?;
            // Metadata may precede the blob or live inside it, never straddle it.
            require(meta >= toc_end && end <= info.len() && (end <= blob || meta >= blob))?;
            occupied.push((meta, end, None));
        } else {
            require(meta == 0 || (toc_end..=info.len()).contains(&meta))?;
        }
        match record[24] {
            0 if base.is_none() && record[25] == 0 => base = Some(Base { id, meta, len }),
            1 => standalone_update |= record[25] != 0,
            2 if record[25] == 0 => {}
            _ => return Err(INVALID),
        }
    }
    let base = base.ok_or(MetadataError::MissingNupBase)?;
    require(!standalone_update)?;

    let valid_name =
        |record: &[u8]| u64::from(u32_at(record, 0)) + u64::from(u32_at(record, 4)) <= strings;
    let mut seen = vec![false; dirs + files];
    let mut seen_slots = vec![false; slots];
    while let Some(node) = roots.pop() {
        require(node < seen.len() && !seen[node])?;
        seen[node] = true;
        if node < dirs {
            let start = dir_start + 24 * node;
            let record = &toc[start..start + 24];
            let first = u32_at(record, 8) as usize;
            let count = u32_at(record, 12) as usize;
            require(valid_name(record) && first <= slots && count <= slots - first)?;
            for (slot, used) in seen_slots.iter_mut().enumerate().skip(first).take(count) {
                require(!*used)?;
                *used = true;
                roots.push(u32_at(&toc, child_start + 4 * slot) as usize);
            }
        }
    }
    require(seen.iter().all(|v| *v))?;
    for (index, record) in toc[file_start..child_start]
        .as_chunks::<80>()
        .0
        .iter()
        .enumerate()
    {
        let raw = u64_at(record, 8);
        let start = u64_at(record, 16);
        let stored = u64_at(record, 24);
        let end = start.checked_add(stored).ok_or(INVALID)?;
        require(valid_name(record) && record[64] <= 1 && record[65] == 0)?;
        if raw == 0 {
            require(stored == 0 && start == 0 && record[64] == 0)?;
        } else {
            require(
                start >= blob
                    && start.is_multiple_of(16)
                    && end <= info.len()
                    && stored > 0
                    && (record[64] == 1 || raw == stored),
            )?;
            occupied.push((start, end, Some(index)));
        }
    }
    // Equal extents may be shared by identical files. No partial overlap,
    // and no metadata block may be interpreted as a game-file extent.
    occupied.sort_unstable();
    for pair in occupied.windows(2) {
        let [(a, end, left), (b, next, right)] = pair else {
            unreachable!()
        };
        if end > b {
            let record = |i: usize| &toc[file_start + i * 80 + 8..file_start + i * 80 + 66];
            require(
                a == b
                    && end == next
                    && record(left.ok_or(INVALID)?) == record(right.ok_or(INVALID)?),
            )?;
        }
    }
    Ok(base)
}

/// Verify the title of the already-open file without changing its offset or
/// parsing images. Intended for repair and launch workers, never the UI.
pub fn nup_title_id(file: &File) -> Result<u64> {
    read_base(file).map(|base| base.id)
}

pub fn inspect_nup_file(file: File, cache_dir: Option<&Path>) -> Result<NupEvidence> {
    let base = read_base(&file)?;
    let mut result = NupEvidence {
        native_id: base.id,
        title: None,
        aliases: vec![],
        publisher: None,
        icon: None,
    };
    // Optional metadata is not required for a valid base to appear offline.
    if base.len == 0 || base.len > MAX_METADATA {
        return Ok(result);
    }
    let bytes = block(&file, base.meta, base.len, MAX_METADATA)?;
    let mut fields = bytes.as_slice();
    let mut titles: Vec<Localized<'_>> = Vec::new();
    let mut icons: Vec<Localized<'_>> = Vec::new();
    for _ in 0..256 {
        if fields.len() < 8 {
            break;
        }
        let kind = u16::from_le_bytes([fields[0], fields[1]]);
        let len = u32_at(fields, 4) as usize;
        let Some((value, rest)) = fields[8..].split_at_checked(len) else {
            break;
        };
        fields = rest;
        match kind {
            3 => icons.push((&[], value)),
            5 => titles.push((&[], value)),
            6 => result.publisher = label(value),
            9 => localized(value, &mut titles),
            10 => localized(value, &mut icons),
            _ => {}
        }
    }
    // The default is the only package-level name. There is no original
    // language marker, so retain the producer's order for translations.
    titles.sort_by_key(|(tag, _)| !tag.is_empty());
    for title in titles.into_iter().filter_map(|(_, data)| label(data)) {
        if result.title.is_none() {
            result.title = Some(title);
        } else if result.aliases.len() < 16
            && result.title.as_ref() != Some(&title)
            && !result.aliases.contains(&title)
        {
            result.aliases.push(title);
        }
    }
    if let Some(cache) = cache_dir {
        // Only artwork follows the UI locale. An empty tag is the default.
        icons.sort_by_cached_key(|(tag, _)| match tag.to_ascii_lowercase().as_slice() {
            b"zh-hans" | b"zh-cn" => 0,
            b"zh" => 1,
            b"zh-hant" | b"zh-tw" | b"zh-hk" => 2,
            b"" => 3,
            _ => 4,
        });
        for (_, bytes) in icons
            .into_iter()
            .filter(|(_, bytes)| {
                bytes.len() <= 2 * 1024 * 1024
                    && (bytes.starts_with(b"\xff\xd8") || bytes.starts_with(b"\x89PNG"))
            })
            .take(2)
        {
            if let Ok((image, _)) = decode_image(bytes) {
                result.icon = cache_icon_image(image, ImageSource::Local, cache).ok();
                break;
            }
        }
    }
    Ok(result)
}

fn label(data: &[u8]) -> Option<String> {
    if data.len() > 4096 {
        return None;
    }
    let name = display_text(std::str::from_utf8(data).ok()?, 256);
    (!name.is_empty()).then_some(name)
}

// Language tag and payload. Only the untagged package defaults use an empty tag.
type Localized<'a> = (&'a [u8], &'a [u8]);

fn localized<'a>(mut data: &'a [u8], fields: &mut Vec<Localized<'a>>) {
    while fields.len() < 64 {
        let Some((&size, record)) = data.split_first() else {
            break;
        };
        let Some((tag, rest)) = record.split_at_checked(size as usize) else {
            break;
        };
        if tag.is_empty() || rest.len() < 4 {
            break;
        }
        let Some((value, next)) = rest[4..].split_at_checked(u32_at(rest, 0) as usize) else {
            break;
        };
        fields.push((tag, value));
        data = next;
    }
}
