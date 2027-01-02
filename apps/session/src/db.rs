mod detached;
mod migration;
pub(super) mod origins;
use anyhow::{ensure, Context, Result};
pub(super) use detached::{
    detached, detached_get, directory_registration, fresh_imports, pristine, reattach,
    reattached_record, verify_exclusive,
};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;
use wdeck_launcher::{RuntimeFingerprint, SteamCatalog, SteamGame};
use wdeck_performance::{LaunchGraphics, Settings};
use wdeck_protocol::{Artwork, Game, Runner, Theme};
use wdeck_workflow::Installation;

#[derive(Clone, Copy, Default, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum PauseMode {
    #[default]
    #[serde(alias = "smart")]
    Auto,
    #[serde(alias = "keep")]
    Manual,
}

#[derive(Clone, Default, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(default)]
pub struct Options {
    pub blur_task_preview: bool,
    pub pause: Option<PauseMode>,
    pub performance: Settings,
    pub graphics: LaunchGraphics,
    pub args: String,
    pub locale: String,
    pub working_dir: String,
    pub java: String,
    pub runtime: Option<RuntimeFingerprint>,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub install: Installation,
    #[serde(default)]
    pub steam: Option<String>,
    #[serde(default)]
    pub options: Options,
    #[serde(default)]
    pub title_override: bool,
    /// Per-slot local overrides must survive Steam catalog refreshes independently.
    #[serde(default)]
    pub art_overrides: u8,
    #[serde(default)]
    pub favorite: bool,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub last_played: i64,
    pub added: i64,
    pub available: bool,
}
impl Record {
    pub(super) fn last_access(&self) -> i64 {
        self.added.max(self.last_played)
    }
    pub fn id(&self) -> String {
        self.install.id.to_string()
    }
    pub fn game(&self, running: bool) -> Game {
        Game {
            id: self.id(),
            name: self.install.name.clone(),
            developer: self.install.developer.clone(),
            category: self.install.category.clone(),
            aliases: self.install.details.aliases.clone(),
            makers: self.install.details.makers.clone(),
            runner: self.install.runner,
            readiness: None,
            art: self.install.art.clone(),
            favorite: self.favorite,
            hidden: self.hidden,
            available: self.available,
            last_played: self.last_played,
            added: self.added,
            task: None,
            state: wdeck_protocol::GameState {
                running,
                ..Default::default()
            },
            profile: String::new(),
        }
    }
    /// Match a selected installation or its exact launch file. A sibling in
    /// the same folder is not an alias, even if it has the same extension.
    pub(super) fn matches_import(&self, path: &Path) -> bool {
        !self.hidden
            && self.steam.is_none()
            && (path == self.install.root
                || path
                    .strip_prefix(&self.install.root)
                    .is_ok_and(|relative| self.install.relative_entry().ok() == Some(relative)))
    }

    /// Reusing an installation also reuses its private saves. Platforms that
    /// supply stable native IDs must match even when both files use one runner.
    pub fn can_reattach(&self, other: &Self) -> bool {
        self.install.runner == other.install.runner
            && self.install.native_id == other.install.native_id
            && (self.install.runner.platform().is_none() || self.install.native_id.is_some())
    }

    pub fn roots(&self, paths: &Paths) -> wdeck_saves::SaveRoots {
        wdeck_saves::SaveRoots {
            game: self.install.root.clone(),
            emulator: match self.install.runner {
                Runner::Emulated(wdeck_protocol::PlatformId::Switch2) => {
                    Some(paths.data.join("emulation").join(self.id()).join("banana"))
                }
                _ => None,
            },
            entry_dir: self
                .install
                .relative_entry()
                .ok()
                .and_then(|p| p.parent())
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| p.to_owned()),
            prefix: (self.install.runner == Runner::Proton)
                .then(|| paths.prefixes.join(self.id()).join("pfx")),
        }
    }
}
#[derive(Clone, Debug)]
pub struct Paths {
    pub home: PathBuf,
    pub data: PathBuf,
    pub prefixes: PathBuf,
    pub saves: PathBuf,
    pub art: PathBuf,
    pub runtime: PathBuf,
    pub bin: PathBuf,
    pub platform: PathBuf,
}
fn private(path: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    let m = fs::symlink_metadata(path)?;
    ensure!(
        m.is_dir() && m.uid() == unsafe { libc::geteuid() },
        "unsafe private directory"
    );
    if m.mode() & 0o077 != 0 {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}
fn data_home(home: &Path) -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".local/share"))
}

fn verify_trial_root(isolated: &Path, normal: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    for name in [
        "",
        "library.sqlite",
        "library.sqlite-wal",
        "library.sqlite-shm",
        "library.sqlite-journal",
    ] {
        let path = isolated.join(name);
        if !path.try_exists()? {
            ensure!(!path.is_symlink(), "dangling trial path");
            continue;
        }
        let local = path.symlink_metadata()?;
        ensure!(
            (name.is_empty() && local.is_dir()) || (local.is_file() && local.nlink() == 1),
            "invalid trial path"
        );
        let other = normal.join(name);
        if other.try_exists()? {
            let real = other.metadata()?;
            ensure!(
                (local.dev(), local.ino()) != (real.dev(), real.ino()),
                "trial and selected data overlap"
            );
        }
    }
    Ok(())
}

