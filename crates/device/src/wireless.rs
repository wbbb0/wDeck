//! Wireless lists contain status and navigation only. Operations are scoped to
//! the selected menu revision, including saved profiles for a single network.
use super::*;
use std::collections::HashSet;

pub struct SavedNetworks {
    pub profiles: Vec<Network>,
    pub next: Option<String>,
}

pub(super) enum Batch<'a> {
    First,
    Next(&'a str),
    Containing(&'a str),
}

impl Batch<'_> {
    fn request(self) -> Value {
        match self {
            Self::First => json!({"op":"wifi"}),
            Self::Next(cursor) => json!({"op":"wifi","profile_cursor":cursor}),
            Self::Containing(uuid) => json!({"op":"wifi","profile_uuid":uuid}),
        }
    }
}

pub fn saved_networks(cursor: Option<&str>) -> Result<SavedNetworks> {
    let batch: Wifi = command::backend(
        cursor.map_or(Batch::First, Batch::Next).request(),
        Duration::from_secs(10),
    )?;
    Ok(SavedNetworks {
        profiles: batch
            .wired_profiles
            .into_iter()
            .chain(batch.profiles.iter().map(WifiProfile::network))
            .collect(),
        next: batch.profile_next,
    })
}

impl WifiProfile {
    fn network(&self) -> Network {
        let target = &self.target;
        Network {
            kind: Kind::Saved,
            name: self.name.clone(),
            uuid: target.id.clone(),
            medium: "wifi".into(),
            bus: target.bus.clone(),
            owner: target.owner.clone(),
            active: String::new(),
            path: target.path.clone(),
            binding: target.binding.as_str().into(),
            local: None,
        }
    }
}

impl DevicePage {
    fn network_proxy(&mut self, mut network: Network, multiple: bool) {
        // A saved profile is editable while disconnected. Its activity path
        // belongs only to a live connection, including the primary shortcut.
        if network.kind == Kind::Saved {
            network.active.clear();
        }
        let mut field = Field::new(format!("device.wifi.proxy.{}", network.uuid), "代理")
            .jump()
            .glyph("settings");
        if network.kind == Kind::Temporary {
            field.detail = "仅本次连接".into();
        } else if multiple {
            field.detail = format!("{} · {}", clean(&network.name, 48), clean(&network.uuid, 8));
        }
        self.add(field, Action::WifiProxy(Box::new(network)));
    }

    fn menu(title: &str, note: String) -> Self {
        Self::new(
            Page::new("device.actions", title)
                .style(Style::Menu)
                .note(note),
        )
    }

    fn item(&mut self, mut field: Field, mut menu: DevicePage) {
        field.control = Control::Menu;
        menu.page.id = format!("{}.actions", field.key);
        menu.add(Field::new("device.cancel", "返回").cancel(), Action::Cancel);
        self.add(field, Action::Open(Box::new(menu)));
    }

    fn confirm(
        &mut self,
        field: Field,
        operation: &'static str,
        id: &str,
        description: String,
        args: Value,
    ) {
        self.add(
            field.action(),
            Action::Confirm {
                operation,
                id: id.into(),
                description,
                args,
            },
        );
    }
}

impl Device {
    /// Called on the device worker only, after opening a particular menu.
    /// Keep the configuration revision out of UI messages.
    pub fn prepare_wifi_menu(&mut self, page: &mut Page) {
        let Some(menu) = self.active.as_mut().filter(|p| {
            p.page.revision == page.revision
                && p.actions
                    .values()
                    .any(|a| matches!(a, Action::WifiProxy(_)))
        }) else {
            return;
        };
        let Ok(current) = Settings::load() else {
            menu.proxy = None;
            for field in &mut page.fields {
                if field.key.starts_with("device.wifi.proxy.") {
                    field.disabled = true;
                    field.value = "配置不可用".into();
                }
            }
            return;
        };
        let settings = std::sync::Arc::new(current);
        menu.proxy = Some(settings.clone());
        for field in &mut page.fields {
            let Some(Action::WifiProxy(target)) = menu.actions.get(&field.key) else {
                continue;
            };
            let selection = settings.selected_network(&NetworkKey::from(target.as_ref()));
            field.value = if settings.migration_pending() {
                "待迁移"
            } else if target.kind == Kind::Temporary && !settings.temporary_supported() {
                field.disabled = true;
                "临时存储不可用"
            } else if let Some(id) = selection {
                settings
                    .profiles()
                    .iter()
                    .find(|p| p.id == id)
                    .map_or("代理已失效", |p| &p.name)
            } else {
                "直连"
            }
            .to_owned();
        }
    }

