//! All package tests use tiny local fixtures. Never fetch a title or run a game.
use super::*;
use wdeck_protocol::PlatformId;

const BASE: u64 = 0x0400_1234_5678_0000;

fn sandbox(fixture: &Fixture) -> Result<Workflow> {
    let mut wizard = fixture.open()?;
    wizard.set_local_backend(Some(wdeck_workflow::LocalBackend {
        bubblewrap: std::env::var_os("WD_TEST_BWRAP")
            .map_or_else(|| PathBuf::from("/usr/bin/bwrap"), PathBuf::from),
        worker: PathBuf::from(env!("CARGO_BIN_EXE_wdeck-workflow-metadata")),
    }));
    Ok(wizard)
}

fn start(wizard: &mut Workflow, f: &Fixture, source: PickedPath) -> Result<String> {
    let path = source.path.clone();
    let key = super::shown(wizard.add_from(&f.db, source)?);
    assert_eq!(wizard.local_draft_source(&key), Some(path.as_path()));
    let draft = wizard.page(&key).unwrap();
    assert_eq!(draft.import.as_ref().unwrap().step, 0);
    assert!(draft.field("destination").is_none());
    let out = field(wizard, f, &key, "start", "")?;
    let [Outcome::Show(key)] = out.as_slice() else {
        panic!("{out:?}")
    };
    assert_eq!(wizard.local_draft_source(key), None);
    Ok(key.clone())
}

fn settle(w: &mut Workflow, f: &Fixture) -> Result<()> {
    while w.busy() {
        event(w, f, register)?;
    }
    Ok(())
}

#[test]
#[ignore = "requires Bubblewrap"]
fn single_package_imports_only_selected_file_after_evidence_and_explicit_platform() -> Result<()> {
    let f = Fixture::new()?;
    let source = f.source.join("source.NUP");
    let meta = [nup::tlv(5, b"Sample"), nup::tlv(6, b"Publisher")].concat();
    let data = nup::fixture(BASE, &[0, 1, 2], &meta);
    fs::write(&source, &data)?;
    fs::write(f.source.join("ignored.nup"), b"unrelated")?;
    let mut w = sandbox(&f)?;
    let key = start(&mut w, &f, file(source.clone()))?;
    settle(&mut w, &f)?;
    let local = w.page(&key).unwrap();
    assert!(local.tabs && local.step == 0, "{local:?}");
    assert_eq!(
        local.field("package-id").unwrap().value,
        format!("{BASE:016X}")
    );
    assert_eq!(local.field("package-publisher").unwrap().value, "Publisher");
    field(&mut w, &f, &key, "step-1", "")?;
    let basic = w.page(&key).unwrap();
    assert_eq!(basic.field("name").unwrap().value, "Sample");
    assert_eq!(basic.field("maker").unwrap().value, "");
    field(&mut w, &f, &key, "name", "My Title")?;
    field(&mut w, &f, &key, "step-3", "")?;
    let preview = w.page(&key).unwrap();
    assert_eq!(preview.game_preview.as_ref().unwrap().title, "My Title");
    let displayed: String = preview
        .fields
        .iter()
        .filter(|f| f.key.starts_with("target-"))
        .flat_map(|f| [f.detail.as_str(), f.value.as_str()])
        .collect();
    assert_eq!(Path::new(&displayed), f.library.join("OTHER/My Title"));
    assert!(preview.field("choose-entry").is_none());
    reach_confirm(&mut w, &f, &key)?;
    let confirm = w.page(&key).unwrap();
    assert_eq!(confirm.import.as_ref().unwrap().step, 3);
    assert!(!confirm.accepts(confirm.revision, "confirm", ""));
    assert!(confirm.accepts(confirm.revision, "platform-confirm", "true"));
    field(&mut w, &f, &key, "confirm", "")?;
    assert_eq!(f.count()?, 0);
    field(&mut w, &f, &key, "platform-confirm", "true")?;
    field(&mut w, &f, &key, "confirm", "")?;
    settle(&mut w, &f)?;
    let data_json: String =
        f.db.query_row("SELECT data FROM installations", [], |r| r.get(0))?;
    let game: Installation = serde_json::from_str(&data_json)?;
    assert_eq!(game.native_id, Some(BASE));
    assert_eq!(game.runner, Runner::Emulated(PlatformId::Switch2));
    assert_eq!(game.root, f.library.join("OTHER/My Title"));
    assert_eq!(game.entry, Path::new("source.NUP"));
    assert_eq!(fs::read_dir(&game.root)?.count(), 1);
    assert_eq!(fs::read(game.root.join(game.entry))?, data);
    assert_eq!(fs::read(source)?, data);
    Ok(())
}

