//! Local aggregate only. Run as the desktop user with the session's XDG environment.
use std::{
    collections::HashMap,
    io::Read,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::Instant,
};
use wdeck_browse::{
    data_dirs,
    icons::{Failure, Resolver},
    scan_desktop,
};

fn old_path(icon: &str, data: &[PathBuf]) -> Result<PathBuf, Failure> {
    if icon.is_empty() {
        return Err(Failure::MissingSource);
    }
    let path = Path::new(icon);
    let has_extension = path.extension().and_then(|s| s.to_str()).is_some_and(|s| {
        ["png", "svg", "xpm", "jpg", "jpeg", "webp"]
            .iter()
            .any(|ext| s.eq_ignore_ascii_case(ext))
    });
    if icon.len() <= 255
        && path.is_absolute()
        && !icon.split('/').any(|v| matches!(v, "." | ".."))
        && has_extension
        && path.is_file()
    {
        return Ok(path.to_owned());
    }
    if icon.len() > 255 || icon.contains(['/', '\\']) {
        return Err(Failure::NotFound);
    }
    let names = if has_extension {
        vec![icon.to_owned()]
    } else {
        ["png", "svg", "xpm"]
            .map(|ext| format!("{icon}.{ext}"))
            .to_vec()
    };
    for root in data {
        for dir in [
            "icons/hicolor/128x128/apps",
            "icons/hicolor/64x64/apps",
            "icons/hicolor/48x48/apps",
            "icons/hicolor/scalable/apps",
            "icons/hicolor/256x256/apps",
            "icons/hicolor/32x32/apps",
            "pixmaps",
        ] {
            for name in &names {
                let p = root.join(dir).join(name);
                if p.is_file() {
                    return Ok(p);
                }
            }
        }
    }
    Err(Failure::NotFound)
}

fn old_decode(path: &Path) -> Result<(), Failure> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| Failure::Unreadable)?;
    let meta = file.metadata().map_err(|_| Failure::Unreadable)?;
    let limit = 24 * 1024 * 1024;
    if !meta.is_file() || meta.len() > limit {
        return Err(Failure::Unreadable);
    }
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Failure::Unreadable)?;
    if bytes.len() as u64 > limit {
        return Err(Failure::Unreadable);
    }
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| Failure::Invalid)?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(100 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode().map_err(|_| Failure::Invalid)?;
    if image.width().max(image.height()) > 112 {
        std::hint::black_box(image.thumbnail(112, 112).into_rgba8());
    } else {
        std::hint::black_box(image.into_rgba8());
    }
    Ok(())
}

fn report(
    label: &str,
    steam: Result<(), Failure>,
    apps: impl Iterator<Item = Result<(), Failure>>,
) {
    let mut counts = [0; 5];
    for result in std::iter::once(steam).chain(apps) {
        counts[match result {
            Ok(()) => 0,
            Err(e) => e as usize + 1,
        }] += 1;
    }
    println!(
        "{label} shown={}/{} no_source={} not_found={} unreadable={} invalid={} steam={steam:?}",
        counts[0],
        counts.iter().sum::<usize>(),
        counts[1],
        counts[2],
        counts[3],
        counts[4]
    );
}

fn main() {
    let start = Instant::now();
    let (apps, steam) = scan_desktop();
    let scan = start.elapsed();
    let data = data_dirs();
    let mut old = HashMap::new();
    for app in &apps {
        old.entry(&app.icon)
            .or_insert_with(|| old_path(&app.icon, &data));
    }
    let old_scan = start.elapsed();
    let before = Instant::now();
    let old: HashMap<_, _> = old
        .into_iter()
        .map(|(name, result)| (name, result.and_then(|p| old_decode(&p))))
        .collect();
    let old_load = before.elapsed();
    let after = Instant::now();
    let resolver = Resolver::environment();
    let init = after.elapsed();
    let steam = resolver.load(&steam, true).map(drop);
    let mut new = HashMap::new();
    for app in &apps {
        new.entry(&app.icon)
            .or_insert_with(|| resolver.load(&app.icon, false).map(drop));
    }
    let new_load = after.elapsed();
    if std::env::args().nth(1).as_deref() == Some("--missing") {
        for (name, result) in &new {
            if let Err(reason) = result {
                let label = if !name.is_empty()
                    && name.len() <= 255
                    && name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || ".-_".contains(c))
                {
                    name.as_str()
                } else {
                    "[redacted]"
                };
                println!("missing icon={label} reason={reason:?}");
            }
        }
    }
    report(
        "before",
        Err(Failure::MissingSource),
        apps.iter().map(|a| old[&a.icon]),
    );
    report("after", steam, apps.iter().map(|a| new[&a.icon]));
    println!("scan_shared_us={} scan_plus_old_lookup_us={} old_decode_us={} new_worker_us={} including_theme_us={} distinct_icons={}",scan.as_micros(),old_scan.as_micros(),old_load.as_micros(),new_load.as_micros(),init.as_micros(),new.len());
}