    pub fn wifi_proxy(&self, revision: u64, key: &str) -> Result<(Network, Settings)> {
        let menu = self
            .active
            .as_ref()
            .filter(|m| m.page.accepts(revision, key, ""))
            .ok_or(DeviceError::Changed)?;
        let Some(Action::WifiProxy(target)) = menu.actions.get(key) else {
            return Err(DeviceError::Changed);
        };
        let settings = menu.proxy.as_deref().ok_or(DeviceError::Unavailable)?;
        Ok((target.as_ref().clone(), settings.clone()))
    }

    /// Whether the published Wi-Fi root currently allows an automatic scan.
    pub fn wifi_scan_due(&self) -> bool {
        self.session.is_some()
            && self.parents.is_empty()
            && self.active.as_ref().is_some_and(|page| {
                page.wifi_scan_due
                    && page
                        .page
                        .accepts(page.page.revision, "device.wifi.scan", "")
            })
    }

    pub fn scan_wifi(&self, automatic: bool, live: impl Fn() -> bool) -> Result<()> {
        let session = self.session.as_ref().ok_or(DeviceError::Inactive)?;
        command::backend_scoped::<Value>(
            json!({"op":"wifi.scan", "session":session, "automatic":automatic}),
            Duration::from_secs(16),
            live,
        )
        .map(drop)
    }

    pub fn set_wifi_power(&self, on: bool, live: impl Fn() -> bool) -> Result<RadioStatus> {
        self.change_radio("wifi.power", "", on, live, |status| {
            status.wifi_switch.then_some(status.wifi).flatten()
        })
    }

    pub fn set_bluetooth_power(
        &self,
        adapter: &str,
        on: bool,
        live: impl Fn() -> bool,
    ) -> Result<RadioStatus> {
        self.change_radio("bt.power", adapter, on, live, |status| {
            if status.bluetooth_switch.as_deref() == Some(adapter) {
                status.bluetooth
            } else {
                None
            }
        })
    }

    fn change_radio(
        &self,
        op: &str,
        id: &str,
        on: bool,
        live: impl Fn() -> bool,
        state: impl Fn(&RadioStatus) -> Option<bool>,
    ) -> Result<RadioStatus> {
        // Reuse the same session-checked operation as the wireless detail page.
        verified_radio_change(
            on,
            live,
            state,
            || self.radio_status(),
            || {
                self.backend_write::<Value>(op, id, json!({"value":on}), 16)
                    .map(drop)
            },
        )
    }

    pub(super) fn wifi_page(&self, profile_uuid: Option<&str>) -> DevicePage {
        let batch = profile_uuid.map_or(Batch::First, Batch::Containing);
        match self.read_wifi_batch(batch, || true) {
            Ok(page) => page,
            Err(_) => {
                let mut page =
                    DevicePage::new(Section::Network.page().note("无法读取 NetworkManager"));
                wifi_refresh(&mut page, None);
                page
            }
        }
    }

    pub(super) fn read_wifi_batch(
        &self,
        batch: Batch<'_>,
        live: impl Fn() -> bool,
    ) -> Result<DevicePage> {
        let snapshot = command::backend_scoped(batch.request(), Duration::from_secs(10), &live)?;
        if !live() {
            return Err(DeviceError::Inactive);
        }
        Ok(self.wifi_snapshot_page(snapshot))
    }

    fn wifi_snapshot_page(&self, snapshot: Wifi) -> DevicePage {
        let activating = snapshot.activating;
        let scan_due = snapshot.scan_due && !activating && snapshot.profile_current.is_none();
        let mut page = wifi_list(snapshot, self.session.is_none());
        page.wifi_scan_due = scan_due;
        if activating {
            page.page.note = DeviceError::ConnectPending.to_string();
        }
        page
    }

    pub(super) fn bluetooth_page(&self) -> DevicePage {
        match command::backend::<Bluetooth>(json!({"op":"bluetooth"}), Duration::from_secs(5)) {
            Ok(snapshot) => bluetooth_list(snapshot, self.session.is_none()),
            Err(_) => DevicePage::new(Section::Bluetooth.page().note("无法读取 BlueZ")),
        }
    }
}

