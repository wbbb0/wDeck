//! The private peer is never a browsable child of the inbox. The binding
//! lives in Session's data directory, so an existing name grants no access.
use super::*;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::os::fd::AsRawFd;
use wdeck_storage::fs::remove_child;

const BINDING: &str = "inbox.json";

fn load<T: DeserializeOwned>(dir: &Dir, name: &str) -> Result<T> {
    let file = dir.read(name.as_ref())?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 || meta.len() > 1024 * 1024 {
        return Err(Failure::Storage);
    }
    serde_json::from_reader(std::io::BufReader::new(file)).map_err(|_| Failure::Storage)
}
fn store(dir: &Dir, name: &str, value: &impl Serialize) -> Result<()> {
    let f = dir.create_unnamed_file(0o600)?;
    serde_json::to_writer(&f, value).map_err(|_| Failure::Storage)?;
    f.sync_all()?;
    if dir.has_name(name.as_ref())? {
        let tmp = token("tmp-");
        dir.link_unnamed_file(&f, tmp.as_ref())?;
        dir.rename_exchange(tmp.as_ref(), dir, name.as_ref())?;
        dir.unlink(tmp.as_ref(), false)?;
    } else {
        dir.link_unnamed_file(&f, name.as_ref())?;
    }
    dir.sync()?;
    Ok(())
}
#[derive(Serialize, Deserialize)]
struct Binding {
    path: PathBuf,
    root: RootIdentity,
    parent: RootIdentity,
    peer: String,
    staging: RootIdentity,
}

pub(super) struct Vault {
    binding: Binding,
    pub path: PathBuf,
    pub home: PathBuf,
    pub auth: Arc<dyn Authority>,
    mount: u64,
    _guard: File,
    pub mutations: Mutex<()>,
}
pub fn registered(state: &Path) -> Option<PathBuf> {
    let data = Dir::open(state).ok()?;
    data.check_private().ok()?;
    let binding: Binding = load(&data, BINDING).ok()?;
    Some(binding.path)
}

impl Vault {
    pub fn open(
        home: &Path,
        state: &Path,
        candidates: &[PathBuf],
        auth: Arc<dyn Authority>,
    ) -> Result<Arc<Self>> {
        let data = Dir::open(state)?;
        data.check_private()?;
        let name = "inbox.lock".as_ref();
        let guard = match data.create_file(name, 0o600) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => data.read(name)?,
            other => other?,
        };
        if unsafe { libc::flock(guard.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(Failure::Busy);
        }
        let protected = auth.excluded_roots()?;
        let binding: Binding = if data.has_name(BINDING.as_ref())? {
            let binding: Binding = load(&data, BINDING)?;
            if !candidates.contains(&binding.path)
                || !binding.path.starts_with(home)
                || !binding.peer.starts_with(".wdeck-save-inbox-")
            {
                return Err(Failure::Expired);
            }
            disjoint(std::slice::from_ref(&binding.path), &protected)?;
            binding
        } else {
            let mut chosen = None;
            for candidate in candidates {
                if let Ok(binding) = Self::create(home, candidate, &protected) {
                    store(&data, BINDING, &binding)?;
                    chosen = Some(binding);
                    break;
                }
            }
            chosen.ok_or(Failure::Conflict("没有可用的独立导入区"))?
        };
        let mount = binding.root.open_verified(&binding.path)?.mount_id()?;
        let vault = Arc::new(Self {
            path: binding.path.clone(),
            binding,
            home: home.to_owned(),
            auth,
            mount,
            _guard: guard,
            mutations: Mutex::default(),
        });
        vault.root()?;
        vault.recover()?;
        Ok(vault)
    }

