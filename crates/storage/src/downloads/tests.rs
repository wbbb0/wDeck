use super::*;
use crate::issue;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{symlink, FileExt};
use std::path::Path;
use tempfile::tempdir;

fn persisted<T: Serialize + serde::de::DeserializeOwned>(value: &T) -> Result<T> {
    Ok(serde_json::from_slice(&serde_json::to_vec(value)?)?)
}

fn ready(root: &Path) -> Result<Stage> {
    let destination = persisted(&Destination::select(root)?)?;
    let (stage, mut file) = destination.create(Uuid::new_v4(), 1)?;
    file.write_all(b"done")?;
    persisted(&stage)
}

fn part(stage: &Stage) -> PathBuf {
    stage.destination.path.join(STAGING).join(stage.name())
}

#[test]
fn fresh_creation_after_lost_registration_leaves_other_names_alone() -> Result<()> {
    let tmp = tempdir()?;
    let dest = Destination::select(tmp.path())?;
    let task = Uuid::new_v4();
    let (legacy, file) = dest.create(task, 7)?;
    drop(file);
    assert!(!serde_json::to_value(&legacy)?
        .as_object()
        .unwrap()
        .contains_key("nonce"));
    let (unrecorded, file) = dest.create_fresh(task, 7)?;
    drop(file);
    let private = tmp.path().join(STAGING);
    let other = private.join(retired(&legacy.name()));
    fs::write(&other, b"unrelated")?;
    let (stage, file) = dest.create_fresh(task, 7)?;
    assert_ne!(stage.name(), unrecorded.name());
    assert_ne!(stage.name(), legacy.name());
    assert_eq!((stage.task(), stage.attempt()), (task, 7));
    file.write_all_at(b"owned", 0)?;
    drop(file);
    let stage = persisted(&stage)?;
    assert_eq!(stage.bytes()?, 5);
    fs::rename(part(&stage), private.join(retired(&stage.name())))?;
    stage.discard()?;
    stage.discard()?;
    assert_eq!(unrecorded.bytes()?, 0);
    assert_eq!(persisted(&legacy)?.bytes()?, 0);
    assert_eq!(fs::read(&other)?, b"unrelated");
    Ok(())
}

#[test]
fn sealed_download_rechecks_the_original_handle_before_planning() -> Result<()> {
    let tmp = tempdir()?;
    let dest = Destination::select(tmp.path())?;
    let (stage, file) = dest.create_fresh(Uuid::new_v4(), 1)?;
    file.write_all_at(b"done", 0)?;
    assert_eq!(issue(&Seal::capture(&file, 3).unwrap_err()), Issue::Review);
    let seal = persisted(&Seal::capture(&file, 4)?)?;
    assert_eq!(
        issue(&stage.plan_sealed("file", &seal).unwrap_err()),
        Issue::Busy
    );
    drop(file);

    let other = ready(tmp.path())?;
    assert_eq!(
        issue(&other.plan_sealed("file", &seal).unwrap_err()),
        Issue::Review
    );
    let plan = persisted(&persisted(&stage)?.plan_sealed("file", &seal)?)?;
    fs::write(plan.path(), b"existing")?;
    assert_eq!(issue(&plan.publish().unwrap_err()), Issue::Conflict);
    let published = plan.replan("file")?.publish()?;
    assert_eq!(fs::read(published.verify()?)?, b"done");
    assert_eq!(fs::read(plan.path())?, b"existing");
    Ok(())
}

#[test]
fn seal_rejects_an_equal_length_rewrite_even_with_restored_mtime() -> Result<()> {
    let tmp = tempdir()?;
    let stage = ready(tmp.path())?;
    let writer = stage.open()?;
    let seal = Seal::capture(&writer, 4)?;
    let modified = writer.metadata()?.modified()?;
    drop(writer);
    let other = stage.open()?;
    other.write_all_at(b"fake", 0)?;
    other.set_modified(modified)?;
    drop(other);
    assert_eq!(
        issue(&stage.plan_sealed("changed", &seal).unwrap_err()),
        Issue::Review
    );
    assert!(!tmp.path().join("changed").exists());
    assert_eq!(fs::read(part(&stage))?, b"fake");
    Ok(())
}

