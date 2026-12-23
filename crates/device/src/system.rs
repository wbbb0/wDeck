use crate::{clean, command, DeviceError, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

const QUERY_TIMEOUT: Duration = Duration::from_secs(3);
pub(crate) const MAIN: &str = "ae94000.dsi.0";
pub(crate) const BOTTOM: &str = "sy7758-backlight";
const BOTTOM_PREFERENCE: &str = "/etc/armada/bottom-screen-brightness";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Backlight {
    pub max: u32,
    pub requested: u32,
    pub actual: u32,
    pub percent: u8,
    pub write_blocked: bool,
}

pub(crate) fn backlight(node: &str) -> Option<Backlight> {
    if !matches!(node, MAIN | BOTTOM) {
        return None;
    }
    read_backlight(
        &Path::new("/sys/class/backlight").join(node),
        node == BOTTOM && Path::new(BOTTOM_PREFERENCE).exists(),
    )
}

fn read_backlight(path: &Path, write_blocked: bool) -> Option<Backlight> {
    let max = text(&path.join("max_brightness"))?.parse::<u32>().ok()?;
    let requested = text(&path.join("brightness"))?.parse::<u32>().ok()?;
    let actual = text(&path.join("actual_brightness"))?.parse::<u32>().ok()?;
    if max == 0 || requested > max || actual > max {
        return None;
    }
    let percent = (u64::from(actual) * 100 / u64::from(max)) as u8;
    Some(Backlight {
        max,
        requested,
        actual,
        percent,
        write_blocked,
    })
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct PowerState {
    pub battery_percent: Option<u8>,
    pub plugged: Option<bool>,
    pub status: Option<String>,
    pub power_microwatts: Option<i64>,
    pub temperature_tenths_c: Option<i32>,
}

pub(crate) fn power() -> PowerState {
    read_power(Path::new("/sys/class/power_supply"))
}

fn read_power(root: &Path) -> PowerState {
    let mut power = PowerState::default();
    let Ok(entries) = fs::read_dir(root) else {
        return power;
    };
    for item in entries.take(32).flatten() {
        let path = item.path();
        let Some(kind) = text(&path.join("type")) else {
            continue;
        };
        if kind == "Battery" {
            if text(&path.join("scope")).as_deref() == Some("Device")
                || power.battery_percent.is_some()
            {
                continue;
            }
            power.battery_percent = text(&path.join("capacity"))
                .and_then(|value| value.parse().ok())
                .filter(|level| *level <= 100);
            power.status = text(&path.join("status")).map(|status| clean(&status, 24));
            power.power_microwatts =
                text(&path.join("power_now")).and_then(|value| value.parse().ok());
            power.temperature_tenths_c = text(&path.join("temp"))
                .and_then(|value| value.parse().ok())
                .filter(|temperature| (-400..=1200).contains(temperature));
        } else if matches!(
            kind.as_str(),
            "Mains" | "USB" | "USB_C" | "USB_PD" | "USB_PD_DRP" | "Wireless"
        ) {
            match text(&path.join("online")).as_deref() {
                Some("1") => power.plugged = Some(true),
                Some("0") if power.plugged.is_none() => power.plugged = Some(false),
                _ => {}
            }
        }
    }
    if power.plugged.is_none() && matches!(power.status.as_deref(), Some("Charging" | "Full")) {
        power.plugged = Some(true);
    }
    power
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AudioLevel {
    pub percent: u16,
    pub muted: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct AudioNode {
    pub(crate) name: String,
    pub(crate) description: String,
}

pub(crate) fn audio_nodes(is_input: bool) -> Result<(Vec<AudioNode>, Option<String>)> {
    let (role, get_default) = if is_input {
        ("sources", "get-default-source")
    } else {
        ("sinks", "get-default-sink")
    };
    let bytes = command::run("pactl", &["--format=json", "list", role], QUERY_TIMEOUT)?;
    let nodes: Vec<AudioNode> =
        serde_json::from_slice(&bytes).map_err(|_| DeviceError::Unavailable)?;
    let current = command::run("pactl", &[get_default], QUERY_TIMEOUT)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .map(|name| name.trim().to_owned());
    let nodes = nodes
        .into_iter()
        .take(64)
        .filter(|node| valid_node(&node.name) && (!is_input || !node.name.ends_with(".monitor")))
        .map(|node| AudioNode {
            description: clean(&node.description, 100),
            ..node
        })
        .collect();
    Ok((nodes, current))
}

pub(crate) fn set_audio_node(is_input: bool, node: &str) -> Result<()> {
    if !valid_node(node)
        || !audio_nodes(is_input)?
            .0
            .iter()
            .any(|entry| entry.name == node)
    {
        return Err(DeviceError::Changed);
    }
    let action = if is_input {
        "set-default-source"
    } else {
        "set-default-sink"
    };
    command::run("pactl", &[action, node], QUERY_TIMEOUT)?;
    Ok(())
}

fn valid_node(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 240
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b':'))
}

fn wp_node(is_input: bool) -> &'static str {
    if is_input {
        "@DEFAULT_AUDIO_SOURCE@"
    } else {
        "@DEFAULT_AUDIO_SINK@"
    }
}

pub(crate) fn volume(is_input: bool) -> Option<AudioLevel> {
    let bytes = command::run("wpctl", &["get-volume", wp_node(is_input)], QUERY_TIMEOUT).ok()?;
    parse_volume(&String::from_utf8_lossy(&bytes))
}

fn parse_volume(output: &str) -> Option<AudioLevel> {
    let value = output
        .strip_prefix("Volume: ")?
        .split_whitespace()
        .next()?
        .parse::<f32>()
        .ok()?;
    if !value.is_finite() || !(0.0..=10.0).contains(&value) {
        return None;
    }
    Some(AudioLevel {
        percent: (value * 100.0).round() as u16,
        muted: output.contains("[MUTED]"),
    })
}

pub(crate) fn set_volume(is_input: bool, value: &str, mute: bool) -> Result<()> {
    if mute {
        let mute = match value {
            "true" => "1",
            "false" => "0",
            _ => return Err(DeviceError::Invalid),
        };
        command::run(
            "wpctl",
            &["set-mute", wp_node(is_input), mute],
            QUERY_TIMEOUT,
        )?;
    } else {
        let level = value
            .parse::<u8>()
            .ok()
            .filter(|level| *level <= 100)
            .ok_or(DeviceError::Invalid)?;
        command::run(
            "wpctl",
            &[
                "set-volume",
                "-l",
                "1.0",
                wp_node(is_input),
                &format!("{level}%"),
            ],
            QUERY_TIMEOUT,
        )?;
    }
    Ok(())
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct UpdateState {
    pub current: Option<String>,
    pub previous: Option<String>,
    pub channel: Option<String>,
    pub pending: Option<String>,
    pub pending_known: bool,
    pub proton: Option<String>,
    pub runtime: Option<String>,
}

pub(crate) fn update() -> UpdateState {
    let cmd = command::run("armada-tools", &["update", "status"], QUERY_TIMEOUT).ok();
    let mut state = cmd
        .as_deref()
        .and_then(|cmd| std::str::from_utf8(cmd).ok())
        .map(parse_update)
        .unwrap_or_default();
    if let Ok(deployments) = command::run("rpm-ostree", &["status", "--json"], QUERY_TIMEOUT) {
        if let Ok(value) = serde_json::from_slice::<Value>(&deployments) {
            if let Some(items) = value.get("deployments").and_then(Value::as_array) {
                if let Some(booted) = items
                    .iter()
                    .position(|item| item.get("booted").and_then(Value::as_bool) == Some(true))
                {
                    state.pending_known = true;
                    if let Some(pending) = items.get(..booted).and_then(|items| items.first()) {
                        state.pending = pending
                            .get("version")
                            .and_then(Value::as_str)
                            .or_else(|| pending.get("checksum").and_then(Value::as_str))
                            .map(|value| clean(value, 60))
                            .or(Some("待启动部署".into()));
                    }
                }
            }
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let common = PathBuf::from(home).join(".local/share/Steam/steamapps/common");
        state.proton = text(&common.join("Proton 11.0 (ARM64)/version"))
            .and_then(|text| text.lines().next().map(|line| clean(line, 100)));
        state.runtime =
            text(&common.join("SteamLinuxRuntime_4-arm64/VERSIONS.txt")).and_then(|text| {
                text.lines()
                    .find(|line| {
                        line.starts_with("SteamLinuxRuntime") || line.starts_with("pressure-vessel")
                    })
                    .map(|line| clean(line, 110))
            });
    }
    state
}

fn parse_update(text: &str) -> UpdateState {
    let mut state = UpdateState::default();
    for line in text.lines().take(64) {
        let Some((key, value)) = line.trim().split_once(':') else {
            continue;
        };
        let value = clean(value.trim(), 80);
        if value.is_empty() {
            continue;
        }
        match key {
            "Current Version" => state.current = Some(value),
            "Previous Version" if value != "No previous version available" => {
                state.previous = Some(value)
            }
            "Update Channel" => state.channel = Some(value),
            _ => {}
        }
    }
    state
}

fn text(path: &Path) -> Option<String> {
    use std::io::Read;
    let file = fs::File::open(path).ok()?;
    let mut value = String::new();
    file.take(16 * 1024 + 1).read_to_string(&mut value).ok()?;
    (value.len() <= 16 * 1024).then(|| value.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_update_status_and_never_claims_current_release_is_latest() {
        let info = parse_update("Operating System:\n  Current Version: 20261010.c3d178c\n  Previous Version: No previous version available\n  Update Channel: beta\n");
        assert_eq!(info.current.as_deref(), Some("20261010.c3d178c"));
        assert_eq!(info.channel.as_deref(), Some("beta"));
        assert!(!info.pending_known && info.previous.is_none() && info.pending.is_none());
    }

    #[test]
    fn reads_display_without_mistaking_requested_value_for_actual() {
        let path = tempfile::tempdir().unwrap();
        for (key, value) in [
            ("max_brightness", "4080\n"),
            ("brightness", "1024"),
            ("actual_brightness", "0"),
        ] {
            fs::write(path.path().join(key), value).unwrap();
        }
        let info = read_backlight(path.path(), true).unwrap();
        assert_eq!(info.requested, 1024);
        assert_eq!(info.actual, 0);
        assert!(info.write_blocked);
    }

    #[test]
    fn aggregates_power_supplies_and_wireplumber_volume() {
        let path = tempfile::tempdir().unwrap();
        for (directory, attributes) in [
            (
                "battery",
                vec![
                    ("type", "Battery"),
                    ("status", "Charging"),
                    ("capacity", "75"),
                ],
            ),
            (
                "qcom-battmgr-wls",
                vec![("type", "Wireless"), ("online", "0")],
            ),
            ("qcom-battmgr-usb", vec![("type", "USB"), ("online", "1")]),
        ] {
            let node = path.path().join(directory);
            fs::create_dir(&node).unwrap();
            for (key, value) in attributes {
                fs::write(node.join(key), value).unwrap();
            }
        }
        assert_eq!(read_power(path.path()).battery_percent, Some(75));
        assert_eq!(read_power(path.path()).plugged, Some(true));
        assert_eq!(
            parse_volume("Volume: 1.25 [MUTED]").unwrap(),
            AudioLevel {
                percent: 125,
                muted: true
            }
        );
        assert!(parse_volume("Volume: NaN").is_none());
    }
}
