//! User-scoped launch hooks. Saving profile names or wDeck-only preferences
//! never takes ownership of system or Steam configuration. Inspection and
//! commit independently build the same bounded snapshot, without sourcing it.
mod entry;
mod files;
pub(crate) mod recovery;
mod templates;
pub use entry::proxy_entry;
#[cfg(test)]
mod tests;

use crate::{Scope, Settings, settings_path};
use files::{Change, Folder, Snapshot, read};
use sha2::{Digest, Sha256};
use std::{
    env, fmt, fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};
use templates::*;

const UNSAFE: &str = "代理目录或文件归属异常，请检查权限和链接";
const INVALID: &str = "代理值或用户路径不适合写入启动配置";
const CONFLICT: &str = "检测到无法安全接管的外部启动设置，已保留原文件";
const MODIFIED: &str = "代理启动文件已被外部修改，请先检查原文件";
const APPROVE: &str = "需要先确认接管已有代理配置";
const STALE: &str = "代理设置或启动文件已变化，请重新核对";
const RECOVERY: &str = "启动文件在保存期间发生变化，请核对代理设置和备份";
const MARK: &str = "# wDeck managed proxy ";
const TEMPLATE_STATIC: &str = "v1 ";
const TEMPLATE_DYNAMIC: &str = "v2 ";
const BASH: &str = "#!/usr/bin/bash\n";

#[derive(Debug)]
struct Reason(&'static str);

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for Reason {}
fn reject(text: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, Reason(text))
}

/// Only fixed, redacted messages are suitable for status bars.
pub fn message(err: &io::Error) -> Option<&'static str> {
    err.get_ref()?
        .downcast_ref::<Reason>()
        .map(|reason| reason.0)
}

#[derive(Clone, Debug, Eq, PartialEq, Default)]
pub struct Plan {
    digest: [u8; 32],
    conflicts: Vec<String>,
}
impl Plan {
    pub fn conflicts(&self) -> &[String] {
        &self.conflicts
    }
}

struct Paths {
    home: PathBuf,
    alias: Option<PathBuf>,
    config: PathBuf,
    data: PathBuf,
    vendor: Option<(PathBuf, u32)>,
}

// rpm-ostree may expose either spelling in HOME, XDG paths and legacy Exec
// entries. Only honor the root-owned /home -> /var/home prefix, never a link
// in a user's home or an arbitrary user-owned redirection.
fn home_paths(
    raw: &Path,
    link: &Path,
    real: &Path,
    uid: u32,
) -> io::Result<(PathBuf, Option<PathBuf>)> {
    let root = raw.canonicalize()?;
    let alias = if root.parent() == Some(real)
        && fs::symlink_metadata(link).is_ok_and(|s| s.is_symlink() && s.uid() == uid)
        && link.canonicalize().is_ok_and(|p| p == real)
        && fs::symlink_metadata(real)
            .is_ok_and(|s| s.is_dir() && s.uid() == uid && s.mode() & 0o022 == 0)
        && fs::read_link(link)
            .is_ok_and(|target| target == real || target == real.strip_prefix("/").unwrap_or(real))
    {
        Some(link.join(root.file_name().ok_or_else(|| reject(UNSAFE))?))
    } else {
        None
    };
    if raw != root && Some(raw) != alias.as_deref() {
        return Err(reject(UNSAFE));
    }
    Ok((root, alias))
}

fn rebase(path: &Path, home: &Path, alias: Option<&Path>) -> io::Result<PathBuf> {
    let rel = path
        .strip_prefix(home)
        .ok()
        .or_else(|| alias.and_then(|a| path.strip_prefix(a).ok()))
        .ok_or_else(|| reject(UNSAFE))?;
    if rel
        .components()
        .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return Err(reject(UNSAFE));
    }
    Ok(home.join(rel))
}