impl Paths {
    pub fn open() -> Result<Self> {
        let home =
            PathBuf::from(std::env::var_os("HOME").context("HOME required")?).canonicalize()?;
        let base = if crate::enabled("WDECK_TRIAL") {
            let p = home.join(".local/share/wdeck-diagnostics");
            private(&p)?;
            p
        } else {
            data_home(&home)
        };
        let data = base.join("wdeck");
        private(&data)?;
        let data = data.canonicalize()?;
        let runtime = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .context("private runtime directory required")?
            .join("wdeck");
        let prefixes = data.join("prefixes");
        let saves = data.join("saves");
        let art = data.join("art");
        for dir in [&runtime, &prefixes, &saves, &art] {
            private(dir)?;
        }
        let bin = std::env::current_exe()?
            .parent()
            .context("missing program directory")?
            .to_owned();
        let platform = bin
            .parent()
            .context("missing install root")?
            .join("platform/armada");
        Ok(Self {
            home,
            data,
            prefixes,
            saves,
            art,
            runtime,
            bin,
            platform,
        })
    }
    /// A launch ticket names a concrete release. It may have been superseded
    /// while this process was waiting for the session lock during a downgrade.
    pub fn verify_selection(&self, trial: bool) -> Result<()> {
        // A one-shot trial uses its own canonical data directory. It must
        // never require changing the selected release of the real library.
        let base = self.home.join(".local/share/wdeck");
        if trial {
            let isolated = self.home.join(".local/share/wdeck-diagnostics/wdeck");
            ensure!(
                self.data == isolated && isolated.canonicalize()? == isolated,
                "trial library is not isolated"
            );
            verify_trial_root(&isolated, &base)?;
            let normal = data_home(&self.home).join("wdeck");
            if normal != base {
                verify_trial_root(&isolated, &normal)?;
            }
            return Ok(());
        }
        let Some(release) = self.bin.parent() else {
            anyhow::bail!("missing release")
        };
        if release.parent() == Some(base.join("releases").as_path()) {
            ensure!(
                base.join("current").canonicalize()? == release,
                "release selection changed before session startup"
            );
        }
        Ok(())
    }
    pub fn database(&self) -> Result<Connection> {
        let path = self.data.join("library.sqlite");
        ensure!(!path.is_symlink(), "invalid database path");
        let db = Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
                | rusqlite::OpenFlags::SQLITE_OPEN_CREATE
                | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        configure(&db)?;
        Ok(db)
    }
    pub fn lock(&self) -> Result<std::fs::File> {
        core_lock(&self.runtime)
    }
}

pub(crate) fn core_lock(runtime: &Path) -> Result<std::fs::File> {
    use std::os::unix::{fs::OpenOptionsExt, io::AsRawFd};
    let f = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(runtime.join("core.lock"))?;
    ensure!(
        unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0,
        "wDeck already running"
    );
    Ok(f)
}
pub(super) fn configure(db: &Connection) -> Result<()> {
    migration::configure(db)?;
    crate::playtime::install_schema(db)?;
    crate::applications::install_schema(db)?;
    crate::downloads::install_schema(db)?;
    Ok(())
}
pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}
// Sort keys only. Preserve the order of adjacent imports and foreground
// handoffs even on devices which boot before network time is available.
pub(super) fn access_time(now: i64, newest: i64) -> i64 {
    now.max(newest.saturating_add(1))
}
pub fn preference<T: DeserializeOwned>(db: &Connection, key: &str) -> Result<Option<T>> {
    let s: Option<String> = db
        .query_row("SELECT value FROM preferences WHERE name=?1", [key], |r| {
            r.get(0)
        })
        .optional()?;
    Ok(s.map(|s| serde_json::from_str(&s)).transpose()?)
}
const UPSERT_PREFERENCE: &str = "INSERT INTO preferences VALUES (?1,?2)
    ON CONFLICT(name) DO UPDATE SET value=excluded.value";

pub fn set<T: Serialize>(db: &Connection, key: &str, v: &T) -> Result<()> {
    db.execute(UPSERT_PREFERENCE, params![key, serde_json::to_string(v)?])?;
    Ok(())
}
pub(super) fn storage_unavailable(error: &anyhow::Error) -> bool {
    use rusqlite::ErrorCode::*;
    matches!(
        error
            .downcast_ref::<rusqlite::Error>()
            .and_then(|e| e.sqlite_error_code()),
        Some(DatabaseBusy | DatabaseLocked | ReadOnly | DiskFull)
    )
}

/// Persist a small save preference without waiting behind another writer.
/// A trigger ignoring the update must not count as a durable acknowledgement.
pub(super) fn save_preference<T: Serialize>(db: &Connection, key: &str, value: &T) -> Result<bool> {
    save_preference_with(db, key, value, &[])
}

/// Commit the destination together with any interrupted saves it would leave
/// behind. Serialize before taking the write lock and verify the final set.
pub(super) fn save_preference_with<T: Serialize>(
    db: &Connection,
    key: &str,
    value: &T,
    related: &[(String, String)],
) -> Result<bool> {
    let encoded = serde_json::to_string(value)?;
    let entries = || {
        related
            .iter()
            .map(|(name, json)| (name.as_str(), json.as_str()))
            .chain(std::iter::once((key, encoded.as_str())))
    };
    let result = (|| -> Result<bool> {
        let tx = try_write(db)?;
        {
            let mut put = tx.prepare(UPSERT_PREFERENCE)?;
            for (name, json) in entries() {
                if put.execute(params![name, json])? != 1 {
                    return Ok(false);
                }
            }
            let mut verify =
                tx.prepare("SELECT EXISTS(SELECT 1 FROM preferences WHERE name=?1 AND value=?2)")?;
            for (name, json) in entries() {
                if !verify.query_row(params![name, json], |row| row.get::<_, bool>(0))? {
                    return Ok(false);
                }
            }
        }
        tx.commit()?;
        Ok(true)
    })();
    match result {
        Err(error) if storage_unavailable(&error) => Ok(false),
        other => other,
    }
}

