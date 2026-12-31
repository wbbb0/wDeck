use super::*;
use std::{
    fs,
    os::unix::fs::{symlink, PermissionsExt},
};
use uuid::Uuid;

fn private(path: &Path) -> Result<()> {
    fs::create_dir_all(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(path, bytes)?;
    Ok(())
}

struct Fixture {
    home: tempfile::TempDir,
    store: SaveStore,
    roots: SaveRoots,
    id: Uuid,
}

impl Fixture {
    fn new() -> Result<Self> {
        let home = tempfile::tempdir()?;
        private(home.path())?;
        let store = SaveStore::open(&home.path().join("saves"))?;
        let roots = SaveRoots {
            game: home.path().join("game"),
            entry_dir: None,
            prefix: None,
            emulator: None,
        };
        fs::create_dir(&roots.game)?;
        Ok(Self {
            home,
            store,
            roots,
            id: Uuid::new_v4(),
        })
    }
    fn lock(&self) -> Result<InstallGuard> {
        self.store.lock_for(self.id, &self.roots, None)
    }
    fn player<'a>(&'a self, guard: &'a InstallGuard) -> Result<Player<'a>> {
        self.store.player(guard, &self.roots)
    }
    fn proton(&mut self) -> Result<PathBuf> {
        let prefix = self.stage("prefixes")?.join(self.id.to_string());
        private(&prefix)?;
        self.roots.prefix = Some(prefix.join("pfx"));
        Ok(prefix.join("pfx/drive_c/users/steamuser"))
    }
    fn emulator(&mut self) -> PathBuf {
        let emu = self
            .home
            .path()
            .join("emulation")
            .join(self.id.to_string())
            .join("banana");
        self.roots.emulator = Some(emu.clone());
        emu
    }
    fn stage(&self, n: &str) -> Result<PathBuf> {
        let root = self.home.path().join(n);
        private(&root)?;
        Ok(root)
    }
}

#[test]
fn variants_nested_ambiguous_and_bundled_artifacts() -> Result<()> {
    let mut f = Fixture::new()?;
    f.roots.entry_dir = Some("bin".into());
    let paths = [
        "savechs/save000.dat",
        "save_cn/slot2.sav",
        "bin/savedata_chs/global.dat",
        "www/save/file1.rpgsave",
        "Game/UserData/save/slot.bin",
        "bin/save01.rvdata2",
        "Save.dat",
        "bin/savedata_en/save001.sav",
    ];
    for path in paths.into_iter().chain([
        "save/album.png",
        "bin/Data/Map001.rvdata2",
        "bin/patch/save/slot.dat",
        "全CG/save/slot.sav",
        "save_backup/save001.sav",
        "userdata/dll.dll",
        "Bonus/save/slot.sav",
        "拷贝/save/slot.sav",
        "Gemini.exe",
        "saveGemini.exe",
        "bin/Data/Audio/x.sav",
        "misc.sav",
    ]) {
        write(&f.roots.game.join(path), b"x")?;
    }
    let lock = f.lock()?;
    let p = f.player(&lock)?;
    let result = p.prepare(&Cancellation::default())?;
    assert_eq!(result.locations.len(), paths.len(), "{result:#?}");
    for path in paths {
        assert!(result
            .binds
            .iter()
            .any(|b| f.roots.game.join(path).starts_with(&b.target)));
    }
    Ok(())
}

#[test]
fn portable_data_remains_private_across_move_reinstall_and_seed_conflict() -> Result<()> {
    let mut f = Fixture::new()?;
    let original = f.roots.game.join("save/slot.sav");
    write(&original, b"original")?;
    let c = Cancellation::default();
    let lock = f.lock()?;
    let p = f.player(&lock)?;
    let a = p.prepare(&c)?;
    assert_eq!(a.bytes, 8);
    let b = &a.binds[0];
    assert_eq!(b.target, f.roots.game.join("save"));
    let private_slot = b.source.join("slot.sav");
    fs::write(&private_slot, b"played")?;
    assert_eq!(fs::read(&original)?, b"original");
    assert!(f.lock().is_err());
    assert!(p.prepare(&c)?.conflicts.is_empty());
    drop(lock);
    let moved = f.home.path().join("moved");
    fs::rename(&f.roots.game, &moved)?;
    f.roots.game = moved.clone();
    let lock = f.lock()?;
    assert_eq!(
        f.player(&lock)?.prepare(&c)?.binds[0].target,
        moved.join("save")
    );
    drop(lock);
    f.roots.game = f.home.path().join("reinstalled");
    write(&f.roots.game.join("save/slot.sav"), b"incoming")?;
    let lock = f.lock()?;
    let p = f.player(&lock)?;
    let review = p.prepare(&c)?;
    assert_eq!(review.conflicts.len(), 1);
    assert_eq!(fs::read(&private_slot)?, b"played");
    let decision = Edit::UseImported(review.conflicts[0].clone());
    fs::write(f.roots.game.join("save/slot.sav"), b"alternate")?;
    assert!(p.edit_checked(decision, review.revision, &c).is_err());
    let choice = p.edit(Edit::KeepLocal(review.conflicts[0].clone()), &c)?;
    assert!(choice.conflicts.is_empty());
    assert_eq!(fs::read(&private_slot)?, b"played");
    fs::write(f.roots.game.join("save/slot.sav"), b"other")?;
    p.edit(Edit::UseImported(review.conflicts[0].clone()), &c)?;
    assert_eq!(fs::read(&private_slot)?, b"other");
    Ok(())
}

#[test]
fn manual_locations_allow_empty_but_not_overlaps_escapes_or_external_links() -> Result<()> {
    let f = Fixture::new()?;
    let c = Cancellation::default();
    fs::create_dir_all(f.roots.game.join("custom/path/deep"))?;
    fs::create_dir_all(f.roots.game.join("another"))?;
    symlink(f.home.path(), f.roots.game.join("host"))?;
    let guard = f.lock()?;
    let p = f.player(&guard)?;
    let first = p.edit(Edit::Add("custom/path".into()), &c)?;
    assert_eq!(first.locations[0].source, Source::Manual);
    assert_eq!(first.bytes, 0);
    for path in [
        "/tmp",
        "..",
        "custom/../custom",
        "custom",
        "custom/path",
        "custom/path/deep",
        "host",
        "host/saves",
        "",
    ] {
        assert!(
            p.edit(Edit::Add(path.into()), &c).is_err(),
            "accepted {path}"
        );
    }
    write(&first.locations[0].path.join("slot.dat"), b"kept")?;
    let second = p.edit(Edit::Add("another".into()), &c)?;
    assert_eq!(second.binds.len(), 2);
    let result = p.edit(Edit::Remove("custom/path".into()), &c)?;
    assert_eq!(result.locations.len(), 1);
    let again = p.edit(Edit::Add("custom/path".into()), &c)?;
    assert_eq!(again.bytes, 4);
    write(&f.roots.game.join("Save/save001.dat"), b"new")?;
    assert_eq!(p.prepare(&c)?.locations.len(), 3);
    p.edit(Edit::Exclude("Save".into()), &c)?;
    assert_eq!(p.edit(Edit::Rediscover, &c)?.locations.len(), 2);
    Ok(())
}

#[test]
fn prefix_buckets_skip_unrelated_program_data_and_refuse_host_links() -> Result<()> {
    let mut f = Fixture::new()?;
    let user = f.proton()?;
    let c = Cancellation::default();
    let lock = f.lock()?;
    let p = f.player(&lock)?;
    let empty = p.prepare(&c)?;
    assert_eq!(empty.binds.len(), 5);
    assert!(!user.exists());
    write(
        &f.roots
            .prefix
            .as_ref()
            .unwrap()
            .join("drive_c/ProgramData/Studio/save/slot.dat"),
        b"ok",
    )?;
    write(
        &f.roots
            .prefix
            .as_ref()
            .unwrap()
            .join("drive_c/ProgramData/Microsoft/save/slot.dat"),
        b"skip",
    )?;
    assert_eq!(p.prepare(&c)?.binds.len(), 6);
    fs::create_dir_all(&user)?;
    let private = f.stage("personal")?;
    write(&private.join("host.sav"), b"secret")?;
    symlink(&private, user.join("Documents"))?;
    let report = p.prepare_launch(false, &c)?;
    assert!(report
        .binds
        .iter()
        .all(|b| b.target.is_dir() && b.source.is_dir()));
    assert_eq!(fs::read(private.join("host.sav"))?, b"secret");
    assert_eq!(
        fs::read_link(user.join(".wdeck-redirect-Documents"))?,
        private
    );
    assert!(!user.join("Documents/host.sav").exists());
    fs::remove_dir_all(user.join("AppData"))?;
    symlink(&private, user.join("AppData"))?;
    assert!(p.prepare_launch(false, &c).is_err());
    let other = SaveRoots {
        prefix: Some(f.home.path().join("other/pfx")),
        ..f.roots.clone()
    };
    assert!(f.store.player(&lock, &other).is_err());
    Ok(())
}

#[test]
fn apply_preserves_local_settings_and_rejects_wrong_revision_and_unapproved_paths() -> Result<()> {
    let f = Fixture::new()?;
    let c = Cancellation::default();
    for name in [
        "slot.sav",
        "global.dat",
        "thumbnail.png",
        "config.ini",
        "graphics.ini",
        "log.txt",
        "Cache/slot.sav",
        "credentials.json",
        "device-id.dat",
        "auth_token",
        "java.log",
    ] {
        write(&f.roots.game.join("save").join(name), b"x")?;
    }
    let guard = f.lock()?;
    let p = f.player(&guard)?;
    let plan = p.prepare(&c)?;
    let live = &plan.locations[0].path;
    let stage = f.stage("outgoing")?;
    let rev = p.export(&stage, &c)?;
    assert_eq!(rev, plan.revision);
    let data = stage.join("game/save");
    let mut names: Vec<_> = fs::read_dir(&data)?
        .map(|item| item.unwrap().file_name())
        .collect();
    names.sort();
    assert_eq!(
        names,
        ["config.ini", "global.dat", "slot.sav", "thumbnail.png"]
    );
    fs::remove_file(data.join("slot.sav"))?;
    fs::write(data.join("new.sav"), b"new")?;
    write(&stage.join("game/evil/run.exe"), b"unsafe")?;
    assert!(p.apply(&stage, rev, &c).is_err());
    fs::remove_dir_all(stage.join("game/evil"))?;
    fs::write(live.join("later.sav"), b"later")?;
    assert!(p.apply(&stage, rev, &c).is_err());
    assert!(live.join("slot.sav").exists());
    let later = p.prepare(&c)?;
    let applied = p.apply(&stage, later.revision, &c)?;
    assert_eq!(fs::read(live.join("new.sav"))?, b"new");
    for name in ["slot.sav", "later.sav"] {
        assert!(!live.join(name).exists());
    }
    for name in [
        "graphics.ini",
        "Cache/slot.sav",
        "credentials.json",
        "java.log",
    ] {
        assert!(live.join(name).exists());
    }
    assert!(p.edit(Edit::Clear(later.revision), &c).is_err());
    let cleared = p.edit(Edit::Clear(applied.revision), &c)?;
    assert!(!live.join("new.sav").exists());
    assert!(live.join("graphics.ini").exists());
    assert_eq!(p.prepare(&c)?, cleared);
    Ok(())
}

#[test]
fn emulator_entire_set_including_size_changes_recovers_at_first_exchange() -> Result<()> {
    let mut f = Fixture::new()?;
    let emu = f.emulator();
    let c = Cancellation::default();
    let guard = f.lock()?;
    let p = f.player(&guard)?;
    for path in [
        "save/slot.dat",
        "save.size",
        "save.work/partial",
        "shader_cache/file",
        "tool.dat",
    ] {
        write(&emu.join(path), b"old")?;
    }
    let before = p.prepare(&c)?;
    assert_eq!(before.bytes, 6);
    assert!(before.binds.is_empty());
    let out = f.stage("exchange")?;
    let rev = p.export(&out, &c)?;
    assert_eq!(rev, before.revision);
    assert!(!out.join("emulator/tool.dat").exists());
    fs::write(out.join("emulator/save/slot.dat"), b"new")?;
    fs::remove_file(out.join("emulator/save.size"))?;
    write(&out.join("emulator/save_device/other"), b"new")?;
    transaction::INTERRUPT.with(|v| v.set(true));
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| p.apply(&out, rev, &c))).is_err()
    );
    drop(guard);
    let guard = f.lock()?;
    let p = f.player(&guard)?;
    assert_eq!(p.prepare(&c)?, before);
    let applied = p.apply(&out, rev, &c)?;
    assert_eq!(fs::read(emu.join("save/slot.dat"))?, b"new");
    assert!(!emu.join("save.size").exists());
    assert_eq!(fs::read(emu.join("save_device/other"))?, b"new");
    assert_eq!(p.edit(Edit::Clear(applied.revision), &c)?.bytes, 0);
    assert!(!emu.join("save").exists());
    for path in ["save.work/partial", "shader_cache/file", "tool.dat"] {
        assert_eq!(fs::read(emu.join(path))?, b"old");
    }
    Ok(())
}

