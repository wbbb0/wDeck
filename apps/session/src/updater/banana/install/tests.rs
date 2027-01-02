use super::super::tests::{controlled, worker, TITLE};
use super::*;
use std::io::Write;

impl Build {
    pub(crate) fn fixture(data: &Path, id: u64, script: &str) -> Self {
        let slot = Uuid::new_v4();
        let dir = root(data).unwrap();
        let stage = slots::stage(&dir, slot).unwrap();
        slots::publish(&dir, &stage, slot, None).unwrap();
        let runtime = dir.join(slot.to_string());
        let app = job::private(&runtime, "app").unwrap();
        job::private(&runtime, "tools").unwrap();
        let entry = app.join("AppRun");
        fs::write(&entry, script).unwrap();
        fs::set_permissions(&entry, fs::Permissions::from_mode(0o700)).unwrap();
        let tools = app.join("usr/share/banananative/tools");
        fs::create_dir_all(&tools).unwrap();
        fs::write(tools.join("spirv-val"), "fixture").unwrap();
        fs::write(
            app.join("usr/share/banananative/layer_watch.py"),
            r#"
import os, sys
assert sys.argv[1] == '--resolve'
tools = sys.argv[sys.argv.index('--env') + 1]
if os.path.isfile(os.path.join(tools, 'venv', 'ready')):
    print('src\t' + tools + '/src-example')
else:
    print('why\tno tools')
"#,
        )
        .unwrap();
        let (job, _) = worker();
        Self {
            release: serde_json::from_value(serde_json::json!({
                "tag":format!("build-{id}"), "id":id, "published":1000 + id, "bytes":1024,
                "digest":format!("{id:064x}"), "package":1, "checksum":2,
            }))
            .unwrap(),
            compat: "1-stable-test".into(),
            hosts: [TITLE, 0x0100000000000000].into(),
            slot,
            stamp: stamp(&app, &job).unwrap(),
        }
    }
}

#[test]
fn startup_recovers_only_owned_incomplete_or_retired_releases() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path();
    let dir = root(data).unwrap();
    let make = |i| Build::fixture(data, i, "#!/bin/sh\nexit 0");
    let state = Selection {
        active: Some(make(2)),
        previous: Some(make(1)),
    };
    job::atomic_json(&dir.join("active.json"), &state).unwrap();
    let orphan = make(3).root(data); // slot was renamed, active.json was not
    let partial = slots::stage(&dir, Uuid::new_v4()).unwrap().keep();
    fs::write(partial.join("partial-image"), "interrupted").unwrap();
    let foreign = job::private(&dir, &Uuid::new_v4().to_string()).unwrap();
    let lookalike = dir.join(format!(".stage-{}", Uuid::new_v4()));
    std::os::unix::fs::symlink(&partial, &lookalike).unwrap();
    let lock = slots::lock(&dir).unwrap();
    assert!(local(data, &worker().0).is_err());
    assert!(inspect(data, &worker().0).is_err());
    assert!(partial.exists() && orphan.exists());
    drop(lock);
    assert_eq!(inspect(data, &worker().0).unwrap(), (state.clone(), false));
    assert_eq!(ensure_current(data, state.current()), Ok(()));
    assert_eq!(ensure_current(data, None), Err(CHANGED));
    assert_eq!(
        ensure_current(data, state.previous.as_ref().map(|b| &b.release)),
        Err(CHANGED)
    );
    assert!(partial.exists() && orphan.exists());
    assert_eq!(local(data, &worker().0).unwrap(), (state.clone(), false));
    assert!(!orphan.exists() && !partial.exists());
    assert!(foreign.is_dir() && lookalike.is_symlink());
    for build in state.active.iter().chain(&state.previous) {
        assert!(build.root(data).join("app/AppRun").is_file());
    }
}

