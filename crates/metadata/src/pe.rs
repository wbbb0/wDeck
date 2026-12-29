use crate::artwork::{cache_icon_image, decode_image, ImageSource};
use crate::{display_text, open_local, CachedImage, MetadataError, Result};
use image::{DynamicImage, GenericImageView, ImageFormat};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
};

pub const PE_INPUT_MAX: u64 = 4 * 1024 * 1024 * 1024;

/// Report only measured values. A limited group does not hide usable siblings.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum PeLimit {
    File(u64),
    Resources(u64),
    Frame(u64),
    IconBytes(u64),
    Groups(usize),
    GroupFrames(usize),
    Frames(usize),
}
impl PeLimit {
    pub fn maximum(self) -> u64 {
        match self {
            Self::File(_) => PE_INPUT_MAX,
            Self::Resources(_) => MAX_RESOURCE_REGION as u64,
            Self::Frame(_) => MAX_ICON_BYTES as u64,
            Self::IconBytes(_) => MAX_ICON_INSPECTION_BYTES as u64,
            Self::Groups(_) => MAX_GROUPS as u64,
            Self::GroupFrames(_) => MAX_FRAMES_PER_GROUP as u64,
            Self::Frames(_) => MAX_INSPECTED_FRAMES as u64,
        }
    }
}

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const RT_VERSION: u16 = 16;
const MAX_RESOURCE_REGION: usize = 24 * 1024 * 1024;
const MAX_ICON_BYTES: usize = 2 * 1024 * 1024;
const MAX_ICON_INSPECTION_BYTES: usize = 24 * 1024 * 1024;
const MAX_GROUPS: usize = 48;
const MAX_FRAMES_PER_GROUP: usize = 64;
const MAX_INSPECTED_FRAMES: usize = 128;

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct PeEvidence {
    pub product_name: Option<String>,
    pub company_name: Option<String>,
    pub file_description: Option<String>,
    pub versions: Vec<VersionEvidence>,
    pub icon_groups: Vec<IconGroup>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub icon_limits: Vec<PeLimit>,
    #[serde(default)]
    pub binding: PeBinding,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct VersionEvidence {
    pub language: u16,
    pub code_page: Option<u16>,
    pub product_name: Option<String>,
    pub company_name: Option<String>,
    pub file_description: Option<String>,
    pub original_filename: Option<String>,
    pub internal_name: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct IconGroup {
    pub id: String,
    pub language: u16,
    pub frames: Vec<IconFrame>,
    pub preferred_frame: u16,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct IconFrame {
    pub id: u16,
    pub width: u32,
    pub height: u32,
    pub bit_depth: u16,
    pub has_transparency: bool,
    /// Same pixels in the same dimensions are a single gallery choice.
    pub pixels: [u8; 32],
}

/// Rebind only the evidence (never the import) when a copy has new
/// inode/timestamps. Recheck every byte range used by the isolated reader.
/// The worker response is untrusted, so cap both the requests and their sum.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct PeBinding {
    length: u64,
    ranges: Vec<(u64, u32)>,
    digest: [u8; 32],
}

impl PeEvidence {
    pub fn matches_file(&self, file: &File) -> bool {
        self.binding.matches_file(file)
    }
}

impl PeBinding {
    pub fn version(&self) -> (u64, [u8; 32]) {
        (self.length, self.digest)
    }

    /// Check only the bytes used by the preview. A match cannot replace
    /// source and full-manifest validation for an installation.
    pub fn matches_file(&self, file: &File) -> bool {
        use std::os::unix::fs::FileExt;
        let binding = self;
        if binding.ranges.is_empty()
            || binding.ranges.len() > 256
            || !file.metadata().is_ok_and(|m| m.len() == binding.length)
        {
            return false;
        }
        let mut remaining = 52 * 1024 * 1024;
        let mut buf = [0; 64 * 1024];
        let mut digest = Sha256::new();
        for &(mut at, size) in &binding.ranges {
            if size > remaining
                || at
                    .checked_add(u64::from(size))
                    .is_none_or(|end| end > binding.length)
            {
                return false;
            }
            remaining -= size;
            let mut left = size as usize;
            while left != 0 {
                let n = left.min(buf.len());
                if file.read_exact_at(&mut buf[..n], at).is_err() {
                    return false;
                }
                digest.update(&buf[..n]);
                left -= n;
                at += n as u64;
            }
        }
        <[u8; 32]>::from(digest.finalize()) == binding.digest
    }
}

pub fn inspect_pe(path: &Path) -> Result<PeEvidence> {
    inspect_pe_file(open_local(path)?)
}

pub fn inspect_pe_file(file: File) -> Result<PeEvidence> {
    inspect_pe_bound(file).map_err(|(error, _)| error)
}

/// Return the header ranges that determined an early rejection, too. A
/// changed or unverifiable header must be tried once on the formal file.
pub fn inspect_pe_bound(file: File) -> std::result::Result<PeEvidence, (MetadataError, PeBinding)> {
    let mut binding = PeBinding::default();
    let mut pe = Pe::new(file, Some(&mut binding)).map_err(|error| (error, binding))?;
    let mut result = PeEvidence::default();
    for (_, language, value) in pe.resources(RT_VERSION).into_iter().take(16) {
        if let Some(bytes) = pe.payload(value, 128 * 1024) {
            result.versions.extend(parse_versions(language, &bytes));
        }
    }
    result.product_name = result
        .versions
        .iter()
        .find_map(|version| version.product_name.clone());
    result.company_name = result
        .versions
        .iter()
        .find_map(|version| version.company_name.clone());
    result.file_description = result
        .versions
        .iter()
        .find_map(|version| version.file_description.clone());

    let resources = icon_resources(&pe);
    let mut decoded: HashMap<(u32, u32, GroupFrame), Option<IconFrame>> = HashMap::new();
    let mut remaining_bytes = MAX_ICON_INSPECTION_BYTES;
    let groups = pe.resources(RT_GROUP_ICON);
    let mut limited = |limit| {
        if !result
            .icon_limits
            .iter()
            .any(|other| std::mem::discriminant(other) == std::mem::discriminant(&limit))
        {
            result.icon_limits.push(limit);
        }
    };
    if groups.len() > MAX_GROUPS {
        limited(PeLimit::Groups(groups.len()));
    }
    for (name, language, value) in groups.into_iter().take(MAX_GROUPS) {
        let Some(group) = pe.group(value) else {
            continue;
        };
        let count = usize::from(le_u16(&group, 4).unwrap_or_default());
        if count > MAX_FRAMES_PER_GROUP {
            limited(PeLimit::GroupFrames(count));
        }
        let mut frames = Vec::new();
        let mut used_ids = HashSet::new();
        for frame in group_frames(&group) {
            if !used_ids.insert(frame.id) {
                continue;
            }
            let Some(resource) = find_frame(&resources, frame.id, language) else {
                continue;
            };
            let key = (resource.rva, resource.size, frame);
            if !decoded.contains_key(&key) {
                if resource.size as usize > MAX_ICON_BYTES {
                    limited(PeLimit::Frame(u64::from(resource.size)));
                    continue;
                }
                if decoded.len() >= MAX_INSPECTED_FRAMES {
                    limited(PeLimit::Frames(decoded.len() + 1));
                    continue;
                }
                if resource.size as usize > remaining_bytes {
                    limited(PeLimit::IconBytes(
                        (MAX_ICON_INSPECTION_BYTES - remaining_bytes) as u64
                            + u64::from(resource.size),
                    ));
                    continue;
                }
                remaining_bytes -= resource.size as usize;
            }
            let evidence = decoded.entry(key).or_insert_with(|| {
                let data = pe.payload(resource, MAX_ICON_BYTES)?;
                let (image, depth) = decode_icon(frame, &data)?;
                let rgba = image.to_rgba8();
                Some(IconFrame {
                    id: frame.id,
                    width: image.width(),
                    height: image.height(),
                    bit_depth: depth,
                    has_transparency: rgba.pixels().any(|pixel| pixel.0[3] != 255),
                    pixels: Sha256::digest(rgba.as_raw()).into(),
                })
            });
            if let Some(evidence) = evidence {
                frames.push(evidence.clone());
            }
        }
        frames.sort_by_key(|frame| (frame.width, frame.height, frame.bit_depth, frame.id));
        let preferred = frames.iter().max_by_key(|frame| {
            (
                frame.width * frame.height,
                frame.has_transparency,
                frame.bit_depth,
                std::cmp::Reverse(frame.id),
            )
        });
        if let Some(preferred) = preferred {
            result.icon_groups.push(IconGroup {
                id: name.display(),
                language,
                preferred_frame: preferred.id,
                frames,
            });
        }
    }
    result.binding = PeBinding {
        length: pe.length,
        ranges: pe.ranges,
        digest: pe.digest.unwrap().finalize().into(),
    };
    Ok(result)
}

pub fn cache_pe_icon(
    path: &Path,
    group_id: &str,
    language: u16,
    frame_id: u16,
    cache_dir: &Path,
) -> Result<CachedImage> {
    cache_pe_icon_file(open_local(path)?, group_id, language, frame_id, cache_dir)
}

pub fn cache_pe_icon_file(
    file: File,
    group_id: &str,
    language: u16,
    frame_id: u16,
    cache_dir: &Path,
) -> Result<CachedImage> {
    if group_id.len() > 512 {
        return Err(MetadataError::IconUnavailable);
    }
    let mut pe = Pe::new(file, None)?;
    let value = pe
        .resources(RT_GROUP_ICON)
        .into_iter()
        .take(MAX_GROUPS)
        .find(|(name, lang, _)| name.display() == group_id && *lang == language)
        .map(|(_, _, value)| value)
        .ok_or(MetadataError::IconUnavailable)?;
    let group = pe.group(value).ok_or(MetadataError::IconUnavailable)?;
    let frame = group_frames(&group)
        .into_iter()
        .find(|frame| frame.id == frame_id)
        .ok_or(MetadataError::IconUnavailable)?;
    let icons = icon_resources(&pe);
    let resource = find_frame(&icons, frame_id, language).ok_or(MetadataError::IconUnavailable)?;
    let bytes = pe
        .payload(resource, MAX_ICON_BYTES)
        .ok_or(MetadataError::IconUnavailable)?;
    let (image, _) = decode_icon(frame, &bytes).ok_or(MetadataError::IconUnavailable)?;
    cache_icon_image(
        image,
        ImageSource::PeIcon {
            group_id: group_id.to_owned(),
            language,
            frame_id,
        },
        cache_dir,
    )
}

#[derive(Clone, Copy)]
struct Section {
    rva: u32,
    raw_offset: u32,
    raw_size: u32,
}

#[derive(Clone, Copy)]
struct Resource {
    rva: u32,
    size: u32,
}

#[derive(Clone, Eq, Hash, PartialEq)]
enum ResourceName {
    Id(u16),
    Named(String),
}

impl ResourceName {
    fn display(&self) -> String {
        match self {
            Self::Id(id) => id.to_string(),
            Self::Named(name) => format!("name:{name}"),
        }
    }
}

struct Pe {
    file: File,
    length: u64,
    sections: Vec<Section>,
    directory: Vec<u8>,
    ranges: Vec<(u64, u32)>,
    digest: Option<Sha256>,
}

impl Pe {
    fn new(mut file: File, mut binding: Option<&mut PeBinding>) -> Result<Self> {
        let metadata = file
            .metadata()
            .map_err(|_| MetadataError::LocalFileUnavailable)?;
        if !metadata.is_file() {
            return Err(MetadataError::LocalFileUnavailable);
        }
        let length = metadata.len();
        if length > PE_INPUT_MAX {
            return Err(MetadataError::PeLimit(PeLimit::File(length)));
        }
        let mut digest = Sha256::new();
        let mut header = |offset, size| {
            let Some(bytes) = read_at(&mut file, length, offset, size) else {
                if let Some(binding) = binding.as_deref_mut() {
                    binding.ranges.clear();
                }
                return Err(MetadataError::InvalidPe);
            };
            if let Some(binding) = binding.as_deref_mut() {
                digest.update(&bytes);
                binding.length = length;
                binding.ranges.push((offset, size as u32));
                binding.digest = digest.clone().finalize().into();
            }
            Ok::<_, MetadataError>(bytes)
        };
        let dos = header(0, 64)?;
        if dos.get(..2) != Some(b"MZ") {
            return Err(MetadataError::InvalidPe);
        }
        let signature_offset = u64::from(le_u32(&dos, 60).ok_or(MetadataError::InvalidPe)?);
        let coff = header(signature_offset, 24)?;
        if coff.get(..4) != Some(b"PE\0\0") {
            return Err(MetadataError::InvalidPe);
        }
        let section_count = usize::from(le_u16(&coff, 6).ok_or(MetadataError::InvalidPe)?);
        let optional_size = usize::from(le_u16(&coff, 20).ok_or(MetadataError::InvalidPe)?);
        if section_count == 0 || section_count > 96 || optional_size > 4096 {
            return Err(MetadataError::InvalidPe);
        }
        let headers = header(signature_offset + 24, optional_size + section_count * 40)?;
        let optional = &headers[..optional_size];
        let table_start = match le_u16(optional, 0) {
            Some(0x10b) => 96,
            Some(0x20b) => 112,
            _ => return Err(MetadataError::InvalidPe),
        };
        let mut sections = Vec::with_capacity(section_count);
        for section in headers[optional_size..].as_chunks::<40>().0 {
            sections.push(Section {
                rva: le_u32(section, 12).ok_or(MetadataError::InvalidPe)?,
                raw_size: le_u32(section, 16).ok_or(MetadataError::InvalidPe)?,
                raw_offset: le_u32(section, 20).ok_or(MetadataError::InvalidPe)?,
            });
        }
        let mut pe = Self {
            ranges: binding
                .as_ref()
                .map(|b| b.ranges.clone())
                .unwrap_or_default(),
            digest: binding.is_some().then_some(digest),
            file,
            length,
            sections,
            directory: Vec::new(),
        };
        if le_u32(optional, table_start - 4).ok_or(MetadataError::InvalidPe)? <= 2 {
            return Ok(pe);
        }
        let rva = le_u32(optional, table_start + 16).ok_or(MetadataError::InvalidPe)?;
        let size = le_u32(optional, table_start + 20).ok_or(MetadataError::InvalidPe)?;
        if rva == 0 || size == 0 {
            return Ok(pe);
        }
        if size as usize > MAX_RESOURCE_REGION {
            return Err(MetadataError::PeLimit(PeLimit::Resources(u64::from(size))));
        }
        let Some(directory) = pe.payload(Resource { rva, size }, MAX_RESOURCE_REGION) else {
            if let Some(binding) = binding {
                binding.ranges.clear();
            }
            return Err(MetadataError::InvalidPe);
        };
        pe.directory = directory;
        Ok(pe)
    }

    fn group(&mut self, mut value: Resource) -> Option<Vec<u8>> {
        let max = 6 + 14 * MAX_FRAMES_PER_GROUP;
        value.size = value.size.min(max as u32);
        self.payload(value, max)
    }

    fn payload(&mut self, resource: Resource, limit: usize) -> Option<Vec<u8>> {
        let size = resource.size as usize;
        if size == 0 || size > limit {
            return None;
        }
        let offset = self.sections.iter().find_map(|section| {
            let delta = resource.rva.checked_sub(section.rva)?;
            if delta.checked_add(resource.size)? > section.raw_size {
                return None;
            }
            Some(u64::from(section.raw_offset) + u64::from(delta))
        })?;
        let bytes = read_at(&mut self.file, self.length, offset, size)?;
        if let Some(digest) = &mut self.digest {
            self.ranges.push((offset, size as u32));
            digest.update(&bytes);
        }
        Some(bytes)
    }

    fn resources(&self, kind: u16) -> Vec<(ResourceName, u16, Resource)> {
        const DIRECTORY_FLAG: u32 = 0x8000_0000;
        let Some((_, root)) =
            directory_entries(&self.directory, 0).find(|(key, _)| *key == u32::from(kind))
        else {
            return Vec::new();
        };
        if root & DIRECTORY_FLAG == 0 {
            return Vec::new();
        }
        let mut result = Vec::new();
        let mut seen = HashSet::new();
        let mut entries_remaining = 4096;
        for (raw_name, branch) in
            directory_entries(&self.directory, (root & !DIRECTORY_FLAG) as usize)
        {
            if branch & DIRECTORY_FLAG == 0 {
                continue;
            }
            let name = if raw_name & DIRECTORY_FLAG == 0 {
                let Ok(id) = u16::try_from(raw_name) else {
                    continue;
                };
                ResourceName::Id(id)
            } else {
                let Some(name) =
                    resource_name(&self.directory, (raw_name & !DIRECTORY_FLAG) as usize)
                else {
                    continue;
                };
                ResourceName::Named(name)
            };
            for (language, leaf) in
                directory_entries(&self.directory, (branch & !DIRECTORY_FLAG) as usize)
            {
                if entries_remaining == 0 {
                    return result;
                }
                entries_remaining -= 1;
                let Ok(language) = u16::try_from(language) else {
                    continue;
                };
                if leaf & DIRECTORY_FLAG != 0 {
                    continue;
                }
                let leaf = leaf as usize;
                if let (Some(rva), Some(size)) = (
                    le_u32(&self.directory, leaf),
                    le_u32(&self.directory, leaf + 4),
                ) {
                    if seen.insert((name.clone(), language)) {
                        result.push((name.clone(), language, Resource { rva, size }));
                    }
                }
            }
        }
        result
    }
}

fn read_at(file: &mut File, length: u64, offset: u64, size: usize) -> Option<Vec<u8>> {
    if offset.checked_add(size as u64)? > length {
        return None;
    }
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut bytes = vec![0; size];
    file.read_exact(&mut bytes).ok()?;
    Some(bytes)
}

fn le_u16(data: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        data.get(offset..offset.checked_add(2)?)?.try_into().ok()?,
    ))
}