pub fn theme(db: &Connection) -> Result<Theme> {
    Ok(preference(db, "theme")?.unwrap_or_default())
}
/// Trials have a different registration database. They cannot see which
/// folders the regular library has claimed, so they must never relocate them.
pub fn move_roots(home: &Path, trial: bool) -> Vec<PathBuf> {
    if trial {
        vec![home.join(".local/share/wdeck-diagnostics/Games")]
    } else {
        vec![home.join("Downloads"), home.join("Games")]
    }
}

pub fn library_root(db: &Connection, paths: &Paths) -> Result<PathBuf> {
    let v: Option<PathBuf> = preference(db, "games")?;
    if let Some(path) = v {
        ensure!(path.is_absolute(), "invalid games root");
        Ok(path)
    } else {
        let path = if crate::enabled("WDECK_TRIAL") {
            paths.home.join(".local/share/wdeck-diagnostics/Games")
        } else {
            paths.home.join("Games")
        };
        if !path.try_exists()? {
            fs::create_dir(&path)?;
        }
        Ok(path.canonicalize().unwrap_or(path))
    }
}
pub(super) fn workflow_roots(
    db: &Connection,
    paths: &Paths,
) -> Result<(PathBuf, wdeck_storage::MoveRoots)> {
    // MoveRoots captures identities of *existing* directories. The first
    // invocation can also be the one that creates Games.
    let library = library_root(db, paths)?;
    let movable = move_roots(&paths.home, crate::enabled("WDECK_TRIAL"));
    let grant = wdeck_storage::MoveRoots::new(movable).unwrap_or_else(|_| {
        eprintln!("wDeck: local folder moves unavailable");
        wdeck_storage::MoveRoots::default()
    });
    Ok((library, grant))
}
pub fn list(db: &Connection) -> Result<Vec<Record>> {
    let mut q = db.prepare("SELECT record FROM library ORDER BY id")?;
    let mut out = vec![];
    for s in q.query_map([], |r| r.get::<_, String>(0))? {
        out.push(serde_json::from_str(&s?)?);
    }
    Ok(out)
}

