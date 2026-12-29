use super::*;
use crate::SaveLimits;
use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    io::{Read, Seek, SeekFrom, Write},
    os::unix::fs::MetadataExt,
};
use wdeck_storage::{
    fs::{remove_child, Dir, Stamp},
    portable_path_key,
};

#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    path: String,
    // None means a directory. A zero-byte file has no chunks.
    size: Option<u64>,
    chunks: Vec<String>,
}

#[derive(Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Tree {
    entries: Vec<Entry>,
}

fn portable(path: &Path) -> Result<String> {
    portable_path_key(path, SaveLimits::default().max_depth)
        .map_err(|_| fail(SaveIssue::UnsafePath, "unsafe sync member"))
}

fn private(path: &Path) -> Result<Dir> {
    let dir = crate::RootIdentity::capture(path)?.open_verified(path)?;
    dir.check_private()?;
    Ok(dir)
}

impl Tree {
    pub fn bytes(&self) -> u64 {
        self.entries.iter().filter_map(|e| e.size).sum()
    }

    fn encode(&self) -> Result<Vec<u8>> {
        let data = serde_json::to_vec(self)?;
        if data.len() > BLOCK {
            return Err(limit());
        }
        Ok(data)
    }

    pub fn id(&self) -> Result<String> {
        Ok(digest(&self.encode()?))
    }

    fn validate(&self) -> Result<()> {
        let limits = SaveLimits::default();
        if self.entries.len() > limits.max_files {
            return Err(limit());
        }
        let mut left = limits.max_bytes;
        let mut names = HashSet::new();
        let mut dirs = HashSet::from([Path::new("")]);
        let mut previous = "";
        for entry in &self.entries {
            let path = Path::new(&entry.path);
            if entry.path.as_str() <= previous
                || !names.insert(portable(path)?)
                || !dirs.contains(path.parent().ok_or_else(invalid)?)
            {
                return Err(invalid());
            }
            previous = &entry.path;
            if entry.size.is_none() {
                dirs.insert(path);
            }
            let bytes = entry.size.unwrap_or(0);
            left = left.checked_sub(bytes).ok_or_else(limit)?;
            if bytes.div_ceil(BLOCK as u64) != entry.chunks.len() as u64
                || entry.chunks.iter().any(|c| !is_hash(c))
            {
                return Err(invalid());
            }
        }
        Ok(())
    }

    pub fn scan(path: &Path, cancel: &Cancellation) -> Result<Self> {
        let dir = private(path)?;
        let mut tree = Self::default();
        let mut budget = Budget {
            bytes: SaveLimits::default().max_bytes,
            names: BLOCK,
            buffer: vec![0; BLOCK],
        };
        budget.walk(&dir, "", &mut tree, cancel)?;
        tree.entries.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        tree.validate()?;
        if dir.identity()? != private(path)?.identity()? {
            return Err(changed());
        }
        check_cancel(cancel)?;
        Ok(tree)
    }

    pub fn fetch(store: &mut dyn Store, game: Uuid, id: &str, bytes: u64) -> Result<Self> {
        let raw = read(store, game, "trees", id, BLOCK)?;
        let tree: Self = serde_json::from_slice(&raw).map_err(|_| invalid())?;
        tree.validate()?;
        if tree.bytes() != bytes || tree.encode()? != raw {
            return Err(invalid());
        }
        Ok(tree)
    }

    pub fn present(&self, available: &HashSet<String>) -> Result<()> {
        if self
            .entries
            .iter()
            .flat_map(|e| &e.chunks)
            .any(|id| !available.contains(id))
        {
            return Err(invalid());
        }
        Ok(())
    }

    fn locations(&self) -> HashMap<&str, (&str, u64)> {
        let mut chunks = HashMap::new();
        for entry in &self.entries {
            for (i, id) in entry.chunks.iter().enumerate() {
                chunks
                    .entry(id.as_str())
                    .or_insert((entry.path.as_str(), i as u64 * BLOCK as u64));
            }
        }
        chunks
    }