fn verified_radio_change(
    on: bool,
    live: impl Fn() -> bool,
    state: impl Fn(&RadioStatus) -> Option<bool>,
    read: impl Fn() -> RadioStatus,
    write: impl FnOnce() -> Result<()>,
) -> Result<RadioStatus> {
    if !live() {
        return Err(DeviceError::Inactive);
    }
    let before = read();
    match state(&before) {
        Some(current) if current == on => return Ok(before),
        None => return Err(DeviceError::Changed),
        _ => {}
    }
    if !live() {
        return Err(DeviceError::Inactive);
    }
    write()?;
    let after = read();
    if state(&after) == Some(on) {
        Ok(after)
    } else {
        Err(DeviceError::Changed)
    }
}

fn security(point: &AccessPoint) -> &'static str {
    match point.security.as_str() {
        "open" => "开放网络",
        "owe" => "增强开放",
        "wpa-psk" => "WPA 个人",
        "sae" => "WPA3 个人",
        _ => "其他认证",
    }
}

fn wifi_refresh(page: &mut DevicePage, cursor: Option<String>) {
    page.add(
        Field::new("device.wifi.refresh", "刷新连接状态")
            .glyph("update")
            .action(),
        cursor.map_or(Action::WifiRefresh, Action::WifiPage),
    );
}

