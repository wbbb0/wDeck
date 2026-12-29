//! Run against a disposable Btrfs fixture in a private mount namespace.
//! The parent harness owns the mounts and subvolumes. Only write a new receipt.
#![cfg(target_os = "linux")]

use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use wdeck_storage::{check_disjoint, Cancellation, RootIdentity};

fn fixture() -> PathBuf {
    PathBuf::from(std::env::var_os("WD_BTRFS_FIXTURE").expect("fixture root"))
}

#[test]
#[ignore = "run before remounting the same filesystem on another block device"]
fn record_btrfs_origin() -> anyhow::Result<()> {
    let root = fixture();
    let game = root.join("original/game");
    let origin = RootIdentity::capture(&game)?;
    origin.open_verified(&game)?;
    let receipt = std::fs::File::create_new(root.join("origin.json"))?;
    serde_json::to_writer(&receipt, &origin)?;
    receipt.sync_all()?;
    Ok(())
}

#[test]
#[ignore = "requires a Btrfs snapshot, a bind alias and a second filesystem"]
fn btrfs_origins_survive_remount_but_reject_replacements() -> anyhow::Result<()> {
    let fixture = fixture();
    let game = fixture.join("original/game");
    let alias = fixture.join("alias/game");
    let snapshot = fixture.join("snapshot/game");
    let other = fixture.join("other/game");
    let stored: RootIdentity =
        serde_json::from_slice(&std::fs::read(fixture.join("origin.json"))?)?;
    let current = stored.open_verified(&game)?;
    let bound = stored.open_verified(&alias)?;
    assert_eq!(current.identity()?, bound.identity()?);
    assert_ne!(current.mount_id()?, bound.mount_id()?);
    assert!(check_disjoint(
        &[alias.join("data")],
        std::slice::from_ref(&game),
        &Cancellation::default(),
    )
    .is_err());

    // A snapshot inherits the game's inode and creation time.
    let a = game.metadata()?;
    let b = snapshot.metadata()?;
    assert_eq!(a.ino(), b.ino());
    assert_eq!(a.created()?, b.created()?);
    assert_ne!(other.metadata()?.dev(), a.dev());
    for path in [snapshot, other, fixture.join("original/replacement")] {
        assert_ne!(RootIdentity::capture(&path)?, stored);
        assert!(stored.open_verified(&path).is_err());
    }
    assert!(RootIdentity::capture(&fixture.join("link/game")).is_err());
    Ok(())
}