#[test]
fn interrupted_apply_recovers_without_touching_another_install() -> Result<()> {
    let f = Fixture::new()?;
    let c = Cancellation::default();
    let guard = f.lock()?;
    let p = f.player(&guard)?;
    let out = f.stage("incoming")?;
    write(&out.join("game/save/slot.sav"), b"remote")?;
    let empty = p.prepare(&c)?;
    let applied = p.apply_checked(&out, empty.revision, true, &c)?;
    assert_eq!(applied.bytes, 6);
    let path = applied.binds[0].source.join("slot.sav");
    assert_eq!(fs::read(&path)?, b"remote");
    assert!(!f.roots.game.join("save").exists());
    fs::write(out.join("game/save/slot.sav"), b"latest")?;
    transaction::INTERRUPT.with(|v| v.set(true));
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| p.apply_checked(
            &out,
            applied.revision,
            true,
            &c
        )))
        .is_err()
    );
    drop(guard);
    let other = f.store.lock_for(Uuid::new_v4(), &f.roots, None)?;
    assert!(f.player(&other)?.prepare(&c)?.binds.is_empty());
    drop(other);
    let guard = f.lock()?;
    let p = f.player(&guard)?;
    assert_eq!(p.prepare(&c)?, applied);
    assert_eq!(fs::read(path)?, b"remote");
    let cancel = Cancellation::default();
    cancel.cancel();
    assert!(p.apply(&out, applied.revision, &cancel).is_err());
    assert_eq!(p.prepare(&c)?, applied);
    Ok(())
}

