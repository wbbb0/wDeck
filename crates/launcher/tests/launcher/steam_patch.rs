use super::{binary_info, manifest};
use std::{
    fs,
    os::unix::fs::{symlink, MetadataExt},
    path::{Path, PathBuf},
};
use wdeck_launcher::{discover_steam, LauncherError, SteamInstallState, SteamPatchTarget};

struct Library {
    _tree: tempfile::TempDir,
    root: PathBuf,
    disk: PathBuf,
    game: PathBuf,
    acf: PathBuf,
}

impl Library {
    fn new() -> Self {
        let tree = tempfile::tempdir().unwrap();
        let root = tree.path().join("Steam");
        let disk = tree.path().join("Second disk");
        let game = disk.join("steamapps/common/游戏");
        let acf = disk.join("steamapps/appmanifest_42.acf");
        fs::create_dir_all(root.join("appcache")).unwrap();
        fs::create_dir_all(root.join("steamapps")).unwrap();
        fs::write(
            root.join("appcache/appinfo.vdf"),
            binary_info(&[(42, "Game", "Test")]),
        )
        .unwrap();
        manifest(&disk, 42, "游戏", 4, 123);
        let lib = Self {
            _tree: tree,
            root,
            disk,
            game,
            acf,
        };
        lib.index(&lib.disk);
        lib
    }

    fn index(&self, disk: &Path) {
        let index = format!(
            r#""libraryfolders" {{ "0" {{ "path" "{}" }} "1" {{ "path" "{}" "apps" {{ "42" "1" }} }} }}"#,
            self.root.display(),
            disk.display()
        );
        fs::write(self.root.join("steamapps/libraryfolders.vdf"), index).unwrap();
    }

    fn capture(&self) -> wdeck_launcher::Result<SteamPatchTarget> {
        SteamPatchTarget::capture(&self.root, "42", &self.game)
    }
}

#[test]
fn selected_install_is_read_only_and_rechecks_the_same_directory() {
    let lib = Library::new();
    manifest(&lib.root, 7, "Tool", 8196, 1);
    let original = fs::read(&lib.acf).unwrap();
    let target = lib.capture().unwrap();
    assert_eq!(target.app_id(), 42);
    assert_eq!(target.build_id(), "123");
    assert_eq!(target.path(), lib.game);
    assert_eq!(target.library(), lib.disk);
    for _ in 0..3 {
        let dir = target.revalidate(&lib.root).unwrap();
        assert_eq!(
            dir.metadata().unwrap().ino(),
            fs::metadata(&lib.game).unwrap().ino()
        );
    }
    assert!(fs::read_dir(&lib.game).unwrap().next().is_none());
    assert_eq!(fs::read(&lib.acf).unwrap(), original);
    assert!(
        SteamPatchTarget::capture(&lib.root, "42", &lib.root.join("steamapps/common/Tool"))
            .is_err()
    );
    assert!(SteamPatchTarget::capture(&lib.root, "7", &lib.game).is_err());
    assert!(target.revalidate(&lib.disk).is_err());
}

#[test]
fn ready_is_insufficient_for_running_updating_and_unknown_states() {
    use LauncherError::{SteamActiveGame, SteamActivityUnknown, SteamBusy};
    let lib = Library::new();
    let target = lib.capture().unwrap();
    for (flags, expected) in [
        (8196, SteamActiveGame),
        (6, SteamBusy),
        (1028, SteamBusy),
        (4 | 8_388_608, SteamBusy),
        (4 | 64, SteamActivityUnknown),
        (4 | 0x8000_0000, SteamActivityUnknown),
        (0, SteamActivityUnknown),
        (1, SteamActivityUnknown),
        (12, SteamActivityUnknown),
    ] {
        manifest(&lib.disk, 42, "游戏", flags, 123);
        if flags == 8196 {
            let catalogue = discover_steam(&lib.root).unwrap();
            assert_eq!(
                catalogue.games[0].installations[0].state,
                SteamInstallState::Ready
            );
        }
        assert_eq!(target.revalidate(&lib.root).unwrap_err(), expected);
    }
    manifest(&lib.disk, 42, "游戏", 4, 123);
    let other_download = lib.root.join("steamapps/downloading/7");
    fs::create_dir_all(&other_download).unwrap();
    let target = lib.capture().unwrap();
    fs::create_dir(lib.root.join("steamapps/downloading/42")).unwrap();
    assert_eq!(target.revalidate(&lib.root).unwrap_err(), SteamBusy);
}

