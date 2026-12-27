use crate::snapshot::Content;
use crate::{check_cancel, fail, Cancellation, Result, SaveIssue};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use uuid::Uuid;

const MAGIC: &[u8; 8] = b"WDSAVE01";
const MAX_HEADER: usize = 4 * 1024 * 1024;
pub(super) const MAX_FILES: usize = 16_384;
pub(super) const MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;
pub(super) const MAX_PACKAGE: u64 = MAX_BYTES + MAX_HEADER as u64 + 44;
pub(super) const MAX_DEPTH: usize = 48;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Area {
    Game,
    Documents,
    SavedGames,
    AppDataLocal,
    AppDataLocalLow,
    AppDataRoaming,
    ProgramData,
}

impl Area {
    pub fn label(self) -> &'static str {
        match self {
            Self::Game => "游戏目录",
            Self::Documents => "Proton Documents",
            Self::SavedGames => "Proton Saved Games",
            Self::AppDataLocal => "Proton AppData/Local",
            Self::AppDataLocalLow => "Proton AppData/LocalLow",
            Self::AppDataRoaming => "Proton AppData/Roaming",
            Self::ProgramData => "Proton ProgramData",
        }
    }
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    pub area: Area,
    pub path: PathBuf,
}

impl Target {
    pub(super) fn fold(&self) -> Result<(Area, PathBuf)> {
        let path = self.path.to_str().ok_or_else(invalid)?;
        if path.len() > 3_900 || path.split('/').any(denied_component) {
            return Err(unsafe_path());
        }
        let key =
            wdeck_storage::portable_path_key(&self.path, MAX_DEPTH).map_err(|_| unsafe_path())?;
        Ok((self.area, key.into()))
    }
}

