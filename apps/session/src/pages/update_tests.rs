//! Exercise update flows through the actual session and page permissions.
use super::*;
use updater::Screen;

#[test]
fn update_projections_never_authorize_a_different_host() {
    let mut pages = Pages::default();
    for role in [
        Role::Home,
        SETTINGS,
        Role::App(ManagementKind::Game),
        UPDATES,
    ] {
        for view in [
            View::Updates(Screen::Hub),
            View::Runtimes(0),
            View::Diagnostics,
        ] {
            pages.stacks.insert(role, vec![view.clone()]);
            let page = Page::new("fixture", "更新").fields([Field::new("online", "检查更新")]);
            let wire = pages.grant(role, view, page);
            assert_eq!(
                pages.authorize(role, wire.revision, "online", "").is_some(),
                role == UPDATES
            );
            pages.forget_client(role);
            assert!(pages.authorize(role, wire.revision, "online", "").is_none());
        }
    }
    pages.stacks.insert(UPDATES, vec![View::Proxy]);
    let proxy = Page::new("proxy", "网络代理").fields([Field::new("apply", "应用")]);
    let wire = pages.grant(UPDATES, View::Proxy, proxy);
    assert!(pages
        .authorize(UPDATES, wire.revision, "apply", "")
        .is_none());
}

#[test]
fn component_links_do_not_cross_platform_boundaries() {
    use updater::Destination::*;
    for (id, target) in [
        (updater::CLIENT, Steam),
        (updater::FRONTEND, Frontend),
        (updater::BANANA, Banana),
    ] {
        assert_eq!(updater::Destination::component(id, false), Some(target));
    }
    assert_eq!(
        updater::Destination::component(updater::SYSTEM, false),
        None
    );
    assert_eq!(
        updater::Destination::component(updater::SYSTEM, true),
        Some(Armada)
    );
    assert_eq!(
        updater::Destination::component("updates.unknown", true),
        None
    );
}

#[test]
#[ignore = "requires isolated X11 and the Updates client"]
fn frontend_actor_bridge_projections() -> Result<()> {
    use updater::shortcut::State;
    ensure!(
        enabled("WD_ISOLATED") && enabled("WD_UPDATE_BRIDGE"),
        "isolated checks only"
    );
    let temp = tempfile::tempdir()?;
    let mut paths = fixture_paths(temp.path())?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(paths.clone(), false, tx, updates)?;
    let current = "wd-7-0123456789ab";
    let target = "wd-8-123456789abc";
    paths.bin = paths
        .home
        .join(".local/share/wdeck/releases")
        .join(current)
        .join("bin");
    core.updater.frontend.attach(&paths, true, 0);
    let base = serde_json::json!({"selected":current,"active":current,"channel":"stable",
        "selected_serial":7,"source_kind":"github"});
    let mut fixture = base.clone();
    fixture["candidate"] = target.into();
    fixture["candidate_serial"] = 8.into();
    fixture["size"] = (33_u64 << 20).into();
    fixture["install"] = "c".repeat(64).into();
    fixture["notes"] = "改善离线更新和版本恢复。".into();
    core.updater.frontend.status = Some(serde_json::from_value(fixture)?);
    let hub = core.update_page(&Screen::Hub);
    assert_eq!(hub.fields[0].key, "online");
    assert_eq!(hub.fields[1].key, "version.wdeck");
    assert_eq!(
        hub.field("updates.components").unwrap().control,
        Control::Link
    );
    assert_eq!(
        hub.field("updates.refresh").unwrap().control,
        Control::Action
    );
    assert_eq!(hub.fields.iter().filter(|row| row.primary).count(), 1);
    assert!(!serde_json::to_string(&hub)?.contains(target));
    let install = core.update_page(&Screen::Frontend);
    assert!(hub.field("frontend.notes").is_none());
    assert!(install.field("frontend.components").is_none());
    assert_eq!(
        install.field("frontend.notes").unwrap().control,
        Control::Link
    );
    assert_eq!(
        install.field("frontend.install").unwrap().control,
        Control::Action
    );
    let available = core.update_page(&Screen::FrontendAdvanced);
    assert_eq!(
        available.field("frontend.target.serial").unwrap().value,
        "8"
    );
    // Adjacent candidates may have the same download size, note and name.
    // A new check must still retire the previous offer.
    core.pages
        .stacks
        .insert(UPDATES, vec![View::Updates(Screen::Hub)]);
    core.render_page(UPDATES)?;
    let old = page(&core).revision;
    core.updater.frontend.generation += 1;
    core.render_page(UPDATES)?;
    assert_ne!(old, page(&core).revision);
    assert!(core
        .pages
        .authorize(UPDATES, old, "frontend.install", "")
        .is_none());
    // With no system or Steam cache there will be no route-key reply.
    core.pages
        .stacks
        .insert(UPDATES, vec![View::Updates(Screen::Frontend)]);
    core.render_page(UPDATES)?;
    let old = page(&core).revision;
    assert!(page(&core).accepts(old, "frontend.install", ""));
    core.updater.network_changed();
    core.update_tick()?;
    assert!(page(&core).field("frontend.install").is_none());
    assert!(core
        .pages
        .authorize(UPDATES, old, "frontend.install", "")
        .is_none());
    let mut waiting = base.clone();
    waiting.as_object_mut().unwrap().extend(
        serde_json::json!({
            "prepared":target,"prepared_size":33_u64<<20,"update_phase":"system-required",
            "system_state":"blocked","reason":"system-required","continue":"a".repeat(64),
            "discard":"b".repeat(64)
        })
        .as_object()
        .unwrap()
        .clone(),
    );
    core.updater.frontend.status = Some(serde_json::from_value(waiting.clone())?);
    let blocked = core.update_page(&Screen::Frontend);
    assert!(blocked.field("frontend.continue").is_none());
    assert_eq!(
        blocked.field("frontend.blocked").unwrap().control,
        Control::Jump
    );
    assert!(blocked
        .field("frontend.blocked")
        .unwrap()
        .detail
        .contains("系统组件"));
    assert_eq!(blocked.field("updates.refresh").unwrap().label, "重新核验");
    assert!(blocked.note.is_empty() && blocked.field("online").is_none());
    for (reason, state) in [
        ("system-incompatible", "blocked"),
        ("system-recovery", "blocked"),
        ("system-unavailable", "unknown"),
    ] {
        let mut cause = waiting.clone();
        cause["reason"] = reason.into();
        cause["system_state"] = state.into();
        core.updater.frontend.status = Some(serde_json::from_value(cause)?);
        for screen in [Screen::Hub, Screen::Frontend] {
            let page = core.update_page(&screen);
            assert!(page.field("frontend.continue").is_none());
            assert!(page.note.is_empty());
            assert!(page.field("updates.refresh").is_some());
        }
        assert!(core
            .update_page(&Screen::FrontendAdvanced)
            .field("frontend.discard")
            .is_some());
    }
    let mut ready = waiting.clone();
    ready["update_phase"] = "prepared".into();
    ready["system_state"] = "verified".into();
    ready.as_object_mut().unwrap().remove("reason");
    core.updater.frontend.status = Some(serde_json::from_value(ready)?);
    let resume = core.update_page(&Screen::Frontend);
    assert!(resume.field("frontend.continue").is_some());
    assert!(resume.field("online").is_none() && resume.field("frontend.install").is_none());
    core.updater.frontend.status = Some(serde_json::from_value(waiting.clone())?);
    let recovery = core.update_page(&Screen::FrontendAdvanced);
    assert_eq!(recovery.field("frontend.target").unwrap().value, target);
    assert!(recovery
        .field("frontend.target")
        .unwrap()
        .detail
        .contains("123456789abc"));
    assert_eq!(
        recovery.field("frontend.selected.serial").unwrap().value,
        "7"
    );
    assert!(recovery.field("frontend.target.serial").is_none());
    assert_eq!(
        recovery.field("frontend.source").unwrap().value,
        "GitHub Releases"
    );
    assert!(recovery.field("frontend.rollback").is_none());
    core.pages
        .stacks
        .insert(UPDATES, vec![View::Updates(Screen::FrontendAdvanced)]);
    core.render_page(UPDATES)?;
    press(&mut core, "frontend.discard")?;
    let discard = page(&core).clone();
    assert_eq!(discard.fields[0].key, "cancel");
    waiting["discard"] = "d".repeat(64).into();
    core.updater.frontend.status = Some(serde_json::from_value(waiting)?);
    press(&mut core, "yes")?;
    assert!(!core.updater.frontend.busy());
    core.managed = true;
    core.updater.shortcut = State::Incomplete;
    core.refresh_shortcut_warning()?;
    let components = core.update_page(&Screen::Components);
    assert!(components.note.is_empty());
    for key in [
        "component.proxy",
        "component.steam",
        "component.firefox",
        "component.dark",
    ] {
        assert!(components.field(key).is_none());
    }
    assert_eq!(
        components.field("component.armada").unwrap().label,
        "Armada 系统更新服务"
    );
    assert_eq!(
        components.field("component.startup").unwrap().control,
        Control::Jump
    );
    assert_eq!(
        components.field("component.plasma").unwrap().section,
        "应用集成"
    );
    assert_eq!(
        components.field("component.plasma").unwrap().control,
        Control::Action
    );
    assert_eq!(
        components.field("component.plasma").unwrap().value,
        "缺少文件"
    );
    assert!(core
        .monitor
        .warnings
        .action("warnings.components")
        .is_some());
    let repair = core.update_page(&Screen::Shortcut(State::Incomplete));
    assert_eq!(repair.fields[0].key, "cancel");
    for state in [
        State::Installed,
        State::Conflict,
        State::Absent,
        State::Unavailable,
    ] {
        core.updater.shortcut = state;
        core.refresh_shortcut_warning()?;
        assert!(core
            .monitor
            .warnings
            .action("warnings.components")
            .is_none());
        assert!(core
            .update_page(&Screen::Shortcut(State::Incomplete))
            .field("yes")
            .is_none());
    }
    core.managed = false;
    let mut selected = base;
    selected["selected"] = target.into();
    selected["selected_serial"] = 8.into();
    selected["relogin_required"] = true.into();
    core.updater.frontend.status = Some(serde_json::from_value(selected)?);
    for screen in [Screen::Hub, Screen::Frontend] {
        let p = core.update_page(&screen);
        assert!(p.field("frontend.switch").is_none());
        if screen == Screen::Hub {
            assert_eq!(p.field("version.wdeck").unwrap().value, "待生效");
            assert!(p.field("frontend.selected").is_none());
        } else {
            assert_eq!(
                p.field("frontend.selected").unwrap().label,
                "下次进入 wDeck 生效"
            );
        }
    }
    let mut warning = components.clone();
    warning.cursor = "component.plasma".into();
    warning.cursor_request = 1;
    let mut fixtures = serde_json::json!({"hub":hub,"install":install,"blocked":blocked,"resume":resume,"warning":warning,
        "recovery":recovery,"discard":discard,"components":components,"repair":repair});
    maintenance_projections(&mut core, &mut fixtures)?;
    steam_projections(&mut core, &mut fixtures)?;
    armada_projections(&mut core, &mut fixtures)?;
    if let Some(path) = std::env::var_os("WD_CENTER_FIXTURE") {
        fs::write(path, serde_json::to_vec(&fixtures)?)?;
    }
    Ok(())
}