fn le_u32(data: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        data.get(offset..offset.checked_add(4)?)?.try_into().ok()?,
    ))
}

fn directory_entries(data: &[u8], offset: usize) -> impl Iterator<Item = (u32, u32)> + '_ {
    let count = le_u16(data, offset + 12).unwrap_or(0) as usize
        + le_u16(data, offset + 14).unwrap_or(0) as usize;
    let count = count.min(4096);
    (0..count).map_while(move |index| {
        let entry = offset + 16 + index * 8;
        Some((le_u32(data, entry)?, le_u32(data, entry + 4)?))
    })
}

fn resource_name(data: &[u8], offset: usize) -> Option<String> {
    let chars = le_u16(data, offset)? as usize;
    if chars == 0 || chars > 120 {
        return None;
    }
    let bytes = data.get(offset + 2..offset + 2 + 2 * chars)?;
    let name = utf16(bytes);
    let cleaned = display_text(&name, 120);
    (name == cleaned && !cleaned.is_empty()).then_some(name)
}

fn utf16(bytes: &[u8]) -> String {
    let units = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
        .take_while(|unit| *unit != 0)
        .collect::<Vec<_>>();
    String::from_utf16_lossy(&units)
}

fn icon_resources(pe: &Pe) -> BTreeMap<u16, BTreeMap<u16, Resource>> {
    let mut icons = BTreeMap::<u16, BTreeMap<u16, Resource>>::new();
    for (name, language, resource) in pe.resources(RT_ICON) {
        if let ResourceName::Id(id) = name {
            icons.entry(id).or_default().insert(language, resource);
        }
    }
    icons
}