#[test]
fn seal_can_be_captured_from_an_anonymous_worker_fixture() -> Result<()> {
    let file = tempfile::tempfile()?;
    file.write_all_at(b"end", 0)?;
    let seal = Seal::capture(&file, 3)?;
    assert_eq!(seal, persisted(&seal)?);
    Ok(())
}

#[test]
fn attempt_ownership_follows_all_file_clones() -> Result<()> {
    let tmp = tempdir()?;
    let dest = Destination::select(tmp.path())?;
    let task = Uuid::new_v4();
    let (stage, file) = dest.create(task, 1)?;
    let writer = file.try_clone()?;
    drop(file);
    assert_eq!(issue(&dest.create(task, 1).unwrap_err()), Issue::Conflict);
    assert_eq!(issue(&stage.open().unwrap_err()), Issue::Busy);
    assert_eq!(issue(&stage.discard().unwrap_err()), Issue::Busy);
    assert_eq!(issue(&stage.plan("file", 0).unwrap_err()), Issue::Busy);
    writer.write_all_at(b"end", 5)?;
    drop(writer);
    let (fresh, new_file) = dest.create(task, 2)?;
    drop(new_file);
    assert_eq!((stage.task(), stage.attempt()), (task, 1));
    assert_ne!(stage.name(), fresh.name());
    assert_eq!(stage.bytes()?, 8);
    let mut reopened = persisted(&stage)?.open()?;
    reopened.write_all_at(b"front", 0)?;
    let mut bytes = vec![];
    reopened.read_to_end(&mut bytes)?;
    assert_eq!(bytes, b"frontend");
    drop(reopened);
    stage.discard()?;
    assert!(!part(&stage).exists());
    assert_eq!(fresh.bytes()?, 0);
    fresh.discard()?;
    Ok(())
}

#[test]
fn pending_and_renamed_states_survive_interruption() -> Result<()> {
    let tmp = tempdir()?;
    let stage = ready(tmp.path())?;
    let plan = persisted(&stage.plan("file.zip", 4)?)?;
    assert_eq!(&stage, plan.stage());
    assert_eq!(plan.recover()?, Recovery::Pending);
    // Crash immediately after rename, before fsync of either directory.
    let (dir, room) = stage.dirs()?;
    room.rename_noreplace(&stage.name(), &dir, OsStr::new("file.zip"))?;
    // An O_PATH descriptor cannot be synced. Both failures must keep
    // publication uncertain until a fresh recovery can sync both names.
    let unsyncable = Dir::from_file(dir.probe_child(OsStr::new(STAGING))?)?;
    assert_eq!(
        issue(&plan.finish(&unsyncable, &room).unwrap_err()),
        Issue::Review
    );
    assert_eq!(
        issue(&plan.finish(&dir, &unsyncable).unwrap_err()),
        Issue::Review
    );
    let Recovery::Published(published) = plan.recover()? else {
        panic!()
    };
    let receipt = persisted(&published)?;
    assert_eq!(plan.recover()?, Recovery::Published(receipt.clone()));
    assert!(plan.publish().is_err());
    fs::remove_dir(tmp.path().join(STAGING))?;
    assert_eq!(receipt.verify()?, plan.path());
    assert_eq!(fs::read(receipt.path())?, b"done");
    fs::rename(receipt.path(), tmp.path().join("elsewhere"))?;
    assert_eq!(issue(&receipt.verify().unwrap_err()), Issue::SourceChanged);
    fs::write(receipt.path(), b"done")?;
    assert_eq!(issue(&receipt.verify().unwrap_err()), Issue::SourceChanged);
    Ok(())
}