fn maintenance_projections(core: &mut Core, fixtures: &mut serde_json::Value) -> Result<()> {
    let current = "wd-7-0123456789ab";
    let target = "wd-8-123456789abc";
    let mut state = serde_json::json!({"selected": current, "active": current, "channel":"stable",
        "maintenance": {"armada-update":"setup", "power":"setup", "desktop_kit":false}});
    core.managed = false;
    core.updater.frontend.status = Some(serde_json::from_value(state.clone())?);
    let components = core.update_page(&Screen::Components);
    let link = components.field("component.maintenance").unwrap();
    assert_eq!(link.control, Control::Link);
    assert_eq!(link.label, "完成设置");
    assert!(components.field("component.plasma").is_none());
    assert_eq!(
        core.update_page(&Screen::Hub)
            .field("updates.components")
            .unwrap()
            .value,
        link.label
    );
    fixtures["setupLink"] = serde_json::to_value(components)?;
    let setup = core.update_page(&Screen::Maintenance);
    assert_eq!(setup.field("maintenance.armada").unwrap().value, "待配置");
    assert_eq!(setup.field("maintenance.power").unwrap().value, "待配置");
    assert!(setup
        .field("maintenance.kit")
        .unwrap()
        .detail
        .contains("取得"));
    assert!(!setup
        .field("maintenance.desktop")
        .unwrap()
        .detail
        .contains("进入桌面"));
    assert!(setup
        .fields
        .iter()
        .all(|f| f.control == Control::Read || f.key == "cancel"));
    fixtures["setup"] = serde_json::to_value(setup)?;

    state["prepared"] = target.into();
    state["maintenance"] = serde_json::json!({"power":"update","desktop_kit":true});
    core.updater.frontend.status = Some(serde_json::from_value(state.clone())?);
    let changed = core.update_page(&Screen::Maintenance);
    assert_eq!(changed.title, "更新系统组件");
    assert_eq!(changed.field("maintenance.power").unwrap().value, "有更新");
    assert!(changed.field("maintenance.armada").is_none());
    let kit = changed.field("maintenance.kit").unwrap();
    assert_eq!(kit.value, target);
    assert!(kit.detail.contains("独立核验"));
    fixtures["setupChanged"] = serde_json::to_value(changed)?;

    state["maintenance"] =
        serde_json::json!({"armada-update":"repair","power":"review","desktop_kit":true});
    core.updater.frontend.status = Some(serde_json::from_value(state.clone())?);
    let repair = core.update_page(&Screen::Maintenance);
    assert_eq!(repair.title, "修复系统组件");
    assert_eq!(repair.field("maintenance.power").unwrap().value, "待核实");
    assert_eq!(repair.field("maintenance.armada").unwrap().value, "需修复");
    fixtures["setupRepair"] = serde_json::to_value(repair)?;
    state["maintenance"] = serde_json::json!({"power":"review","desktop_kit":false});
    core.updater.frontend.status = Some(serde_json::from_value(state.clone())?);
    let review = core.update_page(&Screen::Maintenance);
    assert_eq!(review.title, "核对系统组件");
    assert!(review.field("maintenance.approval").is_none());
    fixtures["setupReview"] = serde_json::to_value(review)?;
    state["maintenance"] = serde_json::Value::Null;
    core.updater.frontend.status = Some(serde_json::from_value(state)?);
    assert!(core
        .update_page(&Screen::Components)
        .field("component.maintenance")
        .is_none());
    let stale = core.update_page(&Screen::Maintenance);
    assert_eq!(stale.fields.len(), 1);
    assert_eq!(stale.fields[0].key, "cancel");
    fixtures["setupStale"] = serde_json::to_value(stale)?;
    Ok(())
}

