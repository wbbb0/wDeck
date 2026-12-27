//! Manual reset of a local internal ALSA card. Only the profile undo record
//! survives a crash. Mixer preferences are reconciled in the original session.
use super::{
    audio_server, command, pactl_json, valid_node, AudioServer, DeviceError, Result, QUERY_TIMEOUT,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs,
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    thread,
    time::Duration,
};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
struct Card {
    name: String,
    bus: String,
    profile: String,
}
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Plan {
    card: Card,
    sink: String,
    port: String,
    cookie: String,
    server: String,
}
fn list(s: &AudioServer, kind: &str) -> Result<Vec<Value>> {
    pactl_json(&["--server", &s.server_string, "--format=json", "list", kind])
}
fn label(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| {
        !s.is_empty() && s.len() <= 256 && !s.starts_with('-') && !s.chars().any(char::is_control)
    })
}
fn internal(v: &Value) -> bool {
    let p = &v["properties"];
    p["device.api"] == "alsa"
        && p["device.form_factor"] == "internal"
        && p["device.bus"] != "usb"
        && label(&p["device.bus_path"]).is_some_and(|bus| !bus.contains("usb"))
}
impl Card {
    fn matches(&self, v: &Value) -> bool {
        internal(v)
            && v["name"] == self.name
            && v["properties"]["device.bus_path"] == self.bus
            && valid_node(&self.name)
            && self.profile != "off"
            && label(&Value::String(self.profile.clone())).is_some()
            && v["profiles"][&self.profile].is_object()
    }
    fn set(&self, s: &AudioServer, profile: &str) -> Result<()> {
        command::run(
            "pactl",
            &[
                "--server",
                &s.server_string,
                "set-card-profile",
                &self.name,
                profile,
            ],
            QUERY_TIMEOUT,
        )?;
        Ok(())
    }
    fn owns(&self, v: &Value) -> bool {
        v["properties"]["device.name"] == self.name
            && v["properties"]["device.bus_path"] == self.bus
    }
}
fn select(s: &AudioServer, cards: &[Value], sinks: &[Value]) -> Option<Card> {
    let sink = sinks.iter().find(|v| v["name"] == s.default_sink_name)?;
    if !valid_node(&s.default_sink_name)
        || !sink["ports"].as_array()?.iter().any(|p| {
            p["name"] == sink["active_port"]
                && matches!(
                    p["type"].as_str(),
                    Some("Speaker" | "Headphones" | "Earpiece")
                )
        })
    {
        return None;
    }
    let mut choices = cards.iter().filter_map(|v| {
        let card = Card {
            name: label(&v["name"])?.into(),
            bus: label(&v["properties"]["device.bus_path"])?.into(),
            profile: label(&v["active_profile"])?.into(),
        };
        (card.matches(v)
            && card.owns(sink)
            && v["profiles"]["off"]["available"] == true
            && v["profiles"][&card.profile]["available"] == true)
            .then_some(card)
    });
    let card = choices.next()?;
    choices.next().is_none().then_some(card)
}
fn inspect(s: &AudioServer, sinks: &[Value]) -> Result<Plan> {
    let card = select(s, &list(s, "cards")?, sinks).ok_or(DeviceError::Unsupported)?;
    Ok(Plan {
        card,
        sink: s.default_sink_name.clone(),
        port: sinks
            .iter()
            .find(|v| v["name"] == s.default_sink_name)
            .and_then(|v| label(&v["active_port"]))
            .ok_or(DeviceError::Changed)?
            .into(),
        cookie: s.cookie.clone(),
        server: s.server_string.clone(),
    })
}
pub(crate) fn plan(target: Option<&super::AudioTarget>) -> Result<Plan> {
    let target = target.ok_or(DeviceError::Unavailable)?;
    let s = audio_server()?;
    let plan = inspect(&s, &list(&s, "sinks")?)?;
    if target.name != plan.sink
        || target.port.as_ref() != Some(&plan.port)
        || target.cookie != plan.cookie
        || target.server != plan.server
    {
        return Err(DeviceError::Changed);
    }
    Ok(plan)
}
#[derive(PartialEq, Debug)]
struct Route {
    name: String,
    port: Option<String>,
    channels: Vec<(String, u32)>,
    mute: bool,
    default: bool,
}
impl Route {
    fn read(v: &Value, default: &str) -> Option<Self> {
        let name = v["name"].as_str().filter(|n| valid_node(n))?;
        let channels = v["channel_map"]
            .as_str()?
            .split(',')
            .map(|c| {
                let key = c.trim();
                let raw = u32::try_from(v["volume"][key]["value"].as_u64()?).ok()?;
                (raw <= 0x7fffffff).then(|| (key.to_owned(), raw))
            })
            .collect::<Option<Vec<_>>>()?;
        if channels.len() > 32 {
            return None;
        }
        Some(Self {
            name: name.into(),
            port: label(&v["active_port"]).map(String::from),
            channels,
            mute: v["mute"].as_bool()?,
            default: name == default,
        })
    }
    fn restore(&self, s: &AudioServer, input: bool, now: &Self) -> Result<()> {
        if self.name != now.name
            || self.port != now.port
            || self
                .channels
                .iter()
                .map(|c| &c.0)
                .ne(now.channels.iter().map(|c| &c.0))
        {
            return Err(DeviceError::Changed);
        }
        let run = |action: &str, values: &[String]| {
            let mut args = vec!["--server", &s.server_string, action, &self.name];
            args.extend(values.iter().map(String::as_str));
            command::run("pactl", &args, QUERY_TIMEOUT)
        };
        let mute = if input {
            "set-source-mute"
        } else {
            "set-sink-mute"
        };
        if self.mute && !now.mute {
            run(mute, &["1".into()])?;
        }
        if self.channels != now.channels {
            run(
                if input {
                    "set-source-volume"
                } else {
                    "set-sink-volume"
                },
                &self
                    .channels
                    .iter()
                    .map(|(_, v)| v.to_string())
                    .collect::<Vec<_>>(),
            )?;
        }
        if !self.mute && now.mute && !input {
            run(mute, &["0".into()])?;
        }
        if self.default && !now.default {
            run(
                if input {
                    "set-default-source"
                } else {
                    "set-default-sink"
                },
                &[],
            )?;
        }
        Ok(())
    }
}
fn routes(card: &Card, nodes: &[Value], default: &str) -> Result<Vec<Route>> {
    nodes
        .iter()
        .filter(|v| card.owns(v) && !v["name"].as_str().is_some_and(|n| n.ends_with(".monitor")))
        .map(|v| Route::read(v, default).ok_or(DeviceError::Invalid))
        .collect()
}
fn same_server(s: &AudioServer) -> Result<AudioServer> {
    let now = audio_server()?;
    if now.server_string != s.server_string || now.cookie != s.cookie {
        return Err(DeviceError::Changed);
    }
    Ok(now)
}
fn reconcile(s: &AudioServer, card: &Card, input: bool, before: &[Route]) -> Result<bool> {
    if before.is_empty() {
        return Ok(true);
    }
    let read = || {
        let now = same_server(s)?;
        let default = if input {
            now.default_source_name
        } else {
            now.default_sink_name
        };
        let nodes = list(s, if input { "sources" } else { "sinks" })?;
        let current = routes(card, &nodes, &default)?;
        Ok::<_, DeviceError>((current, default))
    };
    for _ in 0..10 {
        let (current, default) = read()?;
        if before
            .iter()
            .all(|r| current.iter().any(|v| v.name == r.name))
        {
            for r in before {
                let now = current
                    .iter()
                    .find(|v| v.name == r.name)
                    .ok_or(DeviceError::Changed)?;
                // Never steal the default from another card selected while offline.
                if r.default
                    && !now.default
                    && !default.is_empty()
                    && !current.iter().any(|v| v.default)
                {
                    continue;
                }
                r.restore(s, input, now)?;
            }
            let (after, _) = read()?;
            return Ok(before.iter().all(|r| after.contains(r)));
        }
        thread::sleep(Duration::from_millis(200));
    }
    Ok(false)
}
fn path() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .map(|p| p.join(".local/state/wdeck/audio-recovery.json"))
        .ok_or(DeviceError::Unavailable)
}
fn save(path: &Path, card: &Card) -> std::io::Result<()> {
    let dir = path.parent().unwrap();
    fs::create_dir_all(dir)?;
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| {
        file.write_all(&serde_json::to_vec(card)?)?;
        file.sync_all()?;
        fs::hard_link(&tmp, path)?;
        fs::File::open(dir)?.sync_all()
    })();
    let _ = fs::remove_file(tmp);
    result
}
fn restore_profile(path: &Path, card: &Card, s: &AudioServer) -> Result<()> {
    restore_with(
        path,
        card,
        || {
            list(s, "cards")?
                .iter()
                .find(|v| card.matches(v))
                .and_then(|v| label(&v["active_profile"]).map(String::from))
                .ok_or(DeviceError::Unavailable)
        },
        || {
            let _ = card.set(s, &card.profile);
            thread::sleep(Duration::from_millis(300));
        },
    )
}
fn restore_with(
    path: &Path,
    card: &Card,
    active: impl Fn() -> Result<String>,
    apply: impl FnOnce(),
) -> Result<()> {
    if active()? == "off" {
        apply();
    }
    let profile = active()?;
    if profile == "off" {
        return Err(DeviceError::Failed);
    }
    fs::remove_file(path).map_err(|_| DeviceError::Failed)?;
    if profile != card.profile {
        return Err(DeviceError::Changed);
    }
    Ok(())
}
pub fn recover_interrupted_audio() -> Result<()> {
    if crate::command::ally_platform() {
        return Ok(());
    }
    let path = path()?;
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Ok(m) if m.is_file() && m.len() < 4096 => {}
        _ => return Err(DeviceError::Invalid),
    }
    let card: Card = serde_json::from_slice(&fs::read(&path).map_err(|_| DeviceError::Failed)?)
        .map_err(|_| DeviceError::Invalid)?;
    restore_profile(&path, &card, &audio_server()?)
}
// A timeout can arrive after the server already accepted the write.
fn cycle(
    off: impl FnOnce() -> Result<()>,
    wait: impl FnOnce(),
    undo: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let outcome = off();
    if outcome.is_ok() {
        wait();
    }
    undo()?;
    outcome
}