#[test]
fn loose_file_deletion_masks_the_seed_and_new_writes_become_visible() -> Result<()> {
    let f = Fixture::new()?;
    let c = Cancellation::default();
    write(&f.roots.game.join("Save001.sav"), b"seed")?;
    let guard = f.lock()?;
    let p = f.player(&guard)?;
    let report = p.prepare(&c)?;
    assert_eq!(report.binds.len(), 1);
    let cleared = p.edit(Edit::Clear(report.revision), &c)?;
    let slot = &cleared.binds[0];
    assert!(!slot.directory);
    assert!(fs::read(&slot.source)?.is_empty());
    assert_eq!(fs::read(&slot.target)?, b"seed");
    let out = f.stage("empty")?;
    p.export(&out, &c)?;
    assert_eq!(fs::read_dir(&out)?.count(), 0);
    fs::write(&slot.source, b"new")?;
    p.export(&out, &c)?;
    assert_eq!(fs::read(out.join("game/Save001.sav"))?, b"new");
    Ok(())
}

#[test]
fn fresh_peer_only_creates_trusted_targets_on_owned_launch() -> Result<()> {
    let mut source = Fixture::new()?;
    let user = source.proton()?;
    write(&source.roots.game.join("save_cn/save001.dat"), b"one")?;
    write(&source.roots.game.join("Save002.dat"), b"two")?;
    write(&user.join("Documents/Game/save.dat"), b"private")?;
    let c = Cancellation::default();
    let guard = source.lock()?;
    let player = source.player(&guard)?;
    player.prepare(&c)?;
    let exchange = source.stage("share")?;
    player.export(&exchange, &c)?;
    let mut target = Fixture::new()?;
    let prefix = target.proton()?;
    let guard2 = target.lock()?;
    let p = target.player(&guard2)?;
    let empty = target.stage("empty")?;
    p.prepare(&c)?;
    let revision = p.export(&empty, &c)?;
    assert!(p.is_seed_only(&c)?);
    assert!(p.apply_checked(&exchange, revision, false, &c).is_err());
    assert_eq!(p.prepare(&c)?.revision, revision);
    let imported = p.apply_checked(&exchange, revision, true, &c)?;
    assert!(!p.is_seed_only(&c)?);
    assert_eq!(imported.bytes, 13);
    assert!(!prefix.exists());
    assert!(p.prepare_launch(false, &c).is_err());
    assert!(fs::read_dir(&target.roots.game)?.next().is_none());
    let ready = p.prepare_launch(true, &c)?;
    assert!(ready
        .binds
        .iter()
        .all(|b| b.source.exists() && b.target.exists()));
    assert!(fs::read(target.roots.game.join("Save002.dat"))?.is_empty());
    assert!(p.prepare_launch(true, &c)?.conflicts.is_empty());
    let back = target.stage("return")?;
    p.export(&back, &c)?;
    assert_eq!(fs::read(back.join("game/Save002.dat"))?, b"two");
    assert_eq!(fs::read(back.join("game/save_cn/save001.dat"))?, b"one");
    assert_eq!(
        fs::read(back.join("prefix/drive_c/users/steamuser/Documents/Game/save.dat"))?,
        b"private"
    );
    Ok(())
}

#[test]
fn unapproved_remote_paths_and_revisions_cannot_mask_local_data() -> Result<()> {
    let f = Fixture::new()?;
    let c = Cancellation::default();
    let guard = f.lock()?;
    let p = f.player(&guard)?;
    let rev = p.prepare(&c)?.revision;
    let out = f.stage("incoming")?;
    for name in [
        "game/custom/file.sav",
        "game/bin/Save/save001.dat",
        "game/save/launcher.exe",
        "prefix/drive_c/users/other/Documents/save.dat",
        "emulator/save_device/data",
        "game/backup/save/slot.sav",
        "game/save/credentials.json",
        "game/save/new:slot",
    ] {
        let dir = tempfile::tempdir_in(&out)?;
        private(dir.path())?;
        write(&dir.path().join(name), b"unapproved")?;
        assert!(p.apply(dir.path(), rev, &c).is_err(), "accepted {name}");
        assert_eq!(p.prepare(&c)?.revision, rev);
    }
    write(&out.join("game/save/A.sav"), b"A")?;
    write(&out.join("game/save/a.sav"), b"a")?;
    assert!(p.apply(&out, rev, &c).is_err());
    Ok(())
}

#[test]
fn new_install_with_a_seed_can_reattach_only_until_it_is_changed() -> Result<()> {
    let f = Fixture::new()?;
    let c = Cancellation::default();
    write(&f.roots.game.join("save/slot.sav"), b"first")?;
    let guard = f.lock()?;
    let p = f.player(&guard)?;
    let local = p.prepare(&c)?.locations[0].path.clone();
    assert!(p.is_seed_only(&c)?);
    let under = local.join("staging");
    private(&under)?;
    assert!(p.export(&under, &c).is_err());
    fs::remove_dir(&under)?;
    fs::write(local.join("slot.sav"), b"local")?;
    assert!(!p.is_seed_only(&c)?);
    fs::write(local.join("slot.sav"), b"first")?;
    fs::remove_file(f.roots.game.join("save/slot.sav"))?;
    assert!(!p.is_seed_only(&c)?);
    Ok(())
}

