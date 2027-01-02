use anyhow::{Context, Result};
use rusqlite::Connection;
use std::{fs, path::PathBuf, time::Duration};
use uuid::Uuid;
use wdeck_archive_ui::{Archives, ViewRef};
use wdeck_protocol::{Control, Page, PatchAction, PatchContent};
use wdeck_saves::{RootIdentity, SaveRoots, SaveStore};

struct Fixture {
    _tmp: tempfile::TempDir,
    game: PathBuf,
    store: PathBuf,
    archives: Archives,
    db: Connection,
    owner: ViewRef,
}
impl Fixture {
    fn new() -> Result<Self> {
        let tmp = tempfile::tempdir()?;
        let game = tmp.path().join("game");
        let store = tmp.path().join("player-store");
        fs::create_dir_all(game.join("save"))?;
        fs::write(game.join("save/slot.sav"), b"seed")?;
        fs::create_dir(game.join("manual"))?;
        fs::create_dir(game.join("other"))?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(tmp.path(), game.join("outside"))?;
        let mut archives = Archives::open(store.clone())?;
        let id = Uuid::new_v4();
        archives.view(
            id,
            Some((roots(&game), Some(RootIdentity::capture(&game)?), 1)),
            true,
        );
        let owner = archives.view_ref(id).unwrap();
        let mut f = Self {
            _tmp: tmp,
            game,
            store,
            archives,
            owner,
            db: Connection::open_in_memory()?,
        };
        f.finish()?;
        Ok(f)
    }
    fn finish(&mut self) -> Result<()> {
        let ev = self
            .archives
            .events()
            .recv_timeout(Duration::from_secs(5))?;
        self.archives.handle(&self.db, ev)?;
        Ok(())
    }
    fn page(&self) -> Page {
        self.archives.page(self.owner.install).unwrap()
    }
    fn press(&mut self, key: &str) -> Result<()> {
        let p = self.page();
        assert!(p.accepts(p.revision, key, ""), "{p:?}");
        self.archives
            .edit(self.owner, p.revision, key, String::new())?;
        Ok(())
    }
    fn folder(&mut self, name: &str) -> Result<()> {
        self.press("add")?;
        self.finish()?;
        let picker = self.page().patch.context("folder picker")?;
        let PatchContent::Rows { rows, current, .. } = picker.content else {
            panic!()
        };
        assert!(!current && rows.iter().all(|r| r.name != "outside"));
        let i = rows.iter().position(|r| r.name == name).unwrap();
        self.archives
            .pick(self.owner, picker.ticket, PatchAction::Open(i));
        self.finish()?;
        assert!(self
            .archives
            .pick(self.owner, picker.ticket, PatchAction::Current)
            .is_empty());
        Ok(())
    }
    fn choose(&mut self) -> Result<()> {
        let ticket = self.archives.picker_ticket(self.owner).unwrap();
        self.archives.pick(self.owner, ticket, PatchAction::Current);
        self.finish()
    }
}
fn roots(game: &std::path::Path) -> SaveRoots {
    SaveRoots {
        game: game.into(),
        entry_dir: None,
        emulator: None,
        prefix: None,
    }
}

#[test]
fn loose_saves_explain_group_exclusion_before_confirmation() -> Result<()> {
    let mut f = Fixture::new()?;
    for slot in ["Save01.dat", "Save02.dat"] {
        fs::write(f.game.join(slot), b"progress")?;
    }
    f.press("retry")?;
    f.finish()?;
    let page = f.page();
    let slot = page
        .fields
        .iter()
        .find(|v| v.label == "Save01.dat")
        .unwrap();
    assert_eq!(slot.control, Control::Jump);
    assert_eq!(page.field("add").unwrap().control, Control::Link);
    let key = slot.key.replace("open-", "exclude-");
    assert_eq!(page.field(&key).unwrap().control, Control::Action);
    assert!(page.field(&key).unwrap().detail.contains("一起排除或恢复"));
    f.press(&key)?;
    assert_eq!(f.page().cursor, "cancel");
    assert!(f.page().note.contains("同目录的其他单文件存档"));
    f.press("cancel")?;
    assert!(f.page().field(&key).is_some());
    f.press(&key)?;
    f.press("confirm")?;
    f.finish()?;
    assert!(f
        .page()
        .field("include-0")
        .unwrap()
        .detail
        .contains("一起恢复"));
    Ok(())
}

#[test]
fn player_picker_rejects_stale_tickets() -> Result<()> {
    let mut f = Fixture::new()?;
    assert!(f.page().field("usage").unwrap().detail.contains("4 字节"));
    f.folder("manual")?;
    if let Some(dir) = std::env::var_os("WD_PLAYER_FIXTURE") {
        fs::create_dir_all(&dir)?;
        fs::write(
            PathBuf::from(dir).join("folder.json"),
            serde_json::to_vec(&f.page())?,
        )?;
    }
    f.choose()?;
    f.folder("other")?;
    f.choose()?;
    assert!(f.page().field("usage").unwrap().detail.contains("3 处"));
    let mut page = f.page();
    let index = page
        .fields
        .iter()
        .find(|f| f.label == "manual")
        .unwrap()
        .key
        .strip_prefix("open-")
        .unwrap();
    f.press(&format!("exclude-{index}"))?;
    f.press("confirm")?;
    f.finish()?;
    page = f.page();
    assert!(page.field("usage").unwrap().detail.contains("2 处"));
    f.press("discover")?;
    f.finish()?;
    assert!(f.page().field("usage").unwrap().detail.contains("2 处"));
    f.press("include-0")?;
    f.finish()?;
    assert!(f.page().field("usage").unwrap().detail.contains("3 处"));
    f.press("clear")?;
    assert_eq!(f.page().cursor, "cancel");
    if let Some(dir) = std::env::var_os("WD_PLAYER_FIXTURE") {
        fs::write(
            PathBuf::from(dir).join("clear.json"),
            serde_json::to_vec(&f.page())?,
        )?;
    }
    f.press("cancel")?;
    assert!(f.page().field("usage").is_some());
    f.press("clear")?;
    f.press("confirm")?;
    f.finish()?;
    assert!(f.page().field("usage").unwrap().detail.contains("0 字节"));
    assert_eq!(fs::read(f.game.join("save/slot.sav"))?, b"seed");
    Ok(())
}

#[test]
fn stale_revisions_and_replaced_directories_cannot_authorize_writes() -> Result<()> {
    let mut f = Fixture::new()?;
    f.folder("manual")?;
    fs::rename(f.game.join("manual"), f.game.join("renamed"))?;
    fs::create_dir(f.game.join("manual"))?;
    f.choose()?;
    assert!(f.page().field("usage").is_none());
    f.press("retry")?;
    f.finish()?;
    f.press("clear")?;
    let roots = roots(&f.game);
    let store = SaveStore::open(&f.store)?;
    let lock = store.lock_for(f.owner.install, &roots, None)?;
    let data = store.player(&lock, &roots)?.prepare(&Default::default())?;
    let path = data.binds[0].source.join("slot.sav");
    fs::write(&path, b"new")?;
    drop(lock);
    f.press("confirm")?;
    f.finish()?;
    assert_eq!(fs::read(path)?, b"new");
    assert!(f.page().field("usage").is_none());
    f.press("retry")?;
    f.archives.close_view(f.owner.install);
    f.archives.view(f.owner.install, None, true);
    f.finish()?;
    assert_ne!(f.archives.view_ref(f.owner.install), Some(f.owner));
    assert!(!f.archives.busy());
    assert!(f.page().field("add").is_none());
    Ok(())
}