pub(super) fn remember_directory(db: &Transaction<'_>, install: &Installation) -> Result<()> {
    let origin = install.origin.as_ref().context("missing directory proof")?;
    db.execute(
        "INSERT INTO current_directory_proofs(installation,position,data) VALUES (?1,?2,?3)
         ON CONFLICT(installation) DO UPDATE SET position=excluded.position,data=excluded.data",
        params![
            install.id.to_string(),
            i64::try_from(install.position_version)?,
            serde_json::to_string(origin)?
        ],
    )?;
    Ok(())
}
pub fn get(db: &Connection, id: &str) -> Result<Option<Record>> {
    let s: Option<String> = db
        .query_row("SELECT record FROM library WHERE id=?1", [id], |r| r.get(0))
        .optional()?;
    Ok(s.map(|s| serde_json::from_str(&s)).transpose()?)
}
pub(super) fn try_write(db: &Connection) -> rusqlite::Result<Transaction<'_>> {
    // The session owns its connection. Avoid waiting on an external writer
    // when recording foreground activity, then restore the ordinary timeout.
    let wait: u32 = db.pragma_query_value(None, "busy_timeout", |row| row.get(0))?;
    db.busy_timeout(Duration::ZERO)?;
    let acquired = Transaction::new_unchecked(db, TransactionBehavior::Immediate);
    db.busy_timeout(Duration::from_millis(u64::from(wait)))?;
    acquired
}
pub(super) fn record_visits(
    db: &Connection,
    visits: impl IntoIterator<Item = (Uuid, i64)>,
) -> rusqlite::Result<Vec<(Uuid, i64)>> {
    let tx = try_write(db)?;
    let mut written = Vec::new();
    {
        let mut update = tx.prepare_cached(
            "UPDATE library
             SET record=json_set(record, '$.last_played',
                                 max(coalesce(record ->> '$.last_played', 0), ?2))
             WHERE id=?1
             RETURNING record ->> '$.last_played'",
        )?;
        for (id, at) in visits {
            if let Some(at) = update
                .query_row((id.to_string(), at), |row| row.get(0))
                .optional()?
            {
                written.push((id, at));
            }
        }
    }
    tx.commit()?;
    Ok(written)
}
pub fn save(db: &Connection, v: &Record) -> Result<()> {
    ensure!(
        !v.install.id.is_nil() && v.install.name.chars().any(|c| !c.is_whitespace()),
        "empty installation"
    );
    let updated = db.execute(
        "INSERT INTO library(id,steam,record)
         SELECT ?1,?2,?3
         WHERE NOT EXISTS(SELECT 1 FROM detached_games WHERE id=?1)
           AND NOT EXISTS(SELECT 1 FROM reattached_jobs WHERE job=?1)
           AND NOT EXISTS(SELECT 1 FROM library_uninstalls WHERE id=?1 AND committed=0)
         ON CONFLICT(id) DO UPDATE SET steam=excluded.steam,
           record=CASE WHEN coalesce(library.record ->> '$.last_played', 0)
                             > coalesce(excluded.record ->> '$.last_played', 0)
                       THEN json_set(excluded.record, '$.last_played',
                                     library.record ->> '$.last_played')
                       ELSE excluded.record END
         WHERE COALESCE(library.record ->> '$.install.position_version', 0)
             <= COALESCE(excluded.record ->> '$.install.position_version', 0)",
        params![v.id(), v.steam, serde_json::to_string(v)?],
    )?;
    ensure!(updated == 1, "安装记录已变更或卸载，请刷新游戏库");
    Ok(())
}
/// Hiding and restoring must preserve the current record, including changes
/// made by a completed background task since the dialog opened.
pub fn set_hidden(db: &Connection, id: &str, hidden: bool) -> Result<()> {
    let tx = db.unchecked_transaction()?;
    let mut record = get(&tx, id)?.context("unknown installation")?;
    record.hidden = hidden;
    save(&tx, &record)?;
    tx.commit()?;
    Ok(())
}
/// For a local relocation the workflow supplies the original installation
/// only after a verified move or recovery. For Steam, the editor snapshot
/// distinguishes explicit overrides from a concurrent catalog refresh.
pub(super) fn register_workflow(
    tx: &Transaction<'_>,
    install: &Installation,
    previous: Option<&Installation>,
) -> Result<()> {
    if let Runner::Emulated(wdeck_protocol::PlatformId::Switch2) = install.runner {
        ensure!(
            install.native_id.is_some_and(|id| id != 0)
                && wdeck_storage::EntryKind::from_name(&install.entry)
                    == Some(wdeck_storage::EntryKind::Nup),
            "请核对 Switch 2 游戏本体及入口"
        );
    }
    let id = install.id.to_string();
    let registered = get(tx, &id)?;
    let fresh = registered.is_none();
    let mut record = if let Some(mut r) = registered {
        if let Some(previous) = previous.filter(|_| r.steam.is_none()) {
            ensure!(
                r.steam.is_none()
                    && !r.hidden
                    && &r.install == previous
                    && r.install.root != install.root,
                "stale relocation"
            );
            // Only an authorized, same-object move may retarget a live record.
            // Previous includes the position version, not just a path which may
            // have become valid again after A -> B -> A.
            ensure!(
                previous.position_version.checked_add(1) == Some(install.position_version)
                    && install.origin.is_some()
                    && previous.origin == install.origin
                    && previous.runner == install.runner
                    && previous.native_id == install.native_id
                    && install.entry == previous.relative_entry()?
                    && (previous.managed.is_none() || previous.managed == install.managed)
                    && (install.managed.is_none() || install.managed_location())
                    && !wdeck_storage::lexical_overlap(&previous.root, &install.root),
                "installation relocation mismatch"
            );
            if previous.managed.is_none() {
                ensure!(
                    previous.name == install.name
                        && previous.developer == install.developer
                        && previous.art == install.art
                        && previous.details == install.details
                        && previous.vndb_work == install.vndb_work
                        && previous.vndb_release == install.vndb_release,
                    "relocation unexpectedly changed game metadata"
                );
            }
            for other in list(tx)?
                .into_iter()
                .filter(|other| other.install.id != install.id)
            {
                ensure!(
                    !install.root.starts_with(&other.install.root)
                        && !other.install.root.starts_with(&install.root)
                        && install.origin != other.install.origin,
                    "game tree already registered"
                );
            }
            r.install = install.clone();
        } else {
            ensure!(
                r.install.runner == install.runner
                    && r.install.native_id == install.native_id
                    && r.install.managed == install.managed
                    && r.install.position_version == install.position_version
                    && (r.install.managed.is_none() || r.install.category == install.category)
                    && (r.steam.is_some()
                        || (r.install.root == install.root
                            && r.install.origin == install.origin
                            && r.install.entry == install.entry)),
                "安装位置已变化，请重新核对"
            );
            let mut next = install.clone();
            if r.steam.is_some() {
                next.root = r.install.root.clone();
                next.entry = r.install.entry.clone();
                next.origin = r.install.origin.clone();
                let before = previous.unwrap_or(&r.install);
                ensure!(
                    before.id == r.install.id && before.runner == Runner::Steam,
                    "Steam 游戏已变化"
                );
                if before.name == next.name {
                    next.name.clone_from(&r.install.name);
                } else {
                    r.title_override = true;
                }
                for (flag, old, submitted, live) in [
                    (
                        1,
                        &before.art.cover,
                        &mut next.art.cover,
                        &r.install.art.cover,
                    ),
                    (2, &before.art.hero, &mut next.art.hero, &r.install.art.hero),
                    (4, &before.art.icon, &mut next.art.icon, &r.install.art.icon),
                    (8, &before.art.logo, &mut next.art.logo, &r.install.art.logo),
                ] {
                    if old == submitted {
                        submitted.clone_from(live);
                    } else {
                        r.art_overrides |= flag;
                    }
                }
            }
            r.install = next;
        }
        r
    } else {
        ensure!(
            previous.is_none() && install.managed_location() && install.position_version == 0,
            "新增游戏必须由游戏库按分类目录发布"
        );
        let mut newest = 0;
        for other in list(tx)? {
            newest = newest.max(other.last_access());
            let old = &other.install.root;
            ensure!(
                !install.root.starts_with(old)
                    && !old.starts_with(&install.root)
                    && install.origin != other.install.origin,
                "game tree already registered"
            );
        }
        Record {
            install: install.clone(),
            steam: None,
            options: Options::default(),
            title_override: false,
            art_overrides: 0,
            favorite: false,
            hidden: false,
            last_played: 0,
            added: access_time(now(), newest),
            available: true,
        }
    };
    if record.steam.is_none() {
        record.install.entry = record.install.relative_entry()?.to_path_buf();
        ensure!(
            record.install.managed.is_none() || record.install.managed_location(),
            "游戏库位置与分类不一致"
        );
    }
    wdeck_workflow::makers::save(tx, &record.install.developer, &mut record.install.details)?;
    save(tx, &record)?;
    // Only new managed publications can replace an uninstalled record. We
    // cannot infer that older registrations have never been customized.
    if fresh {
        tx.execute("INSERT INTO fresh_managed_imports(id) VALUES(?1)", [&id])?;
    }
    Ok(())
}
pub fn steam_id(app: &str) -> Option<Uuid> {
    let app = app.parse::<u32>().ok().filter(|x| *x > 0)?;
    Some(Uuid::from_u128(
        0x77646563_6b00_4000_8000_000000000000 | app as u128,
    ))
}
// The session owns the library snapshot. Inspect borrowed Steam fields first:
// a periodic refresh with no changes needs neither SQL nor an artwork clone.
fn steam_record<'a>(
    previous: Option<&'a Record>,
    id: Uuid,
    game: &SteamGame,
    root: &Path,
    added: i64,
) -> Cow<'a, Record> {
    let mut row = match previous {
        Some(row) => Cow::Borrowed(row),
        None => Cow::Owned(Record {
            install: Installation {
                native_id: None,
                id,
                origin: None,
                name: game.title.clone(),
                developer: String::new(),
                root: root.to_owned(),
                entry: PathBuf::new(),
                runner: Runner::Steam,
                art: Artwork::default(),
                vndb_work: None,
                vndb_release: None,
                category: "OTHER".into(),
                details: Default::default(),
                managed: None,
                position_version: 0,
            },
            steam: Some(game.app_id.clone()),
            options: Options::default(),
            title_override: false,
            art_overrides: 0,
            favorite: false,
            hidden: false,
            last_played: 0,
            added,
            available: true,
        }),
    };
    if !row.available || row.install.root != root {
        row.to_mut().available = true;
        row.to_mut().install.root = root.to_owned();
    }
    if !row.title_override && row.install.name != game.title {
        row.to_mut().install.name.clone_from(&game.title);
    }
    // Logos predating the first Steam sync were picked by the user.
    const LOGO_SYNCED: u8 = 16;
    if row.art_overrides & (LOGO_SYNCED | 8) == 0 && !row.install.art.logo.is_empty() {
        row.to_mut().art_overrides |= 8;
    }
    let art = &game.artwork;
    let current = &row.install.art;
    let [cover, hero, icon, logo] = [
        (1, &art.portrait, &current.cover),
        (2, &art.landscape, &current.hero),
        (4, &art.icon, &current.icon),
        (8, &art.logo, &current.logo),
    ]
    .map(|(flag, path, local)| {
        if row.art_overrides & flag != 0 {
            Cow::Borrowed(local.as_str())
        } else {
            path.as_deref()
                .map(Path::to_string_lossy)
                .unwrap_or_default()
        }
    });
    if cover != current.cover
        || hero != current.hero
        || icon != current.icon
        || logo != current.logo
    {
        let updated = Artwork {
            cover: cover.into_owned(),
            hero: hero.into_owned(),
            icon: icon.into_owned(),
            logo: logo.into_owned(),
        };
        row.to_mut().install.art = updated;
        if row.art_overrides & 8 == 0 && !row.install.art.logo.is_empty() {
            row.to_mut().art_overrides |= LOGO_SYNCED;
        }
    }
    row
}