fn find_frame(
    resources: &BTreeMap<u16, BTreeMap<u16, Resource>>,
    id: u16,
    language: u16,
) -> Option<Resource> {
    let choices = resources.get(&id)?;
    choices
        .get(&language)
        .or_else(|| choices.get(&0))
        .or_else(|| {
            choices
                .iter()
                .find(|(candidate, _)| *candidate & 0x3ff == language & 0x3ff)
                .map(|(_, resource)| resource)
        })
        .or_else(|| choices.values().next())
        .copied()
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct GroupFrame {
    id: u16,
    width_byte: u8,
    height_byte: u8,
    colors: u8,
    planes: u16,
    bits: u16,
    size: u32,
}

impl GroupFrame {
    fn dimensions(self) -> (u32, u32) {
        let dimension = |byte| if byte == 0 { 256 } else { u32::from(byte) };
        (dimension(self.width_byte), dimension(self.height_byte))
    }
}

fn group_frames(group: &[u8]) -> Vec<GroupFrame> {
    let Some(count) = le_u16(group, 4).map(usize::from) else {
        return Vec::new();
    };
    if le_u16(group, 0) != Some(0)
        || le_u16(group, 2) != Some(1)
        || count == 0
        || group.len() < 6 + 14 * count.min(MAX_FRAMES_PER_GROUP)
    {
        return Vec::new();
    }
    group[6..]
        .as_chunks::<14>()
        .0
        .iter()
        .take(count)
        .filter_map(|entry| {
            Some(GroupFrame {
                id: le_u16(entry, 12)?,
                width_byte: entry[0],
                height_byte: entry[1],
                colors: entry[2],
                planes: le_u16(entry, 4)?,
                bits: le_u16(entry, 6)?,
                size: le_u32(entry, 8)?,
            })
        })
        .collect()
}

fn decode_icon(frame: GroupFrame, data: &[u8]) -> Option<(DynamicImage, u16)> {
    let dimensions = frame.dimensions();
    let frame_length = usize::try_from(frame.size).ok()?;
    let data = data.get(..frame_length)?;
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        let width = u32::from_be_bytes(data.get(16..20)?.try_into().ok()?);
        let height = u32::from_be_bytes(data.get(20..24)?.try_into().ok()?);
        if (width, height) != dimensions {
            return None;
        }
        let (image, format) = decode_image(data).ok()?;
        let bit_depth = image.color().bits_per_pixel();
        return (format == ImageFormat::Png && image.dimensions() == dimensions)
            .then_some((image, bit_depth));
    }
    let header = le_u32(data, 0)?;
    let (width, height, bit_depth) = if header == 12 {
        (
            u32::from(le_u16(data, 4)?),
            u32::from(le_u16(data, 6)?),
            le_u16(data, 10)?,
        )
    } else if matches!(header, 40 | 52 | 56 | 108 | 124) {
        (
            le_u32(data, 4)?,
            (le_u32(data, 8)? as i32).unsigned_abs(),
            le_u16(data, 14)?,
        )
    } else {
        return None;
    };
    if (width, height) != (dimensions.0, dimensions.1 * 2) {
        return None;
    }
    let mut ico = Vec::with_capacity(22 + data.len());
    ico.extend_from_slice(&[
        0,
        0,
        1,
        0,
        1,
        0,
        frame.width_byte,
        frame.height_byte,
        frame.colors,
        0,
    ]);
    ico.extend_from_slice(&frame.planes.to_le_bytes());
    ico.extend_from_slice(&bit_depth.to_le_bytes());
    ico.extend_from_slice(&frame.size.to_le_bytes());
    ico.extend_from_slice(&22_u32.to_le_bytes());
    ico.extend_from_slice(data);
    let (image, format) = decode_image(&ico).ok()?;
    (format == ImageFormat::Ico && image.dimensions() == dimensions).then_some((image, bit_depth))
}