#[test]
fn interrupted_cleanup_retries_only_inside_the_original_private_directory() -> Result<()> {
    let tmp = tempdir()?;
    let stage = ready(tmp.path())?;
    let private = tmp.path().join(STAGING);
    let trash = private.join(retired(&stage.name()));
    fs::rename(part(&stage), &trash)?;
    persisted(&stage)?.discard()?;
    assert!(!trash.exists());
    persisted(&stage)?.discard()?;
    fs::write(&trash, b"other")?;
    assert_eq!(issue(&stage.discard().unwrap_err()), Issue::Review);
    assert_eq!(fs::read(&trash)?, b"other");
    fs::rename(&private, tmp.path().join("original"))?;
    assert_eq!(issue(&stage.discard().unwrap_err()), Issue::Review);
    fs::create_dir(&private)?;
    assert!(stage.discard().is_err());
    Ok(())
}

#[test]
fn conflict_replans_without_touching_occupants_or_following_links() -> Result<()> {
    let tmp = tempdir()?;
    let stage = ready(tmp.path())?;
    let name = "资源包.zip";
    let initial = stage.plan(name, 4)?;
    fs::write(initial.path(), b"other")?;
    assert_eq!(issue(&initial.publish().unwrap_err()), Issue::Conflict);
    assert_eq!(initial.recover()?, Recovery::Pending);
    let second = initial.replan(name)?;
    assert_eq!(second.path(), tmp.path().join("资源包 (2).zip"));
    symlink("absent", second.path())?;
    assert_eq!(issue(&second.publish().unwrap_err()), Issue::Conflict);
    let plan = persisted(&second.replan(name)?)?;
    assert_eq!(plan.path(), tmp.path().join("资源包 (3).zip"));
    let receipt = plan.publish()?;
    assert_eq!(fs::read(receipt.verify()?)?, b"done");
    assert_eq!(fs::read(initial.path())?, b"other");
    assert!(second.path().is_symlink());
    assert_eq!(plan.recover()?, Recovery::Published(receipt));
    Ok(())
}

#[test]
fn untrusted_suggestions_are_single_portable_components() -> Result<()> {
    for name in [
        "",
        ".",
        "..",
        " ../../ ",
        "/etc/passwd",
        ".bashrc",
        "NUL.zip",
        "x\0foo\n",
        "CON",
        "x\u{202e}exe",
        "A\u{030A}??.zip",
        r"C:\tmp\foo.exe",
        "name. ",
        &"文".repeat(4096),
    ] {
        let safe = safe_name(name);
        assert!(!safe.starts_with('.'));
        assert_eq!(safe_name(&safe), safe);
        crate::names::component_key(&safe)?;
    }
    assert_eq!(safe_name("../dir/file.zip"), "file.zip");
    let tmp = tempdir()?;
    let stage = ready(tmp.path())?;
    let long = format!("{}.zip", "字".repeat(256));
    let first = stage.plan(&long, 4)?;
    fs::write(first.path(), b"other")?;
    let second = stage.plan(&long, 4)?;
    assert!(second.name.len() <= 255 && second.name.ends_with(" (2).zip"));
    assert_eq!(fs::read(second.publish()?.verify()?)?, b"done");
    Ok(())
}

#[test]
fn replacement_link_and_second_hard_link_block_writes_and_cleanup() -> Result<()> {
    let tmp = tempdir()?;
    let stage = ready(tmp.path())?;
    let path = part(&stage);
    let original = tmp.path().join("saved");
    fs::rename(&path, &original)?;
    for kind in 0..3 {
        match kind {
            0 => symlink(&original, &path)?,
            1 => fs::hard_link(&original, &path)?,
            _ => fs::write(&path, b"fake")?,
        }
        assert_eq!(issue(&stage.open().unwrap_err()), Issue::Review);
        assert_eq!(issue(&stage.discard().unwrap_err()), Issue::Review);
        assert!(path.exists());
        fs::remove_file(&path)?;
    }
    assert_eq!(fs::read(original)?, b"done");
    Ok(())
}

