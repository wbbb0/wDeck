//! Runs in a dedicated process so changing process limits cannot interfere
//! with concurrently running protocol tests.
use http_download_engine::*;
use std::{
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use tempfile::tempfile;

#[test]
fn shared_rate_dynamic_connection_limits_and_cancellable_waits() {
    let limits = Limits::default();
    assert_eq!((limits.connections, limits.per_origin), (12, 8));
    for invalid in [
        Limits {
            connections: 13,
            ..limits
        },
        Limits {
            per_origin: 9,
            ..limits
        },
    ] {
        assert_eq!(configure(invalid), Err(Error::InvalidRequest));
    }
    check_single_slot_peak();
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let request = Request::new(format!("http://{}/", server.local_addr().unwrap()));
    let (seen, requests) = mpsc::channel();
    let make_request = |cancel: &Cancellation| {
        download(
            &request,
            &tempfile().unwrap(),
            None,
            cancel,
            |_| {},
            |_| true,
        )
    };
    let cancel = Cancellation::default();
    thread::scope(|scope| {
        scope.spawn(move || {
            for _ in 0..3 {
                let (mut stream, _) = server.accept().unwrap();
                let mut req = String::new();
                let mut reader = BufReader::new(&stream);
                while !req.ends_with("\r\n\r\n") {
                    assert!(reader.read_line(&mut req).unwrap() > 0);
                }
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: 16384\r\n\r\n").unwrap();
                stream.write_all(&[7; 16384]).unwrap();
                seen.send(()).unwrap();
            }
        });
        configure(Limits {
            connections: 2,
            per_origin: 2,
            bytes_per_second: Some(65536),
        })
        .unwrap();
        let start = Instant::now();
        let first = scope.spawn(|| make_request(&Cancellation::default()));
        let second = scope.spawn(|| make_request(&Cancellation::default()));
        for _ in 0..2 {
            requests.recv_timeout(Duration::from_secs(3)).unwrap();
        }
        configure(Limits {
            connections: 1,
            per_origin: 1,
            bytes_per_second: Some(65536),
        })
        .unwrap();
        let third = scope.spawn(|| make_request(&cancel));
        assert!(requests.recv_timeout(Duration::from_millis(80)).is_err());
        assert_eq!(first.join().unwrap().unwrap().bytes, 16384);
        assert_eq!(second.join().unwrap().unwrap().bytes, 16384);
        assert!(start.elapsed() >= Duration::from_millis(450));
        requests.recv_timeout(Duration::from_secs(3)).unwrap();
        configure(Limits {
            bytes_per_second: Some(1),
            ..Limits::default()
        })
        .unwrap();
        let cancel_start = Instant::now();
        cancel.cancel();
        assert_eq!(third.join().unwrap(), Err(Error::Cancelled));
        assert!(cancel_start.elapsed() < Duration::from_secs(1));
        configure(Limits::default()).unwrap();
    });
}

fn check_single_slot_peak() {
    configure(Limits {
        connections: 1,
        ..Limits::default()
    })
    .unwrap();
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut req = Request::new(format!("http://{}/", server.local_addr().unwrap()));
    req.replay = Replay::Allowed;
    let file = tempfile().unwrap();
    thread::scope(|scope| {
        scope.spawn(move || {
            for (start, end) in [(0, 0), (0, 8_388_607), (8_388_608, 16_777_215)] {
                let (mut tcp, _) = server.accept().unwrap();
                let mut request = String::new();
                let mut reader = BufReader::new(&tcp);
                while !request.ends_with("\r\n\r\n") {
                    assert!(reader.read_line(&mut request).unwrap() > 0);
                }
                assert!(request.contains(&format!("Range: bytes={start}-{end}")));
                let len = end - start + 1;
                write!(tcp, "HTTP/1.1 206 Partial\r\nETag: \"v\"\r\nContent-Length: {len}\r\nContent-Range: bytes {start}-{end}/16777216\r\n\r\n").unwrap();
                tcp.write_all(&vec![0; len]).unwrap();
            }
        });
        let result = download(
            &req,
            &file,
            None,
            &Cancellation::default(),
            |p| assert!(p.workers <= 1),
            |_| true,
        )
        .unwrap();
        assert_eq!(result.workers, 1);
    });
    configure(Limits::default()).unwrap();
}
