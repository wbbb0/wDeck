use crate::{clean, command, DeviceError, Result};
use serde::{Deserialize, Serialize};
use std::{fs, path::Path, time::Duration};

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

impl Backlight {
    /// The wDeck fallback for a writable percentage-based panel.
    pub fn default_percent(&self) -> Option<u8> {
        (!self.write_blocked && self.max >= 100).then_some(35)
    }
}

/// Set by the temporary launcher after device-tree identification. Never
/// infer a secondary panel from an installed helper or a stale state file.
pub fn has_bottom_panel() -> bool {
    !command::ally_platform()
        && std::env::var_os("WDECK_HAS_BOTTOM").as_deref() == Some(std::ffi::OsStr::new("1"))
}

pub(crate) fn backlight(node: &str) -> Option<Backlight> {
    if command::ally_platform() {
        return (node == MAIN)
            .then(ally_backlight)
            .flatten()
            .map(|sample| sample.reading);
    }
    if node != MAIN && (node != BOTTOM || !has_bottom_panel()) {
        return None;
    }
    read_backlight(
        &Path::new("/sys/class/backlight").join(node),
        node == BOTTOM && Path::new(BOTTOM_PREFERENCE).exists(),
    )
}

#[derive(Deserialize)]
pub(crate) struct AllyBacklight {
    #[serde(flatten)]
    pub reading: Backlight,
    pub proof: String,
}

pub(crate) fn ally_backlight() -> Option<AllyBacklight> {
    if !command::managed_ally() {
        return None;
    }
    command::backend(
        serde_json::json!({"op":"ally.backlight.read"}),
        QUERY_TIMEOUT,
    )
    .ok()
}

