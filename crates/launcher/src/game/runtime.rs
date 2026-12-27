//! Exact, version-aware Proton pairing for the two supported x86 Steam tools.
use super::{executable, resolve_tools, RuntimeFingerprint, ToolPaths};
use crate::{catalogue, gamescope_x86, kv, read_bounded, LauncherError, Result};
use sha2::{Digest, Sha256};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuntimeChoice {
    ArmadaProton11,
    GamescopeProton10,
    GamescopeProton11,
}

impl RuntimeChoice {
    pub fn label(self) -> &'static str {
        match self {
            Self::ArmadaProton11 => "Proton ARM64 · Steam Linux Runtime 4",
            Self::GamescopeProton10 => "Proton 10.0 · Steam Linux Runtime 3（sniper）",
            Self::GamescopeProton11 => "Proton 11.0 · Steam Linux Runtime 4",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuntimeProblem {
    ProtonMissing,
    RuntimeMissing,
    Updating,
    Ambiguous,
    InvalidFiles,
}

impl RuntimeProblem {
    pub fn message(self) -> &'static str {
        match self {
            Self::ProtonMissing => "请在 Steam 中安装这一版本的 Valve Proton",
            Self::RuntimeMissing => "此 Proton 所需的 Steam Linux Runtime 尚未安装",
            Self::Updating => "该运行器正在下载或更新，请等待 Steam 完成",
            Self::Ambiguous => "有多份同一运行器安装，请在 Steam 中核对库位置",
            Self::InvalidFiles => "无法验证运行器文件或库位置，请在 Steam 中检查安装",
        }
    }

    fn as_launch_error(self) -> LauncherError {
        match self {
            Self::Updating => LauncherError::RuntimeUpdating,
            _ => LauncherError::RuntimeUnavailable,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeCandidate {
    pub choice: RuntimeChoice,
    pub availability: std::result::Result<RuntimeFingerprint, RuntimeProblem>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RuntimeDiagnostic {
    pub candidates: Vec<RuntimeCandidate>,
    pub recommended: Option<RuntimeChoice>,
}

impl RuntimeDiagnostic {
    pub fn candidate(&self, choice: RuntimeChoice) -> Option<&RuntimeCandidate> {
        self.candidates.iter().find(|item| item.choice == choice)
    }

    pub fn recommended(&self) -> Option<&RuntimeCandidate> {
        self.candidate(self.recommended?)
    }

    pub fn exact(&self, fingerprint: &RuntimeFingerprint) -> Option<&RuntimeCandidate> {
        self.candidates
            .iter()
            .find(|item| item.availability.as_ref().ok() == Some(fingerprint))
    }
}

pub fn runtime_diagnostic(root: &Path) -> RuntimeDiagnostic {
    if gamescope_x86() {
        return x86_diagnostic(root);
    }
    let choice = RuntimeChoice::ArmadaProton11;
    let availability = resolve_tools(root)
        .map(|paths| paths.fingerprint)
        .map_err(|error| {
            if error == LauncherError::RuntimeUpdating {
                RuntimeProblem::Updating
            } else {
                RuntimeProblem::InvalidFiles
            }
        });
    let recommended = availability.as_ref().ok().map(|_| choice);
    RuntimeDiagnostic {
        candidates: vec![RuntimeCandidate {
            choice,
            availability,
        }],
        recommended,
    }
}

pub fn resolve_runtime_choice(root: &Path, choice: RuntimeChoice) -> Result<RuntimeFingerprint> {
    if gamescope_x86() {
        let pair = PAIRS
            .iter()
            .find(|pair| pair.choice == choice)
            .ok_or(LauncherError::RuntimeUnavailable)?;
        return X86Library::open(root)
            .and_then(|library| library.tools(pair))
            .map(|paths| paths.fingerprint)
            .map_err(RuntimeProblem::as_launch_error);
    }
    if choice != RuntimeChoice::ArmadaProton11 {
        return Err(LauncherError::RuntimeUnavailable);
    }
    resolve_tools(root).map(|paths| paths.fingerprint)
}

pub(super) fn recommended_x86(root: &Path) -> Result<RuntimeFingerprint> {
    let diagnostic = x86_diagnostic(root);
    if let Some(Ok(fingerprint)) = diagnostic.recommended().map(|ready| &ready.availability) {
        return Ok(fingerprint.clone());
    }
    if diagnostic
        .candidates
        .iter()
        .any(|item| item.availability == Err(RuntimeProblem::Updating))
    {
        return Err(LauncherError::RuntimeUpdating);
    }
    Err(LauncherError::RuntimeUnavailable)
}

fn x86_diagnostic(root: &Path) -> RuntimeDiagnostic {
    let library = X86Library::open(root);
    let candidates: Vec<_> = PAIRS
        .iter()
        .map(|pair| RuntimeCandidate {
            choice: pair.choice,
            availability: library
                .as_ref()
                .map_err(|problem| *problem)
                .and_then(|library| library.tools(pair))
                .map(|paths| paths.fingerprint),
        })
        .collect();
    let recommended = candidates
        .iter()
        .find(|item| item.availability.is_ok())
        .map(|ready| ready.choice);
    RuntimeDiagnostic {
        candidates,
        recommended,
    }
}

pub(super) fn x86_for_launch(root: &Path, pin: Option<&RuntimeFingerprint>) -> Result<ToolPaths> {
    let pin = pin.ok_or(LauncherError::RuntimeApprovalRequired)?;
    let library = X86Library::open(root).map_err(RuntimeProblem::as_launch_error)?;
    let available = PAIRS
        .iter()
        .map(|pair| library.tools(pair))
        .collect::<Vec<_>>();
    if let Some(paths) = available
        .into_iter()
        .find_map(|item| item.ok().filter(|paths| &paths.fingerprint == pin))
    {
        return Ok(paths);
    }
    Err(LauncherError::RuntimeChanged)
}

#[derive(Clone, Copy)]
struct Tool {
    id: u32,
    directory: &'static str,
}

struct Pair {
    choice: RuntimeChoice,
    proton: Tool,
    runtime: Tool,
}

const PAIRS: [Pair; 2] = [
    Pair {
        choice: RuntimeChoice::GamescopeProton11,
        proton: Tool {
            id: 4_628_710,
            directory: "Proton 11.0",
        },
        runtime: Tool {
            id: 4_183_110,
            directory: "SteamLinuxRuntime_4",
        },
    },
    Pair {
        choice: RuntimeChoice::GamescopeProton10,
        proton: Tool {
            id: 3_658_110,
            directory: "Proton 10.0",
        },
        runtime: Tool {
            id: 1_628_350,
            directory: "SteamLinuxRuntime_sniper",
        },
    },
];

type Checked<T> = std::result::Result<T, RuntimeProblem>;

struct X86Library {
    root: PathBuf,
    libraries: Vec<catalogue::SteamLibrary>,
}

impl X86Library {
    fn open(root: &Path) -> Checked<Self> {
        let root = root
            .canonicalize()
            .ok()
            .filter(|root| root.join("steamapps").is_dir())
            .ok_or(RuntimeProblem::InvalidFiles)?;
        let (libraries, _) = catalogue::library_roots(&root);
        Ok(Self { root, libraries })
    }

    fn tool(&self, tool: Tool, missing: RuntimeProblem) -> Checked<catalogue::SteamInstallation> {
        let mut installation = None;
        let filename = format!("appmanifest_{}.acf", tool.id);
        for library in self.libraries.iter().filter(|library| library.available) {
            let path = library.root.join("steamapps").join(&filename);
            match fs::symlink_metadata(&path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Ok(metadata) if metadata.is_file() => {}
                _ => return Err(RuntimeProblem::InvalidFiles),
            }
            if installation.is_some() {
                return Err(RuntimeProblem::Ambiguous);
            }
            let manifest = catalogue::manifest(&path, &library.root, tool.id)
                .filter(|manifest| manifest.directory == tool.directory)
                .ok_or(RuntimeProblem::InvalidFiles)?;
            if manifest.update_activity() || manifest.update_required() {
                return Err(RuntimeProblem::Updating);
            }
            let ready = manifest
                .ready()
                .filter(|entry| {
                    entry
                        .build_id
                        .as_deref()
                        .is_some_and(|build| build.bytes().any(|digit| digit != b'0'))
                })
                .ok_or(RuntimeProblem::InvalidFiles)?;
            installation = Some(ready);
        }
        installation.ok_or(missing)
    }

    fn tools(&self, pair: &Pair) -> Checked<ToolPaths> {
        let proton_install = self.tool(pair.proton, RuntimeProblem::ProtonMissing)?;
        let runtime_install = self.tool(pair.runtime, RuntimeProblem::RuntimeMissing)?;
        let proton_root = &proton_install.path;
        let runtime_root = &runtime_install.path;

        let proton = tool_file(proton_root, "proton", true)?;
        let slr = tool_file(runtime_root, "_v2-entry-point", true)?;
        let manifest_path = tool_file(proton_root, "toolmanifest.vdf", false)?;
        let manifest = contents(&manifest_path, 128 * 1024)?;
        let fields = kv::parse(&manifest).ok_or(RuntimeProblem::InvalidFiles)?;
        let info = fields
            .get("manifest")
            .and_then(kv::Value::map)
            .ok_or(RuntimeProblem::InvalidFiles)?;
        let value = |name| info.get(name).and_then(kv::Value::text);
        if value("version") != Some("2")
            || value("commandline") != Some("/proton %verb%")
            || value("require_tool_appid").and_then(|text| crate::app_id(text).ok())
                != Some(pair.runtime.id)
        {
            return Err(RuntimeProblem::InvalidFiles);
        }
        let wineserver = tool_file(proton_root, "files/bin/wineserver", true)?;
        let pv = tool_file(
            runtime_root,
            "pressure-vessel/bin/pressure-vessel-wrap",
            true,
        )?;

        let proton_build = proton_install
            .build_id
            .ok_or(RuntimeProblem::InvalidFiles)?;
        let runtime_build = runtime_install
            .build_id
            .ok_or(RuntimeProblem::InvalidFiles)?;
        let mut digest = Sha256::new();
        digest.update(b"wdeck-x86-64-proton-pair-v1\0");
        digest.update(pair.proton.id.to_le_bytes());
        digest.update(pair.runtime.id.to_le_bytes());
        for path in [&self.root, proton_root, runtime_root, &proton, &slr] {
            digest_blob(&mut digest, path.as_os_str().as_encoded_bytes());
        }
        for build in [&proton_build, &runtime_build] {
            digest_blob(&mut digest, build.as_bytes());
        }
        digest_blob(&mut digest, &manifest);
        for path in [
            proton.clone(),
            slr.clone(),
            tool_file(proton_root, "version", false)?,
            tool_file(runtime_root, "VERSIONS.txt", false)?,
        ] {
            digest_blob(&mut digest, &contents(&path, 1024 * 1024)?);
        }
        for binary in [wineserver, pv] {
            let bytes = contents(&binary, 16 * 1024 * 1024)?;
            if !x86_elf(&bytes) {
                return Err(RuntimeProblem::InvalidFiles);
            }
            digest_blob(&mut digest, &bytes);
        }
        Ok(ToolPaths {
            steam_root: self.root.clone(),
            proton,
            slr,
            fingerprint: RuntimeFingerprint {
                proton_build,
                runtime_build,
                digest: format!("{:x}", digest.finalize()),
            },
        })
    }
}

fn tool_file(root: &Path, name: &str, run: bool) -> Checked<PathBuf> {
    let path = root.join(name);
    let path = if run {
        executable(&path).ok()
    } else {
        path.canonicalize().ok()
    };
    path.filter(|path| path.starts_with(root) && path.is_file())
        .ok_or(RuntimeProblem::InvalidFiles)
}

fn contents(path: &Path, limit: usize) -> Checked<Vec<u8>> {
    read_bounded(path, limit)
        .ok()
        .filter(|bytes| !bytes.is_empty())
        .ok_or(RuntimeProblem::InvalidFiles)
}

fn x86_elf(bytes: &[u8]) -> bool {
    bytes.len() >= 64
        && bytes.starts_with(b"\x7fELF\x02\x01\x01")
        && bytes[18..20] == 62u16.to_le_bytes()
}

fn digest_blob(digest: &mut Sha256, bytes: &[u8]) {
    digest.update((bytes.len() as u64).to_le_bytes());
    digest.update(bytes);
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