pub fn reconcile_roots(
    db: &Connection,
    catalog: &SteamCatalog,
    roots: Option<&Vec<PathBuf>>,
    current: &[Record],
) -> Result<bool> {
    let mut old = HashMap::with_capacity(catalog.games.len());
    let mut newest = 0;
    for record in current {
        newest = newest.max(record.last_access());
        if record.steam.is_some() {
            old.insert(record.install.id, record);
        }
    }
    let added = access_time(now(), newest);
    let mut changed = Vec::new();
    for game in &catalog.games {
        let Some(first) = game.installations.first() else {
            continue;
        };
        let Some(id) = steam_id(&game.app_id) else {
            continue;
        };
        let previous = old.remove(&id);
        if let Cow::Owned(row) = steam_record(previous, id, game, &first.path, added) {
            changed.push((previous, row));
        }
    }
    if catalog.complete {
        for row in old.into_values().filter(|r| r.available) {
            let mut unavailable = row.clone();
            unavailable.available = false;
            changed.push((Some(row), unavailable));
        }
    }
    if changed.is_empty() && roots.is_none() {
        return Ok(false);
    }
    let tx = db.unchecked_transaction()?;
    if let Some(roots) = roots {
        set(&tx, "steam_roots", roots)?;
    }
    for (before, row) in &changed {
        ensure!(
            get(&tx, &row.id())?.as_ref() == *before,
            "游戏记录已变化，请重新检查"
        );
        save(&tx, row)?;
    }
    tx.commit()?;
    Ok(!changed.is_empty())
}
#[cfg(test)]
mod tests {
    use super::*;
    fn register(tx: &Transaction<'_>, install: &Installation) -> Result<()> {
        register_workflow(tx, install, None)
    }
    #[test]
    fn notification_defaults_and_legacy_theme() {
        let db = Connection::open_in_memory().unwrap();
        configure(&db).unwrap();
        assert!(!theme(&db).unwrap().quiet);
        let legacy = serde_json::json!({"private":true, "accent":4, "quiet":false});
        set(&db, "theme", &legacy).unwrap();
        let mut loaded = theme(&db).unwrap();
        assert_eq!(loaded.accent, 4);
        assert!(!loaded.quiet);
        assert!(serde_json::to_value(&loaded)
            .unwrap()
            .get("private")
            .is_none());
        loaded.quiet = true;
        set(&db, "theme", &loaded).unwrap();
        assert!(theme(&db).unwrap().quiet);
    }
    #[test]
    fn rollback_preserves_unrecognized_accent_on_unrelated_edits() {
        let db = Connection::open_in_memory().unwrap();
        configure(&db).unwrap();
        for id in 0..=u8::MAX {
            set(&db, "theme", &serde_json::json!({"accent": id})).unwrap();
            let mut saved = theme(&db).unwrap();
            let expected = if (id as usize) < Theme::ACCENTS.len() {
                id
            } else {
                Theme::default().accent
            };
            assert_eq!(Theme::display_accent(saved.accent), expected);
            saved.light = true;
            saved.quiet = true;
            saved.reduced = true;
            set(&db, "theme", &saved).unwrap();
            assert_eq!(theme(&db).unwrap().accent, id);
        }
    }

