//! Run via tests/preview_smoke.py against disposable loopback servers.
use std::{
    io::{self, Write},
    process::ExitCode,
    time::{Duration, Instant},
};
use wdeck_protocol::{ConnectionInfo, Endpoint, NetworkError, NetworkProtocol};
use wdeck_remote::{
    save, Client, FileVersion, Pool, PreviewError as Error, EXE_PREVIEW_LIMIT as MAX,
};

fn main() -> ExitCode {
    if std::env::args().nth(1).as_deref() == Some("--network-reader") {
        return wdeck_remote::reader_main();
    }
    let mut lines = std::io::stdin().lines().map(|line| line.unwrap());
    let smb = lines.next().unwrap().parse().unwrap();
    let dav = lines.next().unwrap().parse().unwrap();
    let password = lines.next().unwrap();
    run(
        smb,
        NetworkProtocol::Smb {
            share: "fixture".into(),
            domain: String::new(),
        },
        "",
    );
    run(dav, NetworkProtocol::WebDav, &password);
    ExitCode::SUCCESS
}

fn path(name: &str) -> [String; 2] {
    ["test #1".into(), name.into()]
}

fn preview(
    client: &Client,
    name: &str,
    limit: u64,
    out: &mut dyn Write,
) -> Result<FileVersion, Error> {
    client.preview_file(
        &path(name),
        &client.login_revision(),
        limit,
        Instant::now() + Duration::from_secs(60),
        &|| false,
        out,
    )
}

struct CheckBytes {
    written: u64,
    fail: bool,
}
impl Write for CheckBytes {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.fail {
            return Err(io::Error::other("test output full"));
        }
        assert!(buf.len() <= 256 * 1024);
        assert!(buf.iter().all(|b| *b == b'Z'));
        self.written += buf.len() as u64;
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn download(client: &Client, password: Option<String>) {
    let mut got = Vec::new();
    client
        .transfer(password, &|| false, |reader| {
            reader.stream(&path("small.exe"), |b| {
                got.extend_from_slice(b);
                Ok(())
            })
        })
        .unwrap();
    assert_eq!(got, b"Z".repeat(1024));
}

fn resume(client: &Client) {
    let path = path("small.exe");
    let mut body = Vec::new();
    let complete = client
        .transfer(None, &|| false, |reader| {
            let expected = reader.stat(&path)?;
            reader.read(
                &path,
                Some(expected),
                16,
                &[(0, vec![b'Z'; 16])],
                1024,
                |bytes| {
                    body.extend_from_slice(bytes);
                    Ok(())
                },
            )
        })
        .unwrap();
    assert!(complete);
    assert_eq!(body, b"Z".repeat(1008));
}

fn run(port: u16, protocol: NetworkProtocol, password: &str) {
    let smb = protocol.is_smb();
    let info = save(
        &mut vec![],
        ConnectionInfo {
            endpoint: Endpoint {
                host: "127.0.0.1".into(),
                port,
                protocol,
                user: if smb { String::new() } else { "fixture".into() },
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap();
    let pool = Pool::default();
    let client = pool.access(&info);
    if !smb {
        // A submitted download password must not authorize a second pipe.
        download(&client, Some(password.to_owned()));
        let once = client.login_revision();
        assert!(matches!(
            preview(&client, "small.exe", MAX, &mut io::sink()),
            Err(Error::Remote(NetworkError::Password))
        ));
        assert!(once.current());
        download(&client, None);
        client
            .authenticate(password.to_owned(), false, &|| false)
            .unwrap();
        assert!(!once.current());
    }
    let login = client.login_revision();
    let mut out = CheckBytes {
        written: 0,
        fail: false,
    };
    for (name, size, limit) in [("large.exe", MAX + 1, MAX), ("small.exe", 1024, 1023)] {
        assert!(
            matches!(preview(&client, name, limit, &mut out), Err(Error::TooLarge {size:actual, limit:max}) if actual==size && max==limit)
        );
    }
    assert_eq!(out.written, 0);
    let version = preview(&client, "exact.ExE", MAX * 2, &mut out).unwrap();
    assert_eq!(out.written, MAX);
    if smb {
        assert!(matches!(version, FileVersion::Smb { .. }));
    } else {
        assert!(matches!(version, FileVersion::WebDav { etag: Some(_) }));
    }
    out.fail = true;
    assert!(matches!(
        preview(&client, "small.exe", MAX, &mut out),
        Err(Error::Write(_))
    ));
    // Holding the transfer lane must never block or lend it to the preview.
    client
        .transfer(None, &|| false, |reader| {
            preview(&client, "small.exe", MAX, &mut io::sink()).unwrap();
            assert!(reader.same_login(&login));
            reader.stream(&path("small.exe"), |_| Ok(()))
        })
        .unwrap();
    if !smb {
        let mut data = Vec::new();
        preview(&client, "queried.exe", MAX, &mut data).unwrap();
        assert_eq!(data, b"Z".repeat(1024));
        assert!(matches!(
            preview(&client, "unknown.exe", MAX, &mut io::sink()),
            Err(Error::UnknownSize)
        ));
        assert!(matches!(
            preview(&client, "link.exe", MAX, &mut io::sink()),
            Err(Error::Remote(NetworkError::UnsupportedEntry))
        ));
        assert!(matches!(
            preview(&client, "changed.exe", MAX, &mut io::sink()),
            Err(Error::Remote(NetworkError::Changed))
        ));
        assert!(matches!(
            preview(&client, "queried-large.exe", MAX, &mut io::sink()),
            Err(Error::TooLarge { size, limit: MAX }) if size == MAX + 1
        ));
        assert!(matches!(
            client.preview_file(
                &path("slowhead.exe"),
                &login,
                MAX,
                Instant::now() + Duration::from_millis(500),
                &|| false,
                &mut io::sink()
            ),
            Err(Error::Timeout)
        ));
        let mut short = Vec::new();
        assert!(matches!(
            preview(&client, "growing.exe", MAX, &mut short),
            Err(Error::Remote(NetworkError::Limit | NetworkError::Changed))
        ));
        assert!(short.len() <= 1024);
        let start = Instant::now();
        assert!(matches!(
            preview(&client, "stalled.exe", MAX, &mut io::sink()),
            Err(Error::Timeout)
        ));
        let elapsed = start.elapsed();
        assert!((Duration::from_millis(4900)..Duration::from_secs(6)).contains(&elapsed));
        println!("Stalled preview stopped after {elapsed:?}");
        assert!(login.current());
    }
    download(&client, None);
    resume(&client);
    let mut revoked = |_: &[u8]| pool.disconnect(&info.key);
    struct Revoke<'a>(&'a mut dyn FnMut(&[u8]));
    impl Write for Revoke<'_> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            (self.0)(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    assert!(matches!(
        preview(&client, "small.exe", MAX, &mut Revoke(&mut revoked)),
        Err(Error::Cancelled)
    ));
    assert!(!login.current());
    println!(
        "{} preview passed, {} bytes at limit",
        info.endpoint.protocol.label(),
        MAX
    );
}