#[test]
fn changed_or_missing_part_is_never_mistaken_for_completed_file() -> Result<()> {
    let tmp = tempdir()?;
    let stage = ready(tmp.path())?;
    assert_eq!(issue(&stage.plan("name", 3).unwrap_err()), Issue::Review);
    let plan = stage.plan("name", 4)?;
    let before = fs::metadata(part(&stage))?.modified()?;
    let file = stage.open()?;
    file.write_all_at(b"fake", 0)?;
    file.set_modified(before)?;
    drop(file);
    assert_eq!(issue(&plan.publish().unwrap_err()), Issue::Review);
    assert_eq!(issue(&plan.replan("name").unwrap_err()), Issue::Review);
    assert_eq!(issue(&plan.recover().unwrap_err()), Issue::Review);
    assert!(!plan.path().exists());
    fs::remove_file(part(&stage))?;
    assert_eq!(issue(&plan.recover().unwrap_err()), Issue::Review);
    fs::write(plan.path(), b"fake")?;
    assert_eq!(issue(&plan.recover().unwrap_err()), Issue::Review);
    assert_eq!(fs::read(plan.path())?, b"fake");
    Ok(())
}

#[test]
fn offline_then_replaced_directory_stays_untouched_until_original_returns() -> Result<()> {
    let tmp = tempdir()?;
    let mount = tmp.path().join("mount");
    let old = tmp.path().join("old");
    fs::create_dir(&mount)?;
    let stage = ready(&mount)?;
    let plan = stage.plan("name", 4)?;
    fs::rename(&mount, &old)?;
    assert_eq!(
        issue(&stage.discard().unwrap_err()),
        Issue::SourceUnavailable
    );
    fs::create_dir(&mount)?;
    assert_eq!(issue(&stage.open().unwrap_err()), Issue::SourceChanged);
    assert_eq!(issue(&plan.recover().unwrap_err()), Issue::SourceChanged);
    assert_eq!(issue(&plan.publish().unwrap_err()), Issue::SourceChanged);
    assert!(mount.read_dir()?.next().is_none());
    fs::remove_dir(&mount)?;
    symlink(&old, &mount)?;
    assert!(Destination::select(&mount).is_err());
    assert!(stage.discard().is_err());
    fs::remove_file(&mount)?;
    fs::rename(&old, &mount)?;
    assert_eq!(plan.recover()?, Recovery::Pending);
    stage.discard()?;
    Ok(())
}

#[test]
fn symlinks_cannot_redirect_lazy_creation_or_private_staging() -> Result<()> {
    let tmp = tempdir()?;
    let home = tmp.path();
    let external = tempdir()?;
    let suggested = Destination::suggestion(home, &home.join("config"))?;
    symlink(external.path(), home.join("Downloads"))?;
    assert!(suggested.create(Uuid::new_v4(), 1).is_err());
    let existing = Destination::select(home)?;
    symlink(external.path(), home.join(STAGING))?;
    assert!(existing.create(Uuid::new_v4(), 1).is_err());
    assert!(external.path().read_dir()?.next().is_none());
    Ok(())
}

#[test]
#[ignore = "run in a private mount namespace with CAP_SYS_ADMIN"]
fn different_volume_at_same_path_and_full_device() -> Result<()> {
    let tmp = tempdir()?;
    let root = tmp.path().join("media");
    fs::create_dir(&root)?;
    let stage = ready(&root)?;
    let mount = |path: &Path| -> Result<()> {
        assert!(std::process::Command::new("mount")
            .args(["-t", "tmpfs", "-o", "size=4k,mode=700", "tmpfs"])
            .arg(path)
            .status()?
            .success());
        Ok(())
    };
    let unmount = |path: &Path| -> Result<()> {
        assert!(std::process::Command::new("umount")
            .arg(path)
            .status()?
            .success());
        Ok(())
    };
    mount(&root)?;
    assert_eq!(issue(&stage.open().unwrap_err()), Issue::SourceChanged);
    assert_eq!(issue(&stage.discard().unwrap_err()), Issue::SourceChanged);
    let fresh = Destination::select(&root)?;
    fs::write(root.join("fill"), [0; 4096])?;
    assert_eq!(
        issue(&fresh.create(Uuid::new_v4(), 2).unwrap_err()),
        Issue::NoSpace
    );
    unmount(&root)?;
    mount(&root.join(STAGING))?;
    assert_eq!(issue(&stage.open().unwrap_err()), Issue::Review);
    unmount(&root.join(STAGING))?;
    assert_eq!(stage.bytes()?, 4);
    stage.discard()?;
    Ok(())
}