fn armada_projections(core: &mut Core, fixtures: &mut serde_json::Value) -> Result<()> {
    use wdeck_device::armada::{Candidate, Health as H, Registration as R, Service};

    // A failed deployment read must not erase independent service evidence.
    let db = rusqlite::Connection::open_in_memory()?;
    db.execute_batch("CREATE TABLE preferences(name TEXT PRIMARY KEY, value TEXT NOT NULL);")?;
    let mut local = pending_armada();
    local.pending = None;
    local.pending_digest = None;
    local.pending_checksum = None;
    local.previous = Some("旧版本".into());
    local.previous_checksum = Some("ostree-old".into());
    local.channels.push("beta".into());
    let candidate = Candidate {
        version: "版本 B".into(),
        booted: local.digest.clone(),
        digest: "boot-B".into(),
        channel: local.channel.clone(),
        repository: local.repository.clone(),
        available: true,
        enough_space: Some(true),
        download_bytes: Some(1 << 30),
        free_bytes: None,
    };
    db::set(
        &db,
        "update_center",
        &serde_json::json!({"system":{"key":"route","result":candidate,"at":120000}}),
    )?;
    core.updater = updater::Center::new(&db, true);
    core.updater.writable = true;
    core.updater.system.key = "route".into();
    core.managed = true;
    for (registration, health, label, note) in [
        (R::Enabled, H::Ready, "可用", "已登记"),
        (R::Unknown, H::Ready, "可用", "暂时无法核实登记"),
        (R::Unknown, H::Unknown, "暂时无法确认", ""),
        (R::Missing, H::Incomplete, "组件不完整", "缺少已登记的文件"),
        (
            R::Conflict,
            H::Incomplete,
            "组件不完整",
            "无法核实文件与登记状态",
        ),
        (R::Recovering, H::Unknown, "暂时无法确认", "正在恢复登记"),
        (R::Enabled, H::Unsupported, "系统依赖不满足", "已登记"),
        (R::Absent, H::Absent, "未安装", "未登记"),
    ] {
        core.updater.armada_service = Service {
            registration,
            health,
            desktop_available: false,
        };
        for screen in [Screen::Components, Screen::Armada] {
            let p = core.update_page(&screen);
            let field = p.field("component.armada").unwrap();
            assert_eq!(field.control, Control::Read);
            assert_eq!((field.value.as_str(), field.detail.as_str()), (label, note));
            assert!(p.field("install").is_none());
        }
    }
    core.pages
        .stacks
        .insert(UPDATES, vec![View::Updates(Screen::Armada)]);
    let project = |core: &mut Core, mut local: wdeck_device::armada::Local| -> Result<Page> {
        local.helper = core.updater.armada_service;
        core.updater.system.local = Some(local);
        core.render_page(UPDATES)?;
        Ok(page(core).clone())
    };
    let absent = project(core, local.clone())?;
    assert!(absent.field("install").is_none());
    assert!(!absent.field("online").unwrap().disabled);
    assert_eq!(absent.field("current").unwrap().value, local.current);
    assert!(!absent
        .field("armada.available")
        .unwrap()
        .detail
        .contains("桌面"));
    let advanced = core.update_page(&Screen::ArmadaAdvanced);
    assert_eq!(advanced.field("channel").unwrap().control, Control::Read);
    assert!(advanced.field("rollback").is_none());
    fixtures["armRead"] = serde_json::to_value(advanced)?;

    core.updater.armada_service.desktop_available = true;
    let desktop = project(core, local.clone())?;
    let fallback = desktop.field("armada.available").unwrap();
    assert_eq!(fallback.control, Control::Read);
    assert!(fallback.detail.contains("进入桌面"));
    assert!(!desktop.accepts(desktop.revision, "desktop", ""));
    fixtures["armDesktop"] = serde_json::to_value(desktop)?;
    core.updater.writable = false;
    assert!(!project(core, local.clone())?
        .field("armada.available")
        .unwrap()
        .detail
        .contains("桌面"));
    core.updater.writable = true;
    core.run.steam_starting = true;
    assert!(!project(core, local.clone())?
        .field("armada.available")
        .unwrap()
        .detail
        .contains("桌面"));
    core.run.steam_starting = false;
    core.updater.system.error = "无法连接".into();
    assert!(project(core, local.clone())?
        .field("armada.available")
        .is_none());
    core.updater.system.error.clear();

    core.updater.armada_service = Service {
        registration: R::Unknown,
        ..local.helper
    };
    let ready = project(core, local.clone())?;
    assert!(ready.accepts(ready.revision, "install", ""));
    fixtures["armReady"] = serde_json::to_value(ready)?;
    core.updater.job_error = "更新已停止".into();
    let failed = project(core, local.clone())?;
    assert_eq!(failed.note, "操作未完成");
    assert_eq!(failed.error, "更新已停止");
    assert!(failed.accepts(failed.revision, "install", ""));
    core.updater.job_error.clear();
    let advanced = core.update_page(&Screen::ArmadaAdvanced);
    assert!(matches!(
        advanced.field("channel").unwrap().control,
        Control::Choice { .. }
    ));
    assert!(!advanced.field("rollback").unwrap().disabled);
    fixtures["armAdvanced"] = serde_json::to_value(advanced)?;
    press(core, "install")?;
    let revision = page(core).revision;
    assert!(page(core).accepts(revision, "yes", ""));
    fixtures["armConfirm"] = serde_json::to_value(page(core))?;
    core.updater.system.key.clear();
    core.field(UPDATES, revision, "yes", String::new())?;
    assert!(page(core).field("yes").is_none());
    assert!(!core.updater.armada_locked());
    fixtures["armChanged"] = serde_json::to_value(page(core))?;
    press(core, "cancel")?;
    assert_eq!(page(core).id, "updates.armada");

    let mut rollback = pending_armada();
    rollback.rollback = true;
    rollback.previous_checksum = rollback.pending_checksum.clone();
    let reboot = project(core, rollback)?;
    assert_eq!(
        reboot.field("armada.reboot").unwrap().detail,
        "重启后回退到 版本 B"
    );
    db::set(&db, "armada_operation", &"unreadable")?;
    core.updater = updater::Center::new(&db, true);
    assert!(core.updater.armada_locked());
    core.updater.armada_service = local.helper;
    core.updater.system.key = "route".into();
    let locked = project(core, local)?;
    assert_eq!(locked.note, "待核实");
    assert!(!locked.error.is_empty() && locked.field("install").is_none());
    assert!(!locked.field("updates.refresh").unwrap().disabled);
    fixtures["armUnknown"] = serde_json::to_value(locked)?;
    assert!(
        project(core, pending_armada())?
            .field("armada.reboot")
            .unwrap()
            .disabled
    );
    Ok(())
}

