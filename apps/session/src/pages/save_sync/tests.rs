use super::*;
use wdeck_remote::Pool;

fn connection(protocol: NetworkProtocol) -> ConnectionInfo {
    ConnectionInfo {
        key: "existing".into(),
        revision: 3,
        label: "存档库".into(),
        endpoint: Endpoint {
            host: "example.invalid".into(),
            port: protocol.default_port(),
            user: "account".into(),
            protocol,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn config() -> Config {
    Config {
        device: uuid::Uuid::new_v4(),
        name: "本机".into(),
        target: None,
        enabled: false,
    }
}

#[test]
fn protocol_filter_and_connection_relative_roots_are_enforced() {
    let smb = connection(NetworkProtocol::Smb {
        share: String::new(),
        domain: String::new(),
    });
    let mut share = smb.root();
    assert!(!destination(&smb, &share));
    share.parts.push("games".into());
    assert!(destination(&smb, &share));
    let mut web = connection(NetworkProtocol::WebDav);
    web.endpoint.base = vec!["限定".into()];
    let mut folder = web.root();
    assert!(destination(&web, &folder));
    folder.parts.push("存档".into());
    assert!(destination(&web, &folder));
    assert!(location(&web, &folder).ends_with("/限定/存档"));
    for part in [
        "..",
        "/escape",
        "a/b",
        ".",
        "a\\b",
        "",
        "wdeck-saves-v1",
        "WDECK-SAVES-V1",
    ] {
        folder.parts[0] = part.into();
        assert!(!destination(&web, &folder));
    }
    let mut replaced = web.root();
    replaced.revision += 1;
    assert!(!destination(&web, &replaced));
    let mut other = web.root();
    other.key.push('2');
    assert!(!destination(&web, &other));
    for protocol in [
        NetworkProtocol::Ftp { confirmed: None },
        NetworkProtocol::Ftps,
    ] {
        let ftp = connection(protocol);
        assert!(!destination(&ftp, &ftp.root()));
        assert!(!connections(&[ftp]).note.is_empty());
    }
    assert_eq!(
        connections(std::slice::from_ref(&web))
            .field(&connection_key(&web))
            .unwrap()
            .control,
        Control::Link
    );
}

#[test]
fn stale_or_disabled_never_probes_and_stale_targets_remain_enabled() {
    let mut config = config();
    let web = connection(NetworkProtocol::WebDav);
    let items = [web.clone()];
    let no_reads = || panic!("inactive settings must not query synchronization");
    let page = overview(&config, &items, no_reads);
    assert!(!page.accepts(0, "enabled", "true"));
    assert!(page.accepts(0, "target", ""));
    config.target = Some(web.root());
    let off = overview(&config, &items, no_reads);
    assert!(off.accepts(0, "enabled", "true"));
    assert!(!off.accepts(0, "test", "") && !off.accepts(0, "sync", ""));
    config.enabled = true;
    let peer = uuid::Uuid::new_v4();
    let on = overview(&config, &items, || {
        (
            "已同步".into(),
            vec![(config.device, "旧名称".into()), (peer, "另一台".into())],
        )
    });
    assert!(on.accepts(0, "test", "") && on.accepts(0, "sync", ""));
    assert_eq!(
        on.field("local-id").unwrap().detail,
        config.device.to_string()
    );
    assert_eq!(on.field("status").unwrap().detail, "已同步");
    assert_eq!(on.field(&format!("peer.{peer}")).unwrap().label, "另一台");
    assert!(on.field(&format!("peer.{}", config.device)).is_none());
    let mut changed = web;
    changed.revision += 1;
    for items in [&[][..], &[changed][..]] {
        let stale = overview(&config, items, no_reads);
        assert_eq!(
            stale.field("enabled").unwrap().control,
            Control::Toggle(true)
        );
        assert!(stale.accepts(0, "enabled", "false"));
        assert!(stale.field("target").unwrap().detail.contains("重新选择"));
        assert_eq!(stale.field("target").unwrap().control, Control::Link);
        assert_eq!(stale.field("sync").unwrap().control, Control::Action);
        assert!(!stale.accepts(0, "sync", "") && !stale.accepts(0, "test", ""));
        assert!(config.enabled);
        assert_eq!(config.target.as_ref().unwrap().revision, 3);
    }
}

#[test]
fn picker_honors_ticket_login_age_and_page_scope() -> Result<()> {
    let pool = Pool::default();
    let web = connection(NetworkProtocol::WebDav);
    let login = pool.access(&web).login_revision();
    let mut picker = Picker::Loading {
        serial: 7,
        path: web.root(),
    };
    let mut list = DirectoryListing::default();
    for n in 0..=PAGE_SIZE + 1 {
        list.push(
            RemoteItem {
                name: n.to_string(),
                directory: n != 0,
                size: None,
                modified: None,
            },
            None,
        )?;
    }
    assert!(!picker.complete(6, Err(NetworkError::Cancelled)));
    assert!(picker.complete(7, Ok((list, login))));
    assert!(!picker.complete(7, Err(NetworkError::Changed)));
    let Picker::Browse(mut dir) = picker else {
        panic!("listing lost")
    };
    assert!(dir.current());
    let page = dir.page(&web);
    assert!(page.field("up").is_none());
    assert_eq!(page.field("choose").unwrap().control, Control::Action);
    assert_eq!(page.field("folder.0").unwrap().control, Control::Link);
    assert_eq!(dir.child("folder.0").unwrap().parts, ["1"]);
    assert!(dir.child("folder...").is_none());
    assert!(dir.child(&format!("folder.{PAGE_SIZE}")).is_none());
    assert!(dir.page(&web).accepts(0, "next", ""));
    dir.page = 1;
    assert!(dir.child("folder.0").is_none());
    assert!(!dir.page(&web).accepts(0, "next", ""));
    dir.listed -= wdeck_remote::BROWSE_IDLE;
    assert!(!dir.current());
    dir.listed = Instant::now();
    pool.disconnect(&web.key);
    assert!(!dir.current());
    Ok(())
}

#[test]
fn confirm_and_secret_controls_cannot_be_replayed_on_the_previous_page() {
    let info = connection(NetworkProtocol::WebDav);
    let mut config = config();
    config.target = Some(info.root());
    let mut next = info.root();
    next.parts.push("new".into());
    let mut pages = Pages::default();
    pages.stacks.insert(SETTINGS, vec![View::SaveSync]);
    let password = pages.grant(
        SETTINGS,
        View::SaveSync,
        failure(&next, NetworkError::Password, Some(&info)),
    );
    assert!(pages.settings_editor_allowed(password.revision, "password"));
    assert!(matches!(
        password.field("password").unwrap().control,
        Control::Text { secret: true, .. }
    ));
    assert!(password.field("password").unwrap().value.is_empty());
    let confirm = pages.grant(
        SETTINGS,
        View::SaveSync,
        review(&config, &next, std::slice::from_ref(&info)),
    );
    assert!(!pages.settings_editor_allowed(password.revision, "password"));
    assert!(pages
        .authorize(SETTINGS, password.revision, "apply", "")
        .is_none());
    assert_eq!(confirm.cursor, "cancel");
    assert!(confirm.field("old-0").is_some() && confirm.field("new-0").is_some());
    assert!(pages
        .authorize(SETTINGS, confirm.revision, "apply", "")
        .is_some());
    assert!(pages
        .authorize(Role::Home, confirm.revision, "apply", "")
        .is_none());
    let closed = pages.grant(
        SETTINGS,
        View::SaveSync,
        overview(&config, &[info], Default::default),
    );
    assert!(pages.settings_editor_allowed(closed.revision, "device-name"));
    assert!(pages
        .authorize(SETTINGS, confirm.revision, "apply", "")
        .is_none());
}

#[test]
fn status_refresh_retains_only_the_unchanged_name_editor() {
    let mut config = config();
    let web = connection(NetworkProtocol::WebDav);
    config.enabled = true;
    config.target = Some(web.root());
    let mut pages = Pages::default();
    pages.stacks.insert(SETTINGS, vec![View::SaveSync]);
    let issue = |pages: &mut Pages, config: &Config, status: &str| {
        let page = overview(config, std::slice::from_ref(&web), || {
            (status.into(), vec![])
        });
        pages.grant(SETTINGS, View::SaveSync, page).revision
    };
    let original = issue(&mut pages, &config, "正在同步");
    issue(&mut pages, &config, "完成");
    assert!(pages
        .authorize(SETTINGS, original, "device-name", "掌机")
        .is_some());
    assert!(pages.authorize(SETTINGS, original, "sync", "").is_none());
    config.name = "已更新".into();
    issue(&mut pages, &config, "完成");
    assert!(pages
        .authorize(SETTINGS, original, "device-name", "掌机")
        .is_none());
}

#[test]
#[ignore = "requires isolated X11 and a Home process"]
fn storage_actor_save_settings_commits_only_a_confirmed_live_folder() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"), "isolated checks only");
    let temp = tempfile::tempdir()?;
    let paths = fixture_paths(temp.path())?;
    let mut info = connection(NetworkProtocol::Smb {
        share: "games".into(),
        domain: String::new(),
    });
    info.endpoint.base.push("scope".into());
    info.key = uuid::Uuid::new_v4().to_string();
    db::set(&paths.database()?, "network_connections", &[&info])?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(paths, false, tx, updates)?;
    let page = |c: &Core| c.pages.permits[&SETTINGS].wire.clone();
    let apply = |c: &mut Core, key: &str, value: &str| {
        let visible = page(c);
        assert!(
            visible.accepts(visible.revision, key, value),
            "missing {key} on {}",
            visible.id
        );
        c.field(SETTINGS, visible.revision, key, value.into())
    };
    core.navigate_settings(View::System(SettingsCategory::Storage), SettingsMove::Open)?;
    apply(&mut core, "save-sync", "")?;
    let id = core.save_config.device;
    apply(&mut core, "device-name", "  客厅  ")?;
    assert_eq!(save_settings::load(&core.db)?.name, "客厅");
    apply(&mut core, "target", "")?;
    assert!(page(&core).field(&connection_key(&info)).is_some());

    // Deliver synthetic listings only. No endpoint or credential is accessed.
    let pool = Pool::default();
    let mut path = info.root();
    path.parts.push("saves".into());
    let result = || {
        Ok((
            DirectoryListing::default(),
            pool.access(&info).login_revision(),
        ))
    };
    core.pages.save_picker = Picker::Loading {
        serial: 1,
        path: path.clone(),
    };
    core.render_page(SETTINGS)?;
    apply(&mut core, "cancel", "")?;
    core.save_directory_result(1, result());
    assert_eq!(page(&core).id, "save-sync.connections");
    for serial in 2..=3 {
        core.pages.save_picker = Picker::Loading {
            serial,
            path: path.clone(),
        };
        core.save_directory_result(serial, result());
        apply(&mut core, "choose", "")?;
        let review = page(&core);
        core.refresh_save_settings()?;
        assert_eq!(page(&core).revision, review.revision);
        assert!(save_settings::load(&core.db)?.target.is_none());
        if serial == 2 {
            pool.disconnect(&info.key);
            apply(&mut core, "apply", "")?;
            assert!(core.save_config.target.is_none());
            continue;
        }
        core.back(SETTINGS)?;
        core.field(SETTINGS, review.revision, "apply", String::new())?;
        assert!(core.save_config.target.is_none());
        apply(&mut core, "choose", "")?;
        core.db.execute_batch("PRAGMA query_only=ON")?;
        apply(&mut core, "apply", "")?;
        assert!(core.save_config.target.is_none());
        assert!(save_settings::load(&core.db)?.target.is_none());
        assert!(matches!(core.pages.save_picker, Picker::Review(_)));
        core.db.execute_batch("PRAGMA query_only=OFF")?;
        apply(&mut core, "apply", "")?;
    }
    let saved = save_settings::load(&core.db)?;
    assert_eq!(saved, core.save_config);
    assert_eq!(saved.device, id);
    assert_eq!(saved.target.as_ref(), Some(&path));
    assert!(!saved.enabled);
    assert!(page(&core).field("test").unwrap().disabled);
    assert!(page(&core).field("sync").unwrap().disabled);
    assert!(core.network.rx.is_empty());
    Ok(())
}
