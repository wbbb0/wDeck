#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

#[test]
fn gamescope_rejects_armada_audio_recovery_before_login_or_ui() {
    let home = tempfile::tempdir().unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_wdeck-session"))
        .env_clear()
        .env("HOME", home.path())
        .env("WDECK_MANAGED", "1")
        .env("WDECK_PLATFORM", "gamescope-x86_64")
        .arg("--recover-audio")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--recover-audio"));
    assert!(home.path().read_dir().unwrap().next().is_none());
}
