use super::*;
use image::{ImageFormat, Rgb, RgbImage};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use tempfile::TempDir;

fn fixture() -> Result<(TempDir, Library, PathBuf)> {
    let temp = TempDir::new()?;
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700))?;
    let source = temp.path().join("capture.png");
    RgbImage::from_pixel(7, 11, Rgb([5, 45, 128])).save(&source)?;
    let store = Library::new(temp.path().join("Pictures/wDeck"), temp.path().to_owned());
    Ok((temp, store, source))
}

fn sample() -> Shot {
    Shot {
        captured_ms: 1_700_000_000_123,
        game: Some(Game {
            title: "游戏 <李> & \"abc\"".into(),
            platform: Some("Steam".into()),
            game_id: Some("42".into()),
            installation: Some(Uuid::new_v4()),
        }),
    }
}

#[test]
fn capture_pair_metadata_colour_and_drop() -> Result<()> {
    let (_temp, store, png) = fixture()?;
    let cancel = Cancellation::default();
    let shot = sample();
    for format in [Format::Png, Format::Jpeg(1), Format::Jpeg(100)] {
        let prepared = store.prepare(&png, shot.clone(), format, &cancel)?;
        assert!(store
            .scan(&cancel)?
            .iter()
            .all(|e| e.id != prepared.record.metadata.uuid.simple().to_string()));
        let entry = prepared.commit()?;
        let mut bytes = Vec::new();
        entry.open()?.read_to_end(&mut bytes)?;
        let raw = String::from_utf8_lossy(&bytes);
        assert!(raw.contains("游戏 &lt;李&gt; &amp; &quot;abc&quot;"));
        assert!(raw.contains("2023-11-14T22:13:20.123Z"));
        assert!(!raw.contains(
            &shot
                .game
                .as_ref()
                .unwrap()
                .installation
                .unwrap()
                .to_string()
        ));
        let decoded = image::load_from_memory(&bytes)?;
        assert_eq!((decoded.width(), decoded.height()), (7, 11));
        if format == Format::Png {
            assert_eq!(decoded.to_rgb8(), image::open(&png)?.to_rgb8());
        } else {
            assert_eq!(image::guess_format(&bytes)?, ImageFormat::Jpeg);
        }
        let pkg = &entry.package.as_ref().unwrap().folder;
        let md: Metadata =
            serde_json::from_slice(&fs::read(store.root.join(pkg).join(format!("{pkg}.json")))?)?;
        assert_eq!(md.shot, shot);
        assert!(store.scan(&cancel)?.iter().any(|item| item.matches(&entry)));
    }
    assert!(store
        .prepare(&png, shot.clone(), Format::Jpeg(0), &cancel)
        .is_err());
    let prepared = store.prepare(&png, shot, Format::Png, &cancel)?;
    cancel.cancel();
    assert!(prepared.commit().is_err());
    assert_eq!(store.scan(&Cancellation::default())?.len(), 3);
    assert_eq!(fs::read_dir(store.root.join(".wdeck-staging"))?.count(), 0);
    Ok(())
}

#[test]
fn media_identity_missing_sidecar_extra_files_and_replacement() -> Result<()> {
    let (tmp, store, png) = fixture()?;
    let cancel = Cancellation::default();
    let entry = store
        .prepare(&png, sample(), Format::Png, &cancel)?
        .commit()?;
    let pkg = &entry.package.as_ref().unwrap().folder;
    let folder = store.root.join(pkg);
    let image = folder.join(&entry.name);
    fs::copy(&image, store.root.join("copy.png"))?;
    fs::write(folder.join("extra"), [])?;
    assert!(entry.review_trash(tmp.path(), &[], &cancel).is_err());
    let entries = store.scan(&cancel)?;
    assert_eq!(entries.len(), 2);
    assert!(!entries
        .iter()
        .find(|e| e.id == entry.id)
        .unwrap()
        .can_trash());
    let foreign = entries.iter().find(|e| e.id != entry.id).unwrap();
    assert_eq!(foreign.captured_ms, entry.captured_ms);
    let copy = store.root.join("copy.png");
    fs::rename(&copy, store.root.join("old"))?;
    fs::copy(&image, &copy)?;
    assert!(foreign.open().is_err());
    assert!(store.scan(&cancel)?.iter().all(|e| e.id != foreign.id));
    fs::remove_file(folder.join("extra"))?;
    fs::remove_file(folder.join(format!("{pkg}.json")))?;
    let degraded = store
        .scan(&cancel)?
        .into_iter()
        .find(|e| e.id == entry.id)
        .unwrap();
    assert!(!degraded.can_trash());
    assert_eq!(degraded.title, entry.title);
    fs::rename(image, folder.join("old"))?;
    std::os::unix::fs::symlink(&png, folder.join(entry.name))?;
    assert!(degraded.open().is_err());
    assert!(store.scan(&cancel)?.iter().all(|e| e.id != entry.id));
    Ok(())
}