#[cfg(test)]
mod wifi_tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn explicit_profile_reads_use_the_target_batch_and_skip_the_automatic_first_page_scan() {
        let id = "da56e6f9-3097-4da2-92d7-238c93120a21";
        assert_eq!(
            Batch::Containing(id).request(),
            json!({"op":"wifi","profile_uuid":id})
        );
        assert_eq!(
            Batch::Next("cursor").request(),
            json!({"op":"wifi","profile_cursor":"cursor"})
        );
        let snapshot = serde_json::from_value(json!({
            "enabled":true,"hardware":true,"scan_due":true,"profile_current":"next","points":[],
            "profiles":[{"id":id,"name":"Studio","ssid":"Studio","path":"/p","binding":"rev"}]
        }))
        .unwrap();
        let device = Device::for_session("fixture").unwrap();
        let page = device.wifi_snapshot_page(snapshot);
        assert!(!page.wifi_scan_due);
        assert!(page.page.field("device.wifi.first").is_some());
        assert!(page.page.field("device.wifi.refresh").is_some());
        assert!(page
            .page
            .field(&format!("device.wifi.profile.{id}"))
            .is_some());
    }

    #[test]
    fn quick_radio_needs_a_live_scope_and_confirmed_readback() {
        let enabled = Cell::new(true);
        let live = Cell::new(true);
        let reads = || RadioStatus {
            wifi: Some(enabled.get()),
            ..RadioStatus::default()
        };
        let actual = |status: &RadioStatus| status.wifi;

        assert_eq!(
            verified_radio_change(false, || live.get(), actual, reads, || Ok(())),
            Err(DeviceError::Changed),
        );
        assert!(enabled.get());
        assert_eq!(
            verified_radio_change(
                false,
                || live.get(),
                actual,
                || {
                    live.set(false);
                    reads()
                },
                || panic!("revoked scope reached the write")
            ),
            Err(DeviceError::Inactive),
        );
        live.set(true);
        let after = verified_radio_change(
            false,
            || live.get(),
            actual,
            reads,
            || {
                enabled.set(false);
                Ok(())
            },
        );
        assert_eq!(after.unwrap().wifi, Some(false));
    }

    #[test]
    fn automatic_wifi_scan_requires_a_published_writable_idle_root() {
        let snapshot = json!({
            "enabled": true, "hardware": true, "scan_due": true, "profiles": [], "points": [{
                "id": "/test/ap", "bssid": "00:11:22:33:44:55", "network": "sample",
                "name": "Test Wi-Fi", "strength": 65, "security": "open",
                "connected": false, "profiles": []
            }],
        });
        let publish = |device: &mut Device, value: Value| {
            let root = device.wifi_snapshot_page(serde_json::from_value(value).unwrap());
            device.publish(root)
        };

        let mut read_only = Device::new();
        publish(&mut read_only, snapshot.clone());
        assert!(!read_only.wifi_scan_due());

        let mut device = Device::for_session("test").unwrap();
        assert!(!device.wifi_scan_due());
        let root = publish(&mut device, snapshot.clone());
        assert!(device.wifi_scan_due());
        let menu = device
            .apply(root.revision, "device.wifi.network.sample", "")
            .unwrap();
        assert!(!device.wifi_scan_due());
        device.apply(menu.revision, "device.cancel", "").unwrap();
        assert!(device.wifi_scan_due());

        for (key, value) in [
            ("enabled", json!(false)),
            ("hardware", json!(false)),
            ("activating", json!(true)),
            ("scan_due", json!(false)),
        ] {
            let mut blocked = snapshot.clone();
            blocked[key] = value;
            publish(&mut device, blocked);
            assert!(!device.wifi_scan_due(), "{key}");
        }
        let mut legacy = snapshot.clone();
        legacy.as_object_mut().unwrap().remove("scan_due");
        publish(&mut device, legacy);
        assert!(!device.wifi_scan_due());

        device.publish(DevicePage::new(Section::Bluetooth.page()));
        assert!(!device.wifi_scan_due());
    }

    #[test]
    fn cancelled_wifi_refresh_preserves_the_published_page_and_revision() {
        let snapshot = serde_json::from_value(json!({
            "enabled": true, "hardware": true, "scan_due": true, "profiles": [], "points": [],
        }))
        .unwrap();
        let mut device = Device::for_session("test").unwrap();
        let root = device.wifi_snapshot_page(snapshot);
        let published = device.publish(root);
        let was_checked = Cell::new(false);

        let refreshed = device.apply_scoped(published.revision, "device.wifi.refresh", "", || {
            !was_checked.replace(true)
        });

        assert_eq!(refreshed, Err(DeviceError::Inactive));
        assert_eq!(device.revision, published.revision);
        assert_eq!(device.active.as_ref().unwrap().page, published);
        assert!(device.wifi_scan_due());
    }

    #[test]
    fn wifi_scan_without_a_session_or_live_scope_is_inactive() {
        assert_eq!(
            Device::new().scan_wifi(true, || true),
            Err(DeviceError::Inactive)
        );
        assert_eq!(
            Device::for_session("test")
                .unwrap()
                .scan_wifi(false, || false),
            Err(DeviceError::Inactive)
        );
    }

    #[test]
    fn activating_adapter_blocks_new_joins_without_owning_connection_results() {
        let device = Device::for_session("test").unwrap();
        for activating in [true, false] {
            let page = device.wifi_snapshot_page(serde_json::from_value(json!({
                "enabled":true,"hardware":true,"activating":activating,"profiles":[],
                "points":[{"id":"ap","bssid":"00","network":"sample","security":"wpa-psk",
                "name":"Test","connected":false,"strength":65,"activating":activating,"profiles":[]}]
            })).unwrap());
            let Action::Open(menu) = &page.actions["device.wifi.network.sample"] else {
                unreachable!()
            };
            assert_eq!(
                menu.page.field("device.wifi.password").unwrap().disabled,
                activating
            );
            assert_eq!(page.page.note.is_empty(), !activating);
        }
    }
}