fn read_backlight(path: &Path, write_blocked: bool) -> Option<Backlight> {
    let max = text(&path.join("max_brightness"))?.parse::<u32>().ok()?;
    let requested = text(&path.join("brightness"))?.parse::<u32>().ok()?;
    let actual = text(&path.join("actual_brightness"))?.parse::<u32>().ok()?;
    if max == 0 || requested > max || actual > max {
        return None;
    }
    // Firmware may leave the panel lit just below the first full percent.
    // Zero is reserved for an actual backlight shutdown.
    let percent = ((u64::from(actual) * 100 / u64::from(max)) as u8).max(u8::from(actual != 0));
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

/// Read only power-supply sensors, without probing backlights or starting a helper.
pub fn power() -> PowerState {
    read_power(Path::new("/sys/class/power_supply"))
}

fn read_power(root: &Path) -> PowerState {
    const MAX_SUPPLIES: usize = 32;
    let mut power = PowerState::default();
    let Ok(entries) = fs::read_dir(root) else {
        return power;
    };
    let mut complete = true;
    let mut offline = false;
    let mut charging = false;
    for (index, item) in entries.enumerate() {
        if index == MAX_SUPPLIES {
            complete = false;
            break;
        }
        let Ok(item) = item else {
            complete = false;
            continue;
        };
        let path = item.path();
        if text(&path.join("scope")).as_deref() == Some("Device") {
            continue;
        }
        let Some(kind) = text(&path.join("type")) else {
            complete = false;
            continue;
        };
        if kind == "Battery" {
            let status = text(&path.join("status"));
            charging |= status.as_deref() == Some("Charging");
            if power.battery_percent.is_some() {
                continue;
            }
            power.battery_percent = text(&path.join("capacity"))
                .and_then(|value| value.parse().ok())
                .filter(|level| *level <= 100);
            power.status = status.map(|status| clean(&status, 24));
            power.power_microwatts =
                text(&path.join("power_now")).and_then(|value| value.parse().ok());
            power.temperature_tenths_c = text(&path.join("temp"))
                .and_then(|value| value.parse().ok())
                .filter(|temperature| (-400..=1200).contains(temperature));
        } else {
            match text(&path.join("online")).as_deref() {
                Some("1") => power.plugged = Some(true),
                Some("0") => offline = true,
                _ => complete = false,
            }
        }
    }
    // An online supply is positive evidence on its own. A zero applies only
    // to that supply. Battery charge state cannot establish external power.
    if power.plugged.is_none() && complete && offline && !charging {
        power.plugged = Some(false);
    }
    power
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AudioLevel {
    pub percent: u16,
    pub muted: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AudioTarget {
    input: bool,
    index: u32,
    name: String,
    port: Option<String>,
    server: String,
    cookie: String,
}

impl AudioTarget {
    pub fn input(&self) -> bool {
        self.input
    }

    fn default_output_percent(&self) -> Option<u8> {
        if self.input {
            return None;
        }
        let port = self.port.as_ref()?.to_ascii_lowercase();
        let has = |name| {
            port.split(|c: char| !c.is_ascii_alphanumeric())
                .any(|part| part == name)
        };
        if has("headphones") || has("headphone") || has("headset") {
            Some(15)
        } else if has("earpiece") {
            Some(20)
        } else if has("speaker") || has("speakers") {
            Some(30)
        } else {
            None
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AudioReading {
    pub target: AudioTarget,
    pub level: AudioLevel,
}

impl AudioReading {
    /// Keep a reset within ten points of the confirmed output level when it increases volume.
    pub fn default_percent(&self) -> Option<u8> {
        self.target
            .default_output_percent()
            .filter(|&target| u16::from(target) <= self.level.percent.saturating_add(10))
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AudioStatus {
    pub output: Option<AudioReading>,
    pub input: Option<AudioReading>,
}

impl AudioStatus {
    pub fn reading(&self, input: bool) -> Option<&AudioReading> {
        if input {
            self.input.as_ref()
        } else {
            self.output.as_ref()
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioCommand<'a> {
    Absolute(u8),
    Mute(bool),
    Steps(&'a [bool]),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AudioWrite {
    Volume(u8),
    Mute(bool),
}

#[derive(Deserialize)]
struct AudioServer {
    is_local: String,
    server_string: String,
    cookie: String,
    default_sink_name: String,
    default_source_name: String,
}

#[derive(Deserialize)]
struct PulseNode {
    name: String,
    description: Option<String>,
    index: u32,
    active_port: Option<String>,
    mute: bool,
    volume: Option<std::collections::BTreeMap<String, PulseChannel>>,
}

#[derive(Deserialize)]
struct PulseChannel {
    value: u32,
}

pub(crate) struct AudioNode {
    pub(crate) target: AudioTarget,
    pub(crate) description: String,
    level: Option<AudioLevel>,
}

impl AudioNode {
    pub(crate) fn label(&self) -> String {
        if self.description.is_empty() {
            self.target.name.clone()
        } else {
            self.description.clone()
        }
    }
}

pub(crate) struct AudioNodes {
    pub(crate) nodes: Vec<AudioNode>,
    pub(crate) current: Option<usize>,
}

impl AudioNodes {
    pub(crate) fn reading(&self) -> Option<AudioReading> {
        let current = self.nodes.get(self.current?)?;
        Some(AudioReading {
            target: current.target.clone(),
            level: current.level?,
        })
    }

    fn target(&self) -> Option<&AudioTarget> {
        self.nodes.get(self.current?).map(|node| &node.target)
    }
}

fn pactl_json<T: serde::de::DeserializeOwned>(args: &[&str]) -> Result<T> {
    let bytes = command::run("pactl", args, QUERY_TIMEOUT)?;
    serde_json::from_slice(&bytes).map_err(|_| DeviceError::Unavailable)
}

pub(crate) mod recovery;
pub(crate) mod thermal;

fn audio_server() -> Result<AudioServer> {
    let server: AudioServer = pactl_json(&["--format=json", "info"])?;
    if server.is_local != "yes" || server.cookie.is_empty() || server.server_string.is_empty() {
        return Err(DeviceError::Unavailable);
    }
    Ok(server)
}

fn list_audio_nodes(server: &AudioServer, input: bool) -> Result<AudioNodes> {
    let role = if input { "sources" } else { "sinks" };
    let current = if input {
        &server.default_source_name
    } else {
        &server.default_sink_name
    };
    let nodes: Vec<PulseNode> = pactl_json(&[
        "--server",
        &server.server_string,
        "--format=json",
        "list",
        role,
    ])?;
    let nodes: Vec<_> = nodes
        .into_iter()
        .filter(|node| {
            node.index != 0
                && node.index != u32::MAX
                && valid_node(&node.name)
                && (!input || !node.name.ends_with(".monitor"))
        })
        .take(64)
        .map(|node| AudioNode {
            target: AudioTarget {
                input,
                index: node.index,
                name: node.name,
                port: node.active_port,
                server: server.server_string.clone(),
                cookie: server.cookie.clone(),
            },
            description: clean(node.description.as_deref().unwrap_or_default(), 100),
            level: node
                .volume
                .as_ref()
                .and_then(|channels| pulse_level(channels, node.mute)),
        })
        .collect();
    let current = nodes.iter().position(|node| &node.target.name == current);
    Ok(AudioNodes { nodes, current })
}

pub(crate) fn audio_nodes(input: bool) -> Result<AudioNodes> {
    list_audio_nodes(&audio_server()?, input)
}

pub(crate) fn audio_status() -> AudioStatus {
    let Ok(server) = audio_server() else {
        return AudioStatus::default();
    };
    let read = |input| {
        list_audio_nodes(&server, input)
            .ok()
            .and_then(|nodes| nodes.reading())
    };
    AudioStatus {
        output: read(false),
        input: read(true),
    }
}

pub(crate) fn audio_reading(input: bool) -> Result<AudioReading> {
    audio_nodes(input)?
        .reading()
        .ok_or(DeviceError::Unavailable)
}

pub(crate) fn set_audio_node(
    expected: Option<&AudioTarget>,
    selected: &AudioTarget,
    live: impl Fn() -> bool,
) -> Result<()> {
    let permit = command::audio_write_permit()?;
    let nodes = audio_nodes(selected.input)?;
    if nodes.target() != expected
        || !nodes.nodes.iter().any(|node| &node.target == selected)
        || !live()
    {
        return Err(DeviceError::Changed);
    }
    if expected == Some(selected) {
        return Ok(());
    }
    let action = if selected.input {
        "set-default-source"
    } else {
        "set-default-sink"
    };
    permit.consume()?;
    command::run(
        "pactl",
        &["--server", &selected.server, action, &selected.name],
        QUERY_TIMEOUT,
    )?;
    for _ in 0..3 {
        if audio_nodes(selected.input)?.target() == Some(selected) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(35));
    }
    Err(DeviceError::Changed)
}

fn valid_node(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 240
        && !name.starts_with('-')
        && name.parse::<u32>().is_err()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b':'))
}

fn pulse_level(
    channels: &std::collections::BTreeMap<String, PulseChannel>,
    muted: bool,
) -> Option<AudioLevel> {
    let max = u64::from(channels.values().map(|channel| channel.value).max()?);
    let percent = u16::try_from((max * 100 + 32768) / 65536).ok()?;
    Some(AudioLevel { percent, muted })
}

pub(crate) fn change_audio(
    target: &AudioTarget,
    change: AudioCommand<'_>,
    live: impl Fn() -> bool,
) -> Result<(AudioReading, bool)> {
    change_audio_with(
        target,
        change,
        live,
        command::audio_write_permit,
        || audio_reading(target.input),
        write_audio,
    )
}

fn change_audio_with(
    target: &AudioTarget,
    change: AudioCommand<'_>,
    live: impl Fn() -> bool,
    mut authorize: impl FnMut() -> Result<command::WritePermit>,
    mut read: impl FnMut() -> Result<AudioReading>,
    mut write: impl FnMut(&AudioTarget, AudioWrite) -> Result<()>,
) -> Result<(AudioReading, bool)> {
    let permit = authorize()?;
    let before = read()?;
    if &before.target != target || !live() {
        return Err(DeviceError::Changed);
    }
    let unmute = matches!(change, AudioCommand::Steps(steps) if steps.contains(&true));
    let command = match change {
        AudioCommand::Absolute(level) if level <= 100 => AudioWrite::Volume(level),
        AudioCommand::Absolute(_) => return Err(DeviceError::Invalid),
        AudioCommand::Mute(mute) => AudioWrite::Mute(mute),
        AudioCommand::Steps(steps) if !steps.is_empty() => {
            AudioWrite::Volume(steps.iter().fold(before.level.percent, |level, &up| {
                if up {
                    level.saturating_add(5)
                } else {
                    level.saturating_sub(5)
                }
                .min(100)
            }) as u8)
        }
        AudioCommand::Steps(_) => return Err(DeviceError::Invalid),
    };
    permit.consume()?;
    write(target, command)?;
    if unmute && before.level.muted {
        let permit = authorize()?;
        if &read()?.target != target || !live() {
            return Err(DeviceError::Changed);
        }
        permit.consume()?;
        write(target, AudioWrite::Mute(false))?;
    }
    let after = read()?;
    let matched = match command {
        AudioWrite::Mute(mute) => after.level.muted == mute,
        AudioWrite::Volume(level) => {
            after.level.percent == u16::from(level) && (!unmute || !after.level.muted)
        }
    };
    if &after.target == target && matched {
        let changed = after.level != before.level;
        Ok((after, changed))
    } else {
        Err(DeviceError::Changed)
    }
}

fn write_audio(target: &AudioTarget, change: AudioWrite) -> Result<()> {
    let (command, value) = match (target.input, change) {
        (true, AudioWrite::Volume(level)) => ("set-source-volume", format!("{level}%")),
        (false, AudioWrite::Volume(level)) => ("set-sink-volume", format!("{level}%")),
        (true, AudioWrite::Mute(mute)) => ("set-source-mute", u8::from(mute).to_string()),
        (false, AudioWrite::Mute(mute)) => ("set-sink-mute", u8::from(mute).to_string()),
    };
    // PipeWire-Pulse indexes identify the object's serial for this server, not its
    // reusable registry ID. In particular a removed target cannot resolve to a default.
    command::run(
        "pactl",
        &[
            "--server",
            &target.server,
            command,
            &target.index.to_string(),
            &value,
        ],
        QUERY_TIMEOUT,
    )?;
    Ok(())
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
        assert_eq!(info.percent, 0);
        assert!(info.write_blocked);
        fs::write(path.path().join("max_brightness"), "4096").unwrap();
        for (actual, percent) in [(1, 1), (40, 1), (41, 1), (82, 2), (4096, 100)] {
            fs::write(path.path().join("actual_brightness"), actual.to_string()).unwrap();
            assert_eq!(read_backlight(path.path(), false).unwrap().percent, percent);
        }
    }

    #[test]
    fn aggregates_power_supplies() {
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
    }

    #[test]
    fn offline_requires_complete_noncontradictory_online_readings() {
        let root = tempfile::tempdir().unwrap();
        let supply = |name: &str, kind: &str| {
            let dir = root.path().join(name);
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("type"), kind).unwrap();
            dir
        };
        let plugged = || read_power(root.path()).plugged;
        let battery = supply("battery", "Battery");
        fs::write(battery.join("status"), "Full").unwrap();
        assert_eq!(plugged(), None);
        let wireless = supply("wireless", "Wireless");
        fs::write(wireless.join("online"), "0").unwrap();
        assert_eq!(plugged(), Some(false));
        let usb = supply("port", "USB");
        assert_eq!(plugged(), None);
        fs::write(battery.join("status"), "Charging").unwrap();
        for value in ["", "bad", "0"] {
            fs::write(usb.join("online"), value).unwrap();
            assert_eq!(plugged(), None);
        }
        fs::write(battery.join("status"), "Discharging").unwrap();
        assert_eq!(plugged(), Some(false));
        fs::write(usb.join("online"), "bad").unwrap();
        assert_eq!(plugged(), None);
        fs::write(wireless.join("online"), "1").unwrap();
        assert_eq!(plugged(), Some(true));
        fs::remove_file(usb.join("type")).unwrap();
        assert_eq!(plugged(), Some(true));
        fs::write(wireless.join("online"), "0").unwrap();
        assert_eq!(plugged(), None);
    }

    #[test]
    fn truncated_supply_enumeration_cannot_confirm_offline() {
        let root = tempfile::tempdir().unwrap();
        for index in 0..33 {
            let dir = root.path().join(index.to_string());
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("type"), "USB").unwrap();
            fs::write(dir.join("online"), "0").unwrap();
        }
        assert_eq!(read_power(root.path()).plugged, None);
    }

    #[test]
    fn output_defaults_respect_the_route_and_current_volume() {
        let mut reading = audio_fixture(1, 55, true);
        assert_eq!(reading.default_percent(), Some(30));
        reading.target.port = Some("[Out] Headphones".into());
        assert_eq!(reading.default_percent(), Some(15));
        reading.level.percent = 0;
        assert_eq!(reading.default_percent(), None);
        reading.level.percent = 55;
        reading.target.input = true;
        assert_eq!(reading.default_percent(), None);
        reading.target.input = false;
        reading.target.port = Some("hdmi-output".into());
        assert_eq!(reading.default_percent(), None);
    }

    fn audio_fixture(index: u32, percent: u16, muted: bool) -> AudioReading {
        AudioReading {
            target: AudioTarget {
                input: false,
                index,
                name: format!("fixture_{index}"),
                port: Some("speaker".into()),
                server: "/test/pulse/native".into(),
                cookie: "abcd:1234".into(),
            },
            level: AudioLevel { percent, muted },
        }
    }

    #[test]
    fn pulse_decodes_zero_and_unbalanced_channels() {
        let json = r#"{"name":"speakers","description":"Fixture","index":47,"active_port":"speaker",
            "mute":true,"volume":{"front-left":{"value":0,"value_percent":"0%"},
            "front-right":{"value":81920,"value_percent":"125%"}}}"#;
        let node: PulseNode = serde_json::from_str(json).unwrap();
        assert_eq!(node.index, 47);
        assert_eq!(
            pulse_level(&node.volume.unwrap(), node.mute),
            Some(AudioLevel {
                percent: 125,
                muted: true
            })
        );
        let channels = [("front-left".into(), PulseChannel { value: 0 })].into();
        assert_eq!(
            pulse_level(&channels, false),
            Some(AudioLevel {
                percent: 0,
                muted: false
            })
        );
    }

    #[test]
    fn audio_writes_verify_exact_endpoint_and_keep_mute_and_relative_step_order() {
        use std::cell::RefCell;
        let audio = RefCell::new(audio_fixture(47, 40, true));
        let target = audio.borrow().target.clone();
        let mut calls = Vec::new();
        let mut write = |target: &AudioTarget, change| {
            let mut audio = audio.borrow_mut();
            assert_eq!(&audio.target, target);
            calls.push(change);
            match change {
                AudioWrite::Volume(level) => audio.level.percent = level.into(),
                AudioWrite::Mute(muted) => audio.level.muted = muted,
            }
            Ok(())
        };
        for (change, expected) in [
            (
                AudioCommand::Absolute(0),
                AudioLevel {
                    percent: 0,
                    muted: true,
                },
            ),
            (
                AudioCommand::Steps(&[true]),
                AudioLevel {
                    percent: 5,
                    muted: false,
                },
            ),
            (
                AudioCommand::Mute(true),
                AudioLevel {
                    percent: 5,
                    muted: true,
                },
            ),
            (
                AudioCommand::Steps(&[false]),
                AudioLevel {
                    percent: 0,
                    muted: true,
                },
            ),
        ] {
            let (reading, changed) = change_audio_with(
                &target,
                change,
                || true,
                || Ok(command::WritePermit::default()),
                || Ok(audio.borrow().clone()),
                &mut write,
            )
            .unwrap();
            assert_eq!(reading.level, expected);
            assert!(changed);
        }
        assert_eq!(
            calls,
            [
                AudioWrite::Volume(0),
                AudioWrite::Volume(5),
                AudioWrite::Mute(false),
                AudioWrite::Mute(true),
                AudioWrite::Volume(0)
            ]
        );
    }

    #[test]
    fn volume_steps_distinguish_saturation_from_a_mute_change() {
        for muted in [false, true] {
            let before = audio_fixture(47, 100, muted);
            let after = audio_fixture(47, 100, false);
            let mut reads = [before.clone(), before.clone(), after.clone()].into_iter();
            let mut writes = Vec::new();
            let result = change_audio_with(
                &before.target,
                AudioCommand::Steps(&[true, true]),
                || true,
                || Ok(command::WritePermit::default()),
                || Ok(reads.next().unwrap()),
                |_, command| {
                    writes.push(command);
                    Ok(())
                },
            );
            assert_eq!(result, Ok((after, muted)));
            let expected = if muted {
                &[AudioWrite::Volume(100), AudioWrite::Mute(false)][..]
            } else {
                &[AudioWrite::Volume(100)]
            };
            assert_eq!(writes, expected);
        }
    }

    #[test]
    fn audio_target_disappearance_port_change_and_refusal_do_not_retarget() {
        let old = audio_fixture(47, 40, true);
        let mut replacement = old.clone();
        replacement.target.port = Some("headphones".into());
        for current in [replacement, audio_fixture(51, 50, false)] {
            assert_eq!(
                change_audio_with(
                    &old.target,
                    AudioCommand::Absolute(73),
                    || true,
                    || Ok(command::WritePermit::default()),
                    || Ok(current.clone()),
                    |_, _| panic!("operation retargeted to current device")
                ),
                Err(DeviceError::Changed)
            );
        }
        assert_eq!(
            change_audio_with(
                &old.target,
                AudioCommand::Mute(false),
                || false,
                || Ok(command::WritePermit::default()),
                || Ok(old.clone()),
                |_, _| panic!("retired scope can write")
            ),
            Err(DeviceError::Changed)
        );
        assert_eq!(
            change_audio_with(
                &old.target,
                AudioCommand::Steps(&[true]),
                || true,
                || Ok(command::WritePermit::default()),
                || Ok(old.clone()),
                |_, _| Err(DeviceError::Denied)
            ),
            Err(DeviceError::Denied)
        );
        let mut samples = [old.clone(), audio_fixture(51, 66, true)].into_iter();
        let mut writes = Vec::new();
        assert_eq!(
            change_audio_with(
                &old.target,
                AudioCommand::Steps(&[true]),
                || true,
                || Ok(command::WritePermit::default()),
                || Ok(samples.next().unwrap()),
                |_, command| {
                    writes.push(command);
                    Ok(())
                }
            ),
            Err(DeviceError::Changed)
        );
        assert_eq!(writes, [AudioWrite::Volume(45)]);
    }

    #[test]
    fn release_during_slow_step_check_cancels_volume_or_subsequent_unmute() {
        let endpoint = audio_fixture(47, 40, true);
        for released_at in [1, 2] {
            let reads = std::cell::Cell::new(0);
            let mut writes = Vec::new();
            let result = change_audio_with(
                &endpoint.target,
                AudioCommand::Steps(&[true]),
                || reads.get() < released_at,
                || Ok(command::WritePermit::default()),
                || {
                    reads.set(reads.get() + 1);
                    Ok(endpoint.clone())
                },
                |_, command| {
                    writes.push(command);
                    Ok(())
                },
            );
            assert_eq!(result, Err(DeviceError::Changed));
            assert_eq!(writes.len(), released_at - 1);
        }
    }

    #[test]
    fn audio_authorization_precedes_the_final_endpoint_check_for_each_write() {
        use std::cell::Cell;

        let original = audio_fixture(47, 40, true);
        let mut replacement = original.clone();
        replacement.target.cookie = "restarted-server".into();
        for replaced_on in [1, 2] {
            let authorizations = Cell::new(0);
            let mut writes = Vec::new();
            let result = change_audio_with(
                &original.target,
                AudioCommand::Steps(&[true]),
                || true,
                || {
                    authorizations.set(authorizations.get() + 1);
                    Ok(command::WritePermit::default())
                },
                || {
                    assert!(authorizations.get() > 0);
                    Ok(if authorizations.get() >= replaced_on {
                        replacement.clone()
                    } else {
                        original.clone()
                    })
                },
                |_, command| {
                    writes.push(command);
                    Ok(())
                },
            );
            assert_eq!(result, Err(DeviceError::Changed));
            assert_eq!(writes.len(), replaced_on - 1);
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn audio_never_writes_with_an_expired_permit_even_if_the_endpoint_matches() {
        let endpoint = audio_fixture(47, 40, false);
        let checked = std::cell::Cell::new(false);
        let result = change_audio_with(
            &endpoint.target,
            AudioCommand::Absolute(50),
            || true,
            || Ok(command::WritePermit::expired()),
            || {
                checked.set(true);
                Ok(endpoint.clone())
            },
            |_, _| panic!("expired authorization can write"),
        );
        assert!(checked.get());
        assert_eq!(result, Err(DeviceError::Timeout));
    }

    #[test]
    fn thirty_contiguous_steps_keep_the_order_of_saturation() {
        let before = audio_fixture(47, 3, false);
        let mut after = before.clone();
        after.level.percent = 65;
        let mut samples = [before.clone(), after].into_iter();
        let mut steps = [false; 30];
        steps[12..].fill(true);
        steps[25..].fill(false);
        let mut writes = Vec::new();
        let reply = change_audio_with(
            &before.target,
            AudioCommand::Steps(&steps),
            || true,
            || Ok(command::WritePermit::default()),
            || Ok(samples.next().unwrap()),
            |_, command| {
                writes.push(command);
                Ok(())
            },
        );
        // The initial decreases hit 0, the next 13 increases reach 65,
        // and the remaining 5 decreases end at 40.
        assert_eq!(writes, [AudioWrite::Volume(40)]);
        assert_eq!(reply, Err(DeviceError::Changed));
    }
}