struct VersionBlock<'a> {
    key: String,
    value: &'a [u8],
    children: &'a [u8],
    size: usize,
}

fn align4(offset: usize) -> usize {
    (offset + 3) & !3
}

fn version_block(bytes: &[u8]) -> Option<VersionBlock<'_>> {
    let size = usize::from(le_u16(bytes, 0)?);
    let value_length = usize::from(le_u16(bytes, 2)?);
    let kind = le_u16(bytes, 4)?;
    let block = bytes.get(..size)?;
    let key_end = (6..size.saturating_sub(1))
        .step_by(2)
        .take(128)
        .find(|offset| le_u16(block, *offset) == Some(0))?;
    let key = utf16(block.get(6..key_end)?);
    let start = align4(key_end + 2);
    let end = start
        + if kind == 1 {
            value_length * 2
        } else {
            value_length
        };
    let value = if value_length == 0 {
        &[]
    } else {
        block.get(start..end)?
    };
    let children = block.get(align4(end)..).unwrap_or_default();
    Some(VersionBlock {
        key,
        value,
        children,
        size,
    })
}

fn version_children(mut bytes: &[u8]) -> impl Iterator<Item = VersionBlock<'_>> {
    std::iter::from_fn(move || {
        let block = version_block(bytes)?;
        bytes = bytes.get(align4(block.size)..).unwrap_or_default();
        Some(block)
    })
    .take(64)
}

