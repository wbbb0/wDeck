use super::*;
use crate::{issue, patch::Target};
use std::{
    fs,
    os::unix::fs::{symlink, PermissionsExt},
    process::Command,
};

#[test]
fn only_supported_candidates_are_visible() {
    for name in ["x.zIP", "x.7Z", "x.rAr", "x.PART003.rar", "x.r00"] {
        assert!(available(Path::new(name)));
    }
    for name in ["x.7z.001", "x.zip.001", "x.rev", "x.tar", "x.zip.exe"] {
        assert!(!available(Path::new(name)));
    }
}

fn sample(cancel: &Cancellation) -> Result<Index> {
    Index::from_archive(
        [
            Ok(("wrap/dir/.hidden", Some(3))),
            Ok(("wrap/dir/empty", None)),
            Ok(("wrap/left", Some(0))),
            Ok(("wrap/right", Some(2))),
        ],
        4,
        Limits::default(),
        cancel,
    )
}

#[test]
fn selection_binds_snapshot_parent_and_complete_subtree() -> Result<()> {
    let cancel = Cancellation::default();
    let a = sample(&cancel)?;
    let stale = sample(&cancel)?;
    let wrap = a.children(None)?[0].id;
    let p = Some(wrap);
    let dir = a.children(p)?[0].id;
    let left = a.children(p)?[1].id;
    let right = a.children(p)?[2].id;
    for ids in [
        vec![],
        vec![dir, dir],
        vec![wrap],
        vec![stale.children(None)?[0].id],
    ] {
        assert!(Plan::new(&a, p, &ids, &cancel).is_err());
    }
    let temp = tempfile::tempdir()?;
    fs::create_dir_all(temp.path().join("dir/empty"))?;
    fs::write(temp.path().join("right"), b"ok")?;
    let plan = Plan::new(&a, p, &[right, dir], &cancel)?;
    let check = || {
        let actual = Folder::scan(
            temp.path(),
            &RootIdentity::capture(temp.path())?,
            Limits::default(),
            &cancel,
        )?;
        plan.check(&a, p, actual.index(), &cancel)
    };
    assert!(check().is_err());
    fs::write(temp.path().join("dir/.hidden"), b"bad-size")?;
    assert!(check().is_err());
    fs::write(temp.path().join("dir/.hidden"), b"yes")?;
    assert_eq!(check()?.len(), 2);
    fs::write(temp.path().join("left"), [])?;
    assert!(check().is_err());
    assert!(Plan::new(&a, Some(left), &[right], &cancel).is_err());
    Ok(())
}

#[test]
fn incomplete_manifest_or_extra_records_never_become_a_partial_index() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let out = Dir::open(temp.path())?;
    let read = || catalog::read(&out, Limits::default(), &Cancellation::default());
    let mut data = vec![1, 0, 0, 0, 1, 0, 2, 0, 0, 0, 0, 0, 0, 0, b'a'];
    let file = temp.path().join("members");
    fs::write(&file, &data)?;
    assert_eq!(read()?.children(None)?.len(), 1);
    data.push(0);
    fs::write(&file, &data)?;
    assert!(read().is_err());
    data[0] = 2;
    fs::write(&file, &data)?;
    assert!(read().is_err());
    data[0..4].copy_from_slice(&u32::MAX.to_le_bytes());
    fs::write(&file, &data)?;
    assert_eq!(issue(&read().err().unwrap()), Issue::Limit);
    Ok(())
}