#[test]
#[ignore = "requires Bubblewrap"]
fn supplementary_and_invalid_packages_are_rejected_without_touching_sources() -> Result<()> {
    for (data, expected) in [
        (nup::fixture(BASE, &[1], &[]), "本体"),
        (nup::fixture(BASE, &[2], &[]), "本体"),
        (b"not a package".to_vec(), "无效"),
    ] {
        let f = Fixture::new()?;
        let source = f.source.join("base.nup");
        fs::write(&source, &data)?;
        let mut w = sandbox(&f)?;
        let key = start(&mut w, &f, file(source.clone()))?;
        settle(&mut w, &f)?;
        let page = w.page(&key).unwrap();
        assert!(
            page.field("entry-status").unwrap().value.contains(expected),
            "{page:?}"
        );
        assert!(!page.accepts(page.revision, "art-next", ""));
        field(&mut w, &f, &key, "retry-inspect", "")?;
        settle(&mut w, &f)?;
        let page = w.page(&key).unwrap();
        assert!(!page.accepts(page.revision, "art-next", ""));
        field(&mut w, &f, &key, "cancel-import", "")?;
        field(&mut w, &f, &key, "confirm-cancel", "")?;
        settle(&mut w, &f)?;
        assert_eq!(fs::read(&source)?, data);
        assert_eq!(f.count()?, 0);
        assert!(w.page(&key).is_none());
        let jobs = wdeck_storage::list(&f.db)?;
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].state, wdeck_storage::JobState::Cancelled);
        assert!(jobs[0].issue.is_none());
        assert!(!f.library.join("OTHER/base").exists());
    }
    Ok(())
}

#[test]
#[ignore = "requires Bubblewrap"]
fn replacing_a_package_ignores_old_probe_and_keeps_manual_edits_during_copy() -> Result<()> {
    let f = Fixture::new()?;
    for (i, name) in ["A", "B"].iter().enumerate() {
        fs::write(
            f.source.join(format!("{name}.nup")),
            nup::fixture(
                BASE + (i as u64) * 0x2000,
                &[0],
                &nup::tlv(5, name.as_bytes()),
            ),
        )?;
    }
    let mut w = sandbox(&f)?;
    let key = start(&mut w, &f, folder(f.source.clone()))?;
    settle(&mut w, &f)?;
    let choose = |w: &mut Workflow, path: &str| -> Result<()> {
        let page = w.page(&key).unwrap();
        let action = &page
            .fields
            .iter()
            .find(|field| field.key.starts_with("entry-file-") && field.label == path)
            .unwrap()
            .key;
        field(w, &f, &key, action, "")?;
        Ok(())
    };
    choose(&mut w, "A.nup")?;
    assert!(w.busy());
    field(&mut w, &f, &key, "step-1", "")?;
    field(&mut w, &f, &key, "name", "Manual")?;
    field(&mut w, &f, &key, "step-3", "")?;
    field(&mut w, &f, &key, "choose-entry", "")?;
    choose(&mut w, "B.nup")?;
    settle(&mut w, &f)?;
    let page = w.page(&key).unwrap();
    assert_eq!(page.field("title").unwrap().value, "Manual");
    assert_eq!(
        page.field("native-id").unwrap().value,
        format!("{:016X}", BASE + 0x2000)
    );
    reach_confirm(&mut w, &f, &key)?;
    field(&mut w, &f, &key, "platform-confirm", "true")?;
    field(&mut w, &f, &key, "confirm", "")?;
    settle(&mut w, &f)?;
    let json: String =
        f.db.query_row("SELECT data FROM installations", [], |r| r.get(0))?;
    let game: Installation = serde_json::from_str(&json)?;
    assert_eq!(game.root, f.library.join("OTHER/Manual"));
    assert_eq!(game.entry, Path::new("B.nup"));
    assert_eq!(game.name, "Manual");
    assert!(game.managed_location());
    Ok(())
}
