mod migration;
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;
use wdeck_launcher::{RuntimeFingerprint, SteamCatalog};
use wdeck_performance::{LaunchGraphics, Settings};
use wdeck_protocol::{Artwork, Game, Runner, Theme};
use wdeck_workflow::Installation;

#[derive(Clone, Default, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(default)]
pub struct Options {
    pub blur_task_preview: bool,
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
    pub fn id(&self) -> String {
        self.install.id.to_string()
    }
    pub fn game(&self, running: bool) -> Game {
        Game {
            outside_library: false,
            id: self.id(),
            name: self.install.name.clone(),
            developer: self.install.developer.clone(),
            runner: self.install.runner,
            art: self.install.art.clone(),
            favorite: self.favorite,
            hidden: self.hidden,
            available: self.available,
            last_played: self.last_played,
            added: self.added,
            running,
            profile: String::new(),
        }
    }
    pub fn roots(&self, paths: &Paths) -> wdeck_saves::SaveRoots {
        wdeck_saves::SaveRoots {
            game: self.install.root.clone(),
            entry_dir: self
                .install
                .entry
                .strip_prefix(&self.install.root)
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
impl Paths {
    pub fn open() -> Result<Self> {
        let home =
            PathBuf::from(std::env::var_os("HOME").context("HOME required")?).canonicalize()?;
        let base = if crate::enabled("WDECK_TRIAL") {
            let p = home.join(".local/share/wdeck-diagnostics");
            private(&p)?;
            p
        } else {
            std::env::var_os("XDG_DATA_HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .unwrap_or_else(|| home.join(".local/share"))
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
    pub fn verify_selection(&self) -> Result<()> {
        let base = self.home.join(".local/share/wdeck");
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
        use std::os::unix::{fs::OpenOptionsExt, io::AsRawFd};
        let f = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(self.runtime.join("core.lock"))?;
        ensure!(
            unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0,
            "wDeck already running"
        );
        Ok(f)
    }
}
pub(super) fn configure(db: &Connection) -> Result<()> {
    migration::configure(db)?;
    wdeck_archive_ui::install_schema(db)
}
pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}
pub fn preference<T: DeserializeOwned>(db: &Connection, key: &str) -> Result<Option<T>> {
    let s: Option<String> = db
        .query_row("SELECT value FROM preferences WHERE name=?1", [key], |r| {
            r.get(0)
        })
        .optional()?;
    Ok(s.map(|s| serde_json::from_str(&s)).transpose()?)
}
pub fn set<T: Serialize>(db: &Connection, key: &str, v: &T) -> Result<()> {
    db.execute("INSERT INTO preferences VALUES (?1,?2) ON CONFLICT(name) DO UPDATE SET value=excluded.value",
        params![key,serde_json::to_string(v)?])?;
    Ok(())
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
pub fn get(db: &Connection, id: &str) -> Result<Option<Record>> {
    let s: Option<String> = db
        .query_row("SELECT record FROM library WHERE id=?1", [id], |r| r.get(0))
        .optional()?;
    Ok(s.map(|s| serde_json::from_str(&s)).transpose()?)
}
pub fn save(db: &Connection, v: &Record) -> Result<()> {
    ensure!(
        !v.install.id.is_nil() && v.install.name.chars().any(|c| !c.is_whitespace()),
        "empty installation"
    );
    db.execute(
        "INSERT INTO library(id,steam,record) VALUES(?1,?2,?3)
        ON CONFLICT(id) DO UPDATE SET steam=excluded.steam,record=excluded.record",
        params![v.id(), v.steam, serde_json::to_string(v)?],
    )?;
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
/// The workflow supplies the old installation only after a completed
/// filesystem operation or a verified recovery. The SQLite actor checks the
/// entire prior record and permits only a same-object root change.
pub(super) fn register_workflow(
    tx: &Transaction<'_>,
    install: &Installation,
    previous: Option<&Installation>,
) -> Result<()> {
    let id = install.id.to_string();
    let record = if let Some(mut r) = get(tx, &id)? {
        if let Some(previous) = previous {
            ensure!(
                r.steam.is_none()
                    && !r.hidden
                    && &r.install == previous
                    && r.install.root != install.root,
                "stale relocation"
            );
            // Only a same-directory rename may retarget an existing installation.
            let mut expected = r.install.clone();
            let relative = expected.entry.strip_prefix(&expected.root)?;
            expected.entry = install.root.join(relative);
            expected.root = install.root.clone();
            ensure!(
                expected == *install
                    && install.origin.is_some()
                    && !install.root.starts_with(&r.install.root)
                    && !r.install.root.starts_with(&install.root),
                "installation relocation mismatch"
            );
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
            r.install = expected;
            return save(tx, &r);
        }
        ensure!(
            r.install.runner == install.runner
                && (r.steam.is_some()
                    || (r.install.root == install.root
                        && r.install.origin == install.origin
                        && r.install.entry == install.entry)),
            "cannot reassign a runner during metadata update"
        );
        let mut next = install.clone();
        if r.steam.is_some() {
            next.root = r.install.root.clone();
            next.entry = r.install.entry.clone();
        }
        r.install = next;
        r.title_override = true;
        r
    } else {
        ensure!(
            install.runner != Runner::Steam && previous.is_none(),
            "missing original record or synthetic Steam installation"
        );
        for other in list(tx)? {
            let old = &other.install.root;
            ensure!(
                !install.root.starts_with(old)
                    && !old.starts_with(&install.root)
                    && (install.origin.is_none() || install.origin != other.install.origin),
                "game tree already registered"
            );
        }
        Record {
            install: install.clone(),
            steam: None,
            options: Options::default(),
            title_override: false,
            favorite: false,
            hidden: false,
            last_played: 0,
            added: now(),
            available: true,
        }
    };
    save(tx, &record)
}
pub fn steam_id(app: &str) -> Option<Uuid> {
    let app = app.parse::<u32>().ok().filter(|x| *x > 0)?;
    Some(Uuid::from_u128(
        0x77646563_6b00_4000_8000_000000000000 | app as u128,
    ))
}
pub fn reconcile_roots(
    db: &Connection,
    catalog: &SteamCatalog,
    roots: Option<&Vec<PathBuf>>,
) -> Result<bool> {
    let tx = db.unchecked_transaction()?;
    if let Some(roots) = roots {
        set(&tx, "steam_roots", roots)?;
    }
    let mut live = HashSet::new();
    let mut changed = false;
    for game in &catalog.games {
        let Some(first) = game.installations.first() else {
            continue;
        };
        let Some(id) = steam_id(&game.app_id) else {
            continue;
        };
        live.insert(id);
        let mut r = get(&tx, &id.to_string())?.unwrap_or_else(|| Record {
            install: Installation {
                id,
                origin: None,
                name: game.title.clone(),
                developer: String::new(),
                root: first.path.clone(),
                entry: PathBuf::new(),
                runner: Runner::Steam,
                art: Artwork::default(),
                vndb_work: None,
                vndb_release: None,
            },
            steam: Some(game.app_id.clone()),
            options: Options::default(),
            title_override: false,
            favorite: false,
            hidden: false,
            last_played: 0,
            added: now(),
            available: false,
        });
        let before = serde_json::to_string(&r)?;
        r.install.root = first.path.clone();
        r.available = true;
        let file = |p: &Option<PathBuf>| {
            p.as_ref()
                .map_or_else(String::new, |p| p.to_string_lossy().into_owned())
        };
        if !r.title_override {
            r.install.name = game.title.clone();
            r.install.art = Artwork {
                cover: file(&game.artwork.portrait),
                hero: file(&game.artwork.landscape),
                icon: file(&game.artwork.icon),
            };
        }
        if before != serde_json::to_string(&r)? {
            save(&tx, &r)?;
            changed = true;
        }
    }
    if catalog.complete {
        for mut r in list(&tx)? {
            if r.steam.is_some() && r.available && !live.contains(&r.install.id) {
                r.available = false;
                save(&tx, &r)?;
                changed = true;
            }
        }
    }
    tx.commit()?;
    Ok(changed)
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
        assert!(paths.verify_selection().is_err());
        let link = data.join("current");
        symlink("releases/current-test", &link)?;
        paths.verify_selection()?;
        let db = Connection::open_in_memory()?;
        configure(&db)?;
        let (root, grant) = workflow_roots(&db, &paths)?;
        assert!(root.is_dir());
        assert!(grant.allows_library(&root));
        fs::create_dir_all(data.join("releases/previous"))?;
        symlink("releases/previous", data.join("pending"))?;
        fs::rename(data.join("pending"), link)?;
        assert!(paths.verify_selection().is_err());
        Ok(())
    }
    fn record() -> Installation {
        Installation {
            origin: None,
            id: Uuid::new_v4(),
            name: "日本語".into(),
            developer: "テスト".into(),
            runner: Runner::Proton,
            art: Artwork::default(),
            root: "/ゲーム".into(),
            entry: "/ゲーム/test.exe".into(),
            vndb_work: None,
            vndb_release: None,
        }
    }
    #[test]
    fn hiding_in_place_survives_restart_and_keeps_the_installation_reserved() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("library.sqlite");
        let db = Connection::open(&path)?;
        configure(&db)?;
        let i = record();
        let tx = db.unchecked_transaction()?;
        register(&tx, &i)?;
        tx.commit()?;
        let id = i.id.to_string();
        let mut original = get(&db, &id)?.unwrap();
        original.options.args = "--locale ja".into();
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
        let mut i = record();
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
        let mut game = record();
        game.root = temp.path().join("original");
        fs::create_dir(&game.root)?;
        game.entry = game.root.join("test.exe");
        fs::write(&game.entry, b"sample")?;
        // Use the same capture path as the workflow, without relying on a root string.
        game.origin = Some(wdeck_storage::RootIdentity::capture(&game.root)?);
        let tx = db.unchecked_transaction()?;
        register(&tx, &game)?;
        tx.commit()?;
        let mut record = list(&db)?.pop().unwrap();
        record.favorite = true;
        record.last_played = 123;
        record.options.working_dir = "bin".into();
        save(&db, &record)?;
        let next = temp.path().join("new");
        let original = game.clone();
        fs::rename(&game.root, &next)?;
        game.root = next.clone();
        game.entry = next.join("test.exe");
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
    fn incompatible_database_is_read_only() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("PRAGMA user_version=4;").unwrap();
        assert!(configure(&db).is_err());
        assert_eq!(
            db.pragma_query_value::<i64, _>(None, "user_version", |r| r.get(0))
                .unwrap(),
            4
        );
    }
}