#[test]
fn group_identity_missing_volume_and_same_bytes_replacement() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let first = temp.path().join("test.part1.rar");
    let second = temp.path().join("test.part2.rar");
    let data = b"Rar!\x1a\x07\x01\0";
    fs::write(&second, data)?;
    let source = Source::open(&second, Limits::default())?;
    let cancel = Cancellation::default();
    assert_eq!(
        issue(&source.read(None, &cancel).unwrap_err()),
        Issue::MissingVolume
    );
    fs::write(&first, data)?;
    let original = source.read(None, &cancel)?;
    assert_eq!(original.bytes, 16);
    fs::rename(&first, temp.path().join("old"))?;
    fs::write(&first, data)?;
    assert!(source.recheck(&original, &cancel).is_err());
    fs::remove_file(&first)?;
    symlink(temp.path().join("old"), &first)?;
    assert!(source.read(None, &cancel).is_err());
    cancel.cancel();
    assert_eq!(
        issue(&source.read(None, &cancel).unwrap_err()),
        Issue::Cancelled
    );
    Ok(())
}

fn backend(rar: bool) -> RarBackend {
    let var = |name| {
        std::env::var_os(name)
            .unwrap_or_else(|| panic!("missing {name}"))
            .into()
    };
    RarBackend {
        bubblewrap: var("WD_TEST_BWRAP"),
        worker: var("WD_TEST_ARCHIVE_WORKER"),
        library: var(if rar {
            "WD_TEST_LIBUNRAR"
        } else {
            "WD_TEST_LIBARCHIVE"
        }),
    }
}

fn scratch(root: &Path) -> Result<PathBuf> {
    let path = root.join("private");
    fs::create_dir(&path)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
    Ok(path)
}

fn zip(path: &Path, variant: &str) -> Result<()> {
    let status = Command::new("python3")
        .arg("-c")
        .arg(
            r#"
import sys,zipfile,stat
path, kind=sys.argv[1:]
if kind=='zip64': zipfile.ZIP64_LIMIT=1
with zipfile.ZipFile(path,'w') as z:
    z.writestr('wrap/说明.txt',b'ignore')
    z.writestr('wrap/Data/empty/',b'')
    z.writestr('wrap/Data/.hidden',b'use',compress_type=zipfile.ZIP_DEFLATED)
    z.writestr('wrap/last',b'file')
    if kind=='expand': z.writestr('wrap/big',bytes(65536),compress_type=zipfile.ZIP_DEFLATED)
    if kind=='escape': z.writestr('../outside',b'bad')
    if kind=='collision': z.writestr('wrap/LAST',b'bad')
    if kind=='link':
        m=zipfile.ZipInfo('link')
        m.external_attr=(stat.S_IFLNK | 0o777)<<16
        z.writestr(m,b'outside')
b=open(path,'rb').read()
if kind=='badcrc': b=b.replace(b'ignore',b'broken')
if kind=='truncated': b=b[:-22]
if kind=='nul': b=b.replace(b'wrap/last',b'wrap/l\0st')
if kind=='badcount': b=b[:-14]+b'\x01\0\x01\0'+b[-10:]
open(path,'wb').write(b)
"#,
        )
        .arg(path)
        .arg(variant)
        .status()?;
    assert!(status.success());
    Ok(())
}

