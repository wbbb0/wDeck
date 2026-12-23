//! Private locales for Wine on immutable hosts with only C/en_US installed.
//! Compile from the selected Steam runtime. No root access or global locale updates.
use crate::{read_bounded, LauncherError, Result};
use flate2::read::GzDecoder;
use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

fn platform(versions: &str) -> Option<String> {
    versions.lines().find_map(|line| {
        let mut columns = line.split_whitespace();
        if columns.next() != Some("steamrt4") {
            return None;
        }
        let value = columns.next()?;
        if value.len() > 80
            || !value.starts_with("4.")
            || !value.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        {
            return None;
        }
        Some(format!("steamrt4_platform_{value}/files/share/i18n"))
    })
}

fn command(name: &str) -> Command {
    let mut cmd = Command::new(name);
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::null());
    cmd
}

fn validate(path: &Path, locale: &str) -> bool {
    let dir = path.join(locale);
    if !fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir())
        || ![
            "LC_CTYPE",
            "LC_IDENTIFICATION",
            "LC_TIME",
            "LC_MESSAGES/SYS_LC_MESSAGES",
        ]
        .iter()
        .all(|file| fs::symlink_metadata(dir.join(file)).is_ok_and(|m| m.is_file()))
    {
        return false;
    }
    let mut cmd = command("/usr/bin/locale");
    cmd.env("LOCPATH", path)
        .env("LC_ALL", locale)
        .arg("charmap")
        .stdout(Stdio::piped());
    cmd.output()
        .is_ok_and(|out| out.status.success() && out.stdout == b"UTF-8\n")
}

fn compile(src: &Path, out: &Path, name: &str, lang: &str) -> io::Result<()> {
    let input = read_bounded(&src.join("charmaps/UTF-8.gz"), 4 << 20)?;
    let mut bytes = Vec::new();
    GzDecoder::new(input.as_slice())
        .take((12 << 20) + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 12 << 20 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let staging = tempfile::Builder::new()
        .prefix(".locale-")
        .tempdir_in(out)?;
    let map = staging.path().join("UTF-8");
    fs::File::create_new(&map)?.write_all(&bytes)?;
    let mut child = command("/usr/bin/localedef")
        .env("I18NPATH", src)
        .arg("--no-archive")
        .arg("-f")
        .arg(&map)
        .arg("-i")
        .arg(lang)
        .arg(staging.path().join(name))
        .spawn()?;
    let start = Instant::now();
    while child.try_wait()?.is_none() {
        if start.elapsed() > Duration::from_secs(10) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::ErrorKind::TimedOut.into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if !validate(staging.path(), name) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    fs::rename(staging.path().join(name), out.join(name))
}

pub(super) fn prepare(
    slr: &Path,
    cache: &Path,
    digest: &str,
    locale: &str,
) -> Result<Option<PathBuf>> {
    let lang = match locale {
        "ja_JP.UTF-8" => "ja_JP",
        "zh_CN.UTF-8" => "zh_CN",
        "zh_TW.UTF-8" => "zh_TW",
        _ => return Ok(None),
    };
    let runtime = slr.parent().ok_or(LauncherError::RuntimeUnavailable)?;
    let Ok(versions) = read_bounded(&runtime.join("VERSIONS.txt"), 1 << 20) else {
        return Ok(None);
    };
    let Some(sub) = platform(&String::from_utf8_lossy(&versions)) else {
        return Ok(None);
    };
    let target = cache.join(format!("locales-{digest}"));
    match fs::create_dir(&target) {
        Ok(()) => {}
        Err(e)
            if e.kind() == io::ErrorKind::AlreadyExists
                && fs::symlink_metadata(&target).is_ok_and(|m| m.is_dir()) => {}
        Err(_) => return Err(LauncherError::InvalidLocale),
    }
    if !validate(&target, locale) {
        let src = runtime
            .join(sub)
            .canonicalize()
            .map_err(|_| LauncherError::InvalidLocale)?;
        if !src.starts_with(runtime) {
            return Err(LauncherError::InvalidLocale);
        }
        compile(&src, &target, locale, lang).map_err(|_| LauncherError::InvalidLocale)?;
    }
    Ok(Some(target))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn locale_data_is_pinned_to_the_selected_runtime() {
        assert_eq!(
            platform("depot 4.3\nsteamrt4\t4.0.20261110.268882\tsteamrt4"),
            Some("steamrt4_platform_4.0.20261110.268882/files/share/i18n".to_string())
        );
        assert!(platform("steamrt4 4.0/../../../home").is_none());
        assert!(platform("depot 4.0").is_none());
    }
}