impl Paths {
    fn current(path: &Path) -> io::Result<Self> {
        let home = env::home_dir()
            .filter(|p| p.is_absolute())
            .ok_or_else(|| reject(UNSAFE))?;
        let config = path
            .parent()
            .and_then(Path::parent)
            .ok_or_else(|| reject(UNSAFE))?
            .to_path_buf();
        let data = env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| home.join(".local/share"));
        let (home, alias) = home_paths(&home, Path::new("/home"), Path::new("/var/home"), 0)?;
        let config = rebase(&config, &home, alias.as_deref())?;
        let data = rebase(&data, &home, alias.as_deref())?;
        let vendor = match fs::metadata(LAUNCHER) {
            Ok(st)
                if st.is_file()
                    && st.uid() == 0
                    && st.mode() & 0o022 == 0
                    && st.mode() & 0o111 != 0 =>
            {
                if env::var_os("STEAMCMD").is_some_and(|v| !v.is_empty()) {
                    return Err(reject(CONFLICT));
                }
                Some((PathBuf::from(DESKTOP), 0))
            }
            Ok(_) => return Err(reject(UNSAFE)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        Ok(Self {
            home,
            alias,
            config,
            data,
            vendor,
        })
    }
}

struct Edits {
    plan: Plan,
    changes: Vec<Change>,
    backup: PathBuf,
}

fn changed(old: Option<&Settings>, new: &Settings) -> io::Result<bool> {
    let old = old.filter(|s| s.managed(Scope::System));
    if !new.managed(Scope::System) {
        if old.is_some() {
            return Err(reject(STALE));
        }
        return Ok(false);
    }
    let Some(old) = old else {
        return Ok(true);
    };
    if old.is_per_network() != new.is_per_network() {
        return Ok(true);
    }
    if new.is_per_network() {
        return Ok(old == new);
    }
    // Re-selecting the current settings repairs missing or partially updated
    // hooks after an interruption before proxy.json was published. A genuine
    // edit confined to profile labels or wDeck still skips the integration.
    Ok(old == new
        || old.route(Scope::System)? != new.route(Scope::System)?
        || old.route(Scope::Steam)? != new.route(Scope::Steam)?)
}

/// Whether wDeck may create user-wide environment and external Steam launch hooks.
pub fn external_hooks_supported() -> bool {
    env::var_os("WDECK_PLATFORM").is_none_or(|value| value != "gamescope-x86_64")
}

pub fn inspect(settings: &Settings) -> io::Result<Plan> {
    if !external_hooks_supported() {
        return Ok(Plan::default());
    }
    let before = Settings::load()?;
    let mut settings = settings.clone();
    if !settings.is_per_network() && !settings.migration_pending() && !before.migration_pending() {
        settings.migrate_to_network(None)?;
    }
    if !changed(Some(&before), &settings)? {
        return Ok(Plan::default());
    }
    let paths = Paths::current(&settings_path()?)?;
    Ok(prepare(&paths, &settings, before.managed(Scope::System))?.plan)
}

pub(crate) fn apply(
    path: &Path,
    old: Option<&Settings>,
    new: &Settings,
    approval: Option<&Plan>,
    legacy: Option<&[u8]>,
    commit: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    if !external_hooks_supported() || !changed(old, new)? {
        if let Some(legacy) = legacy {
            recovery::capture(path, legacy, &[])?;
        }
        return commit();
    }
    let paths = Paths::current(path)?;
    let edits = prepare(&paths, new, old.is_some_and(|s| s.managed(Scope::System)))?;
    edits.check(approval)?;
    if let Some(legacy) = legacy {
        recovery::capture(path, legacy, &recovery::entries(&paths, &edits.changes)?)?;
    }
    files::transaction(&paths.home, &edits.backup, edits.changes, commit)
}

impl Edits {
    fn check(&self, approval: Option<&Plan>) -> io::Result<()> {
        if approval.is_some_and(|given| given != &self.plan) {
            return Err(reject(STALE));
        }
        if !self.plan.conflicts.is_empty() && approval.is_none() {
            return Err(reject(APPROVE));
        }
        Ok(())
    }