#[test]
#[ignore = "requires Bubblewrap, the archive worker, libarchive and Python"]
fn sandbox_zip_complete_verification_selection_preview_and_cleanup() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let scratch = scratch(temp.path())?;
    let path = temp.path().join("patch.zip");
    let cancel = Cancellation::default();
    let scan = |limits| Archive::scan_with(backend(false), &path, &scratch, limits, None, &cancel);
    let clean = || assert_eq!(fs::read_dir(&scratch).unwrap().count(), 0);
    for variant in [
        "escape",
        "link",
        "collision",
        "badcrc",
        "truncated",
        "nul",
        "badcount",
    ] {
        zip(&path, variant)?;
        assert!(scan(Limits::default()).is_err(), "{variant}");
        clean();
    }
    zip(&path, "expand")?;
    assert!(fs::metadata(&path)?.len() < 2048);
    let small = Limits {
        bytes: 2048,
        ..Limits::default()
    };
    assert_eq!(issue(&scan(small).err().unwrap()), Issue::Limit);
    clean();
    zip(&path, "zip64")?;
    let large = scan(Limits::default())?;
    assert_eq!(large.index().children(None)?.len(), 1);
    zip(&path, "ok")?;
    let limits = Limits {
        entries: 4,
        ..Limits::default()
    };
    assert_eq!(issue(&scan(limits).err().unwrap()), Issue::Limit);
    let a = scan(Limits::default())?;
    clean();
    assert!(a.matches(
        &RootIdentity::capture(temp.path())?,
        &Stamp::of(&fs::metadata(&path)?)
    ));
    let p = Some(a.index().children(None)?[0].id);
    let data = a.index().children(p)?[0].id;
    let selection = a.extract(p, &[data], None, &cancel)?;
    let extracted = scratch.join(&selection._room.name).join("output");
    assert!(extracted.join("Data/empty").is_dir());
    assert_eq!(fs::read(extracted.join("Data/.hidden"))?, b"use");
    assert!(!extracted.join("last").exists());
    let game = temp.path().join("game");
    fs::create_dir(&game)?;
    let origin = RootIdentity::capture(&game)?;
    let preview = selection.folder().preview(
        None,
        selection.ids(),
        Target {
            game: &game,
            origin: &origin,
            subdirectory: None,
        },
        &cancel,
    )?;
    assert_eq!(
        (preview.added, preview.directories, preview.bytes),
        (1, 2, 3)
    );
    assert_eq!(fs::read_dir(&game)?.count(), 0);
    drop(selection);
    clean();
    a.verify(&cancel)?;
    a.recheck(&cancel)?;
    fs::write(&path, b"changed")?;
    assert!(a.recheck(&cancel).is_err());
    assert!(a.verify(&cancel).is_err());
    assert!(a.extract(p, &[data], None, &cancel).is_err());
    clean();
    Ok(())
}

// Synthetic libarchive fixtures. A solid 7z and an encrypted ZIP both
// contain wrap/left = "ignored!" followed by wrap/right = "right".
const SEVEN_ZIP: &[u8] =
    b"\x37\x7a\xbc\xaf\x27\x1c\x00\x03\xa8\xce\xe6\x59\x75\x00\x00\x00\x00\x00\x00\x00\
    \x20\x00\x00\x00\x00\x00\x00\x00\xe4\x2b\x42\xc7\x00\x34\x99\xca\x21\xea\x15\x16\
    \xd7\x8c\x00\x01\x9e\x03\x39\x12\xdd\x92\x3f\xff\x22\x22\x00\x00\x00\x00\x81\x33\
    \x07\xae\x0f\xcf\x80\xae\x0c\x0f\xeb\xea\x9e\x01\x0d\x62\x03\x8d\xd3\x4c\x42\x3f\
    \x0e\x6f\x48\xd6\x53\xe3\x22\x95\x63\x4b\x60\xf7\x2e\xfd\xb5\x82\x02\xdd\x30\x16\
    \x5a\x08\x3e\x29\x23\x23\x95\xd8\xc4\xbb\xd8\x8f\x50\x50\xe8\x03\x1b\x63\x41\xeb\
    \x2d\xb8\x90\x6b\x7e\x4f\x59\x2f\x68\xeb\xa5\x06\x90\x91\x34\xfb\xd3\x68\xd2\x96\
    \x4f\xb2\x3c\x9f\xff\xf8\xa7\x80\x00\x17\x06\x18\x01\x09\x5d\x00\x07\x0b\x01\x00\
    \x01\x23\x03\x01\x01\x05\x5d\x00\x00\x80\x00\x0c\x68\x0a\x01\x90\x83\x1b\xf8\x00\
    \x00";
