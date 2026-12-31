use super::*;
use serde_json::json;
use std::io::BufRead;

fn caps() -> Capabilities {
    let curve = Curve {
        hot: None,
        points: [(43, 16), (65, 26), (77, 38), (92, 100)],
        stop: false,
        boost: Boost::default(),
        h: 3,
        up: 1,
        down: 1,
    };
    let guards = vec![(77, 96), (80, 112), (84, 153), (90, 204), (96, 255)];
    Capabilities {
        board: "ayn,odin3".into(),
        stop: false,
        boost: false,
        linked: false,
        hot: false,
        fixed: None,
        min_pwm: 40,
        quantum: 8,
        max_restart: 51,
        defaults: Profiles {
            eco: curve,
            balanced: curve,
            performance: curve,
        },
        guards: Profiles {
            eco: guards.clone(),
            balanced: guards.clone(),
            performance: guards,
        },
    }
}

#[test]
fn fixed_prefix_is_a_board_capability_not_a_draft_field() {
    let mut c = caps();
    c.board = "ayaneo,pocketds".into();
    c.linked = true;
    c.hot = true;
    c.min_pwm = 32;
    let pwm = vec![(44, 32), (53, 48), (84, 153), (90, 204)];
    c.fixed = Some(Profiles {
        eco: pwm.clone(),
        balanced: pwm.clone(),
        performance: pwm,
    });
    for &p in Profile::ALL {
        c.defaults[p].points = Default::default();
        c.defaults[p].hot = Some(100);
        c.defaults[p].h = 0;
    }
    assert!(c.valid());
    let p = Profile::Balanced;
    let mut curve = c.defaults[p];
    for hot in 0..=u8::MAX {
        curve.hot = Some(hot);
        assert_eq!(c.allows(p, &curve), (80..=100).contains(&hot));
    }
    curve.hot = Some(100);
    curve.stop = true;
    assert!(!c.allows(p, &curve));
    curve.stop = false;
    curve.boost.enabled = false;
    assert!(!c.allows(p, &curve));
    curve.boost = Boost::default();
    curve.points[0] = (30, 20);
    assert!(!c.allows(p, &curve));
    c.boost = true;
    assert!(!c.valid());
    c.boost = false;
    c.fixed.as_mut().unwrap()[p][3].0 = 95;
    assert!(!c.valid());
    c.fixed.as_mut().unwrap()[p][3].0 = 90;
    c.board = "ayn,odin3".into();
    assert!(!c.valid());
}

#[test]
fn guard_interpolation_and_restart_constraints_are_exact() {
    let mut caps = caps();
    assert!(caps.valid());
    let p = Profile::Balanced;
    let mut c = caps.defaults[p];
    for x in 77..=96 {
        c.points[3] = (x, 100);
        c.points[2] = (70, 26);
        let y = caps.floor(p, x);
        assert!(caps.allows(p, &c));
        c.points[3].1 = y - 1;
        assert!(!caps.allows(p, &c));
        c.points[3].1 = y;
        assert!(caps.allows(p, &c));
    }
    assert_eq!(caps.floor(p, 81), 48);
    assert_eq!(caps.floor(p, 83), 56);
    c.stop = true;
    assert!(!caps.allows(p, &c));
    caps.stop = true;
    c.boost.strength = 20;
    assert!(!caps.allows(p, &c));
    caps.boost = true;
    for strength in 0..=u8::MAX {
        c.boost.strength = strength;
        assert_eq!(
            caps.allows(p, &c),
            (20..=100).contains(&strength) && strength % 5 == 0
        );
    }
    c.boost.strength = 100;
    for ms in 0..=3100 {
        c.boost.duration_ms = ms;
        assert_eq!(
            caps.allows(p, &c),
            (200..=3000).contains(&ms) && ms % 100 == 0
        );
    }
    c.boost.duration_ms = 1000;
    c.points[0].0 = 48;
    assert!(caps.allows(p, &c));
    c.h = 4;
    assert!(!caps.allows(p, &c));
    caps.guards[p].clear();
    assert!(!caps.valid());
}

#[test]
fn linked_requests_remain_valid_for_strict_v1_readers_after_projection() {
    let old = caps();
    let mut linked = old.clone();
    linked.linked = true;
    linked.boost = true;
    linked.stop = true;
    for &profile in Profile::ALL {
        let mut curve = linked.defaults[profile];
        for x in 20..=97 {
            for y in 0..=100 {
                curve.points = [(x, y), (x + 1, y), (x + 2, y), (x + 3, y)];
                for stop in [true, false] {
                    curve.stop = stop;
                    assert_eq!(linked.allows(profile, &curve), !stop || x <= 48);
                    let projected = linked.legacy(profile, curve);
                    assert!(old.allows(profile, &projected));
                    assert_eq!(old.legacy(profile, projected), projected);
                }
            }
        }
        curve.points = [(20, 0), (20, 0), (21, 0), (100, 100)];
        assert!(!linked.allows(profile, &curve));
        curve.points = [(20, 1), (21, 0), (22, 0), (100, 100)];
        assert!(!linked.allows(profile, &curve));
    }
}