fn denied_component(part: &str) -> bool {
    let lower = part.to_ascii_lowercase();
    lower.starts_with(".wdeck-save-")
        || matches!(
            lower.as_str(),
            ".ssh"
                | ".gnupg"
                | "credentials"
                | "credentials.json"
                | "tokens.json"
                | "user.reg"
                | "system.reg"
                | "userdef.reg"
        )
        || lower.rsplit_once('.').is_some_and(|(_, ext)| {
            matches!(
                ext,
                "exe"
                    | "dll"
                    | "com"
                    | "scr"
                    | "msi"
                    | "lnk"
                    | "sys"
                    | "so"
                    | "sh"
                    | "bat"
                    | "cmd"
                    | "ps1"
                    | "desktop"
                    | "pem"
                    | "key"
            )
        })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Generation {
    pub directory: Uuid,
    pub sequence: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub origin: Uuid,
    pub install: Uuid,
    pub game: String,
    pub device: String,
}

impl Source {
    pub fn label(&self) -> String {
        let code = short_code(self.origin);
        if self.device.is_empty() {
            format!("设备 {code}")
        } else {
            format!("{} · {code}", self.device)
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Entry {
    pub target: Target,
    pub content: Content,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Header {
    pub id: Uuid,
    pub source: Source,
    pub time: u64,
    pub generation: Option<Generation>,
    pub selections: Vec<Target>,
    pub entries: Vec<Entry>,
}

impl Header {
    pub fn validate(&self) -> Result<u64> {
        let valid_label = |s: &str| {
            s.len() <= 256
                && !s.chars().any(|ch| {
                    ch.is_control()
                        || matches!(
                            ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
                        )
                })
        };
        if self.id.is_nil()
            || self.source.origin.is_nil()
            || self.source.install.is_nil()
            || self.time > 253_402_300_799_999
            || !valid_label(&self.source.game)
            || !valid_label(&self.source.device)
            || self
                .generation
                .is_some_and(|g| g.directory.is_nil() || g.sequence == 0)
            || self.selections.is_empty()
            || self.selections.len() > 128
            || self.entries.is_empty()
            || self.entries.len() > MAX_FILES
            || !self.selections.windows(2).all(|p| p[0] < p[1])
            || !self.entries.windows(2).all(|p| p[0].target < p[1].target)
        {
            return Err(invalid());
        }
        let mut selection = BTreeSet::new();
        for item in &self.selections {
            item.fold()?;
            if !selection.insert((item.area, item.path.as_path())) {
                return Err(invalid());
            }
        }
        let mut folded = BTreeMap::new();
        let mut bytes = 0_u64;
        for entry in &self.entries {
            let target = &entry.target;
            let key = target.fold()?;
            if folded.insert(key, target.path.as_path()).is_some()
                || !target
                    .path
                    .ancestors()
                    .any(|p| selection.contains(&(target.area, p)))
            {
                return Err(invalid());
            }
            bytes = bytes
                .checked_add(entry.content.bytes)
                .filter(|total| *total <= MAX_BYTES)
                .ok_or_else(|| fail(SaveIssue::Limit, "save package exceeds byte limit"))?;
        }
        let mut previous: Option<(&(Area, PathBuf), &std::path::Path)> = None;
        for (key @ (area, path), spelling) in &folded {
            if path
                .ancestors()
                .skip(1)
                .any(|parent| folded.contains_key(&(*area, parent.into())))
            {
                return Err(invalid());
            }
            if let Some(((older_area, older_path), older_spelling)) = previous {
                let normalized = path.components().zip(older_path.components());
                let raw = spelling.components().zip(older_spelling.components());
                if older_area == area
                    && normalized
                        .zip(raw)
                        .take_while(|((left, right), _)| left == right)
                        .any(|(_, (left, right))| left != right)
                {
                    return Err(invalid());
                }
            }
            // Lexicographic order puts all paths sharing a component prefix
            // next to one another, so one predecessor suffices for alias checks.
            previous = Some((key, spelling));
        }
        Ok(bytes)
    }

    pub fn version(&self) -> Result<[u8; 32]> {
        Ok(Sha256::digest(serde_json::to_vec(&(&self.selections, &self.entries))?).into())
    }
}

pub fn short_code(id: Uuid) -> String {
    id.simple().to_string()[..8].to_owned()
}

pub(super) fn unsafe_path() -> anyhow::Error {
    fail(SaveIssue::UnsafePath, "save package path is not permitted")
}

pub(super) fn invalid() -> anyhow::Error {
    fail(
        SaveIssue::InvalidSnapshot,
        "invalid or unsupported save package",
    )
}

pub(super) struct Package {
    pub header: Header,
    pub fingerprint: [u8; 32],
}

struct Stream {
    digest: Sha256,
    buffer: Box<[u8]>,
}

impl Stream {
    fn new() -> Self {
        Self {
            digest: Sha256::new(),
            buffer: vec![0; 128 * 1024].into_boxed_slice(),
        }
    }

    fn file(
        &mut self,
        reader: &mut File,
        mut output: Option<&mut File>,
        content: Content,
        cancel: &Cancellation,
    ) -> Result<()> {
        let mut remaining = content.bytes;
        let mut digest = Sha256::new();
        while remaining != 0 {
            check_cancel(cancel)?;
            let take = remaining.min(self.buffer.len() as u64) as usize;
            let buffer = &mut self.buffer[..take];
            read_exact(reader, buffer)?;
            if let Some(writer) = output.as_mut() {
                writer.write_all(buffer)?;
            }
            self.digest.update(&*buffer);
            digest.update(&*buffer);
            remaining -= take as u64;
        }
        if <[u8; 32]>::from(digest.finalize()) != content.digest {
            return Err(invalid());
        }
        Ok(())
    }
}

fn read_exact(file: &mut File, buffer: &mut [u8]) -> Result<()> {
    file.read_exact(buffer).map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            invalid()
        } else {
            error.into()
        }
    })
}

pub(super) fn write(
    output: &mut File,
    header: &Header,
    mut input: impl FnMut(usize) -> Result<File>,
    cancel: &Cancellation,
) -> Result<[u8; 32]> {
    header.validate()?;
    let encoded = serde_json::to_vec(header)?;
    if encoded.len() > MAX_HEADER {
        return Err(fail(
            SaveIssue::Limit,
            "save package manifest exceeds size limit",
        ));
    }
    let length = (encoded.len() as u32).to_le_bytes();
    let mut stream = Stream::new();
    for prefix in [MAGIC.as_slice(), length.as_slice(), encoded.as_slice()] {
        output.write_all(prefix)?;
        stream.digest.update(prefix);
    }
    for (index, entry) in header.entries.iter().enumerate() {
        let mut file = input(index)?;
        stream.file(&mut file, Some(output), entry.content, cancel)?;
        if file.read(&mut [0; 1])? != 0 {
            return Err(fail(SaveIssue::Changed, "save changed while exporting"));
        }
    }
    let digest: [u8; 32] = stream.digest.finalize().into();
    output.write_all(&digest)?;
    output.sync_all()?;
    Ok(digest)
}

pub(super) fn read(
    input: &mut File,
    mut output: impl FnMut(usize) -> Result<Option<File>>,
    cancel: &Cancellation,
) -> Result<Package> {
    input.seek(SeekFrom::Start(0))?;
    let mut fixed = [0; 12];
    read_exact(input, &mut fixed)?;
    let length = u32::from_le_bytes(fixed[8..].try_into().unwrap()) as usize;
    if &fixed[..8] != MAGIC || !(1..=MAX_HEADER).contains(&length) {
        return Err(invalid());
    }
    let mut encoded = vec![0; length];
    read_exact(input, &mut encoded)?;
    let header = serde_json::from_slice::<Header>(&encoded).map_err(|_| invalid())?;
    let bytes = header.validate()?;
    if input.metadata()?.len() != 44 + length as u64 + bytes {
        return Err(invalid());
    }
    let mut stream = Stream::new();
    stream.digest.update(fixed);
    stream.digest.update(encoded);
    for (index, entry) in header.entries.iter().enumerate() {
        check_cancel(cancel)?;
        let mut out = output(index)?;
        stream.file(input, out.as_mut(), entry.content, cancel)?;
        if let Some(file) = out {
            file.sync_all()?;
        }
    }
    let fingerprint: [u8; 32] = stream.digest.finalize().into();
    let mut recorded = [0; 32];
    read_exact(input, &mut recorded)?;
    if fingerprint != recorded || input.read(&mut [0; 1])? != 0 {
        return Err(invalid());
    }
    Ok(Package {
        header,
        fingerprint,
    })
}