    pub fn upload(
        &self,
        io: &mut Transfer<'_>,
        path: &Path,
        known: Option<&Self>,
    ) -> Result<String> {
        let dir = private(path)?;
        let manifest = self.encode()?;
        let id = digest(&manifest);
        let directory = namespace(io.game, "trees");
        let exists = reserve_name(io.store, &directory, &id)?;
        let mut available = chunks(io.store, io.game)?;
        let mut pending: HashSet<&str> = self
            .entries
            .iter()
            .flat_map(|e| &e.chunks)
            .filter(|hash| !available.contains(*hash))
            .map(String::as_str)
            .collect();
        reserve(available.len(), pending.len())?;
        let mut writes = 0;
        let known = known.map(Tree::locations).unwrap_or_default();
        let mut checked = HashSet::new();
        let mut done = 0;
        let total = self.bytes();
        for entry in &self.entries {
            check_cancel(io.cancel)?;
            let mut left = entry.size.unwrap_or(0);
            for (i, id) in entry.chunks.iter().enumerate() {
                check_cancel(io.cancel)?;
                let size = left.min(BLOCK as u64);
                if checked.insert(id) {
                    // Large concurrent batches must not independently consume
                    // the entire initial free count. Refresh in bounded groups.
                    if writes == 128 && !pending.is_empty() {
                        available = chunks(io.store, io.game)?;
                        pending.retain(|hash| !available.contains(*hash));
                        reserve(available.len(), pending.len())?;
                        writes = 0;
                    }
                    if !available.contains(id) {
                        if !pending.remove(id.as_str()) {
                            return Err(changed());
                        }
                        let data =
                            local_chunk(&dir, &entry.path, i as u64 * BLOCK as u64, size, id)?;
                        publish(io.store, io.game, "chunks", &data)?;
                        available.insert(id.clone());
                        writes += 1;
                    } else if !known.contains_key(id.as_str()) {
                        // Orphan after a failed upload or a concurrent writer.
                        let data = read(io.store, io.game, "chunks", id, size as usize)?;
                        if data.len() as u64 != size {
                            return Err(invalid());
                        }
                    }
                }
                left -= size;
                done += size;
                (io.progress)(done, total);
            }
        }
        check_cancel(io.cancel)?;
        self.present(&chunks(io.store, io.game)?)?;
        if exists || reserve_name(io.store, &directory, &id)? {
            read(io.store, io.game, "trees", &id, manifest.len())?;
        } else {
            publish(io.store, io.game, "trees", &manifest)?;
        }
        Ok(id)
    }

    pub fn download(
        &self,
        io: &mut Transfer<'_>,
        local: Option<(&Path, &Self)>,
        output: &Path,
    ) -> Result<()> {
        let parent_path = output.parent().ok_or_else(invalid)?;
        let parent = private(parent_path)?;
        let name = output.file_name().ok_or_else(invalid)?;
        if parent.has_name(name)? {
            return Err(changed());
        }
        let total = self.bytes();
        if parent.available()? < total {
            return Err(fail(SaveIssue::NoSpace, "insufficient space for sync"));
        }
        let cache = local
            .map(|(p, t)| -> Result<_> { Ok((private(p)?, t.locations())) })
            .transpose()?;
        let temp = format!(".sync-{}", Uuid::new_v4().simple());
        let temp = OsStr::new(&temp);
        let root = parent.mkdir(temp, 0o700)?;
        let current =
            || -> Result<bool> { Ok(parent.child(temp)?.identity()? == root.identity()?) };
        let result = (|| {
            let mut done = 0;
            let mut found = HashMap::<&str, (&str, u64)>::new();
            for entry in &self.entries {
                check_cancel(io.cancel)?;
                let (dir, leaf) = root.path_parent(Path::new(&entry.path), false)?;
                if let Some(mut left) = entry.size {
                    let mut output = dir.create_file(&leaf, 0o600)?;
                    for (i, id) in entry.chunks.iter().enumerate() {
                        check_cancel(io.cancel)?;
                        let size = left.min(BLOCK as u64);
                        let data = if let Some((dir, (path, offset))) = cache
                            .as_ref()
                            .and_then(|(dir, map)| map.get(id.as_str()).map(|pos| (dir, *pos)))
                        {
                            local_chunk(dir, path, offset, size, id)?
                        } else if let Some(&(path, offset)) = found.get(id.as_str()) {
                            local_chunk(&root, path, offset, size, id)?
                        } else {
                            let bytes = read(io.store, io.game, "chunks", id, size as usize)?;
                            if bytes.len() as u64 != size {
                                return Err(invalid());
                            }
                            found.insert(id, (&entry.path, i as u64 * BLOCK as u64));
                            bytes
                        };
                        output.write_all(&data)?;
                        left -= size;
                        done += size;
                        (io.progress)(done, total);
                    }
                    output.sync_all()?;
                } else {
                    dir.mkdir(&leaf, 0o700)?.sync()?;
                }
                dir.sync()?;
            }
            check_cancel(io.cancel)?;
            root.sync()?;
            if !current()?
                || private(parent_path)?.identity()? != parent.identity()?
                || &Self::scan(&parent_path.join(temp), io.cancel)? != self
                || !current()?
            {
                return Err(changed());
            }
            parent.rename_noreplace(temp, &parent, name)?;
            parent.sync()?;
            if parent.child(name)?.identity()? != root.identity()? {
                return Err(changed());
            }
            Ok(())
        })();
        if result.is_err() && current().unwrap_or(false) {
            let _ = remove_child(&parent, temp, SaveLimits::default().max_depth + 1);
        }
        result
    }
}

