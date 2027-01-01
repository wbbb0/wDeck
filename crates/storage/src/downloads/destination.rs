use super::{changed, review, Destination, STAGING};
use crate::fs::Dir;
use crate::names::{absolute_path, forbidden, reserved};
use crate::{problem, Issue, Result, RootIdentity};
use std::ffi::OsStr;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use unicode_normalization::UnicodeNormalization;

impl Destination {
    /// Bind an existing selection. No directory or test file is created.
    pub fn select(path: &Path) -> Result<Self> {
        Self::capture(path, 0)
    }

    pub fn suggested() -> Result<Self> {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| problem(Issue::SourceUnavailable, "missing home directory"))?;
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| home.join(".config"));
        Self::suggestion(&home, &config)
    }

    pub(super) fn suggestion(home: &Path, config: &Path) -> Result<Self> {
        absolute_path(home)?;
        let configured = RootIdentity::open_local_dir(config)
            .and_then(|dir| dir.read(OsStr::new("user-dirs.dirs")))
            .and_then(|file| {
                let mut text = String::new();
                file.take(65537).read_to_string(&mut text)?;
                Ok(text)
            })
            .ok()
            .filter(|text| text.len() <= 65536)
            .and_then(|text| {
                text.lines().find_map(|line| {
                    let value = line
                        .trim()
                        .strip_prefix("XDG_DOWNLOAD_DIR=\"")?
                        .strip_suffix('"')?;
                    let path = value.strip_prefix("$HOME/").map_or_else(
                        || PathBuf::from(value),
                        |suffix| home.join(suffix.trim_start_matches('/')),
                    );
                    (path != home && absolute_path(&path).is_ok()).then_some(path)
                })
            });
        let downloads = configured.unwrap_or_else(|| home.join("Downloads"));
        // Never create a missing external mount point on the system disk.
        let max_missing = if downloads.parent() == Some(home) {
            2
        } else {
            1
        };
        Self::capture(&downloads.join("wDeck"), max_missing)
    }

    fn capture(path: &Path, max_missing: u8) -> Result<Self> {
        validate_path(path)?;
        for missing in 0..=max_missing {
            let ancestor = path.ancestors().nth(missing.into()).ok_or_else(changed)?;
            let dir = match RootIdentity::open_local_dir(ancestor) {
                Err(e) if e.kind() == io::ErrorKind::NotFound && missing < max_missing => continue,
                result => result.map_err(location_error)?,
            };
            writable(&dir)?;
            let origin = RootIdentity::from_dir(&dir)?;
            if !origin.supports_relocation() {
                return Err(problem(
                    Issue::Unsupported,
                    "download volume lacks birth times",
                ));
            }
            return Ok(Self {
                path: path.to_owned(),
                origin,
                missing,
            });
        }
        Err(changed())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn available(&self) -> Result<u64> {
        let dir = self.resolve(false)?;
        writable(&dir)?;
        Ok(dir.available()?)
    }

    pub(super) fn open(&self) -> Result<Dir> {
        if self.missing != 0 {
            return Err(review());
        }
        self.resolve(false)
    }

    pub(super) fn resolve(&self, create: bool) -> Result<Dir> {
        validate_path(&self.path)?;
        if self.missing > 2 || (self.missing != 0 && !self.path.ends_with("wDeck")) {
            return Err(changed());
        }
        let anchor = self
            .path
            .ancestors()
            .nth(self.missing.into())
            .ok_or_else(changed)?;
        let mut dir = self.origin.open_verified(anchor).map_err(location_error)?;
        for component in self.path.strip_prefix(anchor)?.iter() {
            let next = if create {
                let child = dir.ensure_child(component, 0o700)?;
                dir.sync()?;
                child
            } else {
                match dir.child(component) {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                    child => child?,
                }
            };
            if !self.origin.same_volume(&RootIdentity::from_dir(&next)?) {
                return Err(changed());
            }
            dir = next;
        }
        Ok(dir)
    }
}

fn validate_path(path: &Path) -> Result<()> {
    absolute_path(path)?;
    if path.iter().any(|name| name == STAGING) {
        return Err(problem(
            Issue::UnsafePath,
            "download destination inside staging",
        ));
    }
    Ok(())
}