    #[cfg(test)]
    fn install(
        self,
        home: &Path,
        approval: Option<&Plan>,
        commit: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        self.check(approval)?;
        files::transaction(home, &self.backup, self.changes, commit)
    }
}

#[cfg(test)]
fn seal(body: &str, script: bool) -> Vec<u8> {
    seal_version(body, script, TEMPLATE_STATIC)
}

fn seal_version(body: &str, script: bool, version: &str) -> Vec<u8> {
    let hash = Sha256::digest(body.as_bytes());
    let header = if script { BASH } else { "" };
    format!("{header}{MARK}{version}{hash:x}\n{body}").into_bytes()
}

fn owned(file: &Snapshot, script: bool) -> io::Result<bool> {
    let bytes = file.text()?;
    let header = if script { BASH } else { "" };
    let Some(text) = bytes
        .strip_prefix(header)
        .and_then(|s| s.strip_prefix(MARK))
    else {
        if bytes.contains(MARK) {
            return Err(reject(MODIFIED));
        }
        return Ok(false);
    };
    let (marker, body) = text.split_once('\n').ok_or_else(|| reject(MODIFIED))?;
    let version = [TEMPLATE_STATIC, TEMPLATE_DYNAMIC]
        .into_iter()
        .find(|version| marker.starts_with(version))
        .ok_or_else(|| reject(MODIFIED))?;
    if seal_version(body, script, version) != file.bytes {
        return Err(reject(MODIFIED));
    }
    Ok(true)
}

struct Builder<'a> {
    paths: &'a Paths,
    edits: Edits,
    hash: Sha256,
    version: &'static str,
}
impl Builder<'_> {
    fn observe(&mut self, path: &Path, previous: Option<&Snapshot>) {
        self.hash.update(path.as_os_str().as_encoded_bytes());
        self.hash.update([0]);
        if let Some(old) = previous {
            old.fingerprint(&mut self.hash);
        }
    }

    // An external setting loaded after our override would silently win.
    // Earlier settings remain intact, with explicit consent on takeover.
    fn inspect_env(&mut self, target: &Path, first: bool) -> io::Result<()> {
        let folder = target.parent().ok_or_else(|| reject(UNSAFE))?;
        let Some(dir) = Folder::at(&self.paths.home, folder, false)? else {
            return Ok(());
        };
        let mut names = Vec::new();
        for entry in fs::read_dir(dir.path())? {
            let name = entry?.file_name();
            let path = folder.join(name);
            if path == target || path.extension() != target.extension() {
                continue;
            }
            if names.len() >= 128 {
                return Err(reject(CONFLICT));
            }
            names.push(path);
        }
        names.sort();
        let mut global = false;
        for path in names {
            let data = read(&self.paths.home, &path)?.ok_or_else(|| reject(STALE))?;
            let text = data.text()?.replace("\\\n", "");
            let mut has_proxy = false;
            for key in text.lines().flat_map(edited_keys) {
                if matches!(key, "STEAMCMD" | "CLIENTCMD") && self.paths.vendor.is_some() {
                    return Err(reject(CONFLICT));
                }
                if proxy_key(key) {
                    if path.as_path() > target {
                        return Err(reject(CONFLICT));
                    }
                    global = true;
                    has_proxy = true;
                }
            }
            if has_proxy {
                self.observe(&path, Some(&data));
            }
        }
        if global && first {
            self.edits.plan.conflicts.push(
                if target.extension().is_some_and(|s| s == "sh") {
                    "桌面已有代理设置，将保留原脚本并优先使用 wDeck 设置"
                } else {
                    "会话已有代理设置，将保留原文件并优先使用 wDeck 设置"
                }
                .into(),
            );
        }
        Ok(())
    }

    fn add(
        &mut self,
        path: PathBuf,
        body: String,
        script: bool,
        foreign: Option<(&'static str, &'static str)>,
    ) -> io::Result<()> {
        let prior = read(&self.paths.home, &path)?;
        self.observe(&path, prior.as_ref());
        let contents = seal_version(&body, script, self.version);
        self.hash.update(Sha256::digest(&contents));
        let mode = if script { 0o700 } else { 0o600 };
        let mut backup = None;
        if let Some(file) = &prior {
            if !owned(file, script)? {
                let (name, note) = foreign.ok_or_else(|| reject(CONFLICT))?;
                if name == "steam" && !legacy_exports(file.text()?) {
                    return Err(reject(CONFLICT));
                }
                if name == "steam.desktop"
                    && desktop(
                        file.text()?,
                        absolute(&self.paths.data.join(WRAPPER))?,
                        absolute(&self.paths.home)?,
                        self.paths.alias.as_deref().map(absolute).transpose()?,
                    )? != body
                {
                    return Err(reject(STALE));
                }
                self.edits.plan.conflicts.push(note.into());
                backup = Some(name);
            }
            if file.bytes == contents && file.mode == mode {
                return Ok(());
            }
        }
        self.edits.changes.push(Change {
            path,
            original: prior,
            contents: Some(contents),
            mode,
            backup,
        });
        Ok(())
    }

    fn steam(&mut self, settings: &Settings, vendor: &Path, uid: u32) -> io::Result<()> {
        let paths = self.paths;
        let wrapper_path = paths.data.join(WRAPPER);
        let wrapper = absolute(&wrapper_path)?;
        let home = absolute(&paths.home)?;
        let alias = paths.alias.as_deref().map(absolute).transpose()?;
        let system_file = Snapshot::vendor(vendor, uid)?.ok_or_else(|| reject(CONFLICT))?;
        self.observe(vendor, Some(&system_file));
        let dest = paths.data.join(ENTRY);
        let existing = read(&paths.home, &dest)?;
        let body = if let Some(file) = &existing {
            if owned(file, false)? {
                // A previously adopted desktop file may include user metadata.
                // Retain it while the wrapper path and launch contract match.
                let (_, body) = file
                    .text()?
                    .split_once('\n')
                    .ok_or_else(|| reject(MODIFIED))?;
                if !body
                    .lines()
                    .any(|s| s.starts_with(&format!("Exec={wrapper} --desktop")))
                {
                    return Err(reject(MODIFIED));
                }
                body.to_owned()
            } else {
                desktop(file.text()?, wrapper, home, alias)?
            }
        } else {
            desktop(system_file.text()?, wrapper, home, alias)?
        };
        let (launch, session) = if settings.is_per_network() {
            let config = absolute(&paths.config)?;
            let executable = proxy_executable(paths);
            let login = absolute(&executable)?;
            (
                dynamic_launcher(login, config),
                dynamic_gamescope(
                    wrapper,
                    login,
                    config,
                    absolute(&paths.config.join(PLASMA))?,
                )?,
            )
        } else {
            let route = settings.route(Scope::Steam)?;
            (launcher(&route)?, gamescope(wrapper, &route)?)
        };
        self.add(wrapper_path.clone(), launch, true, None)?;
        self.add(
            paths.config.join(SESSION),
            session,
            false,
            Some(("steam", "原版游戏模式已有 Steam 代理，将备份并接管")),
        )?;
        self.add(
            dest,
            body,
            false,
            Some((
                "steam.desktop",
                "已存在 Steam 桌面入口，将备份后保留原有操作和参数",
            )),
        )?;
        Ok(())
    }
}