// Exercise real mount visibility and writes without mounting on the test
// host. Run this test alone in an unshared mount namespace.
#[test]
#[ignore = "requires unshare --mount --propagation private and mount capability"]
fn private_namespace_game_and_proton_write_their_original_paths() -> Result<()> {
    use std::process::Command;
    assert_ne!(
        fs::read_link("/proc/1/ns/mnt")?,
        fs::read_link("/proc/self/ns/mnt")?
    );
    let mut f = Fixture::new()?;
    let user = f.proton()?;
    let c = Cancellation::default();
    write(&f.roots.game.join("bin/savechs/slot.sav"), b"original")?;
    write(&f.roots.game.join("Save01.dat"), b"seed")?;
    f.roots.entry_dir = Some("bin".into());
    let guard = f.lock()?;
    let p = f.player(&guard)?;
    let data = p.prepare_launch(true, &c)?;
    assert_eq!(data.binds.len(), 7);
    for bind in &data.binds {
        assert!(Command::new("mount")
            .arg("--bind")
            .arg(&bind.source)
            .arg(&bind.target)
            .status()?
            .success());
    }
    let script="printf played > bin/savechs/slot.sav && printf single > Save01.dat && printf progress > \"$DOC/progress.sav\"";
    assert!(Command::new("sh")
        .current_dir(&f.roots.game)
        .env("DOC", user.join("Documents"))
        .args(["-c", script])
        .status()?
        .success());
    for bind in data.binds.iter().rev() {
        assert!(Command::new("umount").arg(&bind.target).status()?.success());
    }
    assert_eq!(
        fs::read(f.roots.game.join("bin/savechs/slot.sav"))?,
        b"original"
    );
    assert_eq!(fs::read(f.roots.game.join("Save01.dat"))?, b"seed");
    assert!(!user.join("Documents/progress.sav").exists());
    drop(guard);
    let guard = f.lock()?;
    let p = f.player(&guard)?;
    let out = f.stage("result")?;
    p.export(&out, &c)?;
    assert_eq!(fs::read(out.join("game/bin/savechs/slot.sav"))?, b"played");
    assert_eq!(fs::read(out.join("game/Save01.dat"))?, b"single");
    assert_eq!(
        fs::read(out.join("prefix/drive_c/users/steamuser/Documents/progress.sav"))?,
        b"progress"
    );
    Ok(())
}

#[test]
fn interrupted_write_followed_by_an_external_edit_does_not_rollback_over_it() -> Result<()> {
    let f = Fixture::new()?;
    let c = Cancellation::default();
    let guard = f.lock()?;
    let p = f.player(&guard)?;
    let src = f.roots.game.join("save/slot.sav");
    write(&src, b"seed")?;
    let current = p.prepare(&c)?;
    let live = current.locations[0].path.join("slot.sav");
    let incoming = f.stage("incoming")?;
    write(&incoming.join("game/save/slot.sav"), b"downloaded")?;
    transaction::INTERRUPT.with(|v| v.set(true));
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| p.apply(
            &incoming,
            current.revision,
            &c
        )))
        .is_err()
    );
    fs::write(&live, b"newer-local")?;
    assert!(p.prepare(&c).is_err());
    assert_eq!(fs::read(&live)?, b"newer-local");
    assert_eq!(fs::read(src)?, b"seed");
    Ok(())
}

#[test]
fn hard_links_foreign_files_and_limited_storage_cannot_be_overwritten() -> Result<()> {
    let f = Fixture::new()?;
    let c = Cancellation::default();
    let guard = f.lock()?;
    let p = f.player(&guard)?;
    let src = f.roots.game.join("save/slot.sav");
    write(&src, b"seed")?;
    let linked = f.home.path().join("personal");
    fs::hard_link(&src, &linked)?;
    assert!(p.prepare(&c).is_err());
    fs::remove_file(&linked)?;
    let limited = SaveStore::open_with_limits(
        &f.store.path,
        crate::SaveLimits {
            max_bytes: 2,
            ..Default::default()
        },
    )?;
    assert!(limited.player(&guard, &f.roots)?.prepare(&c).is_err());
    let first = p.prepare(&c)?;
    let foreign = p.root().join("game/unmanaged.txt");
    write(&foreign, b"unrelated")?;
    assert!(p.edit(Edit::Clear(first.revision), &c).is_err());
    assert_eq!(fs::read(foreign)?, b"unrelated");
    assert_eq!(fs::read(first.locations[0].path.join("slot.sav"))?, b"seed");
    Ok(())
}

#[test]
fn excluded_loose_progress_is_guarded_and_never_auto_enabled() -> Result<()> {
    let f = Fixture::new()?;
    let c = Cancellation::default();
    let guard = f.lock()?;
    let p = f.player(&guard)?;
    let a = f.roots.game.join("Save01.dat");
    let b = f.roots.game.join("Save02.dat");
    write(&a, b"seed")?;
    write(&b, b"seed2")?;
    let before = p.prepare(&c)?;
    let sel = rules::portable("Save01.dat".into());
    let first = before
        .binds
        .iter()
        .find(|b| b.target == a)
        .unwrap()
        .source
        .clone();
    fs::write(&first, b"mine")?;
    let disabled = p.edit(Edit::Exclude(sel.relative.clone()), &c)?;
    assert_eq!(
        disabled.excluded,
        [sel.clone(), rules::portable("Save02.dat".into())]
    );
    assert!(disabled.binds.is_empty());
    assert!(!disabled.unprotected);
    assert!(
        !first.exists(),
        "the projected parent must not expose excluded private data"
    );
    fs::write(&a, b"other")?;
    let changed = p.edit(Edit::Rediscover, &c)?;
    assert_eq!(changed.excluded, disabled.excluded);
    assert!(changed.unprotected);
    assert!(changed.conflicts.is_empty());
    assert!(p
        .edit_checked(Edit::Include(sel.clone()), disabled.revision, &c)
        .is_err());
    let tmp = f.stage("exchange")?;
    p.export(&tmp, &c)?;
    assert!(!tmp.join("game/Save01.dat").exists());
    let after = p.apply(&tmp, changed.revision, &c)?;
    assert!(after.unprotected);
    let restored = p.edit_checked(Edit::Include(sel.clone()), after.revision, &c)?;
    assert_eq!(restored.conflicts, std::slice::from_ref(&sel));
    assert!(restored.excluded.is_empty());
    assert_eq!(fs::read(&first)?, b"mine");
    p.edit_checked(Edit::UseImported(sel), restored.revision, &c)?;
    assert_eq!(fs::read(&first)?, b"other");
    Ok(())
}