fn steam_projections(core: &mut Core, fixtures: &mut serde_json::Value) -> Result<()> {
    use wdeck_launcher::steam_update::{Phase, Status};
    core.pages
        .stacks
        .insert(UPDATES, vec![View::Updates(Screen::Steam)]);
    for (name, status, phase, summary, open) in [
        ("managed", Status::Managed, None, "由 Steam 管理", true),
        (
            "incomplete",
            Status::Incomplete,
            None,
            "安装信息不完整",
            true,
        ),
        (
            "pending",
            Status::Managed,
            Some(Phase::Pending),
            "请在 Steam 中处理更新",
            true,
        ),
        (
            "failed",
            Status::Managed,
            Some(Phase::Failed),
            "Steam 更新失败",
            true,
        ),
        (
            "ready",
            Status::Managed,
            Some(Phase::Ready),
            "由 Steam 管理",
            true,
        ),
        ("absent", Status::Absent, None, "未安装", false),
        ("unread", Status::Unread, None, "暂时无法确认", false),
    ] {
        core.updater.steam_status = status;
        core.updater.phase = phase;
        core.render_page(UPDATES)?;
        let p = page(core);
        assert_eq!(p.note, summary);
        assert_eq!(
            core.update_page(&Screen::Hub)
                .field("client")
                .unwrap()
                .value,
            summary
        );
        assert!(p.field("steam.restart").is_none() && p.field("online").is_none());
        assert!(p.field("current").is_none());
        assert_eq!(p.accepts(p.revision, "steam.open", ""), open);
        if open {
            assert_eq!(p.field("steam.open").unwrap().label, "打开 Steam");
            assert_eq!(p.field("steam.open").unwrap().control, Control::Action);
        }
        assert_eq!(p.field("updates.refresh").unwrap().label, "重新读取");
        fixtures[name] = serde_json::to_value(p)?;
    }
    let old = fixtures["managed"]["revision"].as_u64().unwrap();
    assert!(core
        .pages
        .authorize(UPDATES, old, "steam.open", "")
        .is_none());
    core.updater.steam_status = Status::Managed;
    core.updater.phase = Some(Phase::Downloading(Some(37)));
    core.render_page(UPDATES)?;
    let progress = page(core);
    assert_eq!(progress.field("steam.progress").unwrap().value, "37%");
    assert!(progress.field("steam.open").is_none() && progress.field("online").is_none());
    fixtures["downloading"] = serde_json::to_value(progress)?;
    Ok(())
}

fn page(core: &Core) -> &Page {
    &core.pages.permits[&UPDATES].wire
}

// Drive the same post-focus dispatch as the actor. The separate Xvfb smoke
// test exercises actual processes and first-frame acknowledgement.
pub(super) fn present_updates(core: &mut Core) -> Result<String> {
    let id = present_actor(core, UPDATES)?;
    let mut cards = core
        .management_cards()
        .filter(|c| core.management.role(&c.id) == Some(UPDATES));
    assert_eq!(cards.next().context("missing update card")?.id, id);
    assert!(cards.next().is_none());
    Ok(id)
}

fn pending_armada() -> wdeck_device::armada::Local {
    wdeck_device::armada::Local {
        current: "版本 A".into(),
        digest: "boot-A".into(),
        channel: "stable".into(),
        previous: None,
        previous_checksum: None,
        pending: Some("版本 B".into()),
        pending_digest: Some("boot-B".into()),
        rollback: false,
        channels: vec!["stable".into()],
        repository: "fixture".into(),
        helper: wdeck_device::armada::Service {
            registration: wdeck_device::armada::Registration::Enabled,
            health: wdeck_device::armada::Health::Ready,
            desktop_available: false,
        },
        checksum: "ostree-A".into(),
        pending_checksum: Some("ostree-B".into()),
        boot_id: Some("boot".into()),
    }
}

