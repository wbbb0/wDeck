//! Hold extraction open at each receipt so a post-extraction scan cannot pass
//! this test. The native DLL and Bubblewrap path have a separate storage test.
use super::*;
use std::os::unix::fs::PermissionsExt;

const EXTRACTOR: &str = r#"#!/usr/bin/python3 -I
import os, pathlib, sys, time
if 'WDECK_RECOVERY' in sys.argv: sys.exit(0)
output = int(sys.argv[sys.argv.index('--bind-fd') + 1])
stage = pathlib.Path(__file__).parent
first = not (stage/'retry').exists()
def game(name):
    fd = os.open(name, os.O_CREAT|os.O_EXCL|os.O_WRONLY, 0o600, dir_fd=output)
    os.write(fd, b'one' if first else b'two')
    os.fsync(fd)
    os.close(fd)
    os.fsync(output)
game('game.nup')
os.write(1, (3).to_bytes(8,'little') + b'game.nup')
gate = stage/('retry' if first else 'finish')
deadline = time.monotonic()+5
while not gate.exists():
    if time.monotonic() > deadline: sys.exit(49)
    time.sleep(0.01)
if first: sys.exit(50 if (stage/'repair').exists() else 41)
if (stage/'failure').exists(): sys.exit(43)
if (stage/'replace').exists():
    game('other')
    os.replace('other','game.nup',src_dir_fd=output,dst_dir_fd=output)
"#;

fn receive(w: &mut Workflow, db: &Connection) -> Result<()> {
    let event = w.events().recv_timeout(Duration::from_secs(6))?;
    w.handle(db, event, |_, _, _| panic!("still preparing"))?;
    Ok(())
}

#[test]
fn rar_preview_survives_only_its_own_successful_attempt() -> Result<()> {
    if !crate::isolated_worker_test()? {
        return Ok(());
    }
    for end in ["cancel", "same", "replace", "repair", "failure"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let db = Connection::open_in_memory()?;
        let lib = root.join("games");
        fs::create_dir(&lib)?;
        let mut w = Workflow::open(&db, lib.clone(), root.join("art"))?;
        fs::write(root.join(end), [])?;
        let worker = root.join("wdeck-rar-recovery");
        fs::write(&worker, EXTRACTOR)?;
        fs::set_permissions(&worker, fs::Permissions::from_mode(0o700))?;
        w.set_rar_backend(Some(RarBackend {
            bubblewrap: worker.clone(),
            worker: worker.clone(),
            library: worker,
        }));
        w.set_local_backend(None);
        let source = root.join("sample.rar");
        fs::write(&source, b"Rar!\x1a\x07\x01\0")?;
        let mut t = Task::new(lib.clone());
        t.source = Some(source.clone());
        t.source_directory = Some(false);
        t.mode = Some(ImportMode::ExtractRar);
        t.step = Step::Preparing;
        let key = task_key(t.id);
        let job = storage::create_idempotent(
            &db,
            t.id,
            &ImportPlan {
                source: source.clone(),
                library_root: lib,
                destination: None,
                mode: ImportMode::ExtractRar,
            },
        )?;
        let generation = job.generation;
        t.prepared = Some(Arc::new(job.clone()));
        save(&db, &key, &t)?;
        w.tasks.insert(key.clone(), t);
        let passwords = vec![
            Arc::new(SessionPassword::new("fixture-one".into())?),
            Arc::new(SessionPassword::new("fixture-two".into())?),
        ];
        w.queue(&key, Work::Prepare(job, passwords));
        for pass in 1..=2 {
            while w.tasks[&key].copied.is_empty() && w.busy() {
                receive(&mut w, &db)?;
            }
            let page = w.page(&key).unwrap();
            assert!(page.field("entry-file-0").is_some(), "{page:?}");
            w.field(
                &db,
                &key,
                page.revision,
                "entry-file-0",
                String::new(),
                |_, _, _| unreachable!(),
            )?;
            assert!(w.tasks[&key].editing_during_prepare());
            let saved: String = db.query_row(
                "SELECT data FROM workflow_tasks WHERE task_key=?1",
                [&key],
                |row| row.get(0),
            )?;
            assert!(serde_json::from_str::<Task>(&saved)?.entry.is_none());
            let token = w.active.as_ref().unwrap().cancel.clone();
            for (foreign, stale) in [
                (Cancellation::default(), generation),
                (token, generation + 1),
            ] {
                w.handle(
                    &db,
                    WorkerEvent {
                        key: key.clone(),
                        completion: Completion::Entry(foreign, stale, None),
                    },
                    |_, _, _| unreachable!(),
                )?;
            }
            let t = w.task(&key)?;
            assert!(t.copied_entry().is_some());
            // Stand in for an asynchronous NUP probe and a user edit.
            t.native_id = Some(pass);
            t.nup = Some(wdeck_metadata::NupEvidence {
                native_id: pass,
                title: None,
                aliases: vec![],
                publisher: None,
                icon: None,
            });
            t.probe = entry::Probe::Ready;
            t.platform_confirmed = true;
            if pass == 1 {
                t.name = "手动名称".into();
                t.query = "edited".into();
                t.editor
                    .searches
                    .entry(wdeck_metadata::Provider::Igdb)
                    .or_default()
                    .query = "prior".into();
                if end == "cancel" {
                    w.cancel(&db, &key)?;
                    let t = &w.tasks[&key];
                    assert!(t.copied.is_empty() && t.native_id.is_none());
                    break;
                }
                fs::write(root.join("retry"), [])?;
                while !w.tasks[&key].copied.is_empty() {
                    receive(&mut w, &db)?;
                }
                let t = &w.tasks[&key];
                assert!(t.entry.is_none() && t.nup.is_none() && t.native_id.is_none());
                assert!(!t.platform_confirmed);
            } else {
                fs::write(root.join("finish"), [])?;
            }
        }
        while w.busy() {
            receive(&mut w, &db)?;
        }
        if end == "cancel" {
            assert!(!w.tasks.contains_key(&key));
            assert!(source.is_file());
            continue;
        }
        let t = &w.tasks[&key];
        assert!(t.copied.is_empty());
        assert_eq!(t.name, "手动名称");
        assert_eq!(t.query, "edited");
        assert_eq!(
            t.editor.searches[&wdeck_metadata::Provider::Igdb].query,
            "prior"
        );
        let same = matches!(end, "same" | "repair");
        assert_eq!(t.native_id, same.then_some(2));
        assert_eq!(t.platform_confirmed, same);
        if end == "failure" {
            assert_eq!(t.issue, Some(Issue::InvalidArchive));
            assert!(t.entry.is_none());
        } else {
            assert_eq!(t.step, Step::Metadata);
            assert!(t.issue.is_none());
            assert_eq!(
                t.prepared
                    .as_ref()
                    .unwrap()
                    .prepared
                    .as_ref()
                    .unwrap()
                    .archive_recovered(),
                end == "repair"
            );
        }
    }
    Ok(())
}
