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

    fn confirm(&mut self, field: Field, operation: &'static str, id: &str, description: String) {
        self.add(
            field.action(),
            Action::Confirm {
                operation,
                id: id.into(),
                description,
            },
        );
    }
}

impl Device {
    pub(super) fn wifi_page(&self) -> DevicePage {
        match command::backend::<Wifi>(json!({"op":"wifi"}), Duration::from_secs(8)) {
            Ok(snapshot) => wifi_list(snapshot, self.session.is_none()),
            Err(_) => DevicePage::new(Section::Network.page().note("无法读取 NetworkManager")),
        }
    }
    pub(super) fn bluetooth_page(&self) -> DevicePage {
        match command::backend::<Bluetooth>(json!({"op":"bluetooth"}), Duration::from_secs(5)) {
            Ok(snapshot) => bluetooth_list(snapshot, self.session.is_none()),
            Err(_) => DevicePage::new(Section::Bluetooth.page().note("无法读取 BlueZ")),
        }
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
            let profiles: Vec<_> = wifi
                .profiles
                .iter()
                .filter(|p| point.profiles.contains(&p.id))
                .collect();
            shown.extend(profiles.iter().map(|p| p.id.as_str()));
            let mut field = Field::new(
                format!("device.wifi.network.{}", point.network),
                clean(&point.name, 64),
            )
            .glyph("wifi")
            .note(format!("{}% · {}", point.strength, security(point)))
            .value(if point.connected {
                "已连接"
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
        .filter(|p| !shown.contains(p.id.as_str()))
    {
        let name = clean(&profile.name, 64);
        let ssid = clean(&profile.ssid, 64);
        let mut field = Field::new(format!("device.wifi.profile.{}", profile.id), &name)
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
        forget(&mut menu, profile, false, read_only);
        list.item(field, menu);
    }
    list
}

fn forget(menu: &mut DevicePage, profile: &WifiProfile, multiple: bool, read_only: bool) {
    let name = clean(&profile.name, 64);
    let field = Field::new(
        format!("device.wifi.forget.{}", profile.id),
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
        &profile.id,
        format!("删除「{name}」的已保存配置？再次连接可能需要输入密码。"),
    );
}

pub(super) fn wifi_menu(
    point: &AccessPoint,
    profiles: &[&WifiProfile],
    read_only: bool,
) -> DevicePage {
    let name = clean(&point.name, 64);
    let mut menu = DevicePage::menu(
        &name,
        format!(
            "{} · 信号 {}% · {}",
            security(point),
            point.strength,
            clean(&point.bssid, 32)
        ),
    );
    if point.connected {
        menu.confirm(
            Field::new("device.wifi.disconnect", "断开连接")
                .glyph("wifi")
                .off(read_only),
            "wifi.disconnect",
            &point.id,
            format!("断开「{name}」？使用该网络的下载和远程连接会中断。"),
        );
    } else {
        for profile in profiles {
            let label = if profiles.len() > 1 {
                format!("连接 · {}", clean(&profile.name, 64))
            } else {
                "使用已保存的配置连接".into()
            };
            menu.add(
                Field::new(format!("device.wifi.saved.{}", profile.id), label)
                    .glyph("wifi")
                    .action()
                    .off(read_only),
                Action::Join {
                    point: point.clone(),
                    profile: Some(profile.id.clone()),
                },
            );
        }
        let join = Action::Join {
            point: point.clone(),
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
                .off(read_only);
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
                    .off(read_only),
                join,
            ),
            "other" if profiles.is_empty() => {
                menu.unavailable("请在桌面模式中配置此网络的认证方式")
            }
            _ => {}
        }
    }
    for profile in profiles {
        forget(&mut menu, profile, profiles.len() > 1, read_only);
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
            "points":[{"id":"ap","name":"Wi-Fi","bssid":"00","network":"active","profiles":["a"],"security":"sae","strength":92,"connected":true}],
            "profiles":[{"id":"a","name":"Wi-Fi","ssid":"Wi-Fi"},{"id":"b","name":"Offline","ssid":"Office"}]
        })).unwrap();
        let mut device = Device::new();
        let list = device.publish(wifi_list(snapshot, false));
        assert_eq!(list.fields.len(), 4);
        assert_eq!(list.fields[2].control, Control::Menu);
        assert!(!list.accepts(list.revision, "device.wifi.disconnect", ""));
        let menu = device
            .apply(list.revision, "device.wifi.network.active", "")
            .unwrap();
        assert_eq!(menu.style, Style::Menu);
        assert!(menu.accepts(menu.revision, "device.wifi.forget.a", ""));
        assert!(!menu.accepts(menu.revision, "device.wifi.forget.b", ""));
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