#[test]
fn raw_manifests_reject_duplicate_shared_and_nested_installs_even_for_non_games() {
    let lib = Library::new();
    let target = lib.capture().unwrap();
    manifest(&lib.root, 42, "Other", 4, 123);
    assert!(target.revalidate(&lib.root).is_err());
    assert!(
        SteamPatchTarget::capture(&lib.root, "42", &lib.root.join("steamapps/common/Other"))
            .is_err()
    );
    manifest(&lib.root, 42, "Other", 1, 7);
    assert_eq!(
        discover_steam(&lib.root).unwrap().games[0]
            .installations
            .len(),
        1
    );
    assert!(target.revalidate(&lib.root).is_err());
    fs::remove_file(lib.root.join("steamapps/appmanifest_42.acf")).unwrap();
    manifest(&lib.disk, 100, "游戏", 4, 1);
    assert!(lib.capture().is_err());
    manifest(&lib.disk, 100, "游戏/sub", 4, 1);
    assert!(lib.capture().is_err());
    fs::remove_file(lib.disk.join("steamapps/appmanifest_100.acf")).unwrap();
    fs::write(
        lib.root.join("appcache/appinfo.vdf"),
        binary_info(&[(42, "Game", "Test"), (7, "Game", "Other")]),
    )
    .unwrap();
    let nested = lib.game.join("nested");
    manifest(&nested, 7, "Other", 4, 1);
    fs::write(
        lib.root.join("steamapps/libraryfolders.vdf"),
        format!(
            r#""libraryfolders" {{ "1" "{}" "2" "{}" }}"#,
            lib.disk.display(),
            nested.display()
        ),
    )
    .unwrap();
    assert!(lib.capture().is_err());
    assert!(
        SteamPatchTarget::capture(&lib.root, "7", &nested.join("steamapps/common/Other")).is_err()
    );
}

#[test]
fn index_root_aliases_are_rejected_before_catalogue_deduplication() {
    let lib = Library::new();
    let alias = lib.disk.with_file_name("alias");
    symlink(&lib.disk, &alias).unwrap();
    lib.index(&alias);
    assert_eq!(
        discover_steam(&lib.root).unwrap().games[0].installations[0].path,
        lib.game
    );
    assert!(lib.capture().is_err());
    lib.index(&lib.disk);
    fs::write(
        lib.root.join("steamapps/libraryfolders.vdf"),
        format!(
            r#""libraryfolders" {{ "0" "{}" "1" "{}" "2" "{}" }}"#,
            lib.root.display(),
            lib.disk.display(),
            alias.display()
        ),
    )
    .unwrap();
    assert!(lib.capture().is_err());
}

#[test]
fn links_at_each_component_and_manifest_hardlinks_fail_closed() {
    for component in [
        "",
        "steamapps",
        "steamapps/common",
        "steamapps/common/游戏",
        "steamapps/appmanifest_42.acf",
    ] {
        let lib = Library::new();
        let target = lib.capture().unwrap();
        let path = if component.is_empty() {
            lib.disk.clone()
        } else {
            lib.disk.join(component)
        };
        let moved = path.with_file_name("original");
        fs::rename(&path, &moved).unwrap();
        symlink(&moved, &path).unwrap();
        assert!(target.revalidate(&lib.root).is_err(), "{component}");
        assert!(lib.capture().is_err(), "{component}");
    }
    let lib = Library::new();
    fs::hard_link(&lib.acf, lib.disk.join("second")).unwrap();
    assert!(lib.capture().is_err());
}

