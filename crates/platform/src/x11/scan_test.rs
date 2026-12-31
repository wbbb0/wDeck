use super::*;
use std::time::Instant;

// Standalone Xvfb only. Keep timing descriptive: host scheduling varies.
#[test]
#[ignore = "requires an empty isolated X11 server"]
fn inventory_round_trips() {
    assert_eq!(std::env::var("WD_ISOLATED").as_deref(), Ok("1"));
    let mut display = Display::connect(None).unwrap();
    assert!(display.scan().unwrap().unwrap().is_empty());
    let mut clients = Vec::new();
    for _ in 0..32 {
        let client = display.connection.generate_id().unwrap();
        clients.push(client);
        display
            .connection
            .create_window(
                0,
                client,
                display.root,
                0,
                0,
                128,
                128,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &Default::default(),
            )
            .unwrap()
            .check()
            .unwrap();
        display
            .connection
            .map_window(client)
            .unwrap()
            .check()
            .unwrap();
    }
    let marker = |d: &Display| {
        let cookie = d.connection.get_input_focus().unwrap();
        let serial = cookie.sequence_number();
        cookie.reply().unwrap();
        serial
    };
    for ewmh in [false, true] {
        if ewmh {
            display
                .connection
                .change_property32(
                    PropMode::REPLACE,
                    display.root,
                    display.atoms._NET_CLIENT_LIST,
                    AtomEnum::WINDOW,
                    &clients,
                )
                .unwrap()
                .check()
                .unwrap();
        }
        let mut times = Vec::new();
        let mut requests = 0;
        for i in 0..110 {
            display.force_scan();
            let before = marker(&display);
            let now = Instant::now();
            let info = display.scan().unwrap().unwrap();
            let micros = now.elapsed().as_micros();
            requests = marker(&display) - before - 1;
            assert!(info.iter().all(|w| w.mapped));
            assert!(info.iter().map(|w| w.window).eq(clients.iter().copied()));
            if i >= 10 {
                times.push(micros);
            }
        }
        times.sort_unstable();
        eprintln!(
            "EWMH {ewmh}, X11 requests {requests}, median {} µs, p95 {} µs",
            times[49], times[94]
        );
    }
}
