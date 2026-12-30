use super::*;
use std::{fs, os::unix::fs::symlink};

fn write(path: &Path, data: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, data).unwrap();
}

fn png(path: &Path, code: u8) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    RgbaImage::from_pixel(12, 8, image::Rgba([code, 5, 18, 255]))
        .save(path)
        .unwrap();
}

fn pixel(resolver: &Resolver, name: &str) -> u8 {
    resolver.load(name, false).unwrap().get_pixel(0, 0).0[0]
}

#[test]
fn mounted_network_ancestors_are_rejected_before_probing() {
    let table="1 0 0:1 / / rw - ext4 test rw\n2 1 0:2 / /net rw - autofs x rw\n3 2 0:3 / /net/local rw - tmpfs test rw\n";
    let local = Local::from_table(table);
    assert!(!local.allows(Path::new("/net/local/icon.png")));
    assert!(!local.allows(Path::new("/run/user/1000/gvfs/icon.png")));
    assert!(local.allows(Path::new("/apps/icons/photo.png")));
    assert!(!Local::from_table("").allows(Path::new("/apps/icons/photo.png")));
}

#[test]
fn merged_roots_scale_inheritance_and_cycle() {
    let tmp = tempfile::tempdir().unwrap();
    let system = tmp.path().join("system");
    let user = tmp.path().join("user");
    write(&system.join("icons/test/index.theme"),"[Icon Theme]\nDirectories=small,large\nScaledDirectories=hidpi\nInherits=base\n[large]\nSize=96\nType=Fixed\n[small]\nSize=32\nType=Fixed\n[hidpi]\nSize=48\nScale=2\n");
    write(&system.join("icons/base/index.theme"),"[Icon Theme]\nDirectories=any\nInherits=test\n[any]\nType=Scalable\nSize=32\nMinSize=16\nMaxSize=512\n");
    png(&user.join("icons/test/small/app.png"), 1);
    png(&system.join("icons/test/large/app.png"), 2);
    png(&system.join("icons/test/hidpi/app.png"), 3);
    let first = user.join("icons/test/hidpi/app.png");
    png(&first, 4);
    png(&system.join("icons/base/any/base.png"), 5);
    png(&user.join("icons/hicolor/48x48/apps/base.png"), 6);
    png(&user.join("icons/hicolor/48x48/apps/client.png"), 7);
    png(&system.join("pixmaps/last.png"), 8);
    write(
        &system.join("icons/test/hidpi/last-symbolic.svg"),
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="12" height="12"><rect width="12" height="12" fill="red"/></svg>"#,
    );
    symlink(
        "last-symbolic.svg",
        system.join("icons/test/hidpi/alias-symbolic.svg"),
    )
    .unwrap();
    let r = Resolver::new(Local(vec![]), vec![user, system], None, Some("test"));
    assert_eq!(pixel(&r, "app"), 4);
    write(&first, "bad");
    assert_eq!(pixel(&r, "app"), 3);
    assert_eq!(pixel(&r, "base"), 5);
    assert_eq!(pixel(&r, "client"), 7);
    assert_eq!(pixel(&r, "last"), 8);
    assert_eq!(pixel(&r, "alias"), 255);
    assert_eq!(r.load("", false), Err(Failure::MissingSource));
    assert_eq!(r.load("missing", false), Err(Failure::NotFound));
}

#[test]
fn valid_alias_regular_absolute_export_escape_cycle_and_special_file() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("flatpak/exports/share");
    let apps = root.join("icons/hicolor/128x128/apps");
    let source = tmp
        .path()
        .join("flatpak/app/id/arch/stable/version/export/share/icons/hicolor/128x128/apps/id.png");
    let external = tmp.path().join("private.png");
    png(&external, 1);
    png(&source, 2);
    png(&apps.join("steam.png"), 3);
    symlink("steam.png", apps.join("good.png")).unwrap();
    symlink(&source, apps.join("id.png")).unwrap();
    let app = tmp.path().join("flatpak/app/id");
    symlink("arch/stable", app.join("current")).unwrap();
    symlink("version", app.join("arch/stable/active")).unwrap();
    symlink(
        app.join("current/active/export/share/icons/hicolor/128x128/apps/id.png"),
        apps.join("export.png"),
    )
    .unwrap();
    symlink(
        app.join("current/active/files/private.png"),
        apps.join("private.png"),
    )
    .unwrap();
    symlink(&external, apps.join("escape.png")).unwrap();
    symlink("cycle.png", apps.join("cycle.png")).unwrap();
    let fifo = apps.join("fifo.png");
    let name = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: the path is a live NUL-terminated byte string inside the temporary directory.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let r = Resolver::new(Local(vec![]), vec![root], None, None);
    assert_eq!(pixel(&r, "good"), 3);
    assert_eq!(pixel(&r, "id"), 2);
    assert_eq!(pixel(&r, "export"), 2);
    assert_eq!(r.load("private", false), Err(Failure::Unreadable));
    assert_eq!(pixel(&r, external.to_str().unwrap()), 1);
    assert_eq!(r.load("invalid", true).unwrap().get_pixel(0, 0).0[0], 3);
    for name in ["fifo", "escape", "cycle"] {
        assert_eq!(r.load(name, false), Err(Failure::Unreadable));
    }
    for name in [
        "file:///etc/test.png",
        "../private.png",
        "a/b",
        "https://invalid/icon.png",
    ] {
        assert_eq!(r.load(name, false), Err(Failure::MissingSource));
    }
}

#[test]
fn svg_preserves_aspect_and_straight_alpha_rejects_external_images_and_oversize() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("pixmaps");
    write(
        &p.join("ok.svg"),
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="16"><rect width="32" height="16" fill="#ff0000" opacity=".5"/></svg>"##,
    );
    write(&p.join("ok.png"), "bad");
    for (id, url) in [
        ("remote", "https://example.invalid"),
        ("local", "file:///tmp/image.png"),
        ("inline", "data:image/png;base64,AA=="),
    ] {
        write(
            &p.join(format!("{id}.svg")),
            &format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg"><rect width="2" height="2"/><image href="{url}"/></svg>"#
            ),
        );
    }
    write(&p.join("huge.svg"), &" ".repeat(512 * 1024 + 1));
    write(&p.join("only.xpm"), "unsupported");
    let r = Resolver::new(Local(vec![]), vec![tmp.path().into()], None, None);
    let image = r.load("ok.png", false).unwrap();
    assert_eq!(image.dimensions(), (EDGE, EDGE / 2));
    assert_eq!(image.get_pixel(20, 20).0, [255, 0, 0, 128]);
    for name in ["remote", "local", "inline", "only.xpm"] {
        assert_eq!(r.load(name, false), Err(Failure::Invalid));
    }
    assert_eq!(r.load("huge", false), Err(Failure::Unreadable));
}