pub(crate) fn run(plan: &Plan) -> Result<bool> {
    let s = audio_server()?;
    let sinks = list(&s, "sinks")?;
    let card = &plan.card;
    let outputs = routes(card, &sinks, &s.default_sink_name)?;
    let inputs = routes(card, &list(&s, "sources")?, &s.default_source_name)?;
    if inspect(&s, &sinks)? != *plan || !outputs.iter().any(|r| r.default) {
        return Err(DeviceError::Changed);
    }
    let path = path()?;
    save(&path, card).map_err(|_| DeviceError::Busy)?;
    cycle(
        || card.set(&s, "off"),
        || thread::sleep(Duration::from_secs(6)),
        || {
            restore_profile(&path, card, &s).or_else(|error| {
                if !path.exists() {
                    return Err(error);
                }
                thread::sleep(Duration::from_millis(500));
                restore_profile(&path, card, &s)
            })
        },
    )?;
    let out = reconcile(&s, card, false, &outputs).unwrap_or(false);
    let mic = reconcile(&s, card, true, &inputs).unwrap_or(false);
    Ok(out && mic)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn timed_out_write_still_restores_and_failed_undo_takes_precedence() {
        let state = std::cell::Cell::new("on");
        let outcome = cycle(
            || {
                state.set("off");
                Err(DeviceError::Timeout)
            },
            || panic!(),
            || {
                state.set("on");
                Ok(())
            },
        );
        assert_eq!(outcome, Err(DeviceError::Timeout));
        assert_eq!(state.get(), "on");
        assert_eq!(
            cycle(
                || Err(DeviceError::Timeout),
                || panic!(),
                || Err(DeviceError::Failed)
            ),
            Err(DeviceError::Failed)
        );
        cycle(
            || {
                state.set("off");
                Ok(())
            },
            || state.set("waited"),
            || {
                assert_eq!(state.get(), "waited");
                Ok(())
            },
        )
        .unwrap();
    }

    #[test]
    fn selection_requires_unique_internal_card_and_physical_output() {
        let s = AudioServer {
            is_local: "yes".into(),
            server_string: "local".into(),
            cookie: "test".into(),
            default_sink_name: "speaker".into(),
            default_source_name: "mic".into(),
        };
        let props = json!({"device.api":"alsa","device.name":"card.local","device.bus_path":"platform-fixture","device.form_factor":"internal"});
        let mut cards = [
            json!({"name":"card.local","properties":props,"profiles":{"off":{"available":true},"HiFi (Mic, Speaker)":{"available":true}},"active_profile":"HiFi (Mic, Speaker)"}),
        ];
        let mut sinks = [
            json!({"name":"speaker","properties":props,"ports":[{"name":"out","type":"Speaker"}],"active_port":"out"}),
        ];
        let card = select(&s, &cards, &sinks).unwrap();
        assert_eq!(card.profile, "HiFi (Mic, Speaker)");
        assert!(select(&s, &[cards[0].clone(), cards[0].clone()], &sinks).is_none());
        assert!(select(&s, &cards, &[]).is_none());
        sinks[0]["ports"][0]["type"] = json!("HDMI");
        assert!(select(&s, &cards, &sinks).is_none());
        sinks[0]["ports"][0]["type"] = json!("Headphones");
        for bus in ["usb", "usb-1"] {
            cards[0]["properties"]["device.bus_path"] = json!(bus);
            sinks[0]["properties"]["device.bus_path"] = json!(bus);
            assert!(select(&s, &cards, &sinks).is_none());
        }
    }
    #[test]
    fn raw_channel_balance_survives_node_recreation() {
        let mut node = json!({"name":"speaker","index":45,"channel_map":"front-right,front-left","volume":{"front-left":{"value":30000},"front-right":{"value":42}},"mute":true});
        let route = Route::read(&node, "speaker").unwrap();
        assert_eq!(route.channels[0].1, 42);
        node["index"] = json!(17009);
        assert_eq!(Route::read(&node, "speaker").unwrap(), route);
        node["volume"]["front-left"] = Value::Null;
        assert!(Route::read(&node, "speaker").is_none());
    }
    #[test]
    fn interrupted_reset_never_clobbers_another_profile_or_loses_failed_undo() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("undo");
        let card = Card {
            name: "card.local".into(),
            profile: "HiFi".into(),
            bus: "platform-a".into(),
        };
        save(&path, &card).unwrap();
        assert!(save(&path, &card).is_err());
        assert_eq!(
            serde_json::from_slice::<Card>(&fs::read(&path).unwrap()).unwrap(),
            card
        );
        assert!(restore_with(&path, &card, || Ok("off".into()), || {}).is_err());
        assert!(path.exists());
        let profile = std::cell::Cell::new("off");
        restore_with(
            &path,
            &card,
            || Ok(profile.get().into()),
            || profile.set("HiFi"),
        )
        .unwrap();
        assert!(!path.exists());
        save(&path, &card).unwrap();
        assert!(restore_with(&path, &card, || Ok("another".into()), || panic!()).is_err());
        assert!(!path.exists());
    }
}
