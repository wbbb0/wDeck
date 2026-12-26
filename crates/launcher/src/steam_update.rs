//! Read-only Steam client information. Checks use the exact channel selected
//! by the vendor launcher's -steamdeck client, never a game or SteamCMD feed.
//! Only Steam downloads, verifies and applies packages.
use crate::{catalogue::steam_root, kv, read_bounded, regular_file};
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

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Local {
    pub version: u64,
    pub channel: String,
    manifest: &'static str,
}

fn selected(package: &Path) -> Result<(&'static str, &'static str), String> {
    let marker = read_bounded(&package.join("beta"), 128).map_err(|_| "无法确认 Steam 更新通道")?;
    match marker.trim_ascii() {
        b"steamdeck_stable" => Ok(("稳定版", "steam_client_steamdeck_stable_linuxarm64")),
        b"steamdeck_publicbeta" => {
            Ok(("公开测试版", "steam_client_steamdeck_publicbeta_linuxarm64"))
        }
        _ => Err("请在 Steam 中检查此更新通道".into()),
    }
}

fn version(data: &[u8]) -> Option<u64> {
    let values = kv::parse(data)?;
    let text = values.get("linuxarm64")?.map()?.get("version")?.text()?;
    if text.starts_with('0') || !text.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

pub fn local(home: &Path) -> Result<Local, String> {
    let root = steam_root(home).ok_or("未检测到 Steam")?;
    let package = root.join("package");
    let (channel, manifest) = selected(&package)?;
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
    let version = version(&data).ok_or("无法识别 Steam 版本")?;
    if selected(&package)?.1 != manifest {
        return Err("Steam 更新通道已变化，请重新检查".into());
    }
    Ok(Local {
        version,
        channel: channel.into(),
        manifest,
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
        "\n%{http_code}",
        "--",
    ])
    .arg(format!(
        "https://client-update.steamstatic.com/{}",
        local.manifest
    ))
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    cmd
}

/// The returned number is a hint from Valve's channel feed. Never consume
/// package names, download URLs or commands from this manifest.
pub fn check(local: &Local, route: &Route) -> Result<u64, String> {
    let mut child = request(local, route)
        .spawn()
        .map_err(|_| "无法启动 Steam 更新检查")?;
    let mut data = Vec::new();
    let read = child
        .stdout
        .take()
        .expect("piped stdout")
        .take((LIMIT + 5) as u64)
        .read_to_end(&mut data);
    if read.is_err() || data.len() > LIMIT + 4 {
        let _ = child.kill();
        let _ = child.wait();
        return Err("Steam 更新清单读取失败".into());
    }
    match child.wait().ok().and_then(|s| s.code()) {
        Some(0) => {
            let body = data.strip_suffix(b"\n200").ok_or("Steam 更新服务不可用")?;
            version(body).ok_or_else(|| "无法识别 Steam 更新清单".into())
        }
        Some(28) => Err("Steam 更新检查超时".into()),
        Some(5 | 97) => Err("无法连接 Steam 客户端代理".into()),
        _ => Err("无法获取 Steam 更新清单".into()),
    }
}
