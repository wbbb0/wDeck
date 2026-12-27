use super::*;

fn fixture() -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir_all(root.join("steamapps/downloading")).unwrap();
    fs::create_dir_all(root.join("steamapps/common/Fixture")).unwrap();
    fs::write(root.join("steamapps/libraryfolders.vdf"), format!(
        "\"libraryfolders\" {{ \"0\" {{ \"path\" \"{}\" \"apps\" {{ \"17\" \"1\" \"18\" \"2\" }} }} }}",
        root.display()
    )).unwrap();
    fs::write(root.join("steamapps/appmanifest_17.acf"),
        "\"AppState\" { \"appid\" \"17\" \"name\" \"Fixture\" \"installdir\" \"Fixture\" \"StateFlags\" \"4\" }",
    ).unwrap();
    fs::create_dir(root.join("steamapps/downloading/21")).unwrap();
    temp
}

#[test]
fn physical_presence_and_index_only_entries_have_separate_states() {
    let temp = fixture();
    let scan = SteamPresence::scan(temp.path(), &BTreeSet::from([17, 18, 21, 33])).unwrap();
    assert!(scan.complete());
    assert_eq!(scan.state(17), SteamPresenceKind::Installed);
    assert_eq!(scan.state(18), SteamPresenceKind::Unknown);
    assert_eq!(scan.state(21), SteamPresenceKind::Working);
    assert_eq!(scan.state(33), SteamPresenceKind::Absent);
    assert_eq!(scan.state(34), SteamPresenceKind::Unknown);
    assert!(scan
        .verify_absent(33, Instant::now() + Duration::from_secs(2))
        .is_ok());
    fs::create_dir(temp.path().join("steamapps/downloading/33")).unwrap();
    assert!(scan
        .verify_absent(33, Instant::now() + Duration::from_secs(2))
        .is_err());
}

#[test]
fn conflicting_libraries_never_authorize_a_second_install() {
    let temp = fixture();
    let root = temp.path();
    let other = root.join("other");
    fs::create_dir_all(other.join("steamapps/downloading")).unwrap();
    fs::copy(
        root.join("steamapps/appmanifest_17.acf"),
        other.join("steamapps/appmanifest_17.acf"),
    )
    .unwrap();
    fs::write(root.join("steamapps/libraryfolders.vdf"), format!(
        "\"libraryfolders\" {{\n \"0\" {{ \"path\" \"{}\" \"apps\" {{ }} }}\n \"1\" {{ \"path\" \"{}\" \"apps\" {{ }} }}\n}}",
        root.display(), other.display()
    )).unwrap();
    let scan = SteamPresence::scan(root, &BTreeSet::from([17])).unwrap();
    assert_eq!(scan.state(17), SteamPresenceKind::Unknown);
    assert!(scan
        .verify_absent(17, Instant::now() + Duration::from_secs(2))
        .is_err());
}
