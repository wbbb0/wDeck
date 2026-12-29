use super::*;
use crate::model::PeInspection;
use std::os::unix::fs::{symlink, MetadataExt};
use wdeck_metadata::{IconFrame, IconGroup, PeEvidence};
use wdeck_protocol::{ExeFeedback, RemotePath};
use wdeck_storage::{fs::Stamp, EntryKind};

fn fixture(root: &Path) -> Result<(Workflow, String)> {
    let db = Connection::open_in_memory()?;
    let mut workflow = Workflow::open(&db, root.join("games"), root.join("cache"))?;
    workflow.set_local_backend(None);
    let mut task = Task::new(root.join("games"));
    task.mode = ImportMode::Copy;
    std::fs::create_dir(root.join("source"))?;
    task.source = Some(root.join("source"));
    task.source_directory = Some(true);
    task.step = Step::Creating;
    task.select_entry("game.exe".into(), Some(EntryKind::WindowsExe));
    let key = task_key(task.id);
    workflow.tasks.insert(key.clone(), task);
    workflow.foreground_import = Some(key.clone());
    Ok((workflow, key))
}

fn inspection(file: &Path, pixel: u8) -> Result<Metadata> {
    let icon = IconGroup {
        id: "1".into(),
        language: 1,
        frames: vec![IconFrame {
            width: 64,
            height: 64,
            bit_depth: 32,
            id: 1,
            has_transparency: true,
            pixels: [pixel; 32],
        }],
        preferred_frame: 1,
    };
    Ok(Metadata::Pe(PeInspection {
        stamp: Stamp::of(&file.metadata()?),
        evidence: Arc::new(PeEvidence {
            icon_groups: vec![icon.clone(), icon],
            ..Default::default()
        }),
    }))
}

#[test]
fn selection_binding_rejects_linked_files_and_old_results_but_keeps_adopted_art() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let (mut w, key) = fixture(root)?;
    let game = root.join("source/game.exe");
    std::fs::write(&game, b"MZ")?;
    let input = w.early_icon(&key).unwrap();
    assert_eq!(input.open()?.metadata()?.len(), 2);
    let other = root.join("other.exe");
    std::fs::rename(&game, &other)?;
    symlink(&other, &game)?;
    assert!(input.open().is_err());
    std::fs::remove_file(&game)?;
    std::fs::hard_link(&other, &game)?;
    assert!(input.open().is_err());
    let task = w.task(&key)?;
    task.icons.early = Some(input.clone());
    task.probe = Probe::Reading(9);
    task.art.icon = "adopted.png".into();
    task.select_entry("other.exe".into(), Some(EntryKind::WindowsExe));
    assert!(!input.current());
    w.inspected(&key, 9, inspection(&other, 1));
    let task = &w.tasks[&key];
    assert!(task.pe.is_none());
    assert_eq!(task.art.icon, "adopted.png");
    assert!(task.exe_feedback().is_none());
    Ok(())
}

#[test]
fn deferred_receipt_preserves_edits_and_only_notifies_an_interactive_other_tab() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (mut w, key) = fixture(tmp.path())?;
    for (index, (tab, foreground, late, frozen)) in [
        (0, true, false, false),
        (1, true, true, false),
        (2, true, true, false),
        (3, false, true, false),
        (0, true, true, true),
    ]
    .into_iter()
    .enumerate()
    {
        let token = index as u64 + 1;
        w.foreground_import = foreground.then(|| key.clone());
        let task = w.task(&key)?;
        task.reset_probe();
        task.switch(tab);
        task.icons.followup = late;
        task.editor.frozen = frozen;
        task.probe = Probe::Reading(token);
        task.name = "编辑中".into();
        let previous = w.page(&key).unwrap();
        w.inspected(&key, token, inspection(tmp.path(), token as u8));
        let task = &w.tasks[&key];
        assert_eq!(task.pe.is_some(), !frozen);
        assert_eq!(task.icon_choices().len(), usize::from(!frozen));
        assert_eq!(
            matches!(task.exe_feedback(), Some(ExeFeedback::Available(_))),
            late && foreground && tab != 2 && !frozen
        );
        if tab == 1 {
            assert!(previous.preserves_edit(&w.page(&key).unwrap(), "name"));
        }
        assert_eq!(task.name, "编辑中");
    }
    Ok(())
}

#[test]
fn limits_are_exact_and_limited_subsets_never_auto_open() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (mut w, key) = fixture(tmp.path())?;
    let task = w.task(&key)?;
    task.switch(2);
    let entry = Path::new("game.exe");
    task.icons.sizes.insert(entry.into(), EXE_PREVIEW_LIMIT);
    task.icons.check_size(entry);
    assert!(task.icons.limit.is_none());
    task.icons.sizes.insert(entry.into(), EXE_PREVIEW_LIMIT + 1);
    task.icons.check_size(entry);
    assert!(
        matches!(task.exe_feedback(),Some(ExeFeedback::Limit{message,automatic:true,..})
        if message.contains("16777217") && message.contains("16 MiB") && message.contains("game.exe"))
    );
    task.reset_probe();
    task.probe = Probe::Reading(19);
    let Metadata::Pe(mut pe) = inspection(tmp.path(), 1)? else {
        unreachable!()
    };
    Arc::make_mut(&mut pe.evidence)
        .icon_limits
        .push(PeLimit::Frame(3 * 1024 * 1024));
    w.inspected(&key, 19, Ok(Metadata::Pe(pe)));
    assert!(
        matches!(w.tasks[&key].exe_feedback(),Some(ExeFeedback::Limit{message,automatic:false,..})
        if message.contains("3 MiB") && message.contains("2 MiB"))
    );
    let page = w.page(&key).unwrap();
    assert!(page.field("exe-limit").is_some() && page.field("pe-icon-0").is_some());
    Ok(())
}

