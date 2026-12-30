use super::*;
use std::{
    fs::File,
    os::unix::fs::{FileExt, MetadataExt},
};
use wdeck_storage::{file_actions::private_component, portable_path_key, publication};

fn key(path: &Path) -> Result<String> {
    portable_path_key(path, 64).map_err(|_| Failure::Invalid)
}

impl Installation {
    pub(super) fn open(&self) -> Result<Dir> {
        let relative = self
            .root
            .strip_prefix(&self.library)
            .map_err(|_| Failure::Invalid)?;
        if relative.components().count() != 2
            || key(relative)?.split('/').any(private)
            || self
                .library
                .iter()
                .any(|c| c.eq_ignore_ascii_case("steamapps"))
        {
            return Err(Failure::Invalid);
        }
        let library = self.library_origin.open_verified(&self.library)?;
        let root = Dir::from_file(library.read_path(relative)?)?;
        for dir in [&library, &root] {
            let meta = dir.metadata()?;
            if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o022 != 0 {
                return Err(Failure::Invalid);
            }
        }
        if self.origin != RootIdentity::from_dir(&root)? || root.has_name("steamapps".as_ref())? {
            return Err(Failure::Expired);
        }
        Ok(root)
    }
}

fn private(name: &str) -> bool {
    name.starts_with('.')
        || private_component(name)
        || matches!(
            name,
            "steamapps"
                | "steam"
                | "steamuserdata"
                | "compatdata"
                | "prefix"
                | "pfx"
                | "drive_c"
                | "users"
                | "appdata"
                | "userdata"
                | "user data"
                | "save"
                | "saves"
                | "savedata"
                | "save data"
                | "saved"
                | "profiles"
                | "config"
                | "settings"
                | "cache"
                | "launcher"
                | "webview2"
                | "tmp"
                | "temp"
                | "logs"
                | "backup"
                | "backups"
                | "private"
                | "player"
        )
}

fn candidate(install: &Installation, path: &Path, excluded: &HashSet<String>) -> Result<bool> {
    let normalized = key(path)?;
    if normalized.split('/').any(private)
        || Path::new(&normalized)
            .ancestors()
            .filter_map(Path::to_str)
            .any(|p| excluded.contains(p))
    {
        return Ok(false);
    }
    if path == install.entry {
        return Ok(true);
    }
    if install.kind == EntryKind::Nup {
        return Ok(false);
    }
    // Unknown adjacent assets, archives, scripts and user-selected mixed
    // directories have no positive classification. Only binary companions in
    // known program locations are candidates, and still need a valid header.
    let parent = path.parent().ok_or(Failure::Invalid)?;
    let local = parent
        .strip_prefix(install.entry.parent().ok_or(Failure::Invalid)?)
        .unwrap_or(parent);
    let programs = local.iter().all(|part| {
        matches!(
            part.to_string_lossy().to_ascii_lowercase().as_str(),
            "bin"
                | "bin32"
                | "bin64"
                | "binaries"
                | "lib"
                | "lib64"
                | "win32"
                | "win64"
                | "x86"
                | "x64"
                | "x86_64"
                | "plugins"
        )
    });
    Ok(programs
        && (normalized.ends_with(".dll")
            || normalized.ends_with(".so")
            || normalized.ends_with(".exe")))
}

fn known_format(game: &Installation, proof: &Proof, file: &File) -> Result<bool> {
    let path = proof.path();
    // Session has verified the executable against the registered runner and
    // the NUP base title ID. Shell scripts can include local credentials.
    if path == game.entry && game.kind != EntryKind::NativeExecutable {
        return Ok(true);
    }
    let mut header = [0; 64];
    let n = file.read_at(&mut header, 0)?;
    if n < 4 {
        return Ok(false);
    }
    let ext = path
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    if path == game.entry || ext == "so" {
        return Ok(header.starts_with(b"\x7fELF"));
    }
    if n != header.len() || !header.starts_with(b"MZ") {
        return Ok(false);
    }
    let pos = u32::from_le_bytes(header[60..].try_into().map_err(|_| Failure::Invalid)?) as u64;
    let mut pe = [0; 24];
    if !(64..=16 * 1024 * 1024).contains(&pos) || file.read_at(&mut pe, pos)? != pe.len() {
        return Ok(false);
    }
    let flags = u16::from_le_bytes([pe[22], pe[23]]);
    Ok(pe.starts_with(b"PE\0\0") && flags & 2 != 0 && (flags & 0x2000 != 0) == (ext == "dll"))
}

impl Games {
    pub(super) fn contents(&self, game: &Installation) -> Result<Contents> {
        self.live()?;
        let root = game.open()?;
        let Publication { job, excluded } = self.authority.publication(game, &self.cancel)?;
        let excluded = excluded
            .iter()
            .map(|p| key(p))
            .collect::<Result<HashSet<_>>>()?;
        let mut files = publication::files(job, &self.cancel)
            .map_err(|_| Failure::Conflict("缺少有效发布清单，仅保留安装记录"))?;
        if game.kind == EntryKind::Nup && files.len() != 1 {
            return Err(Failure::Conflict("缺少独立游戏包的发布证明"));
        }
        let mut allowed = Vec::new();
        for file in files.drain(..) {
            self.live()?;
            if candidate(game, file.path(), &excluded)? {
                allowed.push(file)
            }
        }
        allowed.sort_unstable_by(|a, b| a.path().cmp(b.path()));
        Ok(Contents {
            root,
            files: allowed,
        })
    }
}

impl Contents {
    pub(super) fn inspect(
        &self,
        game: &Installation,
        proof: &Proof,
        eager: &mut u64,
        cancel: &Cancellation,
    ) -> Result<(Stamp, bool)> {
        let (file, stamp) = proof.open(&self.root).map_err(|_| Failure::Expired)?;
        if !known_format(game, proof, &file)? {
            return Err(Failure::Invalid);
        }
        let verified = proof.bytes() <= *eager;
        if verified {
            *eager -= proof.bytes();
            proof
                .verify(&self.root, stamp, cancel)
                .map_err(|_| Failure::Expired)?;
        }
        Ok((stamp, verified))
    }
}