pub(super) fn wifi_list(wifi: Wifi, read_only: bool) -> DevicePage {
    let mut list = DevicePage::new(Section::Network.page());
    let mut power = Field::new("device.wifi.power", "Wi-Fi")
        .glyph("wifi")
        .toggle(wifi.enabled)
        .off(read_only || !wifi.hardware);
    if !wifi.hardware {
        power.detail = "无线硬件已禁用".into();
    }
    list.add(power, backend_action("wifi.power", "", true));
    let later = wifi.profile_current.is_some();
    wifi_refresh(&mut list, wifi.profile_current);
    if later {
        list.add(
            Field::new("device.wifi.first", "刷新并返回首批网络")
                .glyph("update")
                .action(),
            Action::WifiRefresh,
        );
    }
    let mut shown = HashSet::new();
    if wifi.enabled && wifi.hardware {
        list.add(
            Field::new("device.wifi.scan", "扫描网络")
                .glyph("update")
                .action()
                .off(read_only),
            backend_action("wifi.scan", "", false),
        );
        if wifi.points.is_empty() {
            list.page.note = "没有发现附近的网络".into();
        }
        let mut group = "";
        for point in &wifi.points {
            let profiles: Vec<_> = point
                .profiles
                .iter()
                .filter_map(|binding| {
                    wifi.profiles
                        .iter()
                        .find(|profile| profile.target.id == binding.profile)
                        .map(|profile| (profile, binding))
                })
                .collect();
            shown.extend(
                profiles
                    .iter()
                    .map(|(profile, _)| profile.target.id.as_str()),
            );
            let mut field = Field::new(
                format!("device.wifi.network.{}", point.target.network),
                clean(&point.name, 64),
            )
            .glyph("wifi")
            .note(format!("{}% · {}", point.strength, security(point)))
            .value(if point.connected {
                match point.identity.as_ref().map(|id| id.kind) {
                    Some(Kind::Temporary) => "已连接 · 仅本次",
                    Some(Kind::Saved) => "已连接",
                    _ => "已连接 · 保存状态待确认",
                }
            } else if point.activating {
                "网卡正在连接"
            } else if !profiles.is_empty() {
                "已保存"
            } else {
                ""
            });
            let section = if point.connected {
                "当前网络"
            } else {
                "附近的网络"
            };
            if group != section {
                field.section = section.into();
                group = section;
            }
            list.item(field, wifi_menu(point, &profiles, read_only));
        }
    }
    let mut first = true;
    for profile in wifi
        .profiles
        .iter()
        .filter(|p| !shown.contains(p.target.id.as_str()))
    {
        let name = profile_label(profile);
        let ssid = clean(&profile.ssid, 64);
        let mut field = Field::new(format!("device.wifi.profile.{}", profile.target.id), &name)
            .glyph("wifi")
            .value("已保存");
        if clean(&profile.name, 64) != ssid {
            field.detail = ssid.clone();
        }
        if first {
            field.section = "其他已保存网络".into();
            first = false;
        }
        let mut menu = DevicePage::menu(&name, format!("已保存 · {ssid}"));
        menu.network_proxy(profile.network(), false);
        forget(&mut menu, profile, None, false, profile.active, read_only);
        list.item(field, menu);
    }
    if let Some(cursor) = wifi.profile_next {
        list.add(
            Field::new("device.wifi.more", "下一批已保存网络").action(),
            Action::WifiPage(cursor),
        );
    }
    list
}

fn profile_label(profile: &WifiProfile) -> String {
    format!(
        "{} · {}",
        clean(&profile.name, 48),
        clean(&profile.target.id, 8)
    )
}

fn forget(
    menu: &mut DevicePage,
    profile: &WifiProfile,
    point: Option<&WifiTarget>,
    multiple: bool,
    active: bool,
    read_only: bool,
) {
    let name = profile_label(profile);
    let impact = if active {
        "当前连接会中断。"
    } else {
        ""
    };
    let field = Field::new(
        format!("device.wifi.forget.{}", profile.target.id),
        if multiple {
            format!("忘记配置 · {name}")
        } else {
            "忘记此网络".into()
        },
    )
    .glyph("remove")
    .off(read_only);
    menu.confirm(
        field,
        "wifi.forget",
        &profile.target.id,
        format!("删除「{name}」的已保存配置？{impact}再次连接可能需要输入密码。"),
        json!({"profile":profile.target, "point":point, "was_active":active}),
    );
}

fn password_field(label: &str, point: &AccessPoint, disabled: bool) -> Field {
    let mut field = Field::new("device.wifi.password", label)
        .glyph("edit")
        .off(disabled);
    field.control = Control::Text {
        secret: true,
        limit: 63 + usize::from(point.security == "wpa-psk"),
    };
    field
}

fn update_password(
    menu: &mut DevicePage,
    point: &AccessPoint,
    profile: &WifiProfile,
    target: &WifiTarget,
    disabled: bool,
) {
    let id = &profile.target.id;
    let name = profile_label(profile);
    let mut editor = DevicePage::menu(
        "更新网络密码",
        format!("验证通过后将更新「{name}」并重新连接"),
    );
    editor.add(
        password_field("输入新密码并连接", point, disabled),
        Action::Join {
            point: target.clone(),
            profile: Some(profile.target.clone()),
        },
    );
    editor.add(Field::new("device.cancel", "返回").cancel(), Action::Cancel);
    let mut confirm = DevicePage::new(
        Page::new("device.wifi.update", "更新已保存的密码")
            .style(Style::Confirm)
            .note(format!(
                "试连成功后，替换「{name}」的密码并重新连接？其他设置将保留。"
            )),
    );
    confirm.add(
        Field::new("device.wifi.replace", "继续").confirm(Emphasis::Warning),
        Action::Open(Box::new(editor)),
    );
    confirm.add(Field::new("device.cancel", "取消").cancel(), Action::Cancel);
    menu.add(
        Field::new(
            format!("device.wifi.update.{id}"),
            format!("更新密码 · {name}"),
        )
        .glyph("edit")
        .action()
        .off(disabled),
        Action::Open(Box::new(confirm)),
    );
}

