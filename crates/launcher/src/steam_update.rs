//! Read-only Steam client information for the verified host and channel.
//! Only Steam downloads, verifies and applies packages.
use crate::{
    catalogue::steam_root, gamescope_x86, kv, read_bounded, regular_file, steam_paths::discover_at,
    SteamRoot, SteamRootState,
};
use std::{
    io::Read,
    path::Path,
    process::{Command, Stdio},
};
use wdeck_proxy::Route;

mod progress;
pub use progress::{Phase, Watch};

#[cfg(test)]
mod tests;

const LIMIT: usize = 256 * 1024;
const HOST: &str = "client-update.steamstatic.com";
const TRAILER: usize = 8;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Local {
    pub version: u64,
    pub channel: String,
    manifest: &'static str,
    root: Option<SteamRoot>,
}

fn selected(package: &Path, native: bool) -> Result<(&'static str, &'static str), String> {
    let path = package.join("beta");
    if native {
        return match std::fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(("稳定版", "steam_client_ubuntu12"))
            }
            Ok(meta) if meta.is_file() => {
                let data = read_bounded(&path, 128).map_err(|_| "无法确认 Steam 更新通道")?;
                if data.trim_ascii() == b"publicbeta" {
                    Ok(("公开测试版", "steam_client_publicbeta_ubuntu12"))
                } else {
                    Err("请在 Steam 中检查此更新通道".into())
                }
            }
            _ => Err("无法确认 Steam 更新通道".into()),
        };
    }
    let marker = read_bounded(&path, 128).map_err(|_| "无法确认 Steam 更新通道")?;
    match marker.trim_ascii() {
        b"steamdeck_stable" => Ok(("稳定版", "steam_client_steamdeck_stable_linuxarm64")),
        b"steamdeck_publicbeta" => {
            Ok(("公开测试版", "steam_client_steamdeck_publicbeta_linuxarm64"))
        }
        _ => Err("请在 Steam 中检查此更新通道".into()),
    }
}

fn version(data: &[u8], native: bool) -> Option<u64> {
    let values = kv::parse(data)?;
    let platform = if native { "ubuntu12" } else { "linuxarm64" };
    let text = values.get(platform)?.map()?.get("version")?.text()?;
    if text.starts_with('0') || !text.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

pub fn local(home: &Path) -> Result<Local, String> {
    if gamescope_x86() {
        let root = match discover_at(home).state {
            SteamRootState::Ready(root) => root,
            SteamRootState::Absent => return Err("未检测到 Steam".into()),
            SteamRootState::Unavailable(problem) => return Err(problem.message().into()),
        };
        let result = local_in(root.path(), Some(&root))?;
        if discover_at(home).state.ready() != Some(&root) {
            return Err("Steam 数据位置已变化，请重新检查".into());
        }
        return Ok(result);
    }
    let root = steam_root(home).ok_or("未检测到 Steam")?;
    local_in(&root, None)
}

fn local_in(root: &Path, native: Option<&SteamRoot>) -> Result<Local, String> {
    let package = root.join("package");
    let (channel, manifest) = selected(&package, native.is_some())?;
    // Old channel manifests survive branch switches. The .installed file is
    // an inventory, its VERSION is the file format, not the client build.
    let inventory = regular_file(&package.join(format!("{manifest}.installed")))
        .and_then(|f| f.metadata())
        .map_err(|_| "未检测到当前通道的 Steam 安装记录")?;
    if inventory.len() == 0 {
        return Err("Steam 安装记录不完整".into());
    }
    let data = read_bounded(&package.join(format!("{manifest}.manifest")), LIMIT)
        .map_err(|_| "无法读取 Steam 版本")?;
    let version = version(&data, native.is_some()).ok_or("无法识别 Steam 版本")?;
    if selected(&package, native.is_some())?.1 != manifest {
        return Err("Steam 更新通道已变化，请重新检查".into());
    }
    Ok(Local {
        version,
        channel: channel.into(),
        manifest,
        root: native.cloned(),
    })
}

fn request(local: &Local, route: &Route) -> Command {
    let mut cmd = Command::new("/usr/bin/curl");
    cmd.env_clear();
    route.apply(&mut cmd);
    cmd.args([
        "--disable",
        "--silent",
        "--globoff",
        "--proto",
        "=https",
        "--max-redirs",
        "0",
        "--connect-timeout",
        "5",
        "--max-time",
        "12",
        "--max-filesize",
        &LIMIT.to_string(),
        "--write-out",
        "\n%{http_code}\n%{http_connect}",
        "--",
    ])
    .arg(format!("https://{HOST}/{}", local.manifest))
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    cmd
}

/// The returned number is a hint from Valve's channel feed. Never consume
/// package names, download URLs or commands from this manifest.
pub fn check(local: &Local, route: &Route) -> Result<u64, String> {
    check_observed(local, route).0
}

/// Transport evidence is independent of the contents of the manifest.
pub fn check_observed(local: &Local, route: &Route) -> (Result<u64, String>, Option<bool>) {
    match fetch(local, route) {
        Ok((code, data)) => (
            response(local, code, &data),
            route.curl_evidence(HOST, code, &data),
        ),
        Err(error) => (Err(error), None),
    }
}

fn fetch(local: &Local, route: &Route) -> Result<(Option<i32>, Vec<u8>), String> {
    let mut child = request(local, route)
        .spawn()
        .map_err(|_| "无法启动 Steam 更新检查")?;
    let mut data = Vec::new();
    let read = child
        .stdout
        .take()
        .expect("piped stdout")
        .take((LIMIT + TRAILER + 1) as u64)
        .read_to_end(&mut data);
    if read.is_err() || data.len() > LIMIT + TRAILER {
        let _ = child.kill();
        let _ = child.wait();
        return Err("Steam 更新清单读取失败".into());
    }
    Ok((child.wait().ok().and_then(|s| s.code()), data))
}

fn response(local: &Local, code: Option<i32>, data: &[u8]) -> Result<u64, String> {
    match code {
        Some(0) => {
            let [body @ .., b'\n', b'2', b'0', b'0', b'\n', b'0'..=b'9', b'0'..=b'9', b'0'..=b'9'] =
                data
            else {
                return Err("Steam 更新服务不可用".into());
            };
            version(body, local.root.is_some()).ok_or_else(|| "无法识别 Steam 更新清单".into())
        }
        Some(28) => Err("Steam 更新检查超时".into()),
        Some(5 | 97) => Err("无法连接 Steam 客户端代理".into()),
        _ => Err("无法获取 Steam 更新清单".into()),
    }
}