#[test]
fn recovery_limits_each_pass_and_ignores_a_broken_index_link() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path();
    let dir = root(data).unwrap();
    let stale: Vec<_> = (0..6)
        .map(|_| slots::stage(&dir, Uuid::new_v4()).unwrap().keep())
        .collect();
    let index = dir.join("active.json");
    std::os::unix::fs::symlink(dir.join("missing"), &index).unwrap();
    assert!(local(data, &worker().0).is_err());
    assert!(stale.iter().all(|p| p.exists()));
    fs::remove_file(index).unwrap();
    local(data, &worker().0).unwrap();
    assert_eq!(stale.iter().filter(|p| p.exists()).count(), 2);
    local(data, &worker().0).unwrap();
    assert!(stale.iter().all(|p| !p.exists()));
}

#[test]
fn offline_rollback_never_replays_a_cancelled_or_stale_confirmation() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path();
    let first = Build::fixture(data, 1, "#!/bin/sh\nexit 0");
    let second = Build::fixture(data, 2, "#!/bin/sh\nexit 1");
    let old = Selection {
        active: Some(second.clone()),
        previous: Some(first.clone()),
    };
    let dir = root(data).unwrap();
    let state = dir.join("active.json");
    job::atomic_json(&state, &old).unwrap();
    let p = Proposal {
        target: first.release.clone(),
        current: old.current().cloned(),
        rollback: true,
        repair: false,
    };
    assert_eq!(
        controlled(false, |j| switch(data, &j, &p, None)),
        Err(job::CANCELLED)
    );
    assert_eq!(Selection::load(&dir).unwrap(), old);
    let selected = controlled(true, |j| switch(data, &j, &p, None)).unwrap();
    assert_eq!(selected.active, Some(first.clone()));
    assert_eq!(selected.previous, Some(second.clone()));
    assert_eq!(Selection::load(&dir).unwrap(), selected);
    assert_eq!(
        controlled(true, |j| switch(data, &j, &p, None)),
        Err(CHANGED)
    );
    fs::write(second.root(data).join("app/AppRun"), "bad replacement").unwrap();
    let invalid = Proposal {
        target: second.release.clone(),
        current: selected.current().cloned(),
        rollback: true,
        repair: false,
    };
    assert_eq!(
        controlled(true, |j| switch(data, &j, &invalid, None)),
        Err(INVALID)
    );
    assert_eq!(Selection::load(&dir).unwrap(), selected);
}

#[test]
fn no_archive_offset_or_link_outside_the_bounded_installed_tree() {
    let tmp = tempfile::tempdir().unwrap();
    let mut image = tempfile::NamedTempFile::new_in(tmp.path()).unwrap();
    let mut header = [0u8; 128];
    header[..11].copy_from_slice(b"\x7fELF\x02\x01\x01\x00AI\x02");
    header[18] = 183;
    header[40] = 64;
    header[58] = 64;
    header[60] = 1;
    image.write_all(&header).unwrap();
    assert!(offset(image.path()).is_err());
    image.write_all(b"hsqs").unwrap();
    assert_eq!(offset(image.path()), Ok(128));
    let app = job::private(tmp.path(), "app").unwrap();
    std::os::unix::fs::symlink(image.path(), app.join("outside")).unwrap();
    assert_eq!(stamp(&app, &worker().0), Err(INVALID));
}

#[test]
fn a_damaged_active_release_can_be_recovered_without_running_it() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path();
    let active = Build::fixture(data, 2, "#!/bin/sh\nexit 0");
    let previous = Build::fixture(data, 1, "#!/bin/sh\nexit 0");
    let state = Selection {
        active: Some(active.clone()),
        previous: Some(previous.clone()),
    };
    job::atomic_json(&root(data).unwrap().join("active.json"), &state).unwrap();
    fs::write(active.root(data).join("app/AppRun"), "changed").unwrap();
    assert_eq!(local(data, &worker().0).unwrap(), (state.clone(), true));
    let proposal = Proposal {
        current: state.current().cloned(),
        target: previous.release.clone(),
        rollback: true,
        repair: true,
    };
    let restored = controlled(true, |j| switch(data, &j, &proposal, None)).unwrap();
    assert_eq!(restored.active, Some(previous));
    assert_eq!(restored.previous, None);
    assert_eq!(local(data, &worker().0).unwrap(), (restored, false));
}