pub(super) fn wifi_menu(
    point: &AccessPoint,
    profiles: &[(&WifiProfile, &BoundProfile)],
    read_only: bool,
) -> DevicePage {
    let name = clean(&point.name, 64);
    let mut menu = DevicePage::menu(
        &name,
        format!(
            "{} · 信号 {}% · {}",
            security(point),
            point.strength,
            clean(&point.target.bssid, 32)
        ),
    );
    if point.connected {
        menu.confirm(
            Field::new("device.wifi.disconnect", "断开连接")
                .glyph("wifi")
                .off(read_only),
            "wifi.disconnect",
            &point.target.id,
            format!("断开「{name}」？使用该网络的下载和远程连接会中断。"),
            json!({"point":point.target}),
        );
    }
    if point.activating {
        menu.unavailable("此网卡正在连接。返回列表可刷新连接状态。");
    }
    let active = |bound: &BoundProfile| {
        point.connected && bound.active && point.active_uuid == bound.profile
    };
    for (profile, bound) in profiles {
        if active(bound) {
            menu.page.note = format!(
                "已连接 · {} · 信号 {}%",
                profile_label(profile),
                point.strength
            );
            continue;
        }
        let label = if profiles.len() > 1 || point.connected {
            format!("使用配置连接 · {}", profile_label(profile))
        } else {
            "使用已保存的配置连接".into()
        };
        menu.add(
            Field::new(format!("device.wifi.saved.{}", profile.target.id), label)
                .glyph("wifi")
                .note(clean(&bound.target.bssid, 32))
                .action()
                .off(read_only || point.activating),
            Action::Join {
                point: bound.target.clone(),
                profile: Some(profile.target.clone()),
            },
        );
    }
    let temporary = point
        .identity
        .as_ref()
        .is_some_and(|id| id.kind == Kind::Temporary);
    if let Some(identity) = &point.identity {
        if temporary || profiles.iter().all(|(p, _)| p.target.id != identity.uuid) {
            menu.network_proxy(identity.clone(), !profiles.is_empty());
        }
    }
    for (profile, _) in profiles {
        menu.network_proxy(profile.network(), profiles.len() > 1 || temporary);
    }
    if !point.connected || temporary {
        let disabled = read_only || point.activating;
        let personal = matches!(point.security.as_str(), "wpa-psk" | "sae");
        let fresh = profiles.is_empty() && !point.profiles_incomplete;
        if fresh && (personal || matches!(point.security.as_str(), "open" | "owe")) {
            menu.add(
                Field::new(wifi_job::SAVE, "保存此网络")
                    .toggle(true)
                    .off(disabled)
                    .note(if personal {
                        "保存后自动连接"
                    } else {
                        "保存后手动连接"
                    }),
                Action::SaveNetwork,
            );
        }
        let join = Action::Join {
            point: point.target.clone(),
            profile: None,
        };
        match point.security.as_str() {
            "wpa-psk" | "sae" => {
                let password = if fresh {
                    password_field("输入密码连接", point, disabled)
                } else {
                    password_field("使用其他密码连接", point, disabled)
                        .note("仅本次连接，不修改已保存的密码")
                };
                menu.add(password, join);
            }
            "open" | "owe" if profiles.is_empty() => menu.add(
                Field::new("device.wifi.connect", "连接")
                    .glyph("wifi")
                    .action()
                    .note(if fresh { "" } else { "仅本次连接" })
                    .off(disabled),
                join,
            ),
            "other" if profiles.is_empty() => {
                menu.unavailable("请在桌面模式中配置此网络的认证方式")
            }
            _ => {}
        }
    }
    for (profile, binding) in profiles {
        if profile.replace_secret && matches!(point.security.as_str(), "wpa-psk" | "sae") {
            update_password(
                &mut menu,
                point,
                profile,
                &binding.target,
                read_only || point.activating,
            );
        }
        forget(
            &mut menu,
            profile,
            Some(&binding.target),
            profiles.len() > 1,
            profile.active || active(binding),
            read_only || point.activating,
        );
    }
    if point.profiles_incomplete && profiles.is_empty() && !point.connected {
        menu.page.note = "已保存配置尚未全部加载，可返回查看下一批网络".into();
    } else if !matches!(point.security.as_str(), "open" | "owe")
        && profiles.iter().any(|(profile, _)| !profile.replace_secret)
        && !point.activating
    {
        menu.unavailable("其他认证或受托管的密码请在桌面模式中修改");
    }
    menu
}