    #[test]
    fn trial_and_regular_move_sources_do_not_overlap() {
        let home = Path::new("/var/home/player");
        let trial = move_roots(home, true);
        let regular = move_roots(home, false);
        assert_eq!(trial, [home.join(".local/share/wdeck-diagnostics/Games")]);
        assert_eq!(regular, [home.join("Downloads"), home.join("Games")]);
        for path in &regular {
            assert!(!trial
                .iter()
                .any(|t| path.starts_with(t) || t.starts_with(path)));
        }
    }
    #[test]
    fn first_session_sees_its_new_games_directory_and_obsolete_ticket_is_rejected() -> Result<()> {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir()?;
        let home = tmp.path().canonicalize()?;
        let data = home.join(".local/share/wdeck");
        let bin = data.join("releases/current-test/bin");
        fs::create_dir_all(&bin)?;
        fs::create_dir_all(home.join(".local/share/wdeck-diagnostics"))?;
        let paths = Paths {
            home,
            data: data.clone(),
            bin,
            prefixes: Default::default(),
            saves: Default::default(),
            art: Default::default(),
            runtime: Default::default(),
            platform: Default::default(),
        };
        assert!(paths.verify_selection(false).is_err());
        assert!(paths.verify_selection(true).is_err());
        let link = data.join("current");
        symlink("releases/current-test", &link)?;
        paths.verify_selection(false)?;
        let db = Connection::open_in_memory()?;
        configure(&db)?;
        let (root, grant) = workflow_roots(&db, &paths)?;
        assert!(root.is_dir());
        assert!(grant.allows_library(&root));
        fs::create_dir_all(data.join("releases/previous"))?;
        symlink("releases/previous", data.join("pending"))?;
        fs::rename(data.join("pending"), link)?;
        assert!(paths.verify_selection(false).is_err());
        let mut trial = paths;
        trial.data = trial.home.join(".local/share/wdeck-diagnostics/wdeck");
        fs::create_dir(&trial.data)?;
        trial.verify_selection(true)?;
        assert!(trial.verify_selection(false).is_err());
        let xdg = trial.home.join("custom");
        symlink(trial.data.parent().unwrap(), &xdg)?;
        assert!(verify_trial_root(&trial.data, &xdg.join("wdeck")).is_err());
        fs::write(data.join("library.sqlite"), b"formal")?;
        fs::hard_link(
            data.join("library.sqlite"),
            trial.data.join("library.sqlite"),
        )?;
        assert!(trial.verify_selection(true).is_err());
        Ok(())
    }
    fn record(library: &Path) -> Installation {
        let root = library.join("OTHER/ゲーム");
        fs::create_dir_all(&root).unwrap();
        Installation {
            native_id: None,
            origin: Some(wdeck_storage::RootIdentity::capture(&root).unwrap()),
            id: Uuid::new_v4(),
            name: "日本語".into(),
            developer: "テスト".into(),
            runner: Runner::Proton,
            art: Artwork::default(),
            root,
            entry: "test.exe".into(),
            vndb_work: None,
            vndb_release: None,
            category: "OTHER".into(),
            details: Default::default(),
            managed: Some(wdeck_workflow::ManagedRoot {
                root: library.to_owned(),
                origin: wdeck_storage::RootIdentity::capture(library).unwrap(),
            }),
            position_version: 0,
        }
    }
    #[test]
    fn new_import_needs_a_managed_publication() -> Result<()> {
        let db = Connection::open_in_memory()?;
        configure(&db)?;
        let temp = tempfile::tempdir()?;
        let install = record(temp.path());
        let tx = db.unchecked_transaction()?;
        for invalid in [
            Installation {
                managed: None,
                ..install.clone()
            },
            Installation {
                origin: None,
                ..install.clone()
            },
            Installation {
                category: "RPG".into(),
                ..install.clone()
            },
            Installation {
                position_version: 1,
                ..install.clone()
            },
        ] {
            assert!(register(&tx, &invalid).is_err());
            assert!(list(&tx)?.is_empty());
        }
        register(&tx, &install)?;
        assert_eq!(list(&tx)?.len(), 1);
        Ok(())
    }