#[test]
fn group_review_and_restore_do_not_move_external_sidecar() -> Result<()> {
    let (tmp, store, png) = fixture()?;
    let cancel = Cancellation::default();
    let system = Shot {
        captured_ms: 50,
        game: None,
    };
    let entry = store
        .prepare(&png, system, Format::Png, &cancel)?
        .commit()?;
    assert_eq!(entry.title, "系统");
    fs::copy(&png, store.root.join("loose.png"))?;
    let neighbour = store.root.join("loose.json");
    fs::write(&neighbour, b"unrelated")?;
    let run = file_actions::Execution {
        home: tmp.path(),
        protected: &[],
        cancel: &cancel,
        options: &Default::default(),
        source_scope: None,
    };
    let mut receipts = Vec::new();
    for entry in store.scan(&cancel)? {
        assert!(entry
            .review_trash(tmp.path(), std::slice::from_ref(&store.root), &cancel)
            .is_err());
        let mut intent = entry.review_trash(tmp.path(), &[], &cancel)?;
        intent.execute(&run, |_| Ok(()))?;
        receipts.push(intent);
    }
    assert_eq!(receipts.len(), 2);
    assert!(store.scan(&cancel)?.is_empty());
    assert!(neighbour.exists());
    for receipt in receipts {
        receipt.reverse()?.execute(&run, |_| Ok(()))?;
    }
    assert!(store
        .scan(&cancel)?
        .iter()
        .any(|e| e.id == entry.id && e.can_trash()));
    Ok(())
}

#[test]
fn media_index_prunes_only_absent_unprotected_packages_from_a_current_scan() -> Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    let (_temp, store, png) = fixture()?;
    let cancel = Cancellation::default();
    let entry = store
        .prepare(&png, sample(), Format::Png, &cancel)?
        .commit()?;
    let folder = &entry.package.as_ref().unwrap().folder;
    let index = store.data.join("media-index").join(folder);
    let epoch = Arc::new(AtomicU64::default());
    let stale = Retention::new(Default::default(), epoch.clone());
    epoch.fetch_add(1, Ordering::Release);
    fs::rename(store.root.join(folder), store.data.join("trash"))?;
    assert!(store.scan_retaining(&cancel, Some(&stale))?.is_empty());
    assert!(index.is_file());
    let active = Retention::new([entry.id].into_iter().collect(), epoch.clone());
    assert!(store.scan_retaining(&cancel, Some(&active))?.is_empty());
    assert!(index.is_file());
    let free = Retention::new(Default::default(), epoch);
    assert!(store.scan_retaining(&cancel, Some(&free))?.is_empty());
    assert!(!index.exists());
    assert!(store.data.join("trash").is_dir());
    Ok(())
}

#[test]
fn moved_gallery_after_grant_does_not_receive_the_package() -> Result<()> {
    let (tmp, store, png) = fixture()?;
    let job = store.prepare(&png, sample(), Format::Png, &Cancellation::default())?;
    let moved = tmp.path().join("old");
    assert!(job
        .commit_with_check(|| {
            fs::rename(&store.root, &moved)?;
            fs::create_dir(&store.root)?;
            Ok(())
        })
        .is_err());
    for folder in [store.root, moved] {
        assert!(!fs::read_dir(folder)?
            .flatten()
            .any(|f| f.file_name().to_string_lossy().starts_with("wDeck-")));
    }
    Ok(())
}

#[test]
fn lost_authorization_or_cancellation_at_the_commit_gate_never_publishes() -> Result<()> {
    let (_tmp, store, png) = fixture()?;
    let cancel = Cancellation::default();
    let denied = store.prepare(&png, sample(), Format::Png, &cancel)?;
    assert!(denied
        .commit_with_check(|| anyhow::bail!("revoked"))
        .is_err());
    let late = store.prepare(&png, sample(), Format::Png, &cancel)?;
    assert!(late
        .commit_with_check(|| {
            cancel.cancel();
            Ok(())
        })
        .is_err());
    assert!(store.scan(&Cancellation::default())?.is_empty());
    assert_eq!(fs::read_dir(store.root.join(".wdeck-staging"))?.count(), 0);
    Ok(())
}
