//! Steam supplies the active channel and owns all package changes.
use super::*;
use wdeck_launcher::steam_update::Phase;

pub(super) fn openable(status: SteamStatus) -> bool {
    matches!(
        status,
        SteamStatus::Managed | SteamStatus::Incomplete | SteamStatus::Verified
    )
}

impl Core {
    pub(super) fn steam_fields(&self, page: &mut Page, details: bool) {
        let u = &self.updater;
        let activity = u.steam_progress().or_else(|| {
            (self.run.steam_starting || self.pending_launch.contains_key("steam"))
                .then(|| "正在启动 Steam".into())
        });
        project(
            u,
            page,
            details,
            activity,
            self.steam_restart_offer().is_some(),
        );
    }
}

fn project(
    u: &updater::Center,
    page: &mut Page,
    details: bool,
    activity: Option<Progress>,
    restart: bool,
) {
    let local = u
        .client
        .local
        .as_ref()
        .filter(|_| u.steam_status == SteamStatus::Verified);

    let latest = u.latest().filter(|_| u.client.error.is_empty());
    let newer = local.zip(latest).is_some_and(|(l, v)| v > l.version);
    let summary = match u.steam_status {
        _ if activity.is_some() => "处理中",
        SteamStatus::Absent => "未安装",
        SteamStatus::Unread if u.client.busy() => "正在读取",
        SteamStatus::Unread => "暂时无法确认",
        _ if restart => "等待重启 Steam",
        _ if u.phase == Some(Phase::Pending) => "请在 Steam 中处理更新",
        _ if u.phase == Some(Phase::Failed) => "Steam 更新失败",
        SteamStatus::Managed => "由 Steam 管理",
        SteamStatus::Incomplete => "安装信息不完整",
        SteamStatus::Verified if !u.client.error.is_empty() => "检查失败",
        SteamStatus::Verified => match (local, latest) {
            _ if newer => "有更新",
            (Some(l), Some(v)) if v == l.version => "已是最新版本",
            (Some(_), Some(_)) => "版本不同",
            _ if u.client.busy() => "正在读取",
            _ if u.phase == Some(Phase::Ready) => "客户端已就绪",
            _ => "未检查",
        },
    };
    if details {
        if activity.is_none() {
            page.note = summary.into();
            page.error = u.client.error.clone();
        }
        if let Some(l) = local {
            page.push(row("current", "当前版本", l.version.to_string()).note(&l.channel));
            if let Some(v) = latest.filter(|_| activity.is_none()) {
                page.push(
                    row("steam.latest", "通道版本", v.to_string())
                        .note(format!("上次成功检查 {}", when(u.last(false)))),
                );
            }
            if !u.steam_updating() && u.restart.is_none() {
                page.push(check_button(u.client.busy()));
            }
        }
    } else {
        page.push(
            Field::new("client", "Steam 客户端")
                .child()
                .glyph("steam")
                .value(summary),
        );
    }
    if let Some(p) = activity {
        page.push(progress("steam.progress", &p));
        return;
    }
    let field = if restart {
        Field::new("steam.restart", "重启 Steam").primary()
    } else if openable(u.steam_status) && (details || newer && u.phase != Some(Phase::Pending)) {
        Field::new("steam.open", "打开 Steam")
    } else {
        return;
    };
    page.push(field.action().glyph("steam").unavailable_if(
        u.active() || u.frontend.writing() || u.restart.is_some(),
        "更新任务进行中",
    ));
}

#[cfg(all(test, target_arch = "x86_64"))]
#[test]
fn steam_verified_version_and_network_result_are_independent() -> Result<()> {
    if !updater::native_fixture() {
        return Ok(());
    }
    let db = rusqlite::Connection::open_in_memory()?;
    db.execute_batch("CREATE TABLE preferences(name TEXT PRIMARY KEY, value TEXT NOT NULL);")?;
    let local = updater::local_client();
    let details = |u: &updater::Center| {
        let mut page = Page::new("updates.steam", "Steam 客户端");
        project(u, &mut page, true, None, false);
        page
    };
    for (version, summary) in [
        (local.version + 1, "有更新"),
        (local.version, "已是最新版本"),
        (local.version - 1, "版本不同"),
    ] {
        db::set(
            &db,
            "update_center",
            &serde_json::json!({"client":{"key":"route","at":120000,"result":version}}),
        )?;
        let mut u = updater::Center::without_armada_fixture(&db);
        u.client.key = "route".into();
        u.client.local = Some(local.clone());
        u.steam_status = SteamStatus::Verified;
        let p = details(&u);
        assert_eq!(p.note, summary);
        assert_eq!(p.field("current").unwrap().value, local.version.to_string());
        assert_eq!(p.field("current").unwrap().detail, local.channel);
        assert_eq!(p.field("steam.latest").unwrap().value, version.to_string());
        assert!(p.field("online").is_some());
        let mut hub = Page::new("updates", "更新中心");
        project(&u, &mut hub, false, None, false);
        assert_eq!(hub.field("client").unwrap().value, summary);
        assert_eq!(hub.field("steam.open").is_some(), version > local.version);
        u.client.error = "无法连接 Steam 客户端代理".into();
        let failed = details(&u);
        assert_eq!(failed.note, "检查失败");
        assert_eq!(
            failed.field("current").unwrap().value,
            local.version.to_string()
        );
        assert!(failed.field("steam.latest").is_none());
        assert!(failed.field("online").is_some() && failed.field("steam.open").is_some());
        u.client.error.clear();
        u.client.key.clear();
        u.phase = Some(Phase::Ready);
        let ready = details(&u);
        assert_eq!(ready.note, "客户端已就绪");
        assert!(ready.field("steam.latest").is_none());
        u.steam_status = SteamStatus::Managed;
        let changed = details(&u);
        assert!(changed.field("online").is_none() && changed.field("current").is_none());
    }
    Ok(())
}
