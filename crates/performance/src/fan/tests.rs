use super::*;
use serde_json::json;
use std::io::BufRead;

fn caps() -> Capabilities {
    let curve = Curve {
        points: [(43, 16), (65, 26), (77, 38), (92, 100)],
        stop: false,
        h: 3,
        up: 1,
        down: 1,
    };
    let guards = vec![(77, 96), (80, 112), (84, 153), (90, 204), (96, 255)];
    Capabilities {
        board: "ayn,odin3".into(),
        stop: false,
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
    c.points[0].0 = 48;
    assert!(caps.allows(p, &c));
    c.h = 4;
    assert!(!caps.allows(p, &c));
    caps.guards[p].clear();
    assert!(!caps.valid());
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
    assert_eq!(socket.is_some(), reply.state.is_some());
    (reply.state, serde_json::from_str(&line).unwrap())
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