pub(super) struct Transfer<'a> {
    pub store: &'a mut dyn Store,
    pub game: Uuid,
    pub cancel: &'a Cancellation,
    pub progress: &'a mut dyn FnMut(u64, u64),
}

pub(super) fn chunks(store: &mut dyn Store, game: Uuid) -> Result<HashSet<String>> {
    let list = store.list(&namespace(game, "chunks"))?;
    if list.len() > MAX_LIST {
        return Err(limit());
    }
    if list.iter().any(|s| !is_hash(s)) {
        return Err(invalid());
    }
    let len = list.len();
    let names: HashSet<_> = list.into_iter().collect();
    if names.len() != len {
        return Err(invalid());
    }
    Ok(names)
}

fn local_chunk(dir: &Dir, path: &str, offset: u64, size: u64, id: &str) -> Result<Vec<u8>> {
    let mut file = dir.read_path(Path::new(path))?;
    let info = file.metadata()?;
    if !info.is_file() || info.nlink() != 1 {
        return Err(changed());
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut data = vec![0; size as usize];
    file.read_exact(&mut data)?;
    if digest(&data) != id {
        return Err(changed());
    }
    Ok(data)
}

struct Budget {
    bytes: u64,
    names: usize,
    buffer: Vec<u8>,
}
impl Budget {
    fn walk(
        &mut self,
        dir: &Dir,
        base: &str,
        tree: &mut Tree,
        cancel: &Cancellation,
    ) -> Result<()> {
        let before = Stamp::of(&dir.metadata()?);
        for child in dir.read_dir()? {
            check_cancel(cancel)?;
            if tree.entries.len() >= SaveLimits::default().max_files {
                return Err(limit());
            }
            let name = child?.file_name();
            let path = Path::new(base).join(&name);
            portable(&path)?;
            let path = path.to_str().ok_or_else(invalid)?.to_owned();
            self.names = self.names.checked_sub(path.len()).ok_or_else(limit)?;
            let mut file = dir.read(&name)?;
            let info = file.metadata()?;
            if info.is_dir() {
                tree.entries.push(Entry {
                    path: path.clone(),
                    size: None,
                    chunks: Vec::new(),
                });
                self.walk(&Dir::from_file(file)?, &path, tree, cancel)?;
            } else {
                if !info.is_file() || info.nlink() != 1 {
                    return Err(invalid());
                }
                let mut left = info.len();
                self.bytes = self.bytes.checked_sub(left).ok_or_else(limit)?;
                let mut chunks = Vec::new();
                while left > 0 {
                    check_cancel(cancel)?;
                    let n = left.min(BLOCK as u64) as usize;
                    file.read_exact(&mut self.buffer[..n])?;
                    chunks.push(digest(&self.buffer[..n]));
                    left -= n as u64;
                }
                if Stamp::of(&file.metadata()?) != Stamp::of(&info) {
                    return Err(changed());
                }
                tree.entries.push(Entry {
                    path,
                    size: Some(info.len()),
                    chunks,
                });
            }
        }
        if Stamp::of(&dir.metadata()?) != before {
            return Err(changed());
        }
        Ok(())
    }
}