    #[test]
    fn emulated_registration_persists_the_id_and_cannot_adopt_another_games_state() -> Result<()> {
        let db = Connection::open_in_memory()?;
        configure(&db)?;
        let temp = tempfile::tempdir()?;
        let mut install = record(temp.path());
        let old = serde_json::to_value(&install)?;
        assert!(old.get("native_id").is_none());
        assert_eq!(old["runner"], "proton");
        install.runner = Runner::Emulated(wdeck_protocol::PlatformId::Switch2);
        let tx = db.unchecked_transaction()?;
        assert!(register(&tx, &install).is_err());
        install.native_id = Some(0x0400_0000_0000_1000);
        assert!(
            register(&tx, &install).is_err(),
            "a renamed executable is not a NUP"
        );
        install.entry = "private/game.NUP".into();
        register(&tx, &install)?;
        tx.commit()?;
        let registered = get(&db, &install.id.to_string())?.unwrap();
        assert_eq!(registered.install.runner, install.runner);
        assert_eq!(registered.install.native_id, install.native_id);
        assert_eq!(registered.install.entry, install.entry);
        assert!(registered.matches_import(&registered.install.root));
        assert!(registered.matches_import(&registered.install.root.join("private/game.NUP")));
        assert!(!registered.matches_import(&registered.install.root.join("private/bonus.NUP")));
        assert!(!registered.matches_import(Path::new("/other/private/game.NUP")));
        let mut hidden = registered.clone();
        hidden.hidden = true;
        assert!(!hidden.matches_import(&hidden.install.root));
        let mut another = registered.clone();
        another.install.id = Uuid::new_v4();
        assert!(registered.can_reattach(&another));
        another.install.native_id = Some(0x0400_0000_0000_2000);
        assert!(!registered.can_reattach(&another));
        install.native_id = another.install.native_id;
        let tx = db.unchecked_transaction()?;
        assert!(register(&tx, &install).is_err());
        assert_eq!(get(&tx, &registered.id())?.unwrap(), registered);
        Ok(())
    }

    #[test]
    fn missing_pause_settings_follow_auto_and_old_preferences_still_load() -> Result<()> {
        let options: Options = serde_json::from_str(r#"{"args":"--locale ja"}"#)?;
        assert_eq!(options.args, "--locale ja");
        assert_eq!(options.pause, None);
        assert_eq!(PauseMode::default(), PauseMode::Auto);
        for (value, mode) in [
            ("smart", PauseMode::Auto),
            ("auto", PauseMode::Auto),
            ("keep", PauseMode::Manual),
            ("manual", PauseMode::Manual),
        ] {
            let old: Options = serde_json::from_value(serde_json::json!({"pause": value}))?;
            assert_eq!(old.pause, Some(mode));
        }
        Ok(())
    }

    #[test]
    fn version_five_record_rewrite_does_not_own_playtime() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("library.sqlite");
        let db = Connection::open(&path)?;
        configure(&db)?;
        let i = record(temp.path());
        let tx = db.unchecked_transaction()?;
        register(&tx, &i)?;
        tx.commit()?;
        let id = i.id.to_string();
        db.execute("INSERT INTO local_playtime VALUES(?1, 60000000000)", [&id])?;
        drop(db);
        let db = Connection::open(&path)?;
        // The v5 startup path before local_playtime existed.
        migration::configure(&db)?;
        let mut r = get(&db, &id)?.unwrap();
        r.favorite = true;
        save(&db, &r)?;
        drop(db);
        let db = Connection::open(&path)?;
        configure(&db)?;
        assert!(get(&db, &id)?.unwrap().favorite);
        assert_eq!(
            crate::playtime::Clock::default().field(&db, i.id).value,
            "1 分钟"
        );
        Ok(())
    }