const LOCKED: &[u8] =
    b"\x50\x4b\x03\x04\x14\x00\x09\x00\x08\x00\x00\x00\x21\x00\x00\x00\x00\x00\x00\x00\
    \x00\x00\x08\x00\x00\x00\x09\x00\x14\x00\x77\x72\x61\x70\x2f\x6c\x65\x66\x74\x55\
    \x54\x01\x00\x00\x75\x78\x0b\x00\x01\x04\x00\x00\x00\x00\x04\x00\x00\x00\x00\x64\
    \x1b\xd5\xcb\x24\x45\x69\x64\x97\xcd\x73\xf8\x02\xc0\xa8\x74\x81\x60\xd7\x7a\x74\
    \x60\x50\x4b\x07\x08\x05\x47\xd9\x0f\x16\x00\x00\x00\x08\x00\x00\x00\x50\x4b\x03\
    \x04\x14\x00\x09\x00\x08\x00\x00\x00\x21\x00\x00\x00\x00\x00\x00\x00\x00\x00\x05\
    \x00\x00\x00\x0a\x00\x14\x00\x77\x72\x61\x70\x2f\x72\x69\x67\x68\x74\x55\x54\x01\
    \x00\x00\x75\x78\x0b\x00\x01\x04\x00\x00\x00\x00\x04\x00\x00\x00\x00\x00\x6a\x68\
    \xe0\x50\x50\x46\xfa\xda\x1d\x12\xef\xd3\x2a\xb8\x37\xcf\xef\x2b\x50\x4b\x07\x08\
    \x14\x75\xca\xb4\x13\x00\x00\x00\x05\x00\x00\x00\x50\x4b\x01\x02\x14\x03\x14\x00\
    \x09\x00\x08\x00\x00\x00\x21\x00\x05\x47\xd9\x0f\x16\x00\x00\x00\x08\x00\x00\x00\
    \x09\x00\x14\x00\x00\x00\x00\x00\x00\x00\x00\x00\xa4\x81\x00\x00\x00\x00\x77\x72\
    \x61\x70\x2f\x6c\x65\x66\x74\x55\x54\x01\x00\x00\x75\x78\x0b\x00\x01\x04\x00\x00\
    \x00\x00\x04\x00\x00\x00\x00\x50\x4b\x01\x02\x14\x03\x14\x00\x09\x00\x08\x00\x00\
    \x00\x21\x00\x14\x75\xca\xb4\x13\x00\x00\x00\x05\x00\x00\x00\x0a\x00\x14\x00\x00\
    \x00\x00\x00\x00\x00\x00\x00\xa4\x81\x61\x00\x00\x00\x77\x72\x61\x70\x2f\x72\x69\
    \x67\x68\x74\x55\x54\x01\x00\x00\x75\x78\x0b\x00\x01\x04\x00\x00\x00\x00\x04\x00\
    \x00\x00\x00\x50\x4b\x05\x06\x00\x00\x00\x00\x02\x00\x02\x00\x97\x00\x00\x00\xc0\
    \x00\x00\x00\x00\x00";

#[test]
#[ignore = "requires Bubblewrap, the archive worker and libarchive"]
fn sandbox_solid_last_member_and_private_zip_password() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let scratch = scratch(temp.path())?;
    let cancel = Cancellation::default();
    for (name, data) in [("test.7z", SEVEN_ZIP), ("test.zip", LOCKED)] {
        let path = temp.path().join(name);
        fs::write(&path, data)?;
        let scan = |password| {
            Archive::scan_with(
                backend(false),
                &path,
                &scratch,
                Limits::default(),
                password,
                &cancel,
            )
        };
        let secret = SessionPassword::new("fixture".into())?;
        let wrong = SessionPassword::new("other".into())?;
        let pass = if name.ends_with("zip") {
            for (password, expected) in [
                (None, PasswordError::Required),
                (Some(&wrong), PasswordError::Incorrect),
            ] {
                let error = scan(password).err().unwrap();
                assert_eq!(error.downcast_ref::<PasswordError>(), Some(&expected));
                assert!(!format!("{error:?}").contains("other"));
            }
            Some(&secret)
        } else {
            None
        };
        let a = scan(pass)?;
        let p = Some(a.index().children(None)?[0].id);
        let last = a.index().children(p)?[1].id;
        let selection = a.extract(p, &[last], pass, &cancel)?;
        let dir = scratch.join(&selection._room.name).join("output");
        assert_eq!(fs::read(dir.join("right"))?, b"right");
        assert!(!dir.join("left").exists());
    }
    Ok(())
}