#[test]
fn replacements_invalidate_evidence_even_when_paths_and_bytes_are_unchanged() {
    for replace in ["manifest", "game", "disk", "root", "build"] {
        let lib = Library::new();
        let target = lib.capture().unwrap();
        match replace {
            "manifest" => {
                let copy = lib.disk.join("new.acf");
                fs::copy(&lib.acf, &copy).unwrap();
                fs::rename(copy, &lib.acf).unwrap();
            }
            "game" => {
                fs::rename(&lib.game, lib.game.with_file_name("old")).unwrap();
                fs::create_dir(&lib.game).unwrap();
            }
            "build" => manifest(&lib.disk, 42, "游戏", 4, 124),
            _ => {
                let root = if replace == "disk" {
                    &lib.disk
                } else {
                    &lib.root
                };
                let old = root.with_file_name("old");
                fs::rename(root, &old).unwrap();
                fs::create_dir(root).unwrap();
                for entry in fs::read_dir(&old).unwrap() {
                    let entry = entry.unwrap();
                    fs::rename(entry.path(), root.join(entry.file_name())).unwrap();
                }
            }
        }
        lib.capture().unwrap();
        assert!(target.revalidate(&lib.root).is_err(), "{replace}");
    }
}

#[test]
fn partial_catalogues_invalid_builds_and_non_games_cannot_authorize_patching() {
    let lib = Library::new();
    let original = fs::read_to_string(&lib.acf).unwrap();
    for invalid in [
        original.replace("123", ""),
        original.replace("123", "0"),
        original.replace("123", "unknown"),
        original.replace("42", "99"),
        original.replace("游戏", "游戏/."),
        original.replace("游戏", "../escape"),
    ] {
        fs::write(&lib.acf, invalid).unwrap();
        assert!(lib.capture().is_err());
    }
    fs::write(&lib.acf, original).unwrap();
    let cache = lib.root.join("appcache/appinfo.vdf");
    fs::write(&cache, binary_info(&[(42, "Tool", "Test")])).unwrap();
    assert!(lib.capture().is_err());
    fs::write(&cache, binary_info(&[(42, "Demo", "Test")])).unwrap();
    lib.capture().unwrap();
    manifest(&lib.root, 7, "Missing", 4, 1);
    fs::remove_dir(lib.root.join("steamapps/common/Missing")).unwrap();
    assert!(lib.capture().is_err());
    let broken = lib.root.join("steamapps/appmanifest_7.acf");
    fs::write(&broken, "truncated").unwrap();
    assert!(lib.capture().is_err());
    fs::remove_file(broken).unwrap();
    fs::write(
        lib.root.join("steamapps/libraryfolders.vdf"),
        format!(
            r#""libraryfolders" {{ "1" "{}" "2" "{}" }}"#,
            lib.disk.display(),
            lib.root.join("missing").display()
        ),
    )
    .unwrap();
    assert!(lib.capture().is_err());
}

