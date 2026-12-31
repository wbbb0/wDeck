use super::*;
use crate::game::{launch, LaunchSpec, Runner};
use std::{os::unix::fs::symlink, process::Command};
use uuid::Uuid;

fn write_executable(path: &Path, contents: &[u8]) {
    let mut child = Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 700 \"$1\"", "runtime-fixture"])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write;
    child.stdin.take().unwrap().write_all(contents).unwrap();
    assert!(child.wait().unwrap().success());
}

fn stamp(arch: u16) -> [u8; 64] {
    let mut bytes = [0; 64];
    bytes[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    bytes[18..20].copy_from_slice(&arch.to_le_bytes());
    bytes
}

fn manifest(root: &Path, tool: Tool, flags: u32, build: u64) -> PathBuf {
    let install = root.join("steamapps/common").join(tool.directory);
    fs::create_dir_all(&install).unwrap();
    fs::write(root.join(format!("steamapps/appmanifest_{}.acf", tool.id)), format!(
        "\"AppState\" {{ \"appid\" \"{}\" \"installdir\" \"{}\" \"StateFlags\" \"{flags}\" \"buildid\" \"{build}\" }}",
        tool.id, tool.directory,
    )).unwrap();
    install
}

fn install(root: &Path, pair: &Pair) -> (PathBuf, PathBuf) {
    let proton = manifest(root, pair.proton, 4, 100);
    let slr = manifest(root, pair.runtime, 4, 200);
    fs::create_dir_all(proton.join("files/bin")).unwrap();
    fs::create_dir_all(slr.join("pressure-vessel/bin")).unwrap();
    fs::write(proton.join("version"), b"100 proton\n").unwrap();
    fs::write(slr.join("VERSIONS.txt"), b"runtime 200\n").unwrap();
    fs::write(proton.join("toolmanifest.vdf"), format!(
        "\"manifest\" {{ \"version\" \"2\" \"commandline\" \"/proton %verb%\" \"require_tool_appid\" \"{}\" }}",
        pair.runtime.id,
    )).unwrap();
    write_executable(&proton.join("proton"), b"#!/bin/sh\nexit 1\n");
    write_executable(&slr.join("_v2-entry-point"),
        b"#!/bin/sh\nprintf '%s\n' \"$@\" \"$STEAM_COMPAT_DATA_PATH\" \"$STEAM_COMPAT_TOOL_PATHS\" > report\n");
    write_executable(&proton.join("files/bin/wineserver"), &stamp(62));
    write_executable(
        &slr.join("pressure-vessel/bin/pressure-vessel-wrap"),
        &stamp(62),
    );
    (proton, slr)
}

#[test]
fn stable_x86_proton_pairs_by_exact_id_manifest_and_binary_architecture() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    let pair = &PAIRS[0];
    let (proton, slr) = install(root, pair);
    assert_eq!(x86_diagnostic(root).recommended, Some(pair.choice));
    let first = recommended_x86(root).unwrap();
    let bad = proton.join("files/bin/wineserver");
    write_executable(&bad, &stamp(183));
    assert_eq!(
        x86_diagnostic(root)
            .candidate(pair.choice)
            .unwrap()
            .availability,
        Err(RuntimeProblem::InvalidFiles)
    );
    write_executable(&bad, &stamp(62));
    fs::write(proton.join("toolmanifest.vdf"), b"\"manifest\" { \"version\" \"2\" \"commandline\" \"/proton %verb%\" \"require_tool_appid\" \"1628350\" }").unwrap();
    assert_eq!(
        x86_diagnostic(root)
            .candidate(pair.choice)
            .unwrap()
            .availability,
        Err(RuntimeProblem::InvalidFiles)
    );
    install(root, pair);
    manifest(root, pair.runtime, 6, 200);
    assert_eq!(recommended_x86(root), Err(LauncherError::RuntimeUpdating));
    manifest(root, pair.runtime, 4, 200);
    fs::write(
        slr.join("VERSIONS.txt"),
        b"runtime contents changed in place\n",
    )
    .unwrap();
    assert_ne!(recommended_x86(root).unwrap(), first);
}

