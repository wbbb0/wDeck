//! Worker protocol. A complete inventory travels separately from private
//! credentials. Selection names always come from the previous immutable index.
use super::{changed, invalid};
use crate::{
    fs::Dir,
    patch::{Index, MemberId},
    problem, Cancellation, Issue, Limits, Result,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    ffi::OsStr,
    fs::File,
    io::{BufReader, BufWriter, Read, Seek, Write},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

pub(crate) const PATH_BYTES: usize = 16 * 1024 * 1024;
const LIST: &str = "members";
const PLAN: &str = "selection";

pub(crate) fn max_bytes(limits: Limits) -> u64 {
    (PATH_BYTES + 4 + limits.entries * 10) as u64
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Plan {
    parent: PathBuf,
    names: HashSet<String>,
}

impl Plan {
    pub(super) fn new(
        index: &Index,
        parent: Option<MemberId>,
        ids: &[MemberId],
        cancel: &Cancellation,
    ) -> Result<Self> {
        let children = index.children(parent)?;
        if ids.is_empty() || ids.len() > children.len() {
            return Err(problem(Issue::Conflict, "invalid patch selection size"));
        }
        let parent = parent
            .map(|id| index.member(id).map(|m| m.path.clone()))
            .transpose()?
            .unwrap_or_default();
        let mut names = HashSet::with_capacity(ids.len());
        for &id in ids {
            cancel.check()?;
            let path = &index.member(id)?.path;
            if path.parent() != Some(&parent)
                || !names.insert(
                    path.file_name()
                        .and_then(OsStr::to_str)
                        .ok_or_else(invalid)?
                        .to_owned(),
                )
            {
                return Err(problem(
                    Issue::Conflict,
                    "expected distinct direct children",
                ));
            }
        }
        Ok(Self { parent, names })
    }

    pub(super) fn write(&self, input: &Dir) -> Result<()> {
        let mut file = BufWriter::new(input.create_file(OsStr::new(PLAN), 0o600)?);
        serde_json::to_writer(&mut file, self)?;
        file.flush()?;
        Ok(())
    }

    fn selected(&self, path: &Path) -> bool {
        path.iter()
            .next()
            .and_then(OsStr::to_str)
            .is_some_and(|s| self.names.contains(s))
    }

    fn relative<'a>(&self, path: &'a Path) -> Option<&'a Path> {
        path.strip_prefix(&self.parent)
            .ok()
            .filter(|relative| self.selected(relative))
    }

    /// Each inventory orders direct children by kind and leaf name. Compare
    /// whole sibling lists including inferred parents and unselected gaps.
    pub(super) fn check(
        &self,
        original: &Index,
        parent: Option<MemberId>,
        output: &Index,
        cancel: &Cancellation,
    ) -> Result<Vec<MemberId>> {
        let mut pending = vec![(parent, None)];
        while let Some((expected, observed)) = pending.pop() {
            cancel.check()?;
            let mut actual = output.children(observed)?.iter();
            for member in original.children(expected)? {
                cancel.check()?;
                let Some(relative) = self.relative(&member.path) else {
                    continue;
                };
                let current = actual.next().ok_or_else(changed)?;
                if current.path != relative || current.bytes != member.bytes {
                    return Err(changed());
                }
                if member.bytes.is_none() {
                    pending.push((Some(member.id), Some(current.id)));
                }
            }
            if actual.next().is_some() {
                return Err(changed());
            }
        }
        let roots = output.children(None)?;
        if roots.len() != self.names.len() {
            return Err(changed());
        }
        Ok(roots.iter().map(|m| m.id).collect())
    }
}

pub(crate) enum Output {
    List(BufWriter<File>, u32),
    Extract(Plan),
}

impl Output {
    pub(crate) fn open(root: &Dir) -> Result<Self> {
        match File::open(Path::new("/input").join(PLAN)) {
            Ok(file) => Ok(Self::Extract(serde_json::from_reader(BufReader::new(
                file,
            ))?)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let mut out = BufWriter::new(root.create_file(OsStr::new(LIST), 0o600)?);
                out.write_all(&0u32.to_le_bytes())?;
                Ok(Self::List(out, 0))
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Only the selected relative subtree is ever writable. The caller
    /// continues reading and verifying every other member, including solids.
    pub(crate) fn record<'a>(
        &mut self,
        path: &'a Path,
        bytes: Option<u64>,
    ) -> Result<Option<&'a Path>> {
        match self {
            Self::Extract(plan) => Ok(plan.relative(path)),
            Self::List(writer, count) => {
                let name = path.as_os_str().as_bytes();
                writer.write_all(&u16::try_from(name.len())?.to_le_bytes())?;
                writer.write_all(&bytes.unwrap_or(u64::MAX).to_le_bytes())?;
                writer.write_all(name)?;
                *count += 1;
                Ok(None)
            }
        }
    }

    pub(crate) fn finish(self) -> Result<()> {
        if let Self::List(mut writer, count) = self {
            writer.rewind()?;
            writer.write_all(&count.to_le_bytes())?;
            writer.flush()?;
        }
        Ok(())
    }
}

pub(super) fn read(output: &Dir, limits: Limits, cancel: &Cancellation) -> Result<Index> {
    let file = output.read_at(OsStr::new(LIST), true)?;
    if file.metadata()?.len() > max_bytes(limits) {
        return Err(problem(Issue::Limit, "archive listing exceeds budget"));
    }
    let mut reader = BufReader::new(file);
    let mut count = [0; 4];
    reader.read_exact(&mut count).map_err(|_| invalid())?;
    let count = u32::from_le_bytes(count) as usize;
    let entries = (0..count).map(|_| {
        let mut length = [0; 2];
        let mut size = [0; 8];
        reader.read_exact(&mut length).map_err(|_| invalid())?;
        reader.read_exact(&mut size).map_err(|_| invalid())?;
        let length = usize::from(u16::from_le_bytes(length));
        if !(1..=4095).contains(&length) {
            return Err(invalid());
        }
        let mut name = vec![0; length];
        reader.read_exact(&mut name).map_err(|_| invalid())?;
        let name = String::from_utf8(name).map_err(|_| invalid())?;
        let size = u64::from_le_bytes(size);
        Ok((name, (size != u64::MAX).then_some(size)))
    });
    let index = Index::from_archive(entries, count, limits, cancel)?;
    if reader.read(&mut [0])? != 0 {
        return Err(invalid());
    }
    Ok(index)
}