    #[test]
    fn hiding_survives_restart_and_keeps_the_installation_reserved() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("library.sqlite");
        let db = Connection::open(&path)?;
        configure(&db)?;
        let i = record(temp.path());
        let tx = db.unchecked_transaction()?;
        register(&tx, &i)?;
        tx.commit()?;
        let id = i.id.to_string();
        let mut original = get(&db, &id)?.unwrap();
        original.options.args = "--locale ja".into();
        original.options.pause = Some(PauseMode::Manual);
        original.last_played = 123;
        original.favorite = true;
        save(&db, &original)?;
        set_hidden(&db, &id, true)?;
        drop(db);
        let db = Connection::open(&path)?;
        configure(&db)?;
        let hidden = get(&db, &id)?.unwrap();
        assert!(hidden.hidden);
        assert_eq!(hidden.install.id, i.id);
        let mut duplicate = i.clone();
        duplicate.id = Uuid::new_v4();
        {
            let tx = db.unchecked_transaction()?;
            assert!(register(&tx, &duplicate).is_err());
        }
        set_hidden(&db, &id, false)?;
        assert_eq!(
            serde_json::to_value(get(&db, &id)?.unwrap())?,
            serde_json::to_value(original)?
        );
        assert_eq!(list(&db)?.len(), 1);
        Ok(())
    }

    #[test]
    fn metadata_preserves_installed_state() {
        let db = Connection::open_in_memory().unwrap();
        configure(&db).unwrap();
        let temp = tempfile::tempdir().unwrap();
        let mut i = record(temp.path());
        let tx = db.unchecked_transaction().unwrap();
        register(&tx, &i).unwrap();
        tx.commit().unwrap();
        let mut original = list(&db).unwrap().pop().unwrap();
        original.favorite = true;
        original.options.locale = "ja_JP.UTF-8".into();
        original.last_played = 123;
        save(&db, &original).unwrap();
        i.name = "変更".into();
        let tx = db.unchecked_transaction().unwrap();
        register(&tx, &i).unwrap();
        tx.commit().unwrap();
        let updated = get(&db, &i.id.to_string()).unwrap().unwrap();
        assert!(updated.favorite);
        assert_eq!(updated.options, original.options);
        assert_eq!(updated.last_played, 123);
        assert_eq!(updated.install.name, "変更");
    }
    #[test]
    fn relocation_keeps_preferences_and_rejects_a_different_directory() -> Result<()> {
        let db = Connection::open_in_memory()?;
        configure(&db)?;
        let temp = tempfile::tempdir()?;
        let mut game = record(temp.path());
        fs::write(game.root.join(&game.entry), b"sample")?;
        let tx = db.unchecked_transaction()?;
        register(&tx, &game)?;
        tx.commit()?;
        let mut record = list(&db)?.pop().unwrap();
        record.favorite = true;
        record.last_played = 123;
        record.options.working_dir = "bin".into();
        save(&db, &record)?;
        let next = temp.path().join("OTHER/new");
        let original = record.install.clone();
        game = original.clone();
        fs::rename(&game.root, &next)?;
        game.root = next.clone();
        game.position_version += 1;
        let tx = db.unchecked_transaction()?;
        assert!(register(&tx, &game).is_err());
        let mut stale = original.clone();
        stale.name.push('!');
        assert!(register_workflow(&tx, &game, Some(&stale)).is_err());
        register_workflow(&tx, &game, Some(&original))?;
        tx.commit()?;
        let updated = list(&db)?.pop().unwrap();
        assert_eq!(updated.install, game);
        assert_eq!(updated.options, record.options);
        assert!(updated.favorite && updated.last_played == 123);
        fs::rename(&next, temp.path().join("away"))?;
        game.root = temp.path().join("other");
        fs::create_dir(&game.root)?;
        game.entry = game.root.join("test.exe");
        let tx = db.unchecked_transaction()?;
        assert!(register(&tx, &game).is_err());
        game.origin = Some(wdeck_storage::RootIdentity::capture(&game.root)?);
        assert!(register_workflow(&tx, &game, Some(&updated.install)).is_err());
        Ok(())
    }
    #[test]
    fn reclassification_is_bound_to_current_position_and_retains_nested_save_root() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let library = tmp.path().join("Games");
        let path = library.join("OTHER/Game");
        fs::create_dir_all(path.join("bin/save"))?;
        let db = Connection::open_in_memory()?;
        configure(&db)?;
        let mut game = record(&library);
        game.root = path.clone();
        game.origin = Some(wdeck_storage::RootIdentity::capture(&path)?);
        game.entry = "bin/game.exe".into();
        let tx = db.unchecked_transaction()?;
        register(&tx, &game)?;
        tx.commit()?;
        let paths = Paths {
            home: tmp.path().to_owned(),
            data: Default::default(),
            bin: Default::default(),
            prefixes: tmp.path().join("prefixes"),
            saves: tmp.path().join("saves"),
            art: Default::default(),
            runtime: Default::default(),
            platform: Default::default(),
        };
        let old = get(&db, &game.id.to_string())?.unwrap();
        let store = wdeck_saves::SaveStore::open(&paths.saves)?;
        fs::write(path.join("bin/save/slot.sav"), b"seed")?;
        let locate = |r: &Record| -> Result<PathBuf> {
            let roots = r.roots(&paths);
            let lock = store.lock_for(r.install.id, &roots, r.install.origin.as_ref())?;
            let data = store.player(&lock, &roots)?.prepare(&Default::default())?;
            Ok(data
                .binds
                .iter()
                .find(|b| b.target == r.install.root.join("bin/save"))
                .context("missing projection")?
                .source
                .join("slot.sav"))
        };
        let save = locate(&old)?;
        fs::write(&save, b"progress")?;
        let mut prev = old.install.clone();
        for category in ["RPG", "SIM", "OTHER"] {
            let mut next = prev.clone();
            next.category = category.into();
            next.root = library.join(category).join("Game");
            next.position_version += 1;
            fs::create_dir_all(next.root.parent().unwrap())?;
            let tx = db.unchecked_transaction()?;
            assert!(register(&tx, &next).is_err());
            fs::rename(&prev.root, &next.root)?;
            register_workflow(&tx, &next, Some(&prev))?;
            tx.commit()?;
            let persisted = get(&db, &game.id.to_string())?.unwrap();
            assert_eq!(
                persisted.roots(&paths).entry_dir.as_deref(),
                Some(Path::new("bin"))
            );
            assert_eq!(persisted.roots(&paths).prefix, old.roots(&paths).prefix);
            assert_eq!(persisted.install.entry, game.entry);
            assert_eq!(persisted.install.root, next.root);
            assert_eq!(locate(&persisted)?, save);
            assert_eq!(fs::read(&save)?, b"progress");
            assert_eq!(fs::read(next.root.join("bin/save/slot.sav"))?, b"seed");
            prev = persisted.install;
        }
        assert_eq!(prev.root, path);
        let tx = db.unchecked_transaction()?;
        let mut stale = old.install.clone();
        stale.name = "stale update".into();
        assert!(register(&tx, &stale).is_err());
        Ok(())
    }

    #[test]
    fn incompatible_database_is_read_only() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("PRAGMA user_version=5;").unwrap();
        assert!(configure(&db).is_err());
        assert_eq!(
            db.pragma_query_value::<i64, _>(None, "user_version", |r| r.get(0))
                .unwrap(),
            5
        );
    }
}