#[test]
fn primary_install_uses_legacy_index_but_never_a_linked_or_broken_override() {
    let lib = Library::new();
    let root = &lib.root;
    manifest(root, 42, "Primary", 4, 7);
    let game = root.join("steamapps/common/Primary");
    let index = root.join("steamapps/libraryfolders.vdf");
    let legacy = root.join("config/libraryfolders.vdf");
    fs::create_dir(root.join("config")).unwrap();
    fs::write(
        &legacy,
        format!(r#""libraryfolders" {{ "0" "{}" }}"#, root.display()),
    )
    .unwrap();
    fs::remove_file(&index).unwrap();
    let target = SteamPatchTarget::capture(root, "42", &game).unwrap();
    target.revalidate(root).unwrap();
    symlink(&legacy, &index).unwrap();
    assert!(target.revalidate(root).is_err());
    fs::remove_file(&index).unwrap();
    fs::write(&index, "truncated").unwrap();
    assert!(target.revalidate(root).is_err());
}

#[test]
fn contradictory_index_and_equivalent_install_aliases_block_selection() {
    let lib = Library::new();
    let alias = lib.game.with_file_name("other");
    symlink(&lib.game, &alias).unwrap();
    fs::write(
        lib.disk.join("steamapps/appmanifest_7.acf"),
        r#""AppState" { "appid" "7" "StateFlags" "4" "installdir" "other" "buildid" "1" }"#,
    )
    .unwrap();
    assert!(lib.capture().is_err());
    fs::remove_file(lib.disk.join("steamapps/appmanifest_7.acf")).unwrap();
    lib.capture().unwrap();
    fs::write(
        lib.root.join("steamapps/libraryfolders.vdf"),
        format!(
            r#""libraryfolders" {{ "0" {{ "path" "{}" "apps" {{ "42" "1" }} }} "1" "{}" }}"#,
            lib.root.display(),
            lib.disk.display()
        ),
    )
    .unwrap();
    assert!(lib.capture().is_err());
}

#[test]
fn unchanged_appinfo_does_not_rescan_thousands_of_unrelated_records() {
    use std::cell::Cell;
    let lib = Library::new();
    let cache = lib.root.join("appcache/appinfo.vdf");
    let mut apps: Vec<_> = (100..4100).map(|id| (id, "Game", "Other")).collect();
    apps.push((42, "Game", "Test"));
    fs::write(&cache, binary_info(&apps)).unwrap();
    let target = lib.capture().unwrap();
    let checks = Cell::new(0usize);
    target
        .revalidate_cancellable(&lib.root, &|| {
            checks.set(checks.get() + 1);
            false
        })
        .unwrap();
    // The parser checks cancellation before each record. Revalidation should
    // only walk mounts, manifests and the few observed classification files.
    assert!(checks.get() < apps.len());
    fs::write(&cache, binary_info(&[(42, "Tool", "Test")])).unwrap();
    assert!(target.revalidate(&lib.root).is_err());
}

// The monolithic reader checks cancellation with its own file still open.
// Change the fixture at that boundary, without sleeps or a racing thread.
fn reading_appinfo(lib: &Library) -> bool {
    let cache = lib.root.join("appcache/appinfo.vdf");
    fs::read_dir("/proc/self/fd")
        .unwrap()
        .flatten()
        .any(|entry| fs::read_link(entry.path()).is_ok_and(|path| path == cache))
}

#[test]
fn rechecks_open_appinfo_after_atomic_game_to_tool_replacement() {
    use std::cell::Cell;

    let lib = Library::new();
    let target = lib.capture().unwrap();
    let replacement = lib.root.join("tool.vdf");
    fs::write(&replacement, binary_info(&[(42, "Tool", "Test")])).unwrap();
    let changed = Cell::new(false);
    let result = target.revalidate_cancellable(&lib.root, &|| {
        if !changed.get() && reading_appinfo(&lib) {
            fs::rename(&replacement, lib.root.join("appcache/appinfo.vdf")).unwrap();
            changed.set(true);
        }
        false
    });
    assert!(changed.get());
    assert!(lib.capture().is_err());
    assert_eq!(result.unwrap_err(), LauncherError::SteamLibraryChanged);
}

#[test]
fn rechecks_missing_and_unclassified_shards_used_for_appinfo_fallback() {
    use std::cell::Cell;

    // AppID 42 maps to shard 5c. A non-game summary needs no payload.
    let mut tool = Vec::new();
    for word in [
        0x0756442a_u32,
        1,
        0x5c,
        256,
        1,
        57,
        0,
        0,
        0,
        0,
        0,
        42,
        0,
        0,
        41,
    ] {
        tool.extend_from_slice(&word.to_le_bytes());
    }
    tool.extend_from_slice(&[0; 37]);
    tool.extend_from_slice(&2_u32.to_le_bytes());
    for state in ["no directory", "missing", "unclassified"] {
        let lib = Library::new();
        let dir = lib.root.join("appcache/appinfo");
        let shard = dir.join("appinfo_5c.vdf");
        if state != "no directory" {
            fs::create_dir(&dir).unwrap();
        }
        if state == "unclassified" {
            fs::write(&shard, b"no summary").unwrap();
        }
        let replacement = lib.root.join("tool.vdf");
        fs::write(&replacement, &tool).unwrap();
        let target = lib.capture().unwrap();
        let changed = Cell::new(false);
        let result = target.revalidate_cancellable(&lib.root, &|| {
            if !changed.get() && reading_appinfo(&lib) {
                fs::create_dir_all(&dir).unwrap();
                fs::rename(&replacement, &shard).unwrap();
                changed.set(true);
            }
            false
        });
        assert!(changed.get(), "{state}");
        assert!(discover_steam(&lib.root).unwrap().games.is_empty());
        assert_eq!(
            result.unwrap_err(),
            LauncherError::SteamLibraryChanged,
            "{state}"
        );
    }
}

#[test]
fn rechecks_common_existing_and_absent_installations_after_appinfo() {
    use std::cell::Cell;
    for change in ["existing", "absent", "common"] {
        let lib = Library::new();
        let common = lib.root.join("steamapps/common");
        let other = common.join("Other");
        let absent = change == "absent";
        manifest(&lib.root, 7, "Other", if absent { 1 } else { 4 }, 123);
        if absent {
            fs::remove_dir(&other).unwrap();
        }
        let target = lib.capture().unwrap();
        let changed = Cell::new(false);
        let result = target.revalidate_cancellable(&lib.root, &|| {
            if !changed.get() && reading_appinfo(&lib) {
                changed.set(true);
                if change == "common" {
                    let moved = lib.root.join("saved");
                    fs::rename(&common, &moved).unwrap();
                    symlink(moved, &common).unwrap();
                } else {
                    if !absent {
                        fs::remove_dir(&other).unwrap();
                    }
                    symlink(&lib.game, &other).unwrap();
                }
            }
            false
        });
        assert!(changed.get(), "{change}");
        assert_eq!(
            result.unwrap_err(),
            LauncherError::SteamLibraryChanged,
            "{change}"
        );
    }
}

#[test]
fn cancelled_scans_and_oversized_appinfo_never_grant_a_handle() {
    let lib = Library::new();
    let target = lib.capture().unwrap();
    assert!(SteamPatchTarget::capture_cancellable(&lib.root, "42", &lib.game, &|| true).is_err());
    assert!(target
        .revalidate_cancellable(&lib.root, &|| reading_appinfo(&lib))
        .is_err());
    target.revalidate(&lib.root).unwrap();
    let cache = lib.root.join("appcache/appinfo.vdf");
    fs::OpenOptions::new()
        .write(true)
        .open(cache)
        .unwrap()
        .set_len(96 * 1024 * 1024 + 1)
        .unwrap();
    assert!(target.revalidate(&lib.root).is_err());
}

#[test]
#[ignore = "run under unshare --mount --propagation private with bind mount permission"]
fn bind_mount_nested_libraries_and_mid_scan_remounts() {
    use std::{cell::Cell, process::Command};
    assert_ne!(
        fs::read_link("/proc/self/ns/mnt").unwrap(),
        fs::read_link("/proc/1/ns/mnt").unwrap()
    );
    let table = fs::read("/proc/self/mountinfo").unwrap();
    assert!(!table
        .split(|&b| b == b' ')
        .any(|field| field.starts_with(b"shared:")));
    let bind = |source: &Path, at: &Path| {
        assert!(Command::new("mount")
            .args(["-n", "--bind"])
            .arg(source)
            .arg(at)
            .status()
            .unwrap()
            .success());
    };
    let unmount = |at: &Path| {
        assert!(Command::new("umount")
            .arg("-n")
            .arg(at)
            .status()
            .unwrap()
            .success());
    };
    let lib = Library::new();
    let other = lib.root.join("steamapps/common/Other");
    manifest(&lib.root, 7, "Other", 4, 123);
    fs::write(
        lib.root.join("appcache/appinfo.vdf"),
        binary_info(&[(42, "Game", "Test"), (7, "Game", "Other")]),
    )
    .unwrap();
    let select_other = || SteamPatchTarget::capture(&lib.root, "7", &other);
    let target = lib.capture().unwrap();
    select_other().unwrap();
    for path in [
        &other,
        &lib.root.join("steamapps/common"),
        &lib.root,
        &lib.acf,
    ] {
        let changed = Cell::new(false);
        let result = target.revalidate_cancellable(&lib.root, &|| {
            if !changed.get() && reading_appinfo(&lib) {
                changed.set(true);
                bind(path, path);
            }
            false
        });
        assert!(changed.get());
        unmount(path);
        assert!(result.is_err(), "{}", path.display());
        target.revalidate(&lib.root).unwrap();
    }

    // The bind mount uses the same device and a different inode. Neither
    // namespace path is a prefix of the other game's directory.
    let nested = other.join("nested library");
    manifest(&nested, 42, "游戏", 4, 123);
    bind(&nested, &lib.disk);
    let outer = select_other();
    let inner = lib.capture();
    unmount(&lib.disk);
    assert_eq!(outer.unwrap_err(), LauncherError::SteamLibraryChanged);
    assert_eq!(inner.unwrap_err(), LauncherError::SteamLibraryChanged);
    let unrelated = lib.root.join("unrelated library");
    fs::rename(&nested, &unrelated).unwrap();
    bind(&unrelated, &lib.disk);
    lib.capture().unwrap();
    select_other().unwrap();
    unmount(&lib.disk);
}