    fn create(home: &Path, path: &Path, protected: &[PathBuf]) -> Result<Binding> {
        let parent = path
            .parent()
            .filter(|p| p.starts_with(home))
            .ok_or(Failure::Invalid)?;
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.starts_with('.'))
            .ok_or(Failure::Invalid)?;
        leaf(name)?;
        disjoint(&[path.to_owned()], protected)?;
        if parent == home.join("Downloads") {
            let d = Dir::open(home)?;
            owned(&d.metadata()?)?;
            if !d.has_name("Downloads".as_ref())? {
                d.mkdir("Downloads".as_ref(), 0o700)?;
                d.sync()?;
            }
        }
        let origin = RootIdentity::capture(parent)?;
        let dir = origin.open_verified(parent)?;
        owned(&dir.metadata()?)?;
        empty_name(&dir, name)?;
        let peer = token(".wdeck-save-inbox-");
        let staging = dir.mkdir(peer.as_ref(), 0o700)?;
        staging.check_private()?;
        staging.create_unnamed_file(0o600)?;
        let root = dir.mkdir(name.as_ref(), 0o700)?;
        root.check_private()?;
        dir.sync()?;
        Ok(Binding {
            path: path.into(),
            root: RootIdentity::from_dir(&root)?,
            parent: origin,
            peer,
            staging: RootIdentity::from_dir(&staging)?,
        })
    }
    fn parent(&self) -> Result<Dir> {
        let dir = self
            .binding
            .parent
            .open_verified(self.path.parent().ok_or(Failure::Expired)?)?;
        owned(&dir.metadata()?)?;
        if dir.mount_id()? != self.mount {
            return Err(Failure::Expired);
        }
        Ok(dir)
    }
    pub fn root(&self) -> Result<Dir> {
        let root = self
            .parent()?
            .child(self.path.file_name().ok_or(Failure::Expired)?)?;
        root.check_private()?;
        if RootIdentity::from_dir(&root)? != self.binding.root {
            return Err(Failure::Expired);
        }
        Ok(root)
    }
    fn peer(&self) -> Result<Dir> {
        let peer = self.parent()?.child(self.binding.peer.as_ref())?;
        peer.check_private()?;
        if RootIdentity::from_dir(&peer)? != self.binding.staging {
            return Err(Failure::Expired);
        }
        Ok(peer)
    }
    pub fn folder(&self, relative: &Path) -> Result<Dir> {
        let mut dir = self.root()?;
        for name in relative.iter() {
            leaf(name.to_str().ok_or(Failure::Invalid)?)?;
            dir = dir.child(name)?;
            owned(&dir.metadata()?)?;
        }
        Ok(dir)
    }

    pub fn destination(
        self: &Arc<Self>,
        parent: &Path,
        identity: Identity,
        name: &str,
        request: Uuid,
    ) -> Result<Box<dyn Destination>> {
        let dir = self.folder(parent)?;
        if dir.identity()? != identity {
            return Err(Failure::Expired);
        }
        empty_name(&dir, name)?;
        let paths = [self.path.join(parent).join(name)];
        disjoint(&paths, &self.auth.protected()?)?;
        let lease = self.auth.reserve(&paths)?;
        let peer = self.peer()?;
        let room_name = token("room-");
        let room = peer.mkdir(room_name.as_ref(), 0o700)?;
        let record = Record {
            request,
            room: room_name,
            owner: RootIdentity::from_dir(&room)?,
            parent: parent.into(),
            origin: RootIdentity::from_dir(&dir)?,
            name: name.into(),
            payload: None,
        };
        store(&peer, &record.journal(), &record)?;
        Ok(Box::new(Incoming {
            vault: self.clone(),
            record,
            room,
            lease: Mutex::new(lease),
        }))
    }
    fn cleanup(&self, record: &Record) -> Result<()> {
        let peer = self.peer()?;
        if !record.room.starts_with("room-") {
            return Err(Failure::Expired);
        }
        if peer.has_name(record.room.as_ref())? {
            let room = peer.child(record.room.as_ref())?;
            if RootIdentity::from_dir(&room)? != record.owner {
                return Err(Failure::Expired);
            }
            if let Some(id) = &record.payload {
                if room.has_name("payload".as_ref())? {
                    if &RootIdentity::from_file(&room.read("payload".as_ref())?)? != id {
                        return Err(Failure::Expired);
                    }
                } else {
                    let dir = self.folder(&record.parent)?;
                    if RootIdentity::from_dir(&dir)? != record.origin
                        || &RootIdentity::from_file(&dir.read(record.name.as_ref())?)? != id
                    {
                        return Err(Failure::Expired);
                    }
                    dir.sync()?;
                    room.sync()?;
                }
            }
            remove_child(&peer, record.room.as_ref(), 66)?;
            peer.sync()?;
        }
        peer.unlink(record.journal().as_ref(), false)?;
        peer.sync()?;
        Ok(())
    }
    pub fn checkpoint(&self, action: &actions::Intent) -> Result<()> {
        let peer = self.peer()?;
        let name = format!("edit-{}", action.id());
        if action.complete() {
            peer.unlink(name.as_ref(), false)?;
            peer.sync()?;
        } else {
            store(&peer, &name, action)?;
        }
        Ok(())
    }
    fn recover(&self) -> Result<()> {
        let peer = self.peer()?;
        for name in peer.entries(8192)? {
            let Some(name) = name.to_str() else { continue };
            if name.starts_with("pending-") {
                let record: Record = load(&peer, name)?;
                if record.journal() == name {
                    self.cleanup(&record)?;
                }
            } else if name.starts_with("edit-") {
                let mut action: actions::Intent = load(&peer, name)?;
                if name != format!("edit-{}", action.id())
                    || action.claims().any(|p| !p.starts_with(&self.path))
                {
                    return Err(Failure::Expired);
                }
                action
                    .keep_visible(&Cancellation::default())
                    .map_err(storage)?;
                self.checkpoint(&action)?;
            }
        }
        Ok(())
    }
}
#[derive(Clone, Serialize, Deserialize)]
struct Record {
    request: Uuid,
    room: String,
    owner: RootIdentity,
    parent: PathBuf,
    origin: RootIdentity,
    name: String,
    payload: Option<RootIdentity>,
}
impl Record {
    fn journal(&self) -> String {
        format!("pending-{}", self.room)
    }
}