fn proxy_executable(paths: &Paths) -> PathBuf {
    // The install and activation tools use this path independently of XDG_DATA_HOME.
    paths
        .home
        .join(".local/share/wdeck/current/bin/wdeck-session")
}

fn prepare(paths: &Paths, settings: &Settings, managed: bool) -> io::Result<Edits> {
    let mut builder = Builder {
        paths,
        hash: Sha256::new(),
        version: if settings.is_per_network() {
            TEMPLATE_DYNAMIC
        } else {
            TEMPLATE_STATIC
        },
        edits: Edits {
            plan: Plan::default(),
            changes: Vec::new(),
            backup: paths.config.join("wdeck/proxy-backups"),
        },
    };
    let env = paths.config.join(ENV);
    let kde = paths.config.join(PLASMA);
    builder.inspect_env(&env, !managed)?;
    builder.inspect_env(&kde, !managed)?;
    // Set Steam's independent hooks first. If a legacy config is present
    // the plan cannot be installed until it has been explicitly approved.
    if let Some((vendor, uid)) = &paths.vendor {
        builder.steam(settings, vendor, *uid)?;
    }
    let (login, static_env) = if settings.is_per_network() {
        let executable = proxy_executable(paths);
        let direct = crate::Route::Direct {
            no_proxy: String::new(),
        };
        (
            desktop_login(absolute(&executable)?, absolute(&paths.config)?)?,
            environment(&direct, false)?,
        )
    } else {
        let system = settings.route(Scope::System)?;
        (environment(&system, true)?, environment(&system, false)?)
    };
    builder.add(kde, login, false, None)?;
    builder.add(env, static_env, false, None)?;
    builder.edits.plan.digest = builder.hash.finalize().into();
    Ok(builder.edits)
}