#[test]
fn loose_parent_tracks_atomic_saves_but_not_placeholders_or_unrelated_files() -> Result<()> {
    let f = Fixture::new()?;
    let c = Cancellation::default();
    let guard = f.lock()?;
    let p = f.player(&guard)?;
    write(&f.roots.game.join("Save01.dat"), b"seed")?;
    write(&f.roots.game.join("game.exe"), b"program")?;
    let first = p.prepare_launch(true, &c)?;
    let source = &first.binds[0].source;
    let projection = source.parent().unwrap();
    fs::write(projection.join("tmp"), b"played")?;
    fs::rename(projection.join("tmp"), source)?;
    fs::write(projection.join("game.exe"), b"")?;
    fs::write(projection.join("Save02.dat"), b"new slot")?;
    fs::write(projection.join("slot.tmp"), b"temporary")?;
    fs::write(projection.join("unknown.txt"), b"unknown")?;
    let after = p.prepare(&c)?;
    assert_eq!(after.locations.len(), 2);
    assert_eq!(fs::read(source)?, b"played");
    let stage = f.stage("stage")?;
    p.export(&stage, &c)?;
    assert_eq!(fs::read_dir(stage.join("game"))?.count(), 2);
    assert_eq!(fs::read(stage.join("game/Save02.dat"))?, b"new slot");
    let ready = p.prepare_launch(false, &c)?;
    assert_eq!(ready.binds.len(), 1);
    assert_eq!(ready.locations.len(), 2);
    assert!(!f.roots.game.join("Save02.dat").exists());
    fs::write(stage.join("game/Save03.dat"), b"remote only")?;
    assert!(p.apply_checked(&stage, after.revision, false, &c).is_err());
    fs::remove_file(stage.join("game/Save03.dat"))?;
    p.apply_checked(&stage, after.revision, false, &c)?;
    assert_eq!(fs::read(projection.join("unknown.txt"))?, b"unknown");
    assert_eq!(fs::read(projection.join("slot.tmp"))?, b"temporary");
    assert_eq!(fs::read(f.roots.game.join("game.exe"))?, b"program");
    fs::remove_file(source)?;
    let deleted = p.prepare(&c)?;
    assert!(!deleted.local_clear);
    let export = f.stage("deleted")?;
    p.export(&export, &c)?;
    assert!(!export.join("game/Save01.dat").exists());
    assert!(source.exists());
    Ok(())
}

#[test]
fn explicit_clear_survives_reopen_but_writes_and_downloads_disarm_it() -> Result<()> {
    let f = Fixture::new()?;
    write(&f.roots.game.join("save/slot.sav"), b"one")?;
    let c = Cancellation::default();
    let g = f.lock()?;
    let p = f.player(&g)?;
    let first = p.prepare(&c)?;
    let path = first.binds[0].source.join("slot.sav");
    assert!(!first.local_clear);
    let clear = p.edit(Edit::Clear(first.revision), &c)?;
    assert!(clear.local_clear);
    drop(g);
    let g = f.lock()?;
    let p = f.player(&g)?;
    assert!(p.prepare(&c)?.local_clear);
    fs::write(&path, b"new")?;
    assert!(!p.prepare(&c)?.local_clear);
    fs::remove_file(&path)?;
    let deleted = p.prepare(&c)?;
    assert!(!deleted.local_clear);
    let clear = p.edit(Edit::Clear(deleted.revision), &c)?;
    assert!(clear.local_clear);
    assert_ne!(clear.revision, deleted.revision);
    let stage = f.stage("local-empty")?;
    assert!(!p.apply(&stage, clear.revision, &c)?.local_clear);
    Ok(())
}

#[test]
fn nested_profiles_and_large_roots_are_never_reported_as_absent() -> Result<()> {
    let f = Fixture::new()?;
    let c = Cancellation::default();
    write(&f.roots.game.join("Save/Profile1/slot.sav"), b"slot")?;
    write(&f.roots.game.join("Data/slot.sav"), b"other")?;
    write(&f.roots.game.join("Data/map.rvdata2"), b"asset")?;
    for i in 0..8193 {
        fs::write(f.roots.game.join(format!("item{i}")), b"")?;
    }
    let guard = f.lock()?;
    let p = f.player(&guard)?;
    let report = p.prepare(&c)?;
    assert_eq!(report.bytes, 9);
    assert_eq!(report.locations.len(), 2);
    assert!(report
        .locations
        .iter()
        .any(|l| l.selection.relative == Path::new("Save")));
    for i in 0..97 {
        fs::create_dir(f.roots.game.join(format!("Profile{i}")))?;
    }
    assert_eq!(crate::issue(&p.prepare(&c).unwrap_err()), SaveIssue::Limit);
    Ok(())
}

#[test]
fn player_recovers_the_existing_journal_before_first_discovery() -> Result<()> {
    let home = tempfile::Builder::new()
        .prefix("wdeck-save-fixture-")
        .tempdir()?;
    let dir = home.path();
    let id = Uuid::new_v4();
    fs::write(dir.join("fixture-id"), id.to_string())?;
    let store = SaveStore::open(&dir.join("store"))?;
    let roots = SaveRoots {
        game: dir.join("game"),
        prefix: None,
        entry_dir: None,
        emulator: None,
    };
    let path = roots.game.join("savedata/slot.sav");
    write(&path, b"old")?;
    let c = Cancellation::default();
    let snap = store.snapshot(
        &store.lock(id)?,
        &roots,
        &[rules::portable("savedata".into())],
        crate::SnapshotKind::Manual,
        2,
        &c,
    )?;
    fs::write(&path, b"new")?;
    let status = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", "restore::tests::restore_crash_child"])
        .env("WD_SAVE_TEST_FIXTURE", dir)
        .env("WD_SAVE_TEST_SNAPSHOT", snap.id.to_string())
        .env("WD_SAVE_TEST_CHECKPOINT", "partial-first")
        .status()?;
    assert_eq!(status.code(), Some(73));
    let guard = store.lock_for(id, &roots, None)?;
    assert!(store.needs_recovery(&guard)?);
    let report = store.player(&guard, &roots)?.prepare(&c)?;
    assert!(!store.needs_recovery(&guard)?);
    assert_eq!(fs::read(report.locations[0].path.join("slot.sav"))?, b"new");
    Ok(())
}

