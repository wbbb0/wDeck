use super::*;
use crate::{Application, DesktopIcons, Game, GameState};
use std::time::Instant;

fn applications(n: usize) -> Event {
    Event::Applications {
        icons: DesktopIcons {
            revision: 7,
            steam: "图标".repeat(n / 16),
        },
        apps: vec![Application {
            id: "a".into(),
            summary: "\"\n".repeat(n / 4),
            ..Default::default()
        }],
        blurred_apps: vec!["a".repeat(n / 4)],
    }
}

#[test]
fn small_events_keep_the_wire_and_sequence_starts_at_each_connection() -> Result<()> {
    let mut expected = vec![];
    let mut wire = vec![];
    let mut writer = EventWriter::new(&mut wire);
    for event in [applications(32), Event::Ping(5)] {
        send(&mut expected, &event, EVENT_LIMIT)?;
        writer.send(&event)?;
    }
    assert_eq!(wire, expected);
    let mut reader = EventReader::new(wire.as_slice());
    assert!(matches!(reader.receive()?, Event::Applications { .. }));
    assert!(matches!(reader.receive()?, Event::Ping(5)));
    Ok(())
}

#[test]
fn one_application_record_straddles_the_legacy_limit() -> Result<()> {
    let make = |size| Event::Applications {
        apps: vec![Application {
            id: "item".into(),
            summary: "x".repeat(size),
            ..Default::default()
        }],
        icons: Default::default(),
        blurred_apps: vec![],
    };
    let fixed = serde_json::to_vec(&make(0))?.len();
    for bytes in [EVENT_LIMIT - 1, EVENT_LIMIT + 1] {
        let event = make(bytes - fixed);
        assert_eq!(
            send(io::sink(), &event, EVENT_LIMIT).is_ok(),
            bytes <= EVENT_LIMIT
        );
        let mut writer = EventWriter::new(vec![]);
        writer.send(&event)?;
        assert_eq!(writer.out.len(), bytes + HEADER * usize::from(writer.part));
        let Event::Applications { apps, .. } = EventReader::new(writer.out.as_slice()).receive()?
        else {
            panic!();
        };
        assert_eq!(apps[0].summary.len(), bytes - fixed);
        assert!(apps[0].summary.bytes().all(|c| c == b'x'));
    }
    Ok(())
}

#[test]
fn bad_fragment_never_commits_or_crosses_a_reconnect() -> Result<()> {
    let mut writer = EventWriter::new(vec![]);
    writer.send(&applications(2 * BLOCK))?;
    let wire = writer.out;
    let second = HEADER + BLOCK;
    for end in [1, HEADER, second, wire.len() - 1] {
        assert!(EventReader::new(&wire[..end]).receive().is_err());
    }
    for offset in [0, 2, 6, 14, 15, 16] {
        let mut bad = wire.clone();
        bad[second + offset] ^= 1;
        assert!(EventReader::new(bad.as_slice()).receive().is_err());
    }
    let mut missing = wire.clone();
    missing.drain(second..2 * second);
    assert!(EventReader::new(missing.as_slice()).receive().is_err());
    let duplicate = [&wire[..second], &wire[..]].concat();
    assert!(EventReader::new(duplicate.as_slice()).receive().is_err());
    let replay = [&wire[..], &wire[..]].concat();
    let mut reader = EventReader::new(replay.as_slice());
    assert!(matches!(reader.receive()?, Event::Applications { .. }));
    assert!(reader.receive().is_err());
    assert!(matches!(
        EventReader::new(wire.as_slice()).receive()?,
        Event::Applications { .. }
    ));
    Ok(())
}

#[test]
fn over_budget_is_atomic_and_recoverable() -> Result<()> {
    let mut writer = EventWriter::new(vec![]);
    writer.send(&Event::Applications {
        icons: Default::default(),
        apps: vec![],
        blurred_apps: vec![String::new(); MAX_ROWS + 1],
    })?;
    // Escapes alone push this single token past the logical budget.
    writer.send(&Event::Library {
        games: vec![Game {
            name: "\0".repeat(8 * 1024 * 1024),
            ..Default::default()
        }],
        icons: Default::default(),
        apps: vec![],
        blurred_apps: vec![],
    })?;
    writer.send(&Event::Ping(8))?;
    writer.send(&applications(BLOCK))?;
    let mut reader = EventReader::new(writer.out.as_slice());
    for expected in [false, true] {
        let event = reader.receive()?;
        assert_eq!(event.frame_content(7), 8);
        assert!(matches!(event, Event::SnapshotFailed { library } if library == expected));
    }
    assert!(matches!(reader.receive()?, Event::Ping(8)));
    assert!(matches!(reader.receive()?, Event::Applications { .. }));
    Ok(())
}

#[test]
fn large_catalog_is_one_fifo_event_even_past_the_writer_queue_depth() -> Result<()> {
    let games: Vec<_> = (0..23_000)
        .map(|i| Game {
            id: format!("game-{i}"),
            name: format!("星空{i}"),
            developer: "製作組".repeat(56),
            aliases: vec!["星空の旅".into(), "Star Trip".into()],
            ..Default::default()
        })
        .collect();
    let event = Event::Library {
        games,
        icons: Default::default(),
        apps: vec![],
        blurred_apps: vec![],
    };
    let mut writer = EventWriter::new(vec![]);
    assert!(send(io::sink(), &event, EVENT_LIMIT).is_err());
    let start = Instant::now();
    writer.send(&event)?;
    let encode = start.elapsed();
    let bytes = writer.out.len();
    assert!(bytes > EVENT_LIMIT && writer.part > 64);
    let parts = writer.part;
    writer.send(&Event::GameState {
        id: "game-42".into(),
        state: GameState {
            running: true,
            ..Default::default()
        },
    })?;
    writer.send(&Event::Ping(17))?;
    writer.send(&applications(BLOCK))?;
    let mut reader = EventReader::new(writer.out.as_slice());
    let start = Instant::now();
    let received = reader.receive()?;
    eprintln!(
        "23000 games, {bytes} bytes, {parts} frames, write {encode:?}, read {:?}",
        start.elapsed()
    );
    assert_eq!(received.frame_content(1), 2);
    let (
        Event::Library { games, .. },
        Event::Library {
            games: expected, ..
        },
    ) = (received, event)
    else {
        panic!()
    };
    assert_eq!(games, expected);
    assert!(
        matches!(reader.receive()?,Event::GameState{id,state} if id=="game-42" && state.running)
    );
    assert!(matches!(reader.receive()?, Event::Ping(17)));
    let apps = reader.receive()?;
    assert_eq!(apps.frame_content(2), 3);
    assert_eq!(
        serde_json::to_vec(&apps)?,
        serde_json::to_vec(&applications(BLOCK))?
    );
    Ok(())
}