/// Developer-supplied, offline release evidence. No ROM or network request.
#[test]
#[ignore = "requires a downloaded ARM64 community AppImage, release.json and matching .sha256"]
fn real_banana_appimage_extracts_and_lists_hosts_offline() {
    let evidence = PathBuf::from(std::env::var_os("WD_BANANA_EVIDENCE").unwrap());
    let raw = fs::read(evidence.join("release.json")).unwrap();
    let release = release::parse(&raw, |url| {
        job::read(&evidence.join(url.rsplit('/').next().unwrap()), 1024)
    })
    .unwrap();
    let name = format!("BananaNative-{}-community-aarch64.AppImage", release.tag);
    let tmp = tempfile::tempdir().unwrap();
    let image = tmp.path().join("asset");
    fs::copy(evidence.join(name), &image).unwrap();
    let mut sha = Sha256::new();
    let mut input = job::file(&image).unwrap();
    assert_eq!(std::io::copy(&mut input, &mut sha).unwrap(), release.bytes);
    assert_eq!(format!("{:x}", sha.finalize()), release.digest);
    let stage = slots::stage(tmp.path(), Uuid::new_v4()).unwrap();
    let out = stage.path().to_path_buf();
    let (job, _rx) = worker();
    extract(&job, &image, &out).unwrap();
    let build = probe(&job, &out, release, Uuid::new_v4()).unwrap();
    assert!(build.hosts.iter().all(|id| build.supports(*id)));
    // Exercise the actual offline layer_watch.py resolver with a synthetic
    // older environment. Empty fixture files are inspected, never executed.
    let app = out.join("app");
    let env = job::private(&out, "tools").unwrap();
    assert!(!tools::check(&job, &app, &env, &build));
    let add = |rel: &str, contents: &str| {
        let file = env.join(rel);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, contents).unwrap();
        fs::set_permissions(file, fs::Permissions::from_mode(0o700)).unwrap();
    };
    for executable in [
        "venv/bin/python",
        "dotnet/dotnet",
        "src-other/dm/gfx/tools/dmsh_xlate_bin/dmsh_xlate-linux",
    ] {
        add(executable, "");
    }
    for file in [
        "shader_layer.py",
        "shader_seed.py",
        "vk_android_build.py",
        "dmsh_xlate_bin/dmsh_xlate.runtimeconfig.json",
    ] {
        add(&format!("src-other/dm/gfx/tools/{file}"), "");
    }
    add(
        "src-other/dm/gfx/tools/dmsh_xlate_bin/dmsh_xlate.deps.json",
        r#"{"targets":{}}"#,
    );
    let chain = build.compat.rsplit('-').next().unwrap();
    let header = "src-other/dm/gfx/nvn/dmsh_chain_vk.h";
    add(header, "wrong chain");
    assert!(!tools::check(&job, &app, &env, &build));
    add(header, &format!("DMSH_VK_CHAIN \"{chain}\""));
    assert!(tools::check(&job, &app, &env, &build));
    fs::remove_file(env.join("dotnet/dotnet")).unwrap();
    assert!(!tools::check(&job, &app, &env, &build));
    println!(
        "{} · {} Switch 2 hosts · ABI and shader chain {}",
        build.release.tag,
        build.hosts.len(),
        build.compat
    );
}

#[test]
#[ignore = "contacts Eden and downloads one ARM64 release into a temporary directory"]
fn live_banana_community_installation_is_explicit_and_reopens() {
    assert_eq!(std::env::var("WD_BANANA_LIVE_CHECK").as_deref(), Ok("1"));
    let (job, _rx) = worker();
    let route = Route::default();
    let latest = release::latest(&job, Some(&route)).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let proposal = Proposal {
        current: None,
        target: latest.clone(),
        rollback: false,
        repair: false,
    };
    let installed = controlled(true, |j| switch(tmp.path(), &j, &proposal, Some(&route))).unwrap();
    assert_eq!(installed.current(), Some(&latest));
    assert_eq!(latest.newer(installed.current()), Ok(false));
    assert_eq!(local(tmp.path(), &job).unwrap(), (installed, false));
    println!("verified {} · {} bytes", latest.tag, latest.bytes);
}
