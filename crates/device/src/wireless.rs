//! Wireless lists contain status and navigation only. Operations are scoped to
//! the selected menu revision, including saved profiles for a single network.
use super::*;
use std::collections::HashSet;

impl DevicePage {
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
    /// Whether the published Wi-Fi root currently allows an automatic scan.
    pub fn wifi_scan_due(&self) -> bool {
        self.session.is_some()
            && self.parents.is_empty()
            && self.wifi_attempt.is_none()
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

    pub(super) fn wifi_page(&mut self) -> DevicePage {
        match self.read_wifi_page(|| true) {
            Ok(page) => page,
            Err(_) => {
                let mut page =
                    DevicePage::new(Section::Network.page().note("无法读取 NetworkManager"));
                wifi_refresh(&mut page);
                page
            }
        }
    }

    pub(super) fn read_wifi_page(&mut self, live: impl Fn() -> bool) -> Result<DevicePage> {
        let snapshot = command::backend_scoped(
            json!({"op":"wifi", "attempt":self.wifi_attempt}),
            Duration::from_secs(8),
            &live,
        )?;
        if !live() {
            return Err(DeviceError::Inactive);
        }
        Ok(self.wifi_snapshot_page(snapshot))
    }

    fn wifi_snapshot_page(&mut self, mut snapshot: Wifi) -> DevicePage {
        let activating = snapshot.activating;
        let attempt = snapshot.attempt.take();
        let scan_due = snapshot.scan_due
            && !activating
            && !matches!(attempt, Some(WifiAttemptStatus::Pending));
        let mut page = wifi_list(snapshot, self.session.is_none());
        page.wifi_scan_due = scan_due;
        match attempt {
            Some(WifiAttemptStatus::Connected) => {
                self.wifi_attempt = None;
                page.page.note = "连接完成".into();
            }
            Some(WifiAttemptStatus::Failed) => {
                self.wifi_attempt = None;
                page.page.error = DeviceError::ConnectFailed.to_string();
            }
            Some(WifiAttemptStatus::Pending) => {
                page.page.note = DeviceError::ConnectPending.to_string()
            }
            None if activating => page.page.note = DeviceError::ConnectPending.to_string(),
            None => {}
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

fn wifi_refresh(page: &mut DevicePage) {
    page.add(
        Field::new("device.wifi.refresh", "刷新连接状态")
            .glyph("update")
            .action(),
        Action::WifiRefresh,
    );
}

#[cfg(test)]
mod wifi_tests {
    use super::*;
    use std::cell::Cell;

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
            ("attempt", json!("pending")),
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

        device.wifi_attempt = Some(WifiAttempt {
            owner: ":1.9".into(),
            active: "/test/active".into(),
            device: "/test/device".into(),
        });
        publish(&mut device, snapshot.clone());
        assert!(!device.wifi_scan_due());
        let mut connected = snapshot;
        connected["attempt"] = json!("connected");
        publish(&mut device, connected);
        assert!(device.wifi_scan_due());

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
    fn wifi_pending_page_refreshes_without_reusing_credentials_and_terminal_pages_can_continue() {
        let mut device = Device::for_session("25").unwrap();
        device.wifi_attempt = Some(WifiAttempt {
            owner: ":1.42".into(),
            active: "/org/freedesktop/NetworkManager/ActiveConnection/1".into(),
            device: "/test/adapter".into(),
        });
        let snapshot = |status, activating, connected| {
            serde_json::from_value(json!({
                "enabled": true, "hardware": true, "activating": activating,
                "attempt": status, "profiles": [], "points": [{
                    "id": "/test/ap", "bssid": "00:11:22:33:44:55", "network": "sample",
                    "name": "示例 Wi-Fi", "strength": 65, "security": "wpa-psk",
                    "connected": connected, "activating": activating, "profiles": []
                }],
            }))
            .unwrap()
        };
        let pending = device.wifi_snapshot_page(snapshot("pending", true, false));
        assert_eq!(pending.page.note, DeviceError::ConnectPending.to_string());
        assert!(device.wifi_attempt.is_some());
        assert!(matches!(
            pending.actions.get("device.wifi.refresh"),
            Some(Action::WifiRefresh)
        ));
        let Some(Action::Open(menu)) = pending.actions.get("device.wifi.network.sample") else {
            panic!("network menu missing");
        };
        let password = |menu: &DevicePage| {
            menu.page
                .fields
                .iter()
                .find(|field| field.key == "device.wifi.password")
                .map(|field| field.disabled)
        };
        assert_eq!(password(menu), Some(true));

        let failed = device.wifi_snapshot_page(snapshot("failed", false, false));
        assert_eq!(failed.page.error, DeviceError::ConnectFailed.to_string());
        assert!(device.wifi_attempt.is_none());
        let Some(Action::Open(menu)) = failed.actions.get("device.wifi.network.sample") else {
            panic!("network menu missing");
        };
        assert_eq!(password(menu), Some(false));
        let connected = device.wifi_snapshot_page(snapshot("connected", false, true));
        assert_eq!(connected.page.note, "连接完成");
        assert!(connected
            .page
            .fields
            .iter()
            .any(|field| field.value == "已连接"));
    }
}

fn wifi_list(wifi: Wifi, read_only: bool) -> DevicePage {
    let mut list = DevicePage::new(Section::Network.page());
    let mut power = Field::new("device.wifi.power", "Wi-Fi")
        .glyph("wifi")
        .toggle(wifi.enabled)
        .off(read_only || !wifi.hardware);
    if !wifi.hardware {
        power.detail = "无线硬件已禁用".into();
    }
    list.add(power, backend_action("wifi.power", "", true));
    wifi_refresh(&mut list);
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
                "已连接"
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
        let name = clean(&profile.name, 64);
        let ssid = clean(&profile.ssid, 64);
        let mut field = Field::new(format!("device.wifi.profile.{}", profile.target.id), &name)
            .glyph("wifi")
            .value("已保存");
        if name != ssid {
            field.detail = ssid.clone();
        }
        if first {
            field.section = "其他已保存网络".into();
            first = false;
        }
        let mut menu = DevicePage::menu(&name, format!("已保存 · {ssid}"));
        forget(&mut menu, profile, None, false, read_only);
        list.item(field, menu);
    }
    list
}

fn forget(
    menu: &mut DevicePage,
    profile: &WifiProfile,
    point: Option<&WifiTarget>,
    multiple: bool,
    read_only: bool,
) {
    let name = clean(&profile.name, 64);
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
        format!("删除「{name}」的已保存配置？再次连接可能需要输入密码。"),
        json!({"profile":profile.target, "point":point}),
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
    for (profile, bound) in profiles.iter().filter(|(_, bound)| !bound.active) {
        let label = if profiles.len() > 1 || point.connected {
            format!("使用配置连接 · {}", clean(&profile.name, 64))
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
    if !point.connected {
        let join = Action::Join {
            point: point.target.clone(),
            profile: None,
        };
        match point.security.as_str() {
            "wpa-psk" | "sae" => {
                let mut password = Field::new(
                    "device.wifi.password",
                    if profiles.is_empty() {
                        "输入密码连接"
                    } else {
                        "使用其他密码连接"
                    },
                )
                .glyph("edit")
                .note("仅本次连接，不保存密码")
                .off(read_only || point.activating);
                password.control = Control::Text {
                    secret: true,
                    limit: 63 + usize::from(point.security == "wpa-psk"),
                };
                menu.add(password, join);
            }
            "open" | "owe" if profiles.is_empty() => menu.add(
                Field::new("device.wifi.connect", "连接")
                    .glyph("wifi")
                    .action()
                    .off(read_only || point.activating),
                join,
            ),
            "other" if profiles.is_empty() => {
                menu.unavailable("请在桌面模式中配置此网络的认证方式")
            }
            _ => {}
        }
    }
    for (profile, binding) in profiles {
        forget(
            &mut menu,
            profile,
            Some(&binding.target),
            profiles.len() > 1,
            read_only,
        );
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
            "points":[{"id":"ap","name":"Wi-Fi","bssid":"00","network":"active","profiles":[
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
