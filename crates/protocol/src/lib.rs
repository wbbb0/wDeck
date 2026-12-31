//! Typed messages shared by the session and its children.
//! One socketpair per spawned UI. There is no public listener.
mod catalog;
pub use catalog::*;
mod share;
pub use share::*;
mod gallery;
pub use gallery::*;
mod curve;
pub use curve::*;
mod hud;
pub use hud::*;
mod hud_sample;
pub use hud_sample::HudSample;
mod messages;
mod snapshot;
pub use snapshot::{EventReader, EventWriter};
mod patch;
pub use patch::*;
mod remote;
pub use remote::*;
mod model;
use anyhow::{ensure, Result};
pub use messages::*;
pub use model::*;
use serde::{de::DeserializeOwned, Serialize};
use std::io::{Read, Write};

pub const VERSION: u16 = 2;
pub const REQUEST_LIMIT: usize = 128 * 1024;
pub const EVENT_LIMIT: usize = 16 * 1024 * 1024;

pub fn send<W: Write, T: Serialize>(mut out: W, msg: &T, limit: usize) -> Result<()> {
    let data = serde_json::to_vec(msg)?;
    ensure!(data.len() <= limit, "message over limit");
    out.write_all(&VERSION.to_le_bytes())?;
    out.write_all(&(data.len() as u32).to_le_bytes())?;
    out.write_all(&data)?;
    Ok(())
}

pub fn receive<R: Read, T: DeserializeOwned>(mut input: R, limit: usize) -> Result<T> {
    let mut header = [0; 6];
    input.read_exact(&mut header)?;
    ensure!(
        header[..2] == VERSION.to_le_bytes(),
        "incompatible protocol"
    );
    let len = u32::from_le_bytes(header[2..].try_into().unwrap()) as usize;
    ensure!(len > 0 && len <= limit, "invalid header");
    let mut data = vec![0; len];
    input.read_exact(&mut data)?;
    // Never include a failed request (it may contain a password) in diagnostics.
    serde_json::from_slice(&data).map_err(|_| anyhow::anyhow!("malformed message"))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pre_frame_handshake_is_rejected_in_both_directions() {
        let old = &[1, 0, 1, 0, 0, 0, b'1'][..];
        for limit in [EVENT_LIMIT, REQUEST_LIMIT] {
            assert_eq!(
                receive::<_, u64>(old, limit).unwrap_err().to_string(),
                "incompatible protocol"
            );
        }
    }

    #[test]
    fn framing_and_limits() {
        let mut buf = vec![];
        for n in [true, false] {
            send(&mut buf, &n, REQUEST_LIMIT).unwrap();
        }
        let mut stream = buf.as_slice();
        assert!(receive::<_, bool>(&mut stream, REQUEST_LIMIT).unwrap());
        assert!(!receive::<_, bool>(&mut stream, REQUEST_LIMIT).unwrap());
        for invalid in [
            &[2, 0, 255, 255, 255, 255][..],
            &[3, 0, 1, 0, 0, 0, b'1'],
            &[2, 0, 0, 0, 0, 0],
            &[2, 0, 1, 0, 0, 0],
        ] {
            assert!(receive::<_, u64>(invalid, REQUEST_LIMIT).is_err());
        }
        assert!(send(&mut vec![], &"very long", 1).is_err());
    }

    #[test]
    fn game_preview_preserves_its_wire_field() {
        let page = Page {
            game_preview: Some(GamePreview::default()),
            ..Page::default()
        };
        let json = serde_json::to_value(&page).unwrap();
        assert!(json.get("recent").is_some());
        assert!(json.get("game_preview").is_none());
        assert_eq!(serde_json::from_value::<Page>(json).unwrap(), page);
    }

    #[test]
    fn older_capture_requests_do_not_authorize_implicit_windows() {
        let event: Event = serde_json::from_value(serde_json::json!({
            "CapturePreview": {
                "id": "task",
                "source": { "window": 4, "pid": 6, "start_time": 9, "blurred": false }
            }
        }))
        .unwrap();
        assert!(matches!(
            event,
            Event::CapturePreview {
                allow_implicit_normal: false,
                ..
            }
        ));
    }

    #[test]
    fn older_task_cards_have_no_pause_capability() {
        let card: Card = serde_json::from_value(serde_json::json!({
            "id": "task",
            "terminate_run": "run",
            "title": "Game",
            "subtitle": "Running",
            "art": "",
            "close_label": "Close",
            "foreground": false,
            "attention": false
        }))
        .unwrap();
        assert_eq!(card.close, None);
        assert_eq!(card.pause_run, None);
        assert!(!card.paused);
    }
}