fn parse_versions(language: u16, bytes: &[u8]) -> Vec<VersionEvidence> {
    let Some(root) = version_block(bytes).filter(|block| block.key == "VS_VERSION_INFO") else {
        return Vec::new();
    };
    let mut versions = Vec::new();
    for info in version_children(root.children)
        .filter(|block| block.key == "StringFileInfo")
        .take(4)
    {
        for table in version_children(info.children).take(16) {
            let locale = table
                .key
                .get(..4)
                .and_then(|code| u16::from_str_radix(code, 16).ok());
            let code_page = table
                .key
                .get(4..8)
                .and_then(|code| u16::from_str_radix(code, 16).ok());
            let mut result = VersionEvidence {
                language: locale.unwrap_or(language),
                code_page,
                ..Default::default()
            };
            for text in version_children(table.children) {
                let target = match text.key.as_str() {
                    "ProductName" => &mut result.product_name,
                    "CompanyName" => &mut result.company_name,
                    "FileDescription" => &mut result.file_description,
                    "OriginalFilename" => &mut result.original_filename,
                    "InternalName" => &mut result.internal_name,
                    _ => continue,
                };
                let value = display_text(&utf16(text.value), 240);
                if !value.is_empty() {
                    *target = Some(value);
                }
            }
            if result.product_name.is_some()
                || result.company_name.is_some()
                || result.file_description.is_some()
                || result.original_filename.is_some()
                || result.internal_name.is_some()
            {
                versions.push(result);
            }
        }
    }
    versions
}