#[test]
#[ignore = "requires permission to create an isolated mount namespace"]
fn private_namespace_loose_parent_supports_rename_and_excluded_siblings() -> Result<()> {
    use std::process::Command;
    assert_ne!(
        fs::read_link("/proc/1/ns/mnt")?,
        fs::read_link("/proc/self/ns/mnt")?
    );
    let f = Fixture::new()?;
    let c = Cancellation::default();
    let game = &f.roots.game;
    write(&game.join("Save01.dat"), b"one")?;
    write(&game.join("Save02.dat"), b"two")?;
    write(&game.join("game.exe"), b"binary")?;
    let g = f.lock()?;
    let p = f.player(&g)?;
    let report = p.prepare(&c)?;
    let second = report
        .binds
        .iter()
        .find(|b| b.target.ends_with("Save02.dat"))
        .unwrap();
    let report = p.prepare_launch(false, &c)?;
    assert_eq!(report.binds.len(), 2);
    let view = report.binds[0].source.parent().unwrap();
    // Mount in a subprocess so even a failed assertion tears down every bind.
    let status = Command::new("unshare")
        .args([
            "--mount",
            "--propagation",
            "private",
            "sh",
            "-eu",
            "-c",
            r#"
        mount --bind "$GAME" "$PINNED"
        mount --bind "$VIEW" "$GAME"
        touch "$GAME/game.exe"
        mount --bind "$PINNED/game.exe" "$GAME/game.exe"
        cd "$GAME"
        test "$(cat game.exe)" = binary
        test "$(cat Save02.dat)" = two
        printf played > slot.tmp
        mv slot.tmp Save01.dat
        printf private > slot.tmp
        mv slot.tmp Save02.dat
        mkdir save
        printf nested > save/slot.sav
        printf local > unknown.bin
    "#,
        ])
        .env("GAME", game)
        .env("PINNED", f.stage("original")?)
        .env("VIEW", view)
        .status()?;
    assert!(status.success());
    assert_eq!(fs::read(game.join("Save01.dat"))?, b"one");
    assert_eq!(fs::read(game.join("Save02.dat"))?, b"two");
    assert_eq!(fs::read(game.join("game.exe"))?, b"binary");
    let checked = p.prepare_launch(false, &c)?;
    assert_eq!(checked.locations.len(), 3);
    assert_eq!(checked.binds.len(), 2);
    let stage = f.stage("export")?;
    let rev = p.export(&stage, &c)?;
    assert_eq!(fs::read_dir(stage.join("game"))?.count(), 3);
    assert_eq!(fs::read(stage.join("game/Save01.dat"))?, b"played");
    assert_eq!(fs::read(stage.join("game/save/slot.sav"))?, b"nested");
    p.apply_checked(&stage, rev, false, &c)?;
    p.edit(Edit::Exclude("Save02.dat".into()), &c)?;
    let paused = p.prepare_launch(false, &c)?;
    assert!(paused.binds.is_empty());
    assert_eq!(paused.excluded.len(), 3);
    assert!(!view.join("Save02.dat").exists());
    fs::write(game.join("slot.tmp"), b"other")?;
    fs::rename(game.join("slot.tmp"), game.join("Save02.dat"))?;
    assert!(p.prepare_launch(false, &c)?.unprotected);
    let restored = p.edit(Edit::Include(rules::portable("Save02.dat".into())), &c)?;
    assert_eq!(restored.conflicts.len(), 1);
    assert_eq!(fs::read(&second.source)?, b"private");
    assert_eq!(fs::read(view.join("unknown.bin"))?, b"local");
    Ok(())
}

#[test]
fn removed_manual_directory_guards_external_progress_and_keeps_the_user_choice() -> Result<()> {
    let f = Fixture::new()?;
    let c = Cancellation::default();
    let g = f.lock()?;
    let p = f.player(&g)?;
    let source = f.roots.game.join("manual/sub");
    private(&source)?;
    let sel = rules::portable("manual/sub".into());
    let first = p.edit(Edit::Add(sel.relative.clone()), &c)?;
    let old = first.locations[0].path.join("slot.sav");
    write(&old, b"private")?;
    let removed = p.edit(Edit::Remove(sel.relative.clone()), &c)?;
    assert!(!removed.unprotected);
    assert!(p.edit(Edit::Add("manual".into()), &c).is_err());
    write(&source.join("slot.sav"), b"external")?;
    let updated = p.prepare(&c)?;
    assert!(updated.unprotected);
    let cleared = p.edit(Edit::Clear(updated.revision), &c)?;
    assert!(cleared.local_clear && cleared.unprotected);
    let enabled = p.edit_checked(Edit::Include(sel.clone()), cleared.revision, &c)?;
    assert!(!enabled.local_clear);
    assert_eq!(enabled.conflicts, std::slice::from_ref(&sel));
    let chosen = p.edit_checked(Edit::KeepLocal(sel), enabled.revision, &c)?;
    assert!(chosen.conflicts.is_empty());
    assert_eq!(fs::read(&old)?, b"private");
    assert_eq!(fs::read(source.join("slot.sav"))?, b"external");
    assert!(p.prepare(&c)?.conflicts.is_empty());
    Ok(())
}

#[test]
fn excluding_either_original_or_projected_slot_never_strands_its_siblings() -> Result<()> {
    for choice in ["Save01.dat", "Save02.dat"] {
        let f = Fixture::new()?;
        let c = Cancellation::default();
        let game = &f.roots.game;
        write(&game.join("Save01.dat"), b"one")?;
        write(&game.join("Data/Save03.dat"), b"other directory")?;
        write(&game.join("SaveData/slot.sav"), b"independent")?;
        let g = f.lock()?;
        let p = f.player(&g)?;
        p.prepare_launch(false, &c)?;
        let private = p.root().join("game/Save02.dat");
        write(&private, b"latest")?;
        let fresh = p.prepare_launch(false, &c)?;
        assert_eq!(fresh.locations.len(), 4);
        assert_eq!(fresh.binds.len(), 3);
        assert!(!game.join("Save02.dat").exists());
        let off = p.edit_checked(Edit::Exclude(choice.into()), fresh.revision, &c)?;
        assert_eq!(off.excluded.len(), 2);
        assert_eq!(p.prepare_launch(false, &c)?.binds.len(), 2);
        assert!(!private.exists());
        let remote = f.stage("incoming")?;
        write(&remote.join("game/Save04.dat"), b"peer")?;
        assert!(p.apply_checked(&remote, off.revision, true, &c).is_err());
        write(&game.join("slot.tmp"), b"external")?;
        fs::rename(game.join("slot.tmp"), game.join("Save02.dat"))?;
        write(&game.join("Save04.dat"), b"new")?;
        let changed = p.prepare_launch(false, &c)?;
        assert_eq!(changed.excluded.len(), 3);
        assert!(changed.unprotected);
        let exported = f.stage("out")?;
        p.export(&exported, &c)?;
        for name in ["Save01.dat", "Save02.dat", "Save04.dat"] {
            assert!(!exported.join("game").join(name).exists());
        }
        let restored = p.edit_checked(
            Edit::Include(rules::portable(choice.into())),
            changed.revision,
            &c,
        )?;
        assert!(restored.excluded.is_empty());
        assert_eq!(restored.conflicts, [rules::portable("Save02.dat".into())]);
        assert_eq!(fs::read(&private)?, b"latest");
        assert_eq!(fs::read(game.join("Save02.dat"))?, b"external");
        assert_eq!(p.prepare_launch(false, &c)?.binds.len(), 5);
    }
    Ok(())
}