fn bluetooth_list(bt: Bluetooth, read_only: bool) -> DevicePage {
    let mut list = DevicePage::new(Section::Bluetooth.page());
    if bt.adapters.is_empty() {
        list.page.note = "找不到蓝牙适配器".into();
        return list;
    }
    for adapter in &bt.adapters {
        let mut power = Field::new(format!("device.bt.power.{}", adapter.id), "蓝牙")
            .glyph("bluetooth")
            .toggle(adapter.powered)
            .off(read_only);
        if bt.adapters.len() > 1 {
            power.detail = clean(&adapter.name, 64);
        }
        list.add(power, backend_action("bt.power", &adapter.id, true));
        if adapter.powered {
            list.add(
                Field::new(
                    format!("device.bt.scan.{}", adapter.id),
                    if adapter.discovering {
                        "正在搜索设备…"
                    } else {
                        "搜索设备"
                    },
                )
                .glyph("search")
                .action()
                .off(read_only || adapter.discovering),
                backend_action("bt.scan", &adapter.id, false),
            );
        }
    }
    let mut group = "";
    for device in bt.devices {
        let Some(adapter) = bt.adapters.iter().find(|a| a.id == device.adapter) else {
            continue;
        };
        if !adapter.powered && !device.paired {
            continue;
        }
        let name = clean(&device.name, 64);
        let address = clean(&device.address, 32);
        let (kind, icon) = match device.kind.as_str() {
            "controller" => ("手柄", "gamepad"),
            "audio" => ("音频设备", "volume"),
            _ => ("蓝牙设备", "bluetooth"),
        };
        let (section, state) = if device.connected {
            ("当前连接", "已连接")
        } else if device.paired {
            ("已配对设备", "未连接")
        } else {
            ("附近的设备", "可配对")
        };
        let mut field = Field::new(format!("device.bt.device.{}", device.id), &name)
            .glyph(icon)
            .note(format!("{kind} · {address}"))
            .value(state);
        if group != section {
            field.section = section.into();
            group = section;
        }
        let mut menu = DevicePage::menu(&name, format!("{kind} · {state} · {address}"));
        if device.connected {
            menu.confirm(
                Field::new("device.bt.disconnect", "断开连接")
                    .glyph("bluetooth")
                    .off(read_only),
                "bt.disconnect",
                &device.id,
                format!("断开「{name}」？若这是唯一的手柄，可用触摸屏返回。"),
                json!({}),
            );
        } else if device.paired {
            if adapter.powered {
                menu.add(
                    Field::new("device.bt.connect", "连接")
                        .action()
                        .glyph("bluetooth")
                        .off(read_only),
                    backend_action("bt.connect", &device.id, false),
                );
            } else {
                menu.page.note = "蓝牙已关闭，开启后可重新连接。".into();
            }
        } else {
            menu.add(
                Field::new("device.bt.pair", "配对")
                    .action()
                    .glyph("bluetooth")
                    .off(read_only),
                Action::Pair {
                    id: device.id.clone(),
                    adapter: device.adapter.clone(),
                    address: device.address.clone(),
                    name: name.clone(),
                },
            );
        }
        if device.paired {
            menu.confirm(
                Field::new("device.bt.remove", "取消配对")
                    .glyph("remove")
                    .off(read_only),
                "bt.remove",
                &device.id,
                format!("取消与「{name}」的配对？再次使用需要重新配对。"),
                json!({}),
            );
        }
        list.item(field, menu);
    }
    if group.is_empty() && bt.adapters.iter().any(|a| a.powered) {
        list.page.note = "没有发现设备，请让设备进入配对模式后搜索。".into();
    }
    list
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menus_scope_actions_and_pop_one_level_with_new_revisions() {
        let snapshot=serde_json::from_value(json!({
            "enabled":true,"hardware":true,
            "points":[{"id":"ap","name":"Wi-Fi","bssid":"00","network":"active","active_uuid":"a","profiles":[
                {"profile":"a","target":{"id":"ap","bssid":"00","network":"active"},"active":true},
                {"profile":"c","target":{"id":"ap-bound","bssid":"22","network":"active"},"active":false}
            ],"security":"sae","strength":92,"connected":true}],
            "profiles":[
                {"id":"a","name":"Wi-Fi","ssid":"Wi-Fi","path":"/a","binding":"active"},
                {"id":"b","name":"Offline","ssid":"Office","path":"/b","binding":"offline"},
                {"id":"c","name":"Bound","ssid":"Wi-Fi","path":"/c","binding":"saved"}
            ]
        })).unwrap();
        let mut device = Device::new();
        let list = device.publish(wifi_list(snapshot, false));
        assert!(list.fields.iter().any(|field| {
            field.key == "device.wifi.network.active" && field.control == Control::Menu
        }));
        assert!(!list.accepts(list.revision, "device.wifi.disconnect", ""));
        let menu = device
            .apply(list.revision, "device.wifi.network.active", "")
            .unwrap();
        assert_eq!(menu.style, Style::Menu);
        assert!(menu.accepts(menu.revision, "device.wifi.forget.a", ""));
        assert!(menu.accepts(menu.revision, "device.wifi.saved.c", ""));
        assert_eq!(
            menu.field("device.wifi.saved.c").unwrap().control,
            Control::Action
        );
        assert_eq!(
            menu.field("device.wifi.proxy.c").unwrap().control,
            Control::Jump
        );
        assert!(!menu.accepts(menu.revision, "device.wifi.saved.a", ""));
        assert!(!menu.accepts(menu.revision, "device.wifi.forget.b", ""));
        let Action::Join {
            point,
            profile: Some(profile),
        } = &device.active.as_ref().unwrap().actions["device.wifi.saved.c"]
        else {
            panic!("group dropped the saved target")
        };
        assert_eq!(
            (&*point.id, &*point.bssid, &*profile.id),
            ("ap-bound", "22", "c")
        );
        let confirm = device
            .apply(menu.revision, "device.wifi.disconnect", "")
            .unwrap();
        assert_eq!(confirm.style, Style::Confirm);
        assert_eq!(
            device.apply(confirm.revision, "device.confirm.apply", ""),
            Err(DeviceError::Inactive)
        );
        let back = device.apply(confirm.revision, "device.cancel", "").unwrap();
        assert_eq!(back.id, menu.id);
        assert_ne!(back.revision, menu.revision);
        assert_eq!(
            device.apply(menu.revision, "device.wifi.disconnect", ""),
            Err(DeviceError::Changed)
        );
        let returned = device.apply(back.revision, "device.cancel", "").unwrap();
        assert_eq!(returned.id, list.id);
        let saved = device
            .apply(returned.revision, "device.wifi.profile.b", "")
            .unwrap();
        assert!(saved.accepts(saved.revision, "device.wifi.forget.b", ""));
        assert!(!saved.accepts(saved.revision, "device.wifi.disconnect", ""));
    }

    #[test]
    fn bluetooth_menu_only_offers_applicable_actions() {
        for (powered, paired, connected, expected) in [
            (true, false, false, vec!["device.bt.pair"]),
            (
                true,
                true,
                false,
                vec!["device.bt.connect", "device.bt.remove"],
            ),
            (
                true,
                true,
                true,
                vec!["device.bt.disconnect", "device.bt.remove"],
            ),
            (false, true, false, vec!["device.bt.remove"]),
        ] {
            let snapshot=serde_json::from_value(json!({
                "adapters":[{"id":"a","name":"adapter","powered":powered,"discovering":false}],
                "devices":[{"id":"d","name":"pad","address":"00","kind":"controller","adapter":"a","paired":paired,"connected":connected}]
            })).unwrap();
            let mut device = Device::new();
            let list = device.publish(bluetooth_list(snapshot, false));
            let menu = device
                .apply(list.revision, "device.bt.device.d", "")
                .unwrap();
            assert_eq!(
                menu.fields
                    .iter()
                    .filter(|f| f.footer.is_none())
                    .map(|f| f.key.as_str())
                    .collect::<Vec<_>>(),
                expected
            );
        }
    }
}
