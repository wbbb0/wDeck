use wdeck_protocol::{ConnectionInfo, Endpoint, NetworkError as Error, NetworkProtocol};
use wdeck_remote::{save, Pool};

fn connection(protocol: NetworkProtocol) -> ConnectionInfo {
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
fn save_scope_excludes_ftp_server_roots_and_untrusted_components_before_io() {
    let pool = Pool::default();
    for protocol in [NetworkProtocol::Ftps, NetworkProtocol::default()] {
        let client = pool.access(&connection(protocol));
        assert!(matches!(client.save_remote(&[]), Err(Error::Invalid)));
    }
    let client = pool.access(&connection(NetworkProtocol::WebDav));
    assert!(matches!(
        client.save_remote(&["..".into()]),
        Err(Error::Invalid)
    ));
    let remote = client.save_remote(&["user folder".into()]).unwrap();
    let stop = || panic!("invalid request reached transfer lane");
    for invalid in [
        "", "..", ".upload", "a:b", "a/b", "a\\b", "a.", "a ", "%2e", "#x",
    ] {
        let path = [invalid.to_owned()];
        assert_eq!(remote.list(&path, &stop), Err(Error::Invalid));
        assert_eq!(remote.read(&path, 10, &stop), Err(Error::Invalid));
        assert_eq!(remote.put(&path, b"", &stop), Err(Error::Invalid));
    }
    assert_eq!(remote.put(&[], b"", &stop), Err(Error::Invalid));
    assert_eq!(remote.read(&[], 0, &stop), Err(Error::Invalid));
    assert_eq!(
        remote.heartbeat(&["objects".into(), "abc".into()], b"x", &stop),
        Err(Error::Invalid)
    );
    let lease = ["games".into(), "x".into(), "leases".into(), "d.json".into()];
    assert_eq!(
        remote.heartbeat(&lease, &vec![0; 65537], &stop),
        Err(Error::Limit)
    );
    assert_eq!(remote.put(&lease, b"immutable", &stop), Err(Error::Invalid));
    assert_eq!(remote.list(&vec!["a".into(); 96], &stop), Err(Error::Limit));
}

#[test]
fn a_cancelled_or_revoked_save_handle_never_reopens_with_other_credentials() {
    let pool = Pool::default();
    let info = connection(NetworkProtocol::WebDav);
    let remote = pool.access(&info).save_remote(&[]).unwrap();
    assert_eq!(remote.list(&[], &|| true), Err(Error::Cancelled));
    pool.disconnect(&info.key);
    let replacement = pool.access(&info).save_remote(&[]).unwrap();
    let path = ["objects".into(), "abc".into()];
    assert_eq!(remote.test(&|| false), Err(Error::Cancelled));
    assert_eq!(remote.read(&path, 1, &|| false), Err(Error::Cancelled));
    assert_eq!(remote.put(&path, b"x", &|| false), Err(Error::Cancelled));
    assert_eq!(replacement.test(&|| true), Err(Error::Cancelled));
}