#[test]
fn projected_directory_survives_reinstall_and_keeps_unknown_neighbors_private() -> Result<()> {
    let f = Fixture::new()?;
    let c = Cancellation::default();
    let game = &f.roots.game;
    write(&game.join("Save01.dat"), b"seed")?;
    let g = f.lock()?;
    let p = f.player(&g)?;
    p.prepare_launch(false, &c)?;
    let view = p.root().join("game");
    write(&view.join("save/Profile1/slot.sav"), b"mine")?;
    write(&view.join("unknown/hidden.dat"), b"local")?;
    private(&view.join("SaveData"))?;
    let initial = p.prepare_launch(false, &c)?;
    assert_eq!(initial.binds.len(), 1);
    assert_eq!(initial.locations.len(), 2);
    assert!(!game.join("save").exists());
    let stage = f.stage("stage")?;
    p.export(&stage, &c)?;
    assert_eq!(
        fs::read(stage.join("game/save/Profile1/slot.sav"))?,
        b"mine"
    );
    assert!(!stage.join("game/unknown").exists());
    assert!(!stage.join("game/SaveData").exists());
    drop(g);
    fs::rename(game, f.home.path().join("old"))?;
    write(&game.join("Save01.dat"), b"seed")?;
    private(&game.join("save"))?;
    let g = f.lock()?;
    let p = f.player(&g)?;
    let reinstall = p.prepare_launch(false, &c)?;
    assert!(reinstall.conflicts.is_empty());
    assert_eq!(reinstall.binds.len(), 2);
    assert_eq!(fs::read(view.join("save/Profile1/slot.sav"))?, b"mine");
    write(&game.join("save/Profile1/slot.sav"), b"new seed")?;
    assert_eq!(p.prepare(&c)?.conflicts, [rules::portable("save".into())]);
    Ok(())
}

#[test]
fn user_profile_is_progress_but_identity_and_browser_stores_are_local_only() -> Result<()> {
    let mut f = Fixture::new()?;
    let user = f.proton()?;
    let c = Cancellation::default();
    let account = "Save/User/user.json";
    write(&f.roots.game.join("Save/User/slot.sav"), b"slot")?;
    write(&f.roots.game.join(account), b"identity")?;
    let app = user.join("AppData/Local/Studio");
    let private = [
        "WebView2/EBWebView/Default/Web Data",
        "WebView2/EBWebView/Default/History",
        "EBWebView/Local State",
        "Studio.exe.WebView2/Default/Network/config.dat",
        "Default/Web Data",
        "Default/Web Data-journal",
        "Local State",
        "Local Storage/leveldb/state",
        "user.json",
    ];
    for name in private {
        write(&app.join(name), b"keep")?;
    }
    write(&app.join("User/slot.sav"), b"play")?;
    write(&app.join("LocalState/slot.sav"), b"saved")?;
    let g = f.lock()?;
    let p = f.player(&g)?;
    let report = p.prepare(&c)?;
    let stage = f.stage("stage")?;
    let rev = p.export(&stage, &c)?;
    assert_eq!(rev, report.revision);
    let base = "prefix/drive_c/users/steamuser/AppData/Local/Studio";
    assert_eq!(fs::read(stage.join("game/Save/User/slot.sav"))?, b"slot");
    assert!(!stage.join("game").join(account).exists());
    assert_eq!(fs::read(stage.join(base).join("User/slot.sav"))?, b"play");
    assert_eq!(
        fs::read(stage.join(base).join("LocalState/slot.sav"))?,
        b"saved"
    );
    for name in private {
        assert!(!stage.join(base).join(name).exists(), "{name}");
    }
    let injected = stage.join(base).join("Local State");
    write(&injected, b"foreign")?;
    assert!(p.apply(&stage, rev, &c).is_err());
    fs::remove_file(injected)?;
    let roundtrip = p.apply(&stage, rev, &c)?;
    let clear = p.edit(Edit::Clear(roundtrip.revision), &c)?;
    assert!(clear.local_clear);
    assert!(!p.root().join("game/Save/User/slot.sav").exists());
    assert!(!p.root().join(base).join("User/slot.sav").exists());
    assert_eq!(fs::read(p.root().join("game").join(account))?, b"identity");
    for name in private {
        assert_eq!(fs::read(p.root().join(base).join(name))?, b"keep");
    }
    Ok(())
}

#[test]
fn new_attachment_candidate_cannot_displace_unknown_files_in_a_projection() -> Result<()> {
    let f = Fixture::new()?;
    let c = Cancellation::default();
    let game = &f.roots.game;
    write(&game.join("Save01.dat"), b"seed")?;
    let g = f.lock()?;
    let p = f.player(&g)?;
    p.prepare(&c)?;
    let unknown = p.root().join("game/save/unknown.bin");
    write(&unknown, b"unclassified")?;
    assert_eq!(p.prepare(&c)?.locations.len(), 1);
    private(&game.join("save"))?;
    let mut state = p.read(&c)?;
    assert_eq!(
        crate::issue(&p.discover(&mut state, &c).unwrap_err()),
        SaveIssue::Changed
    );
    assert_eq!(fs::read(unknown)?, b"unclassified");
    assert!(fs::read_dir(game.join("save"))?.next().is_none());
    Ok(())
}

