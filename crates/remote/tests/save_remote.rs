use wdeck_protocol::{ConnectionInfo, Endpoint, NetworkError as Error, NetworkProtocol};
use wdeck_remote::{save, valid_save_root, Pool};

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
    let proof = remote.login_revision();
    assert!(proof.current());
    assert_eq!(remote.list(&[], &|| true), Err(Error::Cancelled));
    pool.disconnect(&info.key);
    assert!(!proof.current());
    assert!(!remote.login_revision().current());
    let replacement = pool.access(&info).save_remote(&[]).unwrap();
    assert!(replacement.login_revision().current());
    let path = ["objects".into(), "abc".into()];
    assert_eq!(remote.test(&|| false), Err(Error::Cancelled));
    assert_eq!(remote.read(&path, 1, &|| false), Err(Error::Cancelled));
    assert_eq!(remote.put(&path, b"x", &|| false), Err(Error::Cancelled));
    assert_eq!(replacement.test(&|| true), Err(Error::Cancelled));
}

#[test]
fn selection_and_transport_reject_nested_roots_even_when_hidden_in_the_endpoint() {
    let mut info = connection(NetworkProtocol::WebDav);
    let path = [
        "WDECK-Saves-v1".into(),
        "sync-v1".into(),
        "game".into(),
        "versions".into(),
    ];
    for split in 0..=path.len() {
        info.endpoint.base = path[..split].to_vec();
        let selected = &path[split..];
        assert!(!valid_save_root(&info, selected));
        assert!(matches!(
            Pool::default().access(&info).save_remote(selected),
            Err(Error::Invalid)
        ));
    }
    let smb = connection(NetworkProtocol::Smb {
        share: "wdeck-saves-v1".into(),
        domain: String::new(),
    });
    assert!(!valid_save_root(&smb, &[]));
    let server = connection(NetworkProtocol::default());
    assert!(!valid_save_root(&server, &[]));
    assert!(!valid_save_root(&server, &["Wdeck-Saves-v1. ".into()]));
    assert!(valid_save_root(
        &server,
        &["share".into(), "wdeck-saves-v10".into()]
    ));
    assert!(!valid_save_root(&connection(NetworkProtocol::Ftps), &[]));
}

#[test]
fn save_root_leaves_space_for_object_names_including_the_configured_smb_share() {
    let mut info = connection(NetworkProtocol::Smb {
        share: "s".into(),
        domain: String::new(),
    });
    info.endpoint.base = vec!["b".into(); 2];
    let mut selected = vec!["c".into(); 96 - 3 - 5];
    assert!(valid_save_root(&info, &selected));
    selected.push("c".into());
    assert!(!valid_save_root(&info, &selected));
    assert!(matches!(
        Pool::default().access(&info).save_remote(&selected),
        Err(Error::Limit)
    ));

    let suffix = [
        "wdeck-saves-v1".into(),
        "sync-v1".into(),
        "a".repeat(32),
        "versions".into(),
        "b".repeat(64),
    ];
    let available = 4096 - 6 - suffix.iter().map(|part| part.len() + 1).sum::<usize>();
    let mut selected = vec!["a".repeat(255); available / 256];
    selected.push("b".repeat(available % 256 - 1));
    assert!(valid_save_root(&info, &selected));
    selected.last_mut().unwrap().push('x');
    assert!(!valid_save_root(&info, &selected));
    assert!(matches!(
        Pool::default().access(&info).save_remote(&selected),
        Err(Error::Limit)
    ));
}