struct Incoming {
    vault: Arc<Vault>,
    record: Record,
    room: Dir,
    lease: Mutex<Box<dyn Lease>>,
}
impl Destination for Incoming {
    fn room(&self) -> &Dir {
        &self.room
    }
    fn validate(&self, item: &Member) -> Result<()> {
        if item.target.is_some() {
            return Err(Failure::Invalid);
        }
        Ok(())
    }
    fn publish(&self, _: &[Member], permit: &dyn Fn() -> Result<()>) -> Result<()> {
        let _lock = lock(&self.vault.mutations);
        let peer = self.vault.peer()?;
        let mut record = self.record.clone();
        let file = self.room.read("payload".as_ref())?;
        let id = Identity::of(&file)?;
        let sealed = Stamp::of(&file.metadata()?);
        record.payload = Some(RootIdentity::from_file(&file)?);
        store(&peer, &record.journal(), &record)?;
        lock(&self.lease).commit()?;
        let dir = self.vault.folder(&record.parent)?;
        if RootIdentity::from_dir(&dir)? != record.origin
            || RootIdentity::from_dir(&peer.child(record.room.as_ref())?)? != record.owner
        {
            return Err(Failure::Expired);
        }
        let before = Stamp::of(&dir.metadata()?);
        empty_name(&dir, &record.name)?;
        if Stamp::of(&dir.metadata()?) != before
            || Stamp::of(&self.room.read("payload".as_ref())?.metadata()?) != sealed
        {
            return Err(Failure::Expired);
        }
        permit()?;
        self.room
            .rename_noreplace("payload".as_ref(), &dir, record.name.as_ref())?;
        dir.sync()?;
        self.room.sync()?;
        if Identity::of(
            &self
                .vault
                .folder(&record.parent)?
                .read(record.name.as_ref())?,
        )? != id
        {
            return Err(Failure::Expired);
        }
        Ok(())
    }
}
impl Drop for Incoming {
    fn drop(&mut self) {
        let _ = self.vault.peer().and_then(|peer| {
            let record: Record = load(&peer, &self.record.journal())?;
            if record.room != self.record.room || record.owner != self.record.owner {
                return Err(Failure::Expired);
            }
            self.vault.cleanup(&record)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    struct Access;
    impl Authority for Access {
        fn protected(&self) -> Result<Vec<PathBuf>> {
            Ok(Vec::new())
        }
        fn reserve(&self, _: &[PathBuf]) -> Result<Box<dyn Lease>> {
            unreachable!()
        }
    }
    #[test]
    fn recovery_checks_ownership_and_both_sides_of_the_rename() {
        for scenario in ["partial", "approved", "committed", "foreign"] {
            let tmp = tempfile::tempdir().unwrap();
            let home = tmp.path();
            Dir::open(home)
                .unwrap()
                .mkdir("state".as_ref(), 0o700)
                .unwrap();
            let open = || {
                Vault::open(
                    home,
                    &home.join("state"),
                    &[home.join("Inbox")],
                    Arc::new(Access),
                )
            };
            let vault = open().unwrap();
            let peer = vault.peer().unwrap();
            let room = peer.mkdir("room-fixture".as_ref(), 0o700).unwrap();
            let target = vault.root().unwrap();
            let file = room.create_file("payload".as_ref(), 0o600).unwrap();
            file.sync_all().unwrap();
            let mark = Record {
                request: Uuid::new_v4(),
                room: "room-fixture".into(),
                owner: RootIdentity::from_dir(&room).unwrap(),
                parent: PathBuf::new(),
                origin: RootIdentity::from_dir(&target).unwrap(),
                name: "game".into(),
                payload: (scenario != "partial").then(|| RootIdentity::from_file(&file).unwrap()),
            };
            store(&peer, &mark.journal(), &mark).unwrap();
            if scenario == "committed" {
                room.rename_noreplace("payload".as_ref(), &target, "game".as_ref())
                    .unwrap();
            }
            if scenario == "foreign" {
                peer.rename_noreplace("room-fixture".as_ref(), &peer, "other".as_ref())
                    .unwrap();
                let foreign = peer.mkdir("room-fixture".as_ref(), 0o700).unwrap();
                foreign.create_file("outside".as_ref(), 0o600).unwrap();
            }
            drop(vault);
            let reopened = open();
            if scenario == "foreign" {
                assert!(reopened.is_err());
                assert!(peer
                    .child("room-fixture".as_ref())
                    .unwrap()
                    .has_name("outside".as_ref())
                    .unwrap());
                assert!(peer.has_name(mark.journal().as_ref()).unwrap());
            } else {
                assert!(reopened.is_ok());
                assert!(!peer.has_name("room-fixture".as_ref()).unwrap());
                assert!(!peer.has_name(mark.journal().as_ref()).unwrap());
                assert_eq!(
                    fs::read_dir(home.join("Inbox")).unwrap().count(),
                    usize::from(scenario == "committed")
                );
            }
        }
    }
}
