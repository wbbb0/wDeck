use std::time::{Duration, Instant};
use wdeck_protocol::{ConnectionInfo, Endpoint, NetworkError as Error, NetworkProtocol};
use wdeck_remote::{save, Pool, PreviewError, EXE_PREVIEW_LIMIT};

fn info(protocol: NetworkProtocol) -> ConnectionInfo {
    save(
        &mut Vec::new(),
        ConnectionInfo {
            endpoint: Endpoint {
                host: "127.0.0.1".into(),
                port: protocol.default_port(),
                protocol,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap()
}

#[test]
fn preview_requires_an_exe_inside_a_supported_share_and_the_same_live_login() {
    let pool = Pool::default();
    let dav = info(NetworkProtocol::WebDav);
    let client = pool.access(&dav);
    let login = client.login_revision();
    let deadline = Instant::now() + Duration::from_secs(5);
    let exe = ["Game.EXE".to_string()];
    let stopped = || false;
    let mut bytes = Vec::new();
    for invalid in [
        vec![],
        vec!["..".into(), "x.exe".into()],
        vec![".exe".into()],
        vec!["a/b.exe".into()],
        vec!["x.dll".into()],
    ] {
        assert!(matches!(
            client.preview_file(
                &invalid,
                &login,
                EXE_PREVIEW_LIMIT,
                deadline,
                &stopped,
                &mut bytes
            ),
            Err(PreviewError::Remote(Error::Invalid))
        ));
    }
    for protocol in [NetworkProtocol::Ftps, NetworkProtocol::default()] {
        let other = pool.access(&info(protocol));
        assert!(matches!(
            other.preview_file(
                &exe,
                &other.login_revision(),
                EXE_PREVIEW_LIMIT,
                deadline,
                &stopped,
                &mut bytes
            ),
            Err(PreviewError::Remote(Error::Invalid))
        ));
    }
    let other = pool.access(&info(NetworkProtocol::WebDav));
    assert!(matches!(
        client.preview_file(
            &exe,
            &other.login_revision(),
            EXE_PREVIEW_LIMIT,
            deadline,
            &stopped,
            &mut bytes
        ),
        Err(PreviewError::Cancelled)
    ));
    assert!(matches!(
        client.preview_file(&exe, &login, 500, Instant::now(), &stopped, &mut bytes),
        Err(PreviewError::Timeout)
    ));
    assert!(matches!(
        client.preview_file(&exe, &login, 500, deadline, &|| true, &mut bytes),
        Err(PreviewError::Cancelled)
    ));
    pool.disconnect(&dav.key);
    assert!(matches!(
        client.preview_file(
            &exe,
            &login,
            EXE_PREVIEW_LIMIT,
            deadline,
            &stopped,
            &mut bytes
        ),
        Err(PreviewError::Cancelled)
    ));
    assert!(bytes.is_empty());
}