fn writable(dir: &Dir) -> Result<()> {
    // Check the effective credentials and ACLs without touching the directory.
    let rc = unsafe {
        libc::faccessat(
            dir.raw_fd(),
            c".".as_ptr(),
            libc::W_OK | libc::X_OK,
            libc::AT_EACCESS,
        )
    };
    if rc != 0 {
        return Err(location_error(io::Error::last_os_error()));
    }
    Ok(())
}

fn location_error(error: io::Error) -> anyhow::Error {
    match error.kind() {
        io::ErrorKind::NotFound => {
            problem(Issue::SourceUnavailable, "download directory unavailable")
        }
        io::ErrorKind::InvalidData => changed(),
        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => {
            problem(Issue::UnsafePath, "download directory is not accessible")
        }
        _ => error.into(),
    }
}

/// Treat suggestions as untrusted basenames, never as directories or URLs.
pub fn safe_name(input: &str) -> String {
    let leaf = input.rsplit(['/', '\\']).next().unwrap_or("").trim();
    let clean: String = leaf
        .chars()
        .take(4096)
        .nfc()
        .map(|c| {
            let directional = matches!(c,
            '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' |
            '\u{061c}' | '\u{200e}' | '\u{200f}');
            if forbidden(c) || directional {
                '_'
            } else {
                c
            }
        })
        .collect();
    let base = clean.trim_matches(['.', ' ']);
    if base.is_empty() {
        return "download".to_owned();
    }
    candidate(base, "", 255)
}

fn candidate(name: &str, suffix: &str, limit: usize) -> String {
    let (stem, extension) = match name.rfind('.') {
        Some(i) if name.len() - i <= 64 && name.len() - i + suffix.len() + 5 <= limit => {
            (&name[..i], &name[i..])
        }
        _ => (name, ""),
    };
    let budget = limit - suffix.len() - extension.len();
    let mut cut = stem.floor_char_boundary(budget);
    let prefix = if reserved(&stem[..cut]) {
        cut = stem.floor_char_boundary(budget - 1);
        "_"
    } else {
        ""
    };
    format!(
        "{prefix}{}{suffix}{extension}",
        stem[..cut].trim_end_matches(['.', ' '])
    )
}

pub(super) fn unique(dir: &Dir, path: &Path, input: &str) -> Result<String> {
    let limit = (dir.filesystem_stats()?.f_namemax as usize)
        .min(255)
        .min(4094_usize.saturating_sub(path.as_os_str().len()));
    if limit < 16 {
        return Err(problem(Issue::Limit, "download path too long"));
    }
    let name = safe_name(input);
    for i in 1..=4096 {
        let suffix = if i == 1 {
            String::new()
        } else {
            format!(" ({i})")
        };
        let next = candidate(&name, &suffix, limit);
        if !dir.has_name(OsStr::new(&next))? {
            return Ok(next);
        }
    }
    Err(problem(Issue::Limit, "too many duplicate download names"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn xdg_is_lazy_and_binds_only_existing_directories() -> Result<()> {
        let home = tempdir()?;
        let config = home.path().join(".config");
        let fallback = Destination::suggestion(home.path(), &config)?;
        assert_eq!(fallback.path(), home.path().join("Downloads/wDeck"));
        assert!(fallback.available()? > 0);
        assert!(!home.path().join("Downloads").exists());
        fs::create_dir(&config)?;
        let file = config.join("user-dirs.dirs");
        fs::write(&file, "XDG_DOWNLOAD_DIR=\"$HOME/下载 文件\"\n")?;
        let selected = Destination::suggestion(home.path(), &config)?;
        assert_eq!(selected.path(), home.path().join("下载 文件/wDeck"));
        assert!(!selected.path().exists());
        let (stage, file_handle) = selected.create(uuid::Uuid::new_v4(), 1)?;
        drop(file_handle);
        assert_eq!(&Destination::select(selected.path())?, stage.destination());
        stage.discard()?;
        fs::write(&file, "XDG_DOWNLOAD_DIR=\"$HOME/../outside\"\n")?;
        assert_eq!(Destination::suggestion(home.path(), &config)?, fallback);
        Ok(())
    }
}