#[test]
fn only_explicit_handshake_refusals_end_recovery() {
    let hello = Request {
        ticket: 1,
        lease: 0,
        action: Action::Hello,
    };
    for (message, reason) in [
        (r#"{"ok":false,"error":"version"}"#, Failure::Incompatible),
        (
            r#"{"ok":false,"error":"unsupported"}"#,
            Failure::Unsupported,
        ),
        (r#"{"ok":false,"error":"busy"}"#, Failure::Unavailable),
        ("broken", Failure::Unavailable),
        ("", Failure::Unavailable),
    ] {
        let (mut client, mut peer) = UnixStream::pair().unwrap();
        if !message.is_empty() {
            writeln!(peer, "{message}").unwrap();
        }
        peer.shutdown(std::net::Shutdown::Write).unwrap();
        assert_eq!(exchange(&mut client, hello), Err(reason));
    }
    let (mut client, _peer) = UnixStream::pair().unwrap();
    assert_eq!(exchange(&mut client, hello), Err(Failure::Unavailable));
}

#[test]
fn negotiate_complete_fan_capabilities_or_retry_an_explicit_legacy_rejection_once() {
    for (legacy, boost, linked) in [
        (true, false, false),
        (false, true, true),
        (false, true, false),
        (false, false, true),
        (true, true, true),
    ] {
        let (mut client, server) = UnixStream::pair().unwrap();
        let peer = thread::spawn(move || {
            let mut reader = io::BufReader::new(server);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&line).unwrap(),
                json!({"op":"hello","v":1,"boost":true,"linked":true,"hot":true})
            );
            if legacy {
                writeln!(
                    reader.get_mut(),
                    "{}",
                    json!({"ok":false,"error":"invalid"})
                )
                .unwrap();
                line.clear();
                reader.read_line(&mut line).unwrap();
                assert_eq!(
                    serde_json::from_str::<serde_json::Value>(&line).unwrap(),
                    json!({"op":"hello","v":1})
                );
            }
            let mut c = caps();
            if !legacy {
                for &p in Profile::ALL {
                    c.defaults[p].hot = Some(100);
                }
            }
            let mut reply = json!({"ok":true,"v":1,"lease":1,
                "caps":{"board":c.board,"stop":false,"min_pwm":40,"quantum":8,"max_restart":51,
                "defaults":c.defaults,"guards":c.guards},
                "status":{"profile":"balanced","reason":"automatic","epoch":1}});
            if !legacy {
                reply["caps"]["hot"] = true.into();
            }
            if boost {
                reply["caps"]["boost"] = true.into();
            }
            if linked {
                reply["caps"]["linked"] = true.into();
            }
            writeln!(reader.get_mut(), "{reply}").unwrap();
        });
        let state = exchange(
            &mut client,
            Request {
                action: Action::Hello,
                lease: 0,
                ticket: 1,
            },
        );
        peer.join().unwrap();
        if boost != linked || boost == legacy {
            assert_eq!(state.unwrap_err(), Failure::Unavailable);
            continue;
        }
        let state = state.unwrap();
        let caps = state.caps.unwrap();
        assert_eq!(caps.boost, !legacy);
        assert_eq!(caps.linked, !legacy);
        let mut curve = caps.defaults[Profile::Eco];
        assert!(curve.boost.is_default());
        assert_eq!(curve.boost.duration_ms, 1000);
        assert!(serde_json::to_value(curve).unwrap().get("boost").is_none());
        curve.boost.enabled = false;
        assert_eq!(
            serde_json::to_value(curve).unwrap()["boost"],
            json!({"enabled":false,"strength":50})
        );
        curve.boost.duration_ms = 200;
        assert_eq!(
            serde_json::to_value(curve).unwrap()["boost"]["duration_ms"],
            200
        );
    }
}

fn transact(request: Request, response: &[u8]) -> (Option<State>, serde_json::Value) {
    let (client, mut server) = UnixStream::pair().unwrap();
    server.write_all(response).unwrap();
    server.shutdown(std::net::Shutdown::Write).unwrap();
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut socket = Some(Lease::watch(client, request.lease, tx.clone()).unwrap());
    let reply = handle(&mut socket, request, true, &tx);
    let mut line = String::new();
    io::BufReader::new(server).read_line(&mut line).unwrap();
    assert_eq!(socket.is_some(), reply.state.is_ok());
    (reply.state.ok(), serde_json::from_str(&line).unwrap())
}

#[test]
fn closing_an_idle_peer_reports_only_its_lease_without_status_polling() {
    let (tx, rx) = std::sync::mpsc::channel();
    let (client, server) = UnixStream::pair().unwrap();
    let lease = Lease::watch(client, 42, tx).unwrap();
    assert!(rx.try_recv().is_err());
    drop(server);
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        crate::Event::FanClosed(42)
    );
    drop(lease);
    let (tx, _rx) = std::sync::mpsc::channel();
    let (client, _server) = UnixStream::pair().unwrap();
    drop(Lease::watch(client, 43, tx).unwrap());
}

#[test]
fn response_is_bound_to_connection_and_sequence_and_has_a_length_limit() {
    let request = Request {
        ticket: 17,
        lease: 42,
        action: Action::Status,
    };
    let mut reply = json!({"v":1,"ok":true,"seq":17,"lease":42,
       "status":{"profile":"balanced","accepted":0,"applied":null,"temp_mc":41600,
       "pwm":40,"target":40,"preview":null,"reason":"normal","epoch":2}});
    let probe = |body: &serde_json::Value| transact(request, format!("{body}\n").as_bytes());
    let (result, body) = probe(&reply);
    assert_eq!(body, json!({"v":1,"seq":17,"lease":42,"op":"status"}));
    assert_eq!(result.unwrap().status.applied, None);
    reply["lease"] = 43.into();
    assert!(probe(&reply).0.is_none());
    reply["lease"] = 42.into();
    reply["seq"] = 16.into();
    assert!(probe(&reply).0.is_none());
    reply["seq"] = 17.into();
    reply["status"]["unknown"] = 1.into();
    assert!(probe(&reply).0.is_none());
    assert!(transact(request, &[b' '; 4097]).0.is_none());
    assert!(transact(request, b"{\"ok\":false,\"error\":\"stale\"}\n")
        .0
        .is_none());
}
