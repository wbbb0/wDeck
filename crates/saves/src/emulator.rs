//! Banana stores committed saves under the per-install XDG data bind.
//! Keep an explicit allowlist. Neither temporary transactions (e.g. *.work)
//! nor shader, tool and game data may enter a save snapshot or restoration.
use crate::{fail, Result, SaveBase, SaveCandidate, SaveIssue, SaveSelection};
use std::{ffi::OsStr, io, os::unix::fs::MetadataExt, path::Path};
use uuid::Uuid;
use wdeck_storage::fs::Dir;

pub(super) fn ensure_private(path: &Path, install: Uuid) -> Result<Dir> {
    let data = path
        .ancestors()
        .nth(3)
        .filter(|data| {
            data.join("emulation")
                .join(install.to_string())
                .join("banana")
                == path
        })
        .ok_or_else(|| fail(SaveIssue::UnsafePath, "invalid emulator save directory"))?;
    let mut dir = Dir::open(data)?;
    dir.check_private()?;
    for component in ["emulation", &install.to_string(), "banana"] {
        dir = dir.ensure_child(OsStr::new(component), 0o700)?;
        dir.check_private()?;
    }
    Ok(dir)
}

pub(super) fn valid(parts: &[&str]) -> bool {
    let Some(name) = parts.first() else {
        return false;
    };
    let stem = match name.strip_suffix(".size") {
        Some(name) if parts.len() == 1 => name,
        Some(_) => return false,
        None => name,
    };
    matches!(stem, "save" | "save_device")
        || stem
            .strip_prefix("save_user_")
            .is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
}

pub(super) fn discover(root: &Path) -> Result<Vec<SaveCandidate>> {
    let dir = match Dir::open(root) {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    dir.check_private()?;
    let mut saves = Vec::new();
    for entry in dir.entries(1024)? {
        let Some(name) = entry.to_str().filter(|name| valid(&[name])) else {
            continue;
        };
        if name.ends_with(".size") {
            let file = dir.read(&entry)?;
            let meta = file.metadata()?;
            if !meta.is_file() || meta.nlink() != 1 {
                return Err(fail(
                    SaveIssue::UnsafePath,
                    "invalid emulator save size file",
                ));
            }
        } else {
            dir.child(&entry)?;
        }
        saves.push(SaveCandidate {
            selection: SaveSelection {
                base: SaveBase::Emulator,
                relative: entry.into(),
            },
            recommended: true,
        });
    }
    saves.sort_by(|a, b| a.selection.cmp(&b.selection));
    Ok(saves)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cancellation, SaveRoots, SaveStore, SnapshotKind};
    use std::{fs, os::unix::fs::PermissionsExt};

    #[test]
    fn save_names_include_committed_companions_only() {
        assert!(valid(&["save", "slot", "savegame"]));
        assert!(valid(&["save_device.size"]));
        assert!(valid(&["save_user_00112233445566778899AABBCCDDEEFF.size"]));
        for name in [
            "save_user_0",
            "save_user_bad.size",
            "save_device.work",
            "save.size.tmp",
            "shader",
            "tmp",
            "save.bak",
            "save.work",
        ] {
            assert!(!valid(&[name]));
        }
        assert!(!valid(&["save.size", "contents"]));
    }

    #[test]
    fn private_saves_are_locked_restorable_and_never_discovered_in_the_rom_tree() -> Result<()> {
        let data = tempfile::tempdir()?;
        fs::set_permissions(data.path(), fs::Permissions::from_mode(0o700))?;
        let store = SaveStore::open(&data.path().join("snapshots"))?;
        let game = data.path().join("game");
        fs::create_dir_all(game.join("save"))?;
        fs::write(game.join("save/unrelated.sav"), b"private")?;
        let id = Uuid::new_v4();
        let root = data
            .path()
            .join("emulation")
            .join(id.to_string())
            .join("banana");
        let paths = SaveRoots {
            game,
            entry_dir: None,
            prefix: None,
            emulator: Some(root.clone()),
        };
        let guard = store.lock_for(id, &paths, None)?;
        assert!(store.discover_guarded(&guard, &paths)?.is_empty());
        assert!(store.lock_for(id, &paths, None).is_err());
        fs::create_dir(root.join("save"))?;
        fs::create_dir(root.join("save.work"))?;
        fs::write(root.join("save/first"), b"before")?;
        fs::write(root.join("save.work/incomplete"), b"unfinished")?;
        fs::write(root.join("save.size"), b"size")?;
        fs::write(root.join("other.sav"), b"ignore")?;
        let candidates = store.discover_guarded(&guard, &paths)?;
        assert_eq!(candidates.len(), 2);
        let selected: Vec<_> = candidates.into_iter().map(|c| c.selection).collect();
        let cancel = Cancellation::default();
        let snap = |selection: &[SaveSelection]| {
            store.snapshot(&guard, &paths, selection, SnapshotKind::Manual, 3, &cancel)
        };
        let backup = snap(&selected)?;
        assert_eq!(backup.files, 2);
        for (base, relative) in [
            (SaveBase::Game, "save"),
            (SaveBase::Emulator, "save.work"),
            (SaveBase::Emulator, "other.sav"),
        ] {
            assert!(snap(&[SaveSelection {
                base,
                relative: relative.into()
            }])
            .is_err());
        }
        fs::write(root.join("save/first"), b"after")?;
        store.restore(&guard, &paths, backup.id, &cancel)?;
        assert_eq!(fs::read(root.join("save/first"))?, b"before");
        assert_eq!(fs::read(paths.game.join("save/unrelated.sav"))?, b"private");
        assert_eq!(fs::read(root.join("save.work/incomplete"))?, b"unfinished");
        fs::rename(&root, root.with_extension("old"))?;
        fs::create_dir(&root)?;
        assert!(store.discover_guarded(&guard, &paths).is_err());
        assert!(snap(&selected).is_err());
        Ok(())
    }
}
