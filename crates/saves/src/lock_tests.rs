use super::*;
use std::{
    fs,
    io::{Read, Write},
    os::unix::{fs::PermissionsExt, net::UnixStream, process::CommandExt},
    process::Command,
    thread,
    time::Duration,
};

#[test]
fn releasing_a_guard_does_not_wait_for_an_unrelated_exec() -> Result<()> {
    let data = tempfile::tempdir()?;
    let root = data.path();
    fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
    let store = SaveStore::open(&root.join("store"))?;
    let id = Uuid::new_v4();
    let emulator = root.join("emulation").join(id.to_string()).join("banana");
    let roots = SaveRoots {
        game: root.join("game"),
        entry_dir: None,
        prefix: None,
        emulator: Some(emulator.clone()),
    };
    fs::create_dir(&roots.game)?;
    let guard = store.lock_for(id, &roots, None)?;
    fs::create_dir(emulator.join("save"))?;
    fs::write(emulator.join("save/slot"), b"local save")?;
    let backup = store
        .backup_before_uninstall(
            &guard,
            &roots,
            &[SaveSelection {
                base: SaveBase::Emulator,
                relative: "save".into(),
            }],
            &Cancellation::default(),
        )?
        .unwrap();
    assert_eq!(backup.kind, SnapshotKind::BeforeUninstall);
    // Probe the install and both physical directory identities independently.
    let probe = || {
        let directory = |game| {
            let alias = SaveRoots {
                game,
                emulator: None,
                ..roots.clone()
            };
            store.lock_for(Uuid::new_v4(), &alias, None)
        };
        [
            store.lock(id),
            directory(roots.game.clone()),
            directory(emulator.clone()),
        ]
        .map(|r| r.map(drop).map_err(|e| issue(&e)))
    };
    assert_eq!(probe(), [Err(SaveIssue::Busy); 3]);

    // Command::spawn waits for exec. Pause its child between fork and exec
    // on another thread, so the lock holder can finish normally in this one.
    let (mut parent, child) = UnixStream::pair()?;
    for end in [&parent, &child] {
        end.set_read_timeout(Some(Duration::from_secs(10)))?;
    }
    let mut command = Command::new("/bin/true");
    // SAFETY: only async-signal-safe I/O on an inherited socket before exec.
    unsafe {
        command.pre_exec(move || {
            let fd = child.as_raw_fd();
            let mut byte = [0u8];
            if libc::write(fd, byte.as_ptr().cast(), 1) != 1
                || libc::read(fd, byte.as_mut_ptr().cast(), 1) != 1
            {
                return Err(io::Error::from_raw_os_error(libc::EIO));
            }
            Ok(())
        });
    }
    let (paused, snapshots) = thread::scope(|scope| -> Result<_> {
        let exec = scope.spawn(move || command.status());
        parent.read_exact(&mut [0])?;
        drop(guard);
        let result = probe();
        let snapshots = store
            .lock_for(id, &roots, None)
            .and_then(|g| store.list(&g));
        parent.write_all(&[1])?;
        assert!(exec.join().unwrap()?.success());
        Ok((result, snapshots))
    })?;
    assert_eq!(probe(), [Ok(()); 3], "after exec");
    assert_eq!(paused, [Ok(()); 3], "while child is still in pre_exec");
    assert_eq!(snapshots?, [backup]);
    Ok(())
}

#[test]
fn dropping_a_fork_copy_does_not_unlock_the_parents_file() -> Result<()> {
    let data = tempfile::tempdir()?;
    let store = SaveStore::open(&data.path().join("store"))?;
    let id = Uuid::new_v4();
    let mut lock = Some(store.lock(id)?.install_lock);
    let mut command = Command::new("/bin/true");
    // SAFETY: the inherited lock contains only a PID and File. In the child
    // dropping this copy only checks getpid() and closes the descriptor.
    unsafe {
        command.pre_exec(move || {
            drop(lock.take());
            Ok(())
        });
    }
    assert!(command.status()?.success());
    assert!(matches!(store.lock(id), Err(e) if issue(&e) == SaveIssue::Busy));
    drop(command); // Release the parent's original lock.
    store.lock(id)?;
    Ok(())
}