#[test]
fn an_existing_proton_pin_can_use_the_other_supported_pair_or_fail_closed() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    let pair = &PAIRS[1];
    let (_, slr) = install(root, pair);
    let old = recommended_x86(root).unwrap();
    install(root, &PAIRS[0]);
    let diagnostic = x86_diagnostic(root);
    assert_eq!(
        diagnostic.recommended,
        Some(RuntimeChoice::GamescopeProton11)
    );
    assert_eq!(
        diagnostic.exact(&old).unwrap().choice,
        RuntimeChoice::GamescopeProton10
    );
    assert_eq!(
        x86_for_launch(root, Some(&old)).unwrap().slr,
        slr.join("_v2-entry-point")
    );
    assert!(matches!(
        x86_for_launch(root, None),
        Err(LauncherError::RuntimeApprovalRequired)
    ));
    fs::write(
        slr.join("VERSIONS.txt"),
        b"runtime contents changed in place\n",
    )
    .unwrap();
    assert!(matches!(
        x86_for_launch(root, Some(&old)),
        Err(LauncherError::RuntimeChanged)
    ));

    let other = tempfile::tempdir().unwrap();
    install(other.path(), &PAIRS[0]);
    fs::write(
        root.join("steamapps/libraryfolders.vdf"),
        format!(
            "\"libraryfolders\" {{ \"0\" {{ \"path\" \"{}\" }} \"1\" {{ \"path\" \"{}\" }} }}",
            root.display(),
            other.path().display(),
        ),
    )
    .unwrap();
    assert_eq!(
        x86_diagnostic(root)
            .candidate(PAIRS[0].choice)
            .unwrap()
            .availability,
        Err(RuntimeProblem::Ambiguous)
    );
}

#[test]
fn x86_runtime_refuses_a_tool_that_escapes_its_installation() {
    let home = tempfile::tempdir().unwrap();
    let (proton, _) = install(home.path(), &PAIRS[0]);
    let outside = home.path().join("outside");
    write_executable(&outside, b"#!/bin/sh\n");
    fs::remove_file(proton.join("proton")).unwrap();
    symlink(outside, proton.join("proton")).unwrap();
    assert_eq!(
        x86_diagnostic(home.path())
            .candidate(PAIRS[0].choice)
            .unwrap()
            .availability,
        Err(RuntimeProblem::InvalidFiles)
    );
}

#[test]
fn x86_proton_launch_uses_the_pinned_containers_and_private_prefix() {
    if !crate::isolated_test() {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let steam = home.path().join("Steam library");
    let (proton, slr) = install(&steam, &PAIRS[0]);
    let root = home.path().join("Game with spaces");
    fs::create_dir(&root).unwrap();
    let mut exe = [0; 88];
    exe[..2].copy_from_slice(b"MZ");
    exe[60] = 64;
    exe[64..68].copy_from_slice(b"PE\0\0");
    exe[68..70].copy_from_slice(&0x8664_u16.to_le_bytes());
    exe[86] = 2;
    let game = root.join("Entry Game.exe");
    fs::write(&game, exe).unwrap();
    let mut spec = LaunchSpec {
        install_id: Uuid::new_v4(),
        install_root: root.clone(),
        working_dir: None,
        entry: "Entry Game.exe".into(),
        args: vec!["two words".into()],
        locale: None,
        prefix_root: home.path().join("prefixes"),
        runner: Runner::ProtonX86 {
            steam_root: steam.clone(),
        },
        expected_runtime: None,
        cgroup: None,
    };
    assert!(matches!(
        launch(&spec),
        Err(LauncherError::RuntimeApprovalRequired)
    ));
    assert!(!spec.prefix_root.exists());
    spec.expected_runtime = Some(recommended_x86(&steam).unwrap());
    let mut run = launch(&spec).unwrap();
    assert!(run.wait().unwrap().success());
    let report = fs::read_to_string(root.join("report")).unwrap();
    let lines = report.lines().collect::<Vec<_>>();
    assert_eq!(&lines[..2], &["--verb=waitforexitandrun", "--"]);
    assert_eq!(Path::new(lines[2]), proton.join("proton"));
    assert_eq!(lines[3], "waitforexitandrun");
    assert_eq!(Path::new(lines[4]), game);
    assert_eq!(lines[5], "two words");
    assert_eq!(Some(Path::new(lines[6])), run.prefix());
    assert_eq!(
        std::env::split_paths(lines[7]).collect::<Vec<_>>(),
        vec![proton.clone(), slr]
    );
    drop(run);

    let entry_path = fs::canonicalize(proton.join("proton")).unwrap();
    let relocated = proton.join("relocated/proton");
    fs::create_dir(relocated.parent().unwrap()).unwrap();
    fs::rename(&entry_path, &relocated).unwrap();
    std::os::unix::fs::symlink(&relocated, &entry_path).unwrap();
    assert!(matches!(launch(&spec), Err(LauncherError::RuntimeChanged)));
    fs::remove_file(&entry_path).unwrap();
    fs::rename(relocated, entry_path).unwrap();

    let original_root = home.path().join("moved-steam");
    let result = super::super::launch_with(&spec, None, &[], || {
        fs::rename(&steam, &original_root).unwrap();
        fs::create_dir(&steam).unwrap();
        fs::rename(original_root.join("steamapps"), steam.join("steamapps")).unwrap();
        Ok(())
    });
    assert!(matches!(result, Err(LauncherError::RuntimeChanged)));
}
