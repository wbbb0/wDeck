#![cfg(target_os = "linux")]
use std::process::Command;

fn host() -> Command {
    Command::new(env!("CARGO_BIN_EXE_wdeck-game-host"))
}

#[test]
fn nested_host_tracks_detached_grandchild_and_preserves_arguments() {
    let temp = tempfile::tempdir().unwrap();
    let output = temp.path().join("テスト trailer");
    let literal = "sample ; program $(untouched) $HOME";
    let mut process = host()
        .arg("/bin/sh")
        .args([
            "-c",
            r#"setsid /bin/sh -c 'sleep 0.15; printf %s "$2" > "$1"' child "$1" "$2" & exit 0"#,
            "launch",
        ])
        .arg(&output)
        .arg(literal)
        .spawn()
        .unwrap();
    assert!(process.wait().unwrap().success());
    assert_eq!(std::fs::read_to_string(output).unwrap(), literal);
}

#[test]
fn nested_host_reports_failed_primary_or_detached_child() {
    for (script, status) in [("exit 17", 17), ("(sleep 0.02; exit 6) & exit 0", 1)] {
        assert_eq!(
            host()
                .args(["/bin/sh", "-c", script])
                .status()
                .unwrap()
                .code(),
            Some(status)
        );
    }
    assert_eq!(host().arg("relative").status().unwrap().code(), Some(125));
}