#[test]
#[ignore = "requires Bubblewrap, the archive worker and libunrar"]
fn sandbox_rar_only_writes_chosen_file() -> Result<()> {
    // Same synthetic store records as tests/rar_native.rs.
    let data = b"Rar!\x1a\x07\0\xcf\x90s\0\0\r\0\0\0\0\0\0\0\
        \xe7\xc0t\0\x80,\0\x05\0\0\0\x05\0\0\0\x03\xaf\x85\x95(\0\0\0\0\
        \x140\x0c\0\xa4\x81\0\0bin/game.EXEready\
        \x81$t\0\x80)\0\x07\0\0\0\x07\0\0\0\x03NA\xd4\xd6\0\0\0\0\
        \x140\t\0\xa4\x81\0\0notes.txtignored\xc4={\0@\x07\0";
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("test.rar");
    let scratch = scratch(temp.path())?;
    let cancel = Cancellation::default();
    fs::write(&path, data)?;
    let a = Archive::scan_with(
        backend(true),
        &path,
        &scratch,
        Limits::default(),
        None,
        &cancel,
    )?;
    let note = a.index().children(None)?[1].id;
    let selection = a.extract(None, &[note], None, &cancel)?;
    let dir = scratch.join(&selection._room.name).join("output");
    assert_eq!(fs::read(dir.join("notes.txt"))?, b"ignored");
    assert!(!dir.join("bin").exists());
    Ok(())
}

#[test]
#[ignore = "requires the encrypted four-volume fixture from tests/rar_native.rs"]
fn sandbox_split_rar_verifies_every_volume_from_later_selection() -> Result<()> {
    let fixture = PathBuf::from(std::env::var_os("WD_TEST_RAR_FIXTURE").unwrap());
    let temp = tempfile::tempdir()?;
    let scratch = scratch(temp.path())?;
    let cancel = Cancellation::default();
    for part in 1..=4 {
        let name = format!("bundle.part{part}.rar");
        fs::copy(fixture.join(&name), temp.path().join(&name))?;
    }
    let selected = temp.path().join("bundle.part3.rar");
    let scan = |pass| {
        Archive::scan_with(
            backend(true),
            &selected,
            &scratch,
            Limits::default(),
            pass,
            &cancel,
        )
    };
    let secret = SessionPassword::new("synthetic-wdeck-fixture".into())?;
    let wrong = SessionPassword::new("other".into())?;
    assert_eq!(issue(&scan(None).err().unwrap()), Issue::NeedPassword);
    assert_eq!(
        issue(&scan(Some(&wrong)).err().unwrap()),
        Issue::BadPassword
    );
    let a = scan(Some(&secret))?;
    assert_eq!(a.sources().count(), 4);
    let folder = a.index().children(None)?[0].id;
    let selection = a.extract(None, &[folder], Some(&secret), &cancel)?;
    let dir = scratch.join(&selection._room.name).join("output");
    let path = "日本語/セーブ.txt";
    assert_eq!(fs::read(dir.join(path))?, fs::read(fixture.join(path))?);
    assert!(!dir.join("fixture.bin").exists());
    fs::remove_file(temp.path().join("bundle.part2.rar"))?;
    assert!(a.recheck(&cancel).is_err());
    assert!(a.verify(&cancel).is_err());
    assert_eq!(
        issue(&scan(Some(&secret)).err().unwrap()),
        Issue::MissingVolume
    );
    Ok(())
}