#[test]
#[ignore = "requires an isolated home, X11, Bubblewrap, and a built Home client"]
fn banana_actor_prepares_in_background_and_switches_only_when_idle() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"), "isolated checks only");
    let temp = tempfile::tempdir()?;
    let paths = fixture_paths(temp.path())?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(paths, false, tx, updates)?;
    let (state, record) = updater::banana::State::actor_fixture(&core.paths);
    core.updater.banana = state;
    core.save_game(&record)?;
    let id = record.id();
    core.focus.current = Some(crate::focus::Scene {
        base: crate::focus::Target::ui(Role::Home, 1, "home".into()),
        layer: None,
    });
    core.focus.confirmed = true;
    let wait = |core: &mut Core, holding: bool| -> Result<()> {
        let until = Instant::now() + Duration::from_secs(20);
        while core.updater.banana.busy() && !(holding && core.updater.banana.waiting_for_games()) {
            ensure!(Instant::now() < until, "Banana task timed out");
            core.update_tick()?;
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    };
    core.game_action(&id, GameAction::Runner(RunnerReadiness::Prepare))?;
    let task = present_updates(&mut core)?;
    assert!(core.pages.view(Role::Home).is_none());
    assert_eq!(page(&core).fields[0].key, "cancel");
    core.focus.epoch += 1;
    press(&mut core, "yes")?;
    assert!(!core.updater.banana.busy());
    core.pop(UPDATES)?;
    core.game_action(&id, GameAction::Runner(RunnerReadiness::Prepare))?;
    assert_eq!(present_updates(&mut core)?, task);
    press(&mut core, "yes")?;
    assert!(core.preparing_game(record.install.id));
    core.lost_management(UPDATES)?;
    assert!(core.preparing_game(record.install.id));
    wait(&mut core, false)?;
    assert_eq!(
        core.runner_readiness(&record),
        Some(RunnerReadiness::Ready),
        "{}",
        core.updater.banana.message
    );
    assert!(core.pending_launch.is_empty());
    assert!(core.pages.view(UPDATES).is_none());
    assert!(!core.pages.has_update_link());
    let ticket = core.runner_ticket(&record)?.unwrap();
    core.open(Role::Home, Route::Updates)?;
    assert_ne!(present_updates(&mut core)?, task);
    press(&mut core, "updates.banana")?;
    press(&mut core, "banana.advanced")?;
    press(&mut core, "banana.rollback")?;
    let stale = page(&core).revision;
    press(&mut core, "cancel")?;
    core.field(UPDATES, stale, "yes", String::new())?;
    assert!(!core.updater.banana.busy());
    press(&mut core, "banana.rollback")?;
    press(&mut core, "yes")?;
    assert!(core.updater.prevent_sleep() && core.busy());
    wait(&mut core, true)?;
    assert!(core.updater.banana.waiting_for_games());
    assert_eq!(core.runner_readiness(&record), Some(RunnerReadiness::Busy));
    let cancel = page(&core).revision;
    core.updater.banana.progress = "等待游戏退出".into();
    core.render_page(UPDATES)?;
    assert_eq!(page(&core).revision, cancel);
    press(&mut core, "banana.cancel")?;
    wait(&mut core, false)?;
    assert_eq!(core.updater.banana.current().unwrap().tag, "build-2");
    press(&mut core, "banana.advanced")?;
    press(&mut core, "banana.rollback")?;
    press(&mut core, "yes")?;
    wait(&mut core, true)?;
    core.field(UPDATES, cancel, "banana.cancel", String::new())?;
    assert!(core.updater.banana.cancellable());
    drop(ticket);
    wait(&mut core, false)?;
    assert_eq!(core.updater.banana.current().unwrap().tag, "build-1");
    assert_eq!(core.runner_readiness(&record), Some(RunnerReadiness::Ready));
    Ok(())
}
fn press(core: &mut Core, key: &str) -> Result<()> {
    let p = page(core);
    assert!(
        p.accepts(p.revision, key, ""),
        "missing {key} on {} · {}",
        p.id,
        p.note
    );
    core.field(UPDATES, p.revision, key, String::new())
}
fn finish(core: &mut Core) -> Result<()> {
    let stop = Instant::now() + Duration::from_secs(25);
    while core.updater.frontend.busy() {
        ensure!(Instant::now() < stop, "frontend timed out");
        core.update_tick()?;
        std::thread::sleep(Duration::from_millis(8));
    }
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn ally_update_center_routes_only_supported_sources() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"), "isolated checks only");
    let temp = tempfile::tempdir()?;
    let paths = fixture_paths(temp.path())?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(paths, false, tx, updates)?;
    // Exercise the Ally source configuration without requiring actual Ally DMI.
    core.updater = updater::Center::without_armada_fixture(&core.db);
    core.pages.stacks.insert(Role::Home, vec![View::Hidden]);
    core.open(Role::Home, Route::Updates)?;
    let abandoned = core.waiting.as_ref().context("no cold request")?.1.clone();
    core.abandon_management_entry("")?;
    assert!(core.management.role(&abandoned).is_none());
    assert_eq!(core.management_cards().count(), 0);
    core.open_updates(updater::Destination::Steam)?;
    let task = present_updates(&mut core)?;
    assert_ne!(task, abandoned);
    assert_eq!(core.pages.view(UPDATES), Some(View::Updates(Screen::Steam)));
    let first_revision = page(&core).revision;
    core.back(UPDATES)?;
    core.tool_return(UPDATES, first_revision, Some(u64::MAX))?;
    assert_eq!(core.pages.view(UPDATES), Some(View::Updates(Screen::Steam)));
    core.tool_return(UPDATES, first_revision, None)?;
    assert_eq!(core.pages.view(UPDATES), Some(View::Updates(Screen::Steam)));
    core.back(UPDATES)?;
    core.tool_return(UPDATES, first_revision, None)?;
    assert_eq!(core.pages.view(UPDATES), Some(View::Updates(Screen::Hub)));
    core.open(Role::Home, Route::Updates)?;
    assert_eq!(present_updates(&mut core)?, task);
    assert_eq!(core.pages.view(Role::Home), Some(View::Hidden));
    assert!(!core.openable_task(updater::SYSTEM));
    assert!(core.openable_task(updater::CLIENT));
    let hub = page(&core);
    assert!(hub.field("armada").is_none());
    assert!(hub.field("updates.components").is_none());
    assert!(hub.field("updates.banana").is_none());
    assert!(hub.field("client").is_some());
    assert!(hub.field("version.wdeck").is_some());
    assert_eq!(hub.fields.first().unwrap().key, "online");
    assert!(hub.field("updates.games").is_none());
    assert!(hub.field("updates.diagnostics").is_none());
    core.update_field(UPDATES, &Screen::Hub, "armada", "")?;
    assert_eq!(core.pages.view(UPDATES), Some(View::Updates(Screen::Hub)));
    core.open_updates(updater::Destination::Armada)?;
    assert_eq!(core.pages.view(UPDATES), Some(View::Updates(Screen::Hub)));

    core.push(UPDATES, View::Updates(Screen::Armada))?;
    assert_eq!(page(&core).note, "系统更新由当前发行版管理");
    assert!(page(&core).field("armada.reboot").is_none());
    core.update_field(UPDATES, &Screen::Armada, "armada.reboot", "")?;
    assert_eq!(
        core.pages.view(UPDATES),
        Some(View::Updates(Screen::Armada))
    );
    core.pop(UPDATES)?;
    press(&mut core, "client")?;
    assert_eq!(core.pages.view(UPDATES), Some(View::Updates(Screen::Steam)));
    core.pop(UPDATES)?;
    press(&mut core, "version.wdeck")?;
    assert_eq!(
        core.pages.view(UPDATES),
        Some(View::Updates(Screen::Frontend))
    );
    core.pop(UPDATES)?;
    press(&mut core, "advanced")?;
    assert!(page(&core).field("updates.games").is_some());
    assert!(page(&core).field("updates.diagnostics").is_some());
    press(&mut core, "updates.diagnostics")?;
    assert_eq!(core.pages.view(UPDATES), Some(View::Diagnostics));
    core.open(Role::Home, Route::Updates)?;
    assert_eq!(present_updates(&mut core)?, task);
    assert_eq!(core.pages.view(UPDATES), Some(View::Diagnostics));
    core.pop(UPDATES)?;
    press(&mut core, "updates.games")?;
    assert_eq!(core.pages.view(UPDATES), Some(View::Runtimes(0)));
    let stale = page(&core).revision;
    for (id, expected) in [
        (updater::FRONTEND, Screen::Frontend),
        (updater::CLIENT, Screen::Steam),
    ] {
        core.visit_task(id)?;
        assert_eq!(present_updates(&mut core)?, task);
        assert_eq!(core.pages.view(UPDATES), Some(View::Updates(expected)));
        assert_eq!(core.pages.view(Role::Home), Some(View::Hidden));
        assert!(!core.updater.writable);
    }
    core.visit_task(updater::BANANA)?;
    assert_eq!(present_updates(&mut core)?, task);
    assert!(matches!(
        core.pages.view(UPDATES),
        Some(View::Updates(Screen::Banana(None, _)))
    ));
    assert!(!core.updater.banana.busy());
    core.field(UPDATES, stale, "online", String::new())?;
    assert!(!core.updater.banana.busy());
    core.pop(UPDATES)?;
    assert_eq!(core.pages.view(UPDATES), Some(View::Runtimes(0)));
    assert!(!core.pages.has_update_link());
    core.pop(UPDATES)?;
    core.pop(UPDATES)?;
    assert_eq!(core.pages.view(UPDATES), Some(View::Updates(Screen::Hub)));

    use wdeck_launcher::steam_update::Phase;
    for (phase, label, done, total) in [
        (Phase::Downloading(None), "正在下载", 0, 0),
        (Phase::Downloading(Some(27)), "正在下载", 27, 100),
        (Phase::Installing, "正在安装", 0, 0),
        (Phase::Verifying, "正在校验安装", 0, 0),
    ] {
        core.updater.phase = Some(phase);
        core.render_page(UPDATES)?;
        let meter = page(&core).field("steam.progress").unwrap();
        assert_eq!(meter.label, label);
        assert_eq!(meter.control, Control::Progress { done, total });
        assert_eq!(
            meter.value,
            if total == 0 {
                String::new()
            } else {
                format!("{done}%")
            }
        );
        assert!(!page(&core).accepts(page(&core).revision, &meter.key, ""));
        assert!(page(&core).field("steam.open").is_none());
    }
    press(&mut core, "client")?;
    assert!(page(&core).field("steam.progress").is_some());
    core.updater.phase = Some(Phase::Ready);
    core.pop(UPDATES)?;
    assert!(page(&core).field("steam.progress").is_none());
    assert!(page(&core).field("steam.restart").is_none());
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_setup_link_without_shortcut_returns_to_caller_after_advice_expires() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"));
    let home = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(fixture_paths(home.path())?, false, tx, updates)?;
    core.theme.reduced = true;
    present_actor(&mut core, Role::Home)?;
    core.open(Role::Home, Route::System)?;
    let settings = present_actor(&mut core, SETTINGS)?;
    core.managed = false;
    assert!(!core.shortcut_supported());
    core.updater.frontend.status = Some(serde_json::from_value(serde_json::json!({
        "selected":"fixture-a","active":"fixture-a","channel":"stable",
        "maintenance":{"power":"setup","desktop_kit":false}
    }))?);
    core.open_updates(updater::Destination::Components)?;
    present_updates(&mut core)?;
    let component = core.pages.tool_entry(UPDATES).unwrap();
    assert!(core.at_management_landing(UPDATES));
    assert_eq!(page(&core).cursor, "component.maintenance");
    let old = page(&core).revision;
    press(&mut core, "component.maintenance")?;
    assert_eq!(
        core.pages.view(UPDATES),
        Some(View::Updates(Screen::Maintenance))
    );
    assert!(!core.at_management_landing(UPDATES));
    core.updater.frontend.status = None;
    core.render_page(UPDATES)?;
    assert!(page(&core).field("maintenance.kit").is_none());
    assert!(core
        .pages
        .authorize(UPDATES, old, "component.maintenance", "")
        .is_none());
    let detail = page(&core).revision;
    core.back(UPDATES)?;
    core.tool_return(UPDATES, detail, Some(component))?;
    assert!(core.at_management_landing(UPDATES));
    assert!(page(&core).field("component.maintenance").is_none());
    let revision = page(&core).revision;
    core.back(UPDATES)?;
    core.tool_return(UPDATES, revision, None)?;
    assert_eq!(present_actor(&mut core, SETTINGS)?, settings);
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_direct_component_returns_after_children_and_can_be_cancelled() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"));
    let home = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(fixture_paths(home.path())?, false, tx, updates)?;
    core.theme.reduced = true;
    present_actor(&mut core, Role::Home)?;
    core.open(Role::Home, Route::System)?;
    let settings = present_actor(&mut core, SETTINGS)?;
    let network = View::System(SettingsCategory::Network);
    let source = core.pages.permits[&SETTINGS].wire.revision;
    let mut paths = fixture_paths(home.path())?;
    paths.bin = paths.home.join(".local/share/wdeck/releases/fixture-a/bin");
    core.updater.frontend.attach(&paths, true, 0);
    core.updater.frontend.status = Some(serde_json::from_value(serde_json::json!({
        "selected":"fixture-a","active":"fixture-a","channel":"stable"
    }))?);
    core.managed = true;
    core.updater.shortcut = updater::shortcut::State::Incomplete;
    core.refresh_shortcut_warning()?;
    core.open_updates(updater::Destination::Shortcut)?;
    let task = present_updates(&mut core)?;
    let component = core.pages.tool_entry(UPDATES).unwrap();
    assert!(core.at_management_landing(UPDATES));
    assert_eq!(page(&core).cursor, "component.plasma");
    let first_cursor = page(&core).cursor_request;
    assert_ne!(first_cursor, 0);
    core.updater.shortcut = updater::shortcut::State::Incomplete;
    core.render_page(UPDATES)?;
    assert!(page(&core).cursor.is_empty());
    press(&mut core, "component.plasma")?;
    assert!(!core.at_management_landing(UPDATES));
    let detail = page(&core).revision;
    core.back(UPDATES)?;
    core.tool_return(UPDATES, detail, Some(component))?;
    assert_eq!(core.pages.tool_entry(UPDATES), Some(component));
    assert!(core.at_management_landing(UPDATES));
    let revision = page(&core).revision;
    core.back(UPDATES)?;
    core.tool_return(UPDATES, revision, None)?;
    assert_eq!(core.waiting.as_ref().unwrap().1, settings);
    core.abandon_management_entry("")?;
    core.go(&task)?;
    present_updates(&mut core)?;
    assert!(core.at_management_landing(UPDATES));
    let revision = page(&core).revision;
    core.back(UPDATES)?;
    core.tool_return(UPDATES, revision, None)?;
    assert_eq!(present_actor(&mut core, SETTINGS)?, settings);
    assert_eq!(core.pages.view(SETTINGS), Some(network));
    assert!(core.pages.authorize(UPDATES, source, "wifi", "").is_none());
    assert!(core
        .pages
        .authorize(SETTINGS, revision, "component.plasma", "")
        .is_none());
    // A fresh, explicit visit into a previously parked Updates stack gets
    // its own landing. Choosing the card manually clears it.
    core.open_updates(updater::Destination::Shortcut)?;
    assert_eq!(present_updates(&mut core)?, task);
    assert_eq!(page(&core).cursor, "component.plasma");
    assert!(page(&core).cursor_request > first_cursor);
    core.manual_management_switch(&task);
    assert!(!core.at_management_landing(UPDATES));
    // Losing the requested setting between intent and render must neither
    // select the first available row nor replace the parked page's caller.
    core.open_management(
        ManagementKind::Settings,
        None,
        Some(View::CategoryTarget(SettingsCategory::Power, "removed")),
    )?;
    assert_eq!(present_actor(&mut core, SETTINGS)?, settings);
    assert_eq!(
        core.pages.view(SETTINGS),
        Some(View::System(SettingsCategory::Network))
    );
    assert!(!core.at_management_landing(SETTINGS));
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_power_menu_returns_to_the_settings_caller_only_after_commit() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"));
    let home = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(fixture_paths(home.path())?, false, tx, updates)?;
    core.theme.reduced = true;
    present_actor(&mut core, Role::Home)?;
    core.open(Role::Home, Route::System)?;
    let task = present_actor(&mut core, SETTINGS)?;
    core.settings_category(SETTINGS, SettingsCategory::Power)?;
    let revision = core.pages.permits[&SETTINGS].wire.revision;
    core.field(SETTINGS, revision, "power", String::new())?;
    assert!(core.pages.view(Role::Home).is_none());
    present_actor(&mut core, Role::Home)?;
    assert_eq!(core.pages.view(Role::Home), Some(View::Power));
    core.back(Role::Home)?;
    assert_eq!(core.pages.view(Role::Home), Some(View::Power));
    assert_eq!(present_actor(&mut core, SETTINGS)?, task);
    assert!(core.pages.view(Role::Home).is_none());
    assert_eq!(
        core.pages.view(SETTINGS),
        Some(View::System(SettingsCategory::Power))
    );
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn ally_update_center_shortcuts_keep_the_source_and_do_not_lend_its_grant() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"));
    let home = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(fixture_paths(home.path())?, false, tx, updates)?;
    for (source, key, target) in [
        (
            View::Diagnostics,
            "storage",
            Role::App(ManagementKind::Storage),
        ),
        (View::Diagnostics, "display", SETTINGS),
        (View::Updates(Screen::Preferences), "proxy", SETTINGS),
        (
            View::Updates(Screen::BananaAdvanced),
            "banana.proxy",
            SETTINGS,
        ),
    ] {
        core.open(Role::Home, Route::Updates)?;
        present_updates(&mut core)?;
        core.push(UPDATES, source.clone())?;
        let revision = page(&core).revision;
        assert_eq!(page(&core).field(key).unwrap().control, Control::Jump);
        press(&mut core, key)?;
        assert_eq!(core.waiting.as_ref().map(|pending| pending.0), Some(target));
        assert_eq!(core.pages.view(UPDATES), Some(source));
        assert!(core.pages.authorize(target, revision, key, "").is_none());
        core.pop(UPDATES)?;
    }
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn armada_update_center_uses_vendor_total_and_revokes_stale_reboot() -> Result<()> {
    ensure!(enabled("WD_ISOLATED") && crate::update_guard::armada_supported());
    use wdeck_device::armada::Job;
    let temp = tempfile::tempdir()?;
    let paths = fixture_paths(temp.path())?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(paths, false, tx, updates)?;
    core.open(Role::Home, Route::Updates)?;
    let live = present_updates(&mut core)?;
    let limit = Instant::now() + Duration::from_secs(10);
    while core.updater.system.busy() {
        ensure!(
            Instant::now() < limit,
            "local Armada inspection did not finish"
        );
        core.update_tick()?;
        std::thread::sleep(Duration::from_millis(8));
    }
    core.updater.job = Some(Job {
        id: "fixture".into(),
        target: "boot-B".into(),
        action: "install".into(),
        state: "running".into(),
        progress: Some(72),
        error: None,
    });
    core.render_page(UPDATES)?;
    let meter = page(&core).field("armada.progress").unwrap();
    assert_eq!(meter.label, "外部系统更新");
    assert_eq!(meter.value, "72%");
    assert!(page(&core).field("armada.reboot").is_none());
    let work = core.updater.work_card().unwrap();
    let cards = core.card_list();
    assert!(!cards.iter().any(|c| c.id == work.id));
    let card = cards.iter().find(|c| c.id == live).unwrap();
    assert!(card.subtitle.contains("72%") && card.close.is_some());
    core.focus.current = None;
    core.focus.confirmed = false;
    core.close_internal(&live)?;
    assert!(core.updater.prevent_sleep());
    assert!(core.pages.view(UPDATES).is_none());
    assert!(core
        .card_list()
        .iter()
        .any(|c| c.id == work.id && c.close.is_none()));
    core.open_updates(core.updater.work_target(&work.id).unwrap())?;
    // present_actor skips process startup. A live client generation is
    // required to exercise the asynchronous power authorization below.
    core.ui
        .start(&core.paths.bin, UPDATES, &core.theme, &core.status)?;
    let reopened = present_updates(&mut core)?;
    assert_ne!(reopened, live);
    assert_eq!(
        core.pages.view(UPDATES),
        Some(View::Updates(Screen::Armada))
    );
    assert_eq!(page(&core).field("armada.progress").unwrap().value, "72%");
    assert!(!core.card_list().iter().any(|c| c.id == work.id));
    core.pop(UPDATES)?;
    core.updater.job.as_mut().unwrap().state = "done".into();
    core.updater.writable = true;
    let pending = pending_armada();
    core.updater.system.local = Some(pending.clone());
    core.render_page(UPDATES)?;
    assert!(page(&core).field("armada.progress").is_none());
    core.updater.reboot_check.fixture = core.updater.system.local.clone();
    press(&mut core, "armada.reboot")?;
    press(&mut core, "cancel")?;
    core.power_tick()?;
    assert_eq!(page(&core).id, "updates");
    assert!(core.control.power_exit.is_none());
    core.updater.reboot_check.fixture = core.updater.system.local.clone();
    press(&mut core, "armada.reboot")?;
    assert!(page(&core).field("yes").is_none());
    core.power_tick()?;
    let reboot = View::Updates(Screen::Reboot(updater::Reboot::Armada(Box::new(pending))));
    let stale = page(&core).revision;
    assert!(page(&core).note.contains("重启后使用 版本 B"));
    assert!(core.pages.tool_top(UPDATES, &reopened, &reboot));
    assert!(core.pages.authorize(UPDATES, stale, "yes", "").is_some());
    core.visit_task(updater::CLIENT)?;
    assert_eq!(present_updates(&mut core)?, reopened);
    // Rebinding renews the grant even when the link is refused. The same
    // task must still be confirming the original Armada deployment.
    assert!(core.pages.tool_top(UPDATES, &reopened, &reboot));
    assert_eq!(page(&core).id, "confirm.restart");
    let renewed = page(&core).revision;
    assert!(core.pages.authorize(UPDATES, stale, "yes", "").is_none());
    assert!(core.pages.authorize(UPDATES, renewed, "yes", "").is_some());

    // A click already in flight must also recheck the deployment before
    // executing, even if the changed version has not yet been rendered.
    core.updater.system.local.as_mut().unwrap().pending = Some("版本 C".into());
    core.field(UPDATES, renewed, "yes", String::new())?;
    assert!(core.control.leaving.is_none());
    assert!(page(&core).field("yes").is_none());
    core.field(UPDATES, stale, "yes", String::new())?;
    assert!(core.control.leaving.is_none());
    press(&mut core, "cancel")?;
    assert_eq!(
        page(&core).field("armada.reboot").unwrap().detail,
        "重启后使用 版本 C"
    );
    core.updater.reboot_check.fixture = core.updater.system.local.clone();
    press(&mut core, "armada.reboot")?;
    assert!(page(&core).field("yes").is_none());
    core.power_tick()?;
    // Losing the original deployment during the asynchronous preflight
    // revokes it even if the Updates app stays focused.
    let (sender, requests) = crossbeam_channel::unbounded();
    core.run.requests = sender;
    let system = core.workers.fixture_chassis();
    core.managed = true;
    core.monitor.sequence = 1;
    press(&mut core, "yes")?;
    assert!(page(&core).field("yes").is_none());
    core.power_tick()?;
    let run::Start::SwitchProbe {
        permit: Some(permit),
        ..
    } = requests.try_recv()?
    else {
        anyhow::bail!("missing power preflight")
    };
    assert!(permit.current() && core.control.power_exit.is_some());
    core.updater.system.local.as_mut().unwrap().pending = Some("版本 D".into());
    core.revoke_stale_power()?;
    assert!(!permit.current() && core.control.power_exit.is_none() && system.is_empty());
    assert!(page(&core).field("yes").is_none());
    press(&mut core, "cancel")?;
    core.updater.reboot_check.fixture = core.updater.system.local.clone();
    press(&mut core, "armada.reboot")?;
    assert!(page(&core).field("yes").is_none());
    core.power_tick()?;
    press(&mut core, "yes")?;
    // Unrelated probes can redraw Updates while deployment verification runs.
    let checking = page(&core).revision;
    core.render_page(UPDATES)?;
    assert_eq!(page(&core).revision, checking);
    assert!(core.pages.permits[&UPDATES].power.is_none());
    core.power_tick()?;
    assert_eq!(page(&core).id, "power.wait");
    press(&mut core, "cancel")?;
    assert!(core.control.power_exit.is_none() && system.is_empty());
    assert_eq!(page(&core).id, "updates");
    let _cancelled = requests.try_recv()?;
    // Keep the in-memory version label unchanged and change the actual
    // checksum/digest returned by the isolated deployment reader.
    for phase in 0..3 {
        core.updater.reboot_check.fixture = core.updater.system.local.clone();
        let mut changed = core.updater.system.local.clone().unwrap();
        changed.pending_digest = Some(format!("replacement-{phase}"));
        let old = changed.pending.clone();
        if phase == 0 {
            core.updater.reboot_check.fixture = Some(changed.clone());
        }
        press(&mut core, "armada.reboot")?;
        core.power_tick()?;
        if phase > 0 {
            if phase == 1 {
                core.updater.reboot_check.fixture = Some(changed.clone());
            }
            press(&mut core, "yes")?;
            assert!(requests.is_empty());
            core.power_tick()?;
        }
        if phase == 2 {
            let run::Start::SwitchProbe { reply, .. } = requests.try_recv()? else {
                anyhow::bail!("missing final preflight")
            };
            core.updater.reboot_check.fixture = Some(changed.clone());
            reply.send(Ok(()))?;
            core.power_tick()?;
            assert!(system.is_empty());
            core.power_tick()?;
        }
        assert!(core.control.power_exit.is_none() && system.is_empty() && requests.is_empty());
        assert_eq!(core.updater.system.local.as_ref().unwrap().pending, old);
        assert_eq!(core.updater.system.local.as_ref(), Some(&changed));
        assert!(page(&core).field("yes").is_none());
        press(&mut core, "cancel")?;
    }

    // An unchanged deployment does not authorize pausing a new download.
    core.download_tick()?;
    core.updater.reboot_check.fixture = core.updater.system.local.clone();
    press(&mut core, "armada.reboot")?;
    core.power_tick()?;
    press(&mut core, "yes")?;
    core.downloads.live = true;
    let id = core.downloads.add(
        &core.db,
        "https://example.invalid/game.zip",
        "",
        wdeck_storage::downloads::Destination::select(&core.paths.home)?,
        true,
    )?;
    core.render_page(UPDATES)?;
    core.power_tick()?;
    assert!(core.downloads.get(id).unwrap().live());
    assert!(core.control.power_exit.is_none() && system.is_empty() && requests.is_empty());
    assert!(page(&core).field("yes").is_none());
    Ok(())
}

#[test]
#[ignore = "requires signed temporary release, isolated X11 and network namespaces"]
fn frontend_actor_bridge() -> Result<()> {
    ensure!(
        enabled("WD_ISOLATED") && enabled("WD_UPDATE_BRIDGE"),
        "isolated checks only"
    );
    let temp = tempfile::tempdir()?;
    let mut paths = fixture_paths(temp.path())?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(paths.clone(), false, tx, updates)?;
    // Leave the actual session and UI in the sandbox. The isolated installer
    // targets a second temporary data directory with an independent database.
    paths.home = std::env::var("WD_FRONTEND_HOME")?.into();
    paths.data = std::path::PathBuf::from(std::env::var("WD_FRONTEND_DATA")?).join("wdeck");
    let root = paths.home.join(".local/share/wdeck");
    let selected = root.join("current");
    paths.bin = root.join("releases/fixture-a/bin");
    core.updater.frontend.attach(&paths, true, 0);
    core.push(UPDATES, View::Updates(Screen::Frontend))?;
    let generation = core.updater.frontend.generation;
    // The hub allows querying all sources as soon as it opens, including
    // while the local inspection is still in progress. Coalesce presses.
    for _ in 0..3 {
        core.updater.frontend.request(updater::Request::Check);
    }
    finish(&mut core)?;
    assert_eq!(core.updater.frontend.generation, generation + 1);
    assert!(
        page(&core).field("frontend.install").is_some(),
        "{}",
        page(&core).note
    );
    let checked = core.updater.frontend.last;
    let before = page(&core).revision;
    press(&mut core, "updates.refresh")?;
    assert!(page(&core).field("frontend.advanced").is_some());
    assert!(page(&core).field("updates.refresh").unwrap().disabled);
    core.field(UPDATES, before, "frontend.install", String::new())?;
    assert!(!core.updater.frontend.writing());
    finish(&mut core)?;
    assert_eq!(core.updater.frontend.last, checked);
    assert!(page(&core).field("frontend.install").is_some());
    let notes = "支持离线切换。".repeat(64);
    core.updater.frontend.status.as_mut().unwrap().notes = Some(notes.clone());
    core.render_page(UPDATES)?;
    press(&mut core, "frontend.notes")?;
    assert_eq!(page(&core).style, Style::Reader);
    assert_eq!(page(&core).body, notes);
    core.back(UPDATES)?;
    press(&mut core, "frontend.advanced")?;
    assert!(page(&core).field("frontend.channel").is_some());
    core.pop(UPDATES)?;
    let install = page(&core).revision;
    press(&mut core, "frontend.install")?;
    assert!(core.updater.prevent_sleep() && core.busy());
    core.field(UPDATES, install, "frontend.install", String::new())?;
    assert!(page(&core).field("frontend.install").is_none());
    core.open_full_steam_library()?;
    assert!(!core.pending_launch.contains_key("steam"));
    let cancel = page(&core).revision;
    core.updater.frontend.progress = updater::Progress {
        label: "正在下载".into(),
        units: Some((42, 100)),
    };
    core.render_page(UPDATES)?;
    assert_eq!(page(&core).revision, cancel);
    assert_eq!(
        page(&core).field("frontend.progress").unwrap().detail,
        "42 B / 100 B"
    );
    press(&mut core, "frontend.cancel")?;
    finish(&mut core)?;
    assert!(selected.canonicalize()?.ends_with("fixture-a"));
    assert!(page(&core).field("frontend.install").is_none());
    press(&mut core, "online")?;
    finish(&mut core)?;
    core.pop(UPDATES)?;
    core.push(UPDATES, View::Updates(Screen::Hub))?;
    press(&mut core, "frontend.install")?;
    assert!(page(&core).field("frontend.progress").is_some());
    press(&mut core, "version.wdeck")?;
    core.field(UPDATES, cancel, "frontend.cancel", String::new())?;
    assert!(core.updater.frontend.cancellable());
    core.pop(UPDATES)?;
    core.pop(UPDATES)?;
    assert!(core.busy() && core.frontend_available() && !core.admit_task());
    core.execute(UPDATES, "exit")?;
    assert!(!core.done);
    core.push(UPDATES, View::Updates(Screen::Hub))?;
    finish(&mut core)?;
    assert!(
        selected.canonicalize()?.ends_with("fixture-b"),
        "{}",
        page(&core).note
    );
    assert!(page(&core).field("frontend.progress").is_none());
    assert_eq!(page(&core).field("version.wdeck").unwrap().value, "待生效");
    core.updater.writable = true;
    core.updater.system.local = Some(pending_armada());
    core.updater.expected_deployment_fixture(Some("boot-B"));
    core.render_page(UPDATES)?;
    assert!(!page(&core).field("armada.reboot").unwrap().disabled);
    assert!(page(&core).field("frontend.reboot").is_none());
    if core.frontend_relogin_required() {
        assert!(page(&core).field("frontend.switch").is_none());
    } else {
        assert!(page(&core).field("frontend.switch").unwrap().disabled);
    }
    core.updater.reboot_check.fixture = core.updater.system.local.clone();
    press(&mut core, "armada.reboot")?;
    assert!(page(&core).field("yes").is_none());
    core.power_tick()?;
    let stale_reboot = page(&core).revision;
    core.updater.expected_deployment_fixture(Some("boot-C"));
    core.field(UPDATES, stale_reboot, "yes", String::new())?;
    assert!(core.control.leaving.is_none());
    assert!(page(&core).field("yes").is_none());
    press(&mut core, "cancel")?;
    assert!(page(&core).field("armada.reboot").unwrap().disabled);
    core.updater.system.local = None;
    core.updater.writable = false;
    core.updater.expected_deployment_fixture(None);
    core.render_page(UPDATES)?;
    press(&mut core, "version.wdeck")?;
    assert!(page(&core).field("online").is_none());
    press(&mut core, "frontend.advanced")?;
    press(&mut core, "frontend.rollback")?;
    press(&mut core, "yes")?;
    finish(&mut core)?;
    assert!(selected.canonicalize()?.ends_with("fixture-a"));
    assert!(page(&core).field("frontend.rollback").is_none());
    press(&mut core, "online")?;
    finish(&mut core)?;
    press(&mut core, "frontend.install")?;
    finish(&mut core)?;
    core.pop(UPDATES)?;
    paths.bin = root.join("releases/fixture-b/bin");
    core.updater.frontend = Default::default();
    core.updater.frontend.attach(&paths, true, 0);
    core.push(UPDATES, View::Updates(Screen::Frontend))?;
    finish(&mut core)?;
    core.monitor.sequence = 1;
    assert!(core.updater.frontend.activate(true));
    finish(&mut core)?;
    assert_eq!(
        core.updater
            .frontend
            .status
            .as_ref()
            .and_then(|s| s.active.as_deref()),
        Some("fixture-b")
    );
    let feed = paths.home.parent().unwrap().join("channel");
    fs::rename(&feed, feed.with_file_name("offline"))?;
    press(&mut core, "online")?;
    finish(&mut core)?;
    assert!(page(&core).note.contains("更新源"), "{}", page(&core).note);
    press(&mut core, "frontend.advanced")?;
    press(&mut core, "frontend.rollback")?;
    press(&mut core, "yes")?;
    finish(&mut core)?;
    assert!(
        selected.canonicalize()?.ends_with("fixture-a"),
        "{}",
        page(&core).note
    );
    Ok(())
}