#[test]
fn cancelled_and_short_writes_count_toward_same_draft_and_private_input_is_read_only() -> Result<()>
{
    let mut draft = Draft::default();
    let fail = PreviewFile::receive(4, |out| {
        let mut writer = Budget {
            file: out,
            spent: &draft.spent,
            left: 4,
        };
        writer.write_all(b"MZ")?;
        writer.write_all(b"123")?;
        Ok(())
    });
    assert!(fail.is_err());
    draft.reset();
    assert_eq!(draft.spent.load(Ordering::Relaxed), 2);
    let mut output = PreviewFile::receive(4, |out| Ok(out.write_all(b"abcd")?))?;
    assert_eq!(output.file.metadata()?.nlink(), 0);
    assert!(output.file.write_all(b"x").is_err());
    Ok(())
}

#[test]
fn remote_selection_cannot_expand_a_single_file_or_escape_a_directory() {
    let mut source = RemoteSource {
        location: RemotePath {
            key: "share".into(),
            revision: 1,
            parts: vec!["game.exe".into()],
        },
        directory: false,
    };
    assert!(remote_entry(&source, Path::new("game.exe")).is_ok());
    assert!(remote_entry(&source, Path::new("other.exe")).is_err());
    source.directory = true;
    assert!(remote_entry(&source, Path::new("../other.exe")).is_err());
    assert!(remote_entry(&source, Path::new("/other.exe")).is_err());
    assert!(remote_entry(&source, Path::new("bin/game.exe")).is_ok());
}

#[test]
fn manifest_after_a_late_preview_failure_fills_the_missing_receipt_only_once() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use wdeck_metadata::WorkerResponse;
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let (mut workflow, key) = fixture(root)?;
    let dir = root.join("source");
    for n in 0..40 {
        std::fs::write(dir.join(format!("{n:02}.exe")), b"unselected")?;
    }
    let file = dir.join("game.exe");
    std::fs::write(&file, b"selected")?;
    std::fs::create_dir(root.join("games"))?;
    let db = Connection::open_in_memory()?;
    storage::install_schema(&db)?;
    let job = storage::create_idempotent(
        &db,
        workflow.tasks[&key].id,
        &ImportPlan {
            source: dir,
            mode: ImportMode::Copy,
            library_root: Some(root.join("games")),
            destination: None,
        },
    )?;
    let prepared = storage::prepare(&job, &Default::default(), &Cancellation::default())?;
    assert_eq!(prepared.entries.len(), 41);
    let early = workflow.early_icon(&key).unwrap();
    let task = workflow.task(&key)?;
    task.icons.early = Some(early);
    task.probe = Probe::Reading(81);
    // The complete manifest wins the race against the earlier request.
    advance_entry(task, &prepared).unwrap();
    task.prepared = Some(Arc::new(storage::record_prepared(&db, job.id, &prepared)?));
    assert!(task.copied.is_empty());
    let Metadata::Pe(pe) = inspection(&file, 8)? else {
        unreachable!()
    };
    let worker = root.join("fake-decoder");
    let response = serde_json::to_string(&WorkerResponse::Pe {
        evidence: (*pe.evidence).clone(),
    })?;
    std::fs::write(&worker,format!("#!/usr/bin/python3 -I\nimport sys\nassert sys.stdin.buffer.read() == b'selected'\nprint('{response}')\n"))?;
    std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o700))?;
    workflow.inspection = Some(81);
    workflow.token = 81;
    workflow.set_local_backend(Some(LocalBackend {
        worker: worker.clone(),
        bubblewrap: worker,
    }));
    let late = WorkerEvent {
        key: key.clone(),
        completion: Completion::Metadata(81, Err(Wait::Timeout.into())),
    };
    let outcomes = workflow.handle(&db, late, |_, _, _| unreachable!())?;
    assert!(outcomes.is_empty());
    assert_eq!(workflow.inspection, Some(82));
    let completion = workflow.events().recv_timeout(Duration::from_secs(5))?;
    let outcomes = workflow.handle(&db, completion, |_, _, _| unreachable!())?;
    assert!(outcomes.is_empty());
    assert_eq!(workflow.tasks[&key].icon_choices().len(), 1);
    assert_eq!(workflow.tasks[&key].icons.notice, 82);
    workflow.inspect_next();
    assert!(workflow.inspection.is_none());
    assert_eq!(workflow.token, 82);
    let task = workflow.task(&key)?;
    task.reset_probe();
    task.probe = Probe::Reading(83);
    task.icons.followup = true;
    workflow.inspected(&key, 83, inspection(&file, 8));
    assert!(workflow.tasks[&key].exe_feedback().is_none());
    Ok(())
}