fn web_fixture(f: &Fixture) -> Result<sharing::Candidate> {
    use std::io::Write;
    let source = f.roots.game.join("save");
    write(&source.join("slot1.sav"), b"old")?;
    write(&source.join("slot2.sav"), b"untouched")?;
    write(&source.join("config.ini"), b"mixed")?;
    write(&source.join("unclassified.rpgsave"), b"mixed")?;
    write(&source.join("credentials.json"), b"private")?;
    private(&source.join("empty"))?;
    let c = Cancellation::default();
    let guard = f.lock()?;
    let p = f.player(&guard)?;
    let export = p.web_export([42; 32], &c)?;
    let index = export
        .items
        .iter()
        .position(|item| item.name == "game/save/slot1.sav")
        .unwrap();
    assert!(export.items[index].automatic);
    assert!(export
        .items
        .iter()
        .any(|i| i.name.ends_with("config.ini") && !i.automatic));
    assert!(export
        .items
        .iter()
        .any(|i| i.name.ends_with("unclassified.rpgsave") && !i.automatic));
    assert!(export
        .items
        .iter()
        .all(|i| !i.name.ends_with("credentials.json")));
    let room = sharing::Room::new(&f.store)?;
    let data = room.directory().mkdir("payload".as_ref(), 0o700)?;
    let mut file = data.create_file("copy".as_ref(), 0o600)?;
    file.write_all(b"new")?;
    file.sync_all()?;
    data.sync()?;
    let replacement = (index, "copy".to_owned());
    let request = Uuid::new_v4();
    assert!(export
        .candidate(
            &room,
            request,
            "Test".into(),
            &[replacement.clone(), replacement.clone()],
            &c
        )
        .is_err());
    let receipt = export.candidate(&room, request, "Test".into(), &[replacement], &c)?;
    room.retain();
    Ok(serde_json::from_slice(&serde_json::to_vec(&receipt)?)?)
}

#[test]
fn web_save_receipt_restores_only_one_file_after_restart() -> Result<()> {
    let f = Fixture::new()?;
    let receipt = web_fixture(&f)?;
    let c = Cancellation::default();
    let store = SaveStore::open(&f.store.path)?;
    sharing::collect(&store, |key| Ok(key == receipt.id))?;
    let lock = store.lock_for(f.id, &f.roots, None)?;
    let p = store.player(&lock, &f.roots)?;
    let live = p.root().join("game/save");
    assert!(p.web_restore([43; 32], &receipt, &c, || Ok(())).is_err());
    assert!(p
        .web_restore([42; 32], &receipt, &c, || anyhow::bail!("revoked"))
        .is_err());
    assert_eq!(fs::read(live.join("slot1.sav"))?, b"old");
    p.web_restore([42; 32], &receipt, &c, || Ok(()))?;
    assert_eq!(fs::read(live.join("slot1.sav"))?, b"new");
    assert_eq!(fs::read(live.join("slot2.sav"))?, b"untouched");
    assert_eq!(fs::read(live.join("credentials.json"))?, b"private");
    assert_eq!(fs::read(live.join("config.ini"))?, b"mixed");
    assert!(live.join("empty").is_dir());
    assert!(p.web_restore([42; 32], &receipt, &c, || Ok(())).is_err());
    use std::os::unix::fs::MetadataExt;
    let inode = fs::metadata(live.join("slot1.sav"))?.ino();
    assert!(p
        .web_restore_or_confirm([42; 32], &receipt, &c, || anyhow::bail!("revoked"))
        .is_err());
    p.web_restore_or_confirm([42; 32], &receipt, &c, || Ok(()))?;
    assert_eq!(fs::metadata(live.join("slot1.sav"))?.ino(), inode);
    fs::write(live.join("slot2.sav"), b"newer")?;
    assert!(p
        .web_restore_or_confirm([42; 32], &receipt, &c, || Ok(()))
        .is_err());
    receipt.discard(&store)?;
    assert!(!store
        .path
        .join(".web-exchange")
        .join(receipt.id.to_string())
        .exists());
    Ok(())
}

#[test]
fn web_save_refuses_damaged_replacements_and_private_baseline_changes() -> Result<()> {
    let f = Fixture::new()?;
    let receipt = web_fixture(&f)?;
    let c = Cancellation::default();
    let lock = f.lock()?;
    let p = f.player(&lock)?;
    let live = p.root().join("game/save");
    let uploaded = f
        .store
        .path
        .join(".web-exchange")
        .join(receipt.id.to_string())
        .join("payload/copy");
    fs::write(&uploaded, b"bad")?;
    assert!(p.web_restore([42; 32], &receipt, &c, || Ok(())).is_err());
    fs::write(&uploaded, b"new")?;
    fs::write(live.join("credentials.json"), b"changed")?;
    assert!(p.web_restore([42; 32], &receipt, &c, || Ok(())).is_err());
    assert_eq!(fs::read(live.join("slot1.sav"))?, b"old");
    assert_eq!(fs::read(live.join("credentials.json"))?, b"changed");
    Ok(())
}

#[test]
fn web_save_interrupted_exchange_recovers_before_reapplying() -> Result<()> {
    let f = Fixture::new()?;
    let receipt = web_fixture(&f)?;
    let c = Cancellation::default();
    let lock = f.lock()?;
    let p = f.player(&lock)?;
    transaction::INTERRUPT.with(|flag| flag.set(true));
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| p.web_restore(
            [42; 32],
            &receipt,
            &c,
            || Ok(())
        )))
        .is_err()
    );
    drop(lock);
    let lock = f.lock()?;
    let p = f.player(&lock)?;
    p.prepare(&c)?;
    let live = p.root().join("game/save");
    assert_eq!(fs::read(live.join("slot1.sav"))?, b"old");
    p.web_restore([42; 32], &receipt, &c, || Ok(()))?;
    assert_eq!(fs::read(live.join("slot1.sav"))?, b"new");
    Ok(())
}

#[test]
fn web_save_collects_only_unclaimed_owned_rooms() -> Result<()> {
    let f = Fixture::new()?;
    let room = sharing::Room::new(&f.store)?;
    let root = f.store.path.join(".web-exchange");
    let foreign = root.join(Uuid::new_v4().to_string());
    private(&foreign)?;
    write(&foreign.join("other"), b"keep")?;
    room.retain();
    sharing::collect(&f.store, |_| Ok(false))?;
    assert_eq!(fs::read_dir(&root)?.count(), 2);
    drop(room);
    sharing::collect(&f.store, |_| Ok(false))?;
    assert_eq!(fs::read_dir(&root)?.count(), 1);
    assert_eq!(fs::read(foreign.join("other"))?, b"keep");
    Ok(())
}
