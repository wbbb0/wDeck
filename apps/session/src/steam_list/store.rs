use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicU8, Ordering},
    Arc,
};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{ensure, Context, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use wdeck_storage::fs::{Dir, Identity};

use super::input::{clean_label, Game, Origin, MAX_GAMES};

pub(super) const MAX_LISTS: usize = 8;
const HEAD: &str = "head.json";
const CURRENT_FORMAT: u8 = 1;
const HEAD_SIZE: u64 = 4096;
const VERSION_SIZE: u64 = 12 * 1024 * 1024;
const MAX_DIRECTORIES: usize = 64;

#[derive(Clone, Default, Debug)]
pub(super) struct Permit(Arc<AtomicU8>);

impl Permit {
    pub(super) fn live(&self) -> bool {
        self.0.load(Ordering::Acquire) == 0
    }

    pub(super) fn revoke(&self) {
        let _ = self
            .0
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire);
    }

    pub(super) fn claim(&self) -> bool {
        self.0
            .compare_exchange(0, 2, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Content {
    pub(super) games: BTreeMap<u32, Game>,
    pub(super) last_import: Option<(Origin, u64)>,
}

impl Content {
    pub(super) fn empty() -> Self {
        Self {
            games: BTreeMap::new(),
            last_import: None,
        }
    }

    fn verify(self) -> Result<Self> {
        ensure!(self.games.len() <= MAX_GAMES, "too many games");
        ensure!(
            self.games.iter().all(|(id, game)| {
                *id != 0
                    && game.appid == *id
                    && game
                        .title
                        .as_ref()
                        .is_none_or(|title| clean_label(title, 120) == Some(title))
            }),
            "invalid game"
        );
        Ok(self)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Version {
    key: Uuid,
    fingerprint: [u8; 32],
    identity: Identity,
}

impl Version {
    fn name(&self) -> String {
        format!("v-{}.json", self.key)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Head {
    format: u8,
    id: Uuid,
    revision: Uuid,
    name: String,
    count: usize,
    current: Option<Version>,
    restore: Option<Version>,
    retired: Vec<Version>,
}

impl Head {
    fn read(dir: &Dir, id: Uuid) -> Result<Self> {
        let (head, _) = read_json::<Self>(dir, OsStr::new(HEAD), HEAD_SIZE)?;
        ensure!(
            head.format == CURRENT_FORMAT
                && head.id == id
                && head.count <= MAX_GAMES
                && head.retired.len() <= 3
                && clean_label(&head.name, 60) == Some(&head.name)
        );
        let mut keys = std::collections::BTreeSet::new();
        ensure!(
            head.current
                .iter()
                .chain(&head.restore)
                .chain(&head.retired)
                .all(|version| keys.insert(version.key)),
            "duplicate version"
        );
        Ok(head)
    }

    fn handle(&self) -> Handle {
        Handle {
            id: self.id,
            revision: self.revision,
            name: self.name.clone(),
            count: self.count,
            restorable: self.restore.is_some(),
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct Handle {
    pub(super) id: Uuid,
    pub(super) revision: Uuid,
    pub(super) name: String,
    pub(super) count: usize,
    pub(super) restorable: bool,
}

#[derive(Debug)]
pub(super) struct Summary {
    pub(super) items: Vec<Handle>,
    pub(super) damaged: bool,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Update {
    Edit,
    Import,
    Undo,
    Delete,
}

pub(super) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Clone)]
pub(super) struct Store {
    path: PathBuf,
}

impl Store {
    pub(super) fn new(data: &Path) -> Self {
        Self {
            path: data.join("steam-lists"),
        }
    }

    pub(super) fn root(&self) -> Result<Dir> {
        let parent = Dir::open(self.path.parent().context("missing private root")?)?;
        let name = self.path.file_name().context("missing private name")?;
        let dir = match parent.child(name) {
            Ok(dir) => dir,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let dir = parent.mkdir(name, 0o700)?;
                parent.sync()?;
                dir
            }
            Err(error) => return Err(error.into()),
        };
        private(&dir)?;
        Ok(dir)
    }

    pub(super) fn list(&self) -> Result<Summary> {
        let root = self.root()?;
        let mut items = Vec::new();
        let mut damaged = false;
        for (i, entry) in root.read_dir()?.enumerate() {
            ensure!(i < MAX_DIRECTORIES, "too many private directories");
            let name = entry?.file_name();
            if name == "volumes.json" {
                continue;
            }
            let Some(id) = name
                .to_str()
                .and_then(|value| Uuid::parse_str(value).ok())
                .filter(|id| id.to_string() == name.to_string_lossy())
            else {
                damaged = true;
                continue;
            };
            let result = (|| {
                let dir = root.child(&name)?;
                private(&dir)?;
                if !dir.has_name(OsStr::new(HEAD))? && dir.read_dir()?.next().is_none() {
                    ensure!(root.child(&name)?.identity()? == dir.identity()?);
                    root.unlink(&name, true)?;
                    root.sync()?;
                    return Ok(None);
                }
                let head = Head::read(&dir, id)?;
                if head.current.is_none() {
                    finish_delete(&root, &name, &dir, &head)?;
                    return Ok::<_, anyhow::Error>(None);
                }
                if clean_versions(&dir, &head.retired).is_err() {
                    damaged = true;
                }
                Ok(Some(head.handle()))
            })();
            match result {
                Ok(Some(handle)) => items.push(handle),
                Ok(None) => {}
                Err(_) => damaged = true,
            }
        }
        ensure!(items.len() <= MAX_LISTS, "too many local lists");
        items.sort_by_cached_key(|h| (h.name.to_lowercase(), h.id));
        Ok(Summary { items, damaged })
    }

    pub(super) fn load(&self, handle: &Handle, restore: bool) -> Result<Content> {
        let (dir, head) = self.open(handle)?;
        let version = if restore { head.restore } else { head.current };
        let bytes = read_version(&dir, &version.context("list version missing")?)?;
        if !restore {
            ensure!(head.count == bytes.games.len(), "list count changed");
        }
        Ok(bytes)
    }

    fn open(&self, handle: &Handle) -> Result<(Dir, Head)> {
        let root = self.root()?;
        let dir = root.child(OsStr::new(&handle.id.to_string()))?;
        private(&dir)?;
        let head = Head::read(&dir, handle.id)?;
        ensure!(
            head.revision == handle.revision && head.current.is_some(),
            "list changed"
        );
        Ok((dir, head))
    }

    pub(super) fn create(&self, name: &str, content: &Content, permit: &Permit) -> Result<Handle> {
        validate(name, content)?;
        let summary = self.list()?;
        ensure!(summary.items.len() < MAX_LISTS, "已达到八份清单上限");
        ensure!(unique_name(&summary, name, None), "已有同名清单");
        let root = self.root()?;
        let id = Uuid::new_v4();
        let dir_name = id.to_string();
        let dir_name = OsStr::new(&dir_name);
        let dir = root.mkdir(dir_name, 0o700)?;
        let result = (|| {
            let current = write_version(&dir, content)?;
            let head = Head {
                format: CURRENT_FORMAT,
                id,
                revision: Uuid::new_v4(),
                name: name.to_owned(),
                count: content.games.len(),
                current: Some(current.clone()),
                restore: None,
                retired: Vec::new(),
            };
            if let Err(error) = commit(&dir, None, &head, permit, || Ok(())) {
                if !dir.has_name(OsStr::new(HEAD))? {
                    clean_versions(&dir, &[current])?;
                }
                return Err(error);
            }
            root.sync()?;
            Ok(head.handle())
        })();
        if result.is_err()
            && !dir.has_name(OsStr::new(HEAD)).unwrap_or(true)
            && dir.read_dir().is_ok_and(|mut iter| iter.next().is_none())
        {
            let _ = root.unlink(dir_name, true);
            let _ = root.sync();
        }
        result
    }

    pub(super) fn update(
        &self,
        handle: &Handle,
        name: &str,
        content: &Content,
        update: Update,
        permit: &Permit,
    ) -> Result<Option<Handle>> {
        validate(name, content)?;
        let (dir, old) = self.open(handle)?;
        if old.name != name {
            ensure!(
                unique_name(&self.list()?, name, Some(handle.id)),
                "已有同名清单"
            );
        }
        ensure!(permit.live(), "approval expired");
        let _ = clean_versions(&dir, &old.retired);
        let mut head = old.clone();
        head.revision = Uuid::new_v4();
        head.retired.clear();
        head.name = name.to_owned();
        head.count = content.games.len();
        let deleting = matches!(update, Update::Delete);
        head.current = if deleting {
            None
        } else {
            Some(write_version(&dir, content)?)
        };
        if matches!(update, Update::Import) {
            head.restore = old.current.clone();
        } else {
            head.retired.extend(old.current.clone());
            if deleting || matches!(update, Update::Undo) {
                head.restore = None;
            }
        }
        if old.restore != head.restore {
            head.retired.extend(old.restore.clone());
        }
        let check_versions = || {
            match update {
                Update::Edit | Update::Import => {
                    read_version(
                        &dir,
                        old.current.as_ref().context("missing current version")?,
                    )?;
                }
                Update::Undo => {
                    let source = old.restore.as_ref().context("missing restore point")?;
                    ensure!(
                        read_version(&dir, source)? == *content,
                        "restore point changed"
                    );
                }
                Update::Delete => {}
            }
            Ok(())
        };
        if let Err(error) = commit(&dir, Some(&old), &head, permit, check_versions) {
            if let Some(current) = head
                .current
                .as_ref()
                .filter(|_| Head::read(&dir, old.id).is_ok_and(|observed| observed == old))
            {
                clean_versions(&dir, std::slice::from_ref(current))?;
            }
            return Err(error);
        }
        if deleting {
            let root = self.root()?;
            let name = head.id.to_string();
            // The tombstone is authoritative even if reclamation must wait.
            let _ = finish_delete(&root, OsStr::new(&name), &dir, &head);
            Ok(None)
        } else {
            let _ = clean_versions(&dir, &head.retired);
            Ok(Some(head.handle()))
        }
    }
}

fn unique_name(summary: &Summary, name: &str, except: Option<Uuid>) -> bool {
    let name = name.to_lowercase();
    summary
        .items
        .iter()
        .all(|item| Some(item.id) == except || item.name.to_lowercase() != name)
}

fn validate(name: &str, content: &Content) -> Result<()> {
    ensure!(clean_label(name, 60) == Some(name) && content.games.len() <= MAX_GAMES);
    Ok(())
}

fn private(dir: &Dir) -> Result<()> {
    let meta = dir.metadata()?;
    // The UID comes from this local OS process.
    ensure!(meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0);
    Ok(())
}

fn private_file(meta: &std::fs::Metadata) -> bool {
    meta.is_file()
        && meta.nlink() == 1
        && meta.mode() & 0o077 == 0
        && meta.uid() == unsafe { libc::geteuid() }
}

fn read_json<T: DeserializeOwned>(dir: &Dir, name: &OsStr, limit: u64) -> Result<(T, Identity)> {
    let (bytes, identity) = read(dir, name, limit)?;
    Ok((serde_json::from_slice(&bytes)?, identity))
}

fn read(dir: &Dir, name: &OsStr, limit: u64) -> Result<(Vec<u8>, Identity)> {
    let file = dir.read(name)?;
    let meta = file.metadata()?;
    ensure!(
        private_file(&meta) && meta.len() <= limit,
        "not a private regular file"
    );
    let identity = Identity::of(&file)?;
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= limit);
    Ok((bytes, identity))
}

fn write(dir: &Dir, name: &OsStr, bytes: &[u8], limit: u64) -> Result<Identity> {
    ensure!(bytes.len() as u64 <= limit);
    let mut file = dir.create_file(name, 0o600)?;
    let identity = Identity::of(&file)?;
    let result = file
        .write_all(bytes)
        .and_then(|()| file.sync_all())
        .and_then(|()| dir.sync());
    if let Err(error) = result {
        let _ = unlink_known(dir, name, identity);
        return Err(error.into());
    }
    Ok(identity)
}

fn write_version(dir: &Dir, content: &Content) -> Result<Version> {
    let key = Uuid::new_v4();
    let bytes = serde_json::to_vec(content)?;
    let fingerprint = Sha256::digest(&bytes).into();
    let identity = write(
        dir,
        OsStr::new(&format!("v-{key}.json")),
        &bytes,
        VERSION_SIZE,
    )?;
    Ok(Version {
        key,
        fingerprint,
        identity,
    })
}

fn read_version(dir: &Dir, version: &Version) -> Result<Content> {
    let (bytes, identity) = read(dir, OsStr::new(&version.name()), VERSION_SIZE)?;
    ensure!(
        identity == version.identity
            && <[u8; 32]>::from(Sha256::digest(&bytes)) == version.fingerprint,
        "list contents changed"
    );
    serde_json::from_slice::<Content>(&bytes)?.verify()
}

fn unlink_known(dir: &Dir, name: &OsStr, identity: Identity) -> Result<()> {
    let current = dir.read(name)?;
    ensure!(
        private_file(&current.metadata()?) && Identity::of(&current)? == identity,
        "private file changed"
    );
    dir.unlink(name, false)?;
    Ok(())
}

fn commit(
    dir: &Dir,
    old: Option<&Head>,
    next: &Head,
    permit: &Permit,
    check: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let staged = format!("p-{}.json", next.revision);
    let staged = OsStr::new(&staged);
    let head = OsStr::new(HEAD);
    let candidate = write(dir, staged, &serde_json::to_vec(next)?, HEAD_SIZE)?;
    let mut exchanged = false;
    let result = (|| {
        check()?;
        let previous = match old {
            Some(expected) => {
                let (seen, identity) = read_json::<Head>(dir, head, HEAD_SIZE)?;
                ensure!(seen == *expected, "list changed");
                Some(identity)
            }
            None => None,
        };
        ensure!(permit.claim(), "approval expired");
        if let Some(previous) = previous {
            dir.rename_exchange(staged, dir, head)?;
            exchanged = true;
            dir.sync()?;
            let _ = unlink_known(dir, staged, previous);
            dir.sync()?;
        } else {
            dir.rename_noreplace(staged, dir, head)?;
            exchanged = true;
            dir.sync()?;
        }
        Ok(())
    })();
    if !exchanged && result.is_err() {
        let _ = unlink_known(dir, staged, candidate);
        let _ = dir.sync();
    }
    result
}

fn clean_versions(dir: &Dir, versions: &[Version]) -> Result<()> {
    for version in versions {
        let name = version.name();
        let name = OsStr::new(&name);
        if dir.has_name(name)? {
            read_version(dir, version)?;
            unlink_known(dir, name, version.identity)?;
        }
    }
    dir.sync()?;
    Ok(())
}

fn finish_delete(root: &Dir, name: &OsStr, dir: &Dir, head: &Head) -> Result<()> {
    clean_versions(dir, &head.retired)?;
    let mut entries = dir.read_dir()?;
    ensure!(
        entries
            .next()
            .transpose()?
            .is_some_and(|entry| entry.file_name() == HEAD)
            && entries.next().is_none(),
        "private directory has objects for review"
    );
    let (observed, identity) = read_json::<Head>(dir, OsStr::new(HEAD), HEAD_SIZE)?;
    ensure!(observed == *head && root.child(name)?.identity()? == dir.identity()?);
    unlink_known(dir, OsStr::new(HEAD), identity)?;
    dir.sync()?;
    root.unlink(name, true)?;
    root.sync()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::input::Source;
    use super::*;

    #[test]
    fn restore_point_survives_an_edit_and_rename() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path());
        let mut contents = Content::empty();
        let created = store
            .create("original", &contents, &Permit::default())
            .unwrap();
        contents.games.insert(
            5,
            Game {
                appid: 5,
                title: None,
                source: Source::Unknown,
                origin: Origin::Valve,
            },
        );
        let imported = store
            .update(
                &created,
                "original",
                &contents,
                Update::Import,
                &Permit::default(),
            )
            .unwrap()
            .unwrap();
        let renamed = store
            .update(
                &imported,
                "new",
                &contents,
                Update::Edit,
                &Permit::default(),
            )
            .unwrap()
            .unwrap();
        assert!(store.load(&renamed, true).unwrap().games.is_empty());
        assert_eq!(renamed.name, "new");
        store
            .update(
                &renamed,
                "new",
                &contents,
                Update::Delete,
                &Permit::default(),
            )
            .unwrap();
        assert!(store.list().unwrap().items.is_empty());
    }

    #[test]
    fn cancelled_publish_leaves_previous_state_and_tombstone_recovers() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path());
        let content = Content::empty();
        let created = store
            .create("original", &content, &Permit::default())
            .unwrap();
        let permit = Permit::default();
        permit.revoke();
        assert!(store
            .update(&created, "changed", &content, Update::Edit, &permit)
            .is_err());
        let (dir, old) = store.open(&created).unwrap();
        let mut tombstone = old.clone();
        tombstone.revision = Uuid::new_v4();
        tombstone.retired.push(tombstone.current.take().unwrap());
        commit(&dir, Some(&old), &tombstone, &Permit::default(), || Ok(())).unwrap();
        assert!(store.list().unwrap().items.is_empty());
        assert!(!store.path.join(created.id.to_string()).exists());
    }
}
