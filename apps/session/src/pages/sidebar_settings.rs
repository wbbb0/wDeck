//! The sidebar can point at a Settings object but never transfer authorization.
use super::*;

const SETTINGS_KEY: &str = "sidebar.settings.";
pub(super) const BOTTOM_TIMEOUT: &str = "sidebar.settings.display-timeout";

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum SidebarAction {
    Open,
    Layout,
    Proxy,
    Wired,
    WifiProxy(uuid::Uuid),
    WifiUpdate(uuid::Uuid),
}

impl SidebarAction {
    pub(super) fn from_key(key: &str) -> Option<Self> {
        if key == "sidebar.settings.proxy" {
            return Some(Self::Proxy);
        }
        if key == "sidebar.settings.wired" {
            return Some(Self::Wired);
        }
        if let Some(id) = key.strip_prefix("sidebar.settings.wifi-proxy.") {
            return Some(Self::WifiProxy(id.parse().ok()?));
        }
        if let Some(id) = key.strip_prefix("sidebar.settings.wifi-update.") {
            return Some(Self::WifiUpdate(id.parse().ok()?));
        }
        if key == BOTTOM_TIMEOUT {
            return Some(Self::Open);
        }
        let (action, index) = key.strip_prefix(SETTINGS_KEY)?.split_once('.')?;
        index.parse::<usize>().ok()?;
        match action {
            "open" => Some(Self::Open),
            "layout" => Some(Self::Layout),
            _ => None,
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum Destination {
    Settings(View),
    Game(String),
    Layout(Option<String>),
}

fn replacement(view: &View, field: &Field, index: usize) -> Option<Field> {
    let key = field.key.as_str();
    let layout = matches!(view, View::System(_)) && key == "layouts";
    let game = matches!((view, key), (View::Shelf(ShelfTab::System), "settings"));
    let proxy = matches!(view, View::System(SettingsCategory::Network)) && key == "proxy";
    let wired = matches!(view, View::System(SettingsCategory::Network)) && key == "wired";
    // Open and OWE networks can create profiles without showing an editor.
    // Like a password or first pairing, creating that profile belongs in Settings.
    let new_connection = matches!(view, View::Device(section)
        if (section == "bluetooth" && key == "device.bt.pair")
            || (section == "wifi" && (key == "device.wifi.connect" || key.starts_with("device.wifi.update.") || key.starts_with("device.wifi.proxy."))));
    if !matches!(field.control, Control::Text { .. })
        && !layout
        && !game
        && !new_connection
        && !proxy
        && !wired
    {
        return None;
    }
    if proxy || wired {
        return Some(
            Field::new(format!("{SETTINGS_KEY}{key}"), &field.label)
                .note("前往设置")
                .glyph(&field.icon)
                .off(field.disabled)
                .jump(),
        );
    }
    let (key, label, note) = if key == "bottom.seconds" {
        (BOTTOM_TIMEOUT.into(), "自定义副屏熄屏时间", "前往设置")
    } else if layout {
        (
            format!("{SETTINGS_KEY}layout.{index}"),
            field.label.as_str(),
            "前往设置编辑",
        )
    } else {
        let (label, note) = match key {
            "device.wifi.connect" => ("连接新网络", "前往设置连接"),
            "device.wifi.password" => ("输入 Wi-Fi 密码", "前往设置连接"),
            "device.bt.pair" | "device.bt.pin" => ("配对蓝牙设备", "前往设置配对"),
            _ if game => (field.label.as_str(), ""),
            _ => (field.label.as_str(), "前往设置"),
        };
        (format!("{SETTINGS_KEY}open.{index}"), label, note)
    };
    // Build a new action without the editor's value, defaults, submission
    // hints or interaction metadata. Preserve the original availability.
    let mut action = Field::new(key, label).jump().note(note);
    if let Some(id) = field.key.strip_prefix("device.wifi.update.") {
        action.key = format!("{SETTINGS_KEY}wifi-update.{id}");
    } else if let Some(id) = field.key.strip_prefix("device.wifi.proxy.") {
        action.key = format!("{SETTINGS_KEY}wifi-proxy.{id}");
        if !field.detail.is_empty() {
            action.label = format!("代理 · {}", field.detail);
        }
    }
    if layout && !matches!(field.control, Control::Text { .. }) {
        action.value.clone_from(&field.value);
        action.icon.clone_from(&field.icon);
    }
    action.disabled = field.disabled;
    action.unavailable.clone_from(&field.unavailable);
    Some(action)
}

fn project_fields(view: &View, fields: &mut [Field]) -> Vec<(String, String)> {
    let mut replaced = Vec::new();
    for (index, field) in fields.iter_mut().enumerate() {
        if let Some(next) = replacement(view, field, index) {
            let key = next.key.clone();
            let previous = std::mem::replace(field, next);
            replaced.push((previous.key, key));
        }
    }
    replaced
}

pub(super) fn project(view: &View, page: &mut Page) {
    if matches!(view, View::Device(section) if section == "wifi") {
        page.fields.retain(|field| field.key != "device.wifi.save");
    }
    let replaced = project_fields(view, &mut page.fields);
    if !replaced.is_empty() {
        let remap = |key: &mut String| {
            if let Some((_, replacement)) = replaced.iter().find(|(old, _)| old == key) {
                key.clone_from(replacement);
            }
        };
        for key in [&mut page.cursor, &mut page.primary, &mut page.secondary] {
            remap(key);
        }
        if let Some(map) = &mut page.device_map {
            for item in &mut map.items {
                for key in [&mut item.key, &mut item.reset, &mut item.other] {
                    remap(key);
                }
            }
        }
    }
    if let Some(settings) = &mut page.settings {
        for (category, fields) in &mut settings.categories {
            project_fields(&View::System(*category), fields);
        }
    }
}

// Cursor hints are derived from a trusted menu id, never supplied by the
// client. They carry no capability. Re-read and match the row in Settings.
fn device_cursor(section: &str, page: &Page) -> Option<String> {
    if section == "display" && page.field(BOTTOM_TIMEOUT).is_some() {
        return Some("bottom.seconds".into());
    }
    let key = page.id.strip_suffix(".actions")?;
    let prefix = match section {
        "wifi" if key.starts_with("device.wifi.profile.") => "device.wifi.profile.",
        "wifi" => "device.wifi.network.",
        "bluetooth" => "device.bt.device.",
        _ => return None,
    };
    key.starts_with(prefix).then(|| key.to_owned())
}

fn destination(view: &View, action: SidebarAction, owner: Option<String>) -> Option<Destination> {
    Some(match (view, action) {
        (View::Shelf(ShelfTab::System), SidebarAction::Open) => Destination::Game(owner?),
        (View::System(_), SidebarAction::Layout) => Destination::Layout(None),
        (View::System(category), SidebarAction::Open) => {
            Destination::Settings(View::System(*category))
        }
        (View::System(SettingsCategory::Network) | View::Warnings, SidebarAction::Proxy) => {
            Destination::Settings(View::Proxy)
        }
        (View::System(SettingsCategory::Network), SidebarAction::Wired) => {
            Destination::Settings(View::WiredTarget)
        }
        (View::Device(section), SidebarAction::WifiProxy(id)) if section == "wifi" => {
            Destination::Settings(View::SettingsTarget {
                device: SettingsDevice::Wifi,
                cursor: None,
                menu_cursor: Some(format!("device.wifi.proxy.{id}")),
            })
        }
        (View::Device(section), SidebarAction::WifiUpdate(id)) if section == "wifi" => {
            Destination::Settings(View::SettingsTarget {
                device: SettingsDevice::Wifi,
                cursor: None,
                menu_cursor: Some(format!("device.wifi.update.{id}")),
            })
        }
        (
            _,
            SidebarAction::Proxy
            | SidebarAction::Wired
            | SidebarAction::WifiProxy(_)
            | SidebarAction::WifiUpdate(_),
        ) => return None,
        (View::Device(section), _) => Destination::Settings(View::SettingsTarget {
            device: SettingsDevice::from_section(section)?,
            cursor: None,
            menu_cursor: None,
        }),
        (View::Layout(owner), _) => Destination::Layout(owner.clone()),
        _ => return None,
    })
}

impl Core {
    pub(super) fn open_sidebar_settings(
        &mut self,
        revision: u64,
        view: &View,
        action: SidebarAction,
        value: &str,
    ) -> Result<()> {
        let role = Role::Shell;
        if !value.is_empty()
            || !self.focus.valid(self.focus.epoch, role)
            || !self
                .pages
                .permits
                .get(&role)
                .is_some_and(|permit| permit.wire.revision == revision)
        {
            return Ok(());
        }
        let owner = self.focused_install().map(|(id, _)| id.to_owned());
        let Some(destination) = destination(view, action, owner) else {
            return Ok(());
        };
        match destination {
            Destination::Layout(owner) => self.open_layout(owner),
            Destination::Settings(mut target) => {
                if let View::SettingsTarget { device, cursor, .. } = &mut target {
                    *cursor = device_cursor(device.section(), &self.pages.permits[&role].wire);
                }
                self.open_management(ManagementKind::Settings, None, Some(target))
            }
            Destination::Game(id) => {
                let Ok(record) = self.game(&id) else {
                    return Ok(());
                };
                self.open_game_management(&record)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wifi_proxy_and_wired_links_carry_only_navigation_targets() {
        let row = "device.wifi.network.card:group";
        let source = "device.wifi.proxy.4636aa75-3c9c-4532-b16e-f3afb0fd070c";
        let view = View::Device("wifi".into());
        let mut menu = Page::new(format!("{row}.actions"), "").fields([
            Field::new(source, "代理")
                .note("工作室 · 4636aa75")
                .value("旧值"),
            Field::new("device.wifi.disconnect", "断开连接").action(),
            Field::new("device.wifi.forget.1", "忘记此网络").action(),
        ]);
        project(&view, &mut menu);
        let link = &menu.fields[0];
        assert_eq!(link.control, Control::Jump);
        assert!(link.label.contains("4636aa75") && link.value.is_empty());
        assert!(menu.accepts(menu.revision, "device.wifi.disconnect", ""));
        assert!(menu.accepts(menu.revision, "device.wifi.forget.1", ""));
        assert_eq!(device_cursor("wifi", &menu).as_deref(), Some(row));
        let action = SidebarAction::from_key(&link.key).unwrap();
        assert_eq!(
            destination(&view, action, None),
            Some(Destination::Settings(View::SettingsTarget {
                device: SettingsDevice::Wifi,
                cursor: None,
                menu_cursor: Some(source.into()),
            }))
        );
        let connection = View::System(SettingsCategory::Network);
        let wired = replacement(&connection, &Field::new("wired", "有线连接"), 1).unwrap();
        let action = SidebarAction::from_key(&wired.key).unwrap();
        assert_eq!(
            destination(&connection, action, None),
            Some(Destination::Settings(View::WiredTarget))
        );
        assert!(destination(&view, action, None).is_none());
    }

    #[test]
    fn proxy_entry_opens_settings_without_an_editor_or_old_permissions() {
        let view = View::System(SettingsCategory::Network);
        let mut page = Page::new("settings", "网络")
            .fields([Field::new("proxy", "网络代理").glyph("settings")]);
        project(&view, &mut page);
        let key = "sidebar.settings.proxy";
        assert!(page.field("proxy").is_none());
        let field = page.field(key).unwrap();
        assert!(field.checked("") && !field.checked("0") && field.value.is_empty());
        let action = SidebarAction::from_key(key).unwrap();
        assert_eq!(
            destination(&view, action, None),
            Some(Destination::Settings(View::Proxy))
        );
        assert!(destination(&View::System(SettingsCategory::Input), action, None).is_none());
    }

    #[test]
    fn wireless_dialog_exposes_only_a_new_empty_settings_action() {
        let view = View::Device("wifi".into());
        let mut page = Page::new("device.menu", "无线网络")
            .style(Style::Menu)
            .fields([
                Field::new("device.wifi.password", "密码")
                    .password()
                    .value("password")
                    .keep_edit()
                    .default_value("default")
                    .details("edit-password")
                    .note("original edit")
                    .unavailable("正在连接"),
                Field::new("device.wifi.saved.id", "使用已保存的配置连接").action(),
                Field::new("device.cancel", "取消").cancel(),
            ]);
        page.cursor = "device.wifi.password".into();
        project(&view, &mut page);
        let key = "sidebar.settings.open.0";
        assert_eq!(page.cursor, key);
        assert!(page.dialog());
        assert_eq!(
            page.field(key),
            Some(
                &Field::new(key, "输入 Wi-Fi 密码")
                    .jump()
                    .note("前往设置连接")
                    .unavailable("正在连接")
            )
        );
        assert!(page.field("device.wifi.password").is_none());
        assert!(page.field("device.wifi.saved.id").unwrap().checked(""));
        assert!(page.field("device.cancel").unwrap().checked(""));
        let once = page.clone();
        project(&view, &mut page);
        assert_eq!(page, once);

        let mut pages = Pages::default();
        pages.stacks.insert(Role::Shell, vec![view.clone()]);
        let first = pages.grant(Role::Shell, view.clone(), page.clone());
        assert!(pages
            .authorize(Role::Shell, first.revision, key, "")
            .is_none());
        page.fields[0] = page.fields[0].clone().off(false);
        let next = pages.grant(Role::Shell, view, page);
        for (revision, key, value) in [
            (first.revision, key, ""),
            (next.revision, key, "password"),
            (next.revision, "device.wifi.password", "password"),
        ] {
            assert!(pages.authorize(Role::Shell, revision, key, value).is_none());
        }
        assert!(pages
            .authorize(Role::Shell, next.revision, key, "")
            .is_some());
    }

    #[test]
    fn new_connections_only_send_a_named_target_but_saved_connections_stay_local() {
        for (section, row, create, connect) in [
            (
                "wifi",
                "device.wifi.network.ap",
                "device.wifi.connect",
                "device.wifi.saved.profile",
            ),
            (
                "bluetooth",
                "device.bt.device.pad",
                "device.bt.pair",
                "device.bt.connect",
            ),
        ] {
            let view = View::Device(section.into());
            let mut menu = Page::new(format!("{row}.actions"), "")
                .style(Style::Menu)
                .fields([
                    Field::new(create, "new").action().value("old"),
                    Field::new(connect, "known").action(),
                ]);
            project(&view, &mut menu);
            assert!(menu.field(create).is_none());
            assert_eq!(menu.fields[0].control, Control::Jump);
            assert_eq!(menu.fields[1].control, Control::Action);
            assert!(menu.fields[0].value.is_empty());
            assert!(menu.accepts(menu.revision, "sidebar.settings.open.0", ""));
            assert!(!menu.accepts(menu.revision, "sidebar.settings.open.0", "old"));
            assert!(menu.accepts(menu.revision, connect, ""));
            assert_eq!(device_cursor(section, &menu).as_deref(), Some(row));
        }
    }

    #[test]
    fn sidebar_hides_save_and_edit_controls_without_issuing_a_password_update() {
        let view = View::Device("wifi".into());
        let mut menu = Page::new("device.wifi.profile.uuid.actions", "network").fields([
            Field::new("device.wifi.save", "保存此网络").toggle(true),
            Field::new("device.wifi.password", "密码").password(),
            Field::new("device.wifi.update.uuid", "更新密码").action(),
            Field::new("device.wifi.saved.uuid", "连接").action(),
        ]);
        project(&view, &mut menu);
        assert_eq!(
            device_cursor("wifi", &menu).as_deref(),
            Some("device.wifi.profile.uuid")
        );
        assert_eq!(menu.fields.len(), 3);
        assert!(menu.accepts(menu.revision, "sidebar.settings.open.0", ""));
        assert!(menu.accepts(menu.revision, "sidebar.settings.wifi-update.uuid", ""));
        let id = "b36f73fd-a5d3-4166-a580-4bb998aacd63";
        let entry = SidebarAction::from_key(&format!("sidebar.settings.wifi-update.{id}")).unwrap();
        assert_eq!(
            destination(&view, entry, None),
            Some(Destination::Settings(View::SettingsTarget {
                device: SettingsDevice::Wifi,
                cursor: None,
                menu_cursor: Some(format!("device.wifi.update.{id}")),
            }))
        );
        assert!(menu.accepts(menu.revision, "device.wifi.saved.uuid", ""));
        assert!(!menu.accepts(menu.revision, "device.wifi.save", "true"));
        assert!(!menu.accepts(menu.revision, "device.wifi.update.uuid", ""));
    }

    #[test]
    fn pairing_and_layout_actions_redirect_before_entering_the_editor() {
        let view = View::Device("bluetooth".into());
        let mut page = Page::new("device.menu", "蓝牙设备")
            .style(Style::Menu)
            .fields([
                Field::new("device.bt.pair", "配对").action(),
                Field::new("device.bt.connect", "连接").action(),
            ]);
        project(&view, &mut page);
        assert!(page.field("device.bt.pair").is_none());
        assert!(page.field("device.bt.connect").unwrap().checked(""));
        assert_eq!(
            destination(&view, SidebarAction::Open, None),
            Some(Destination::Settings(View::SettingsTarget {
                device: SettingsDevice::Bluetooth,
                cursor: None,
                menu_cursor: None,
            }))
        );

        let view = View::Shelf(ShelfTab::System);
        let mut page = Page::new("system", "系统").fields([
            Field::new("layout-override", "输入布局").choice(["跟随", "Xbox 手柄", "键鼠"], 0),
            Field::new("profile", "性能预设").choice(["跟随", "性能"], 0),
            Field::new("settings", "打开应用设置"),
            Field::new("audio", "声音设置"),
        ]);
        project(&view, &mut page);
        assert!(page.field("settings").is_none());
        let key = "sidebar.settings.open.2";
        let action = SidebarAction::from_key(key).unwrap();
        assert_eq!(destination(&view, action, None), None);
        assert_eq!(
            destination(&view, action, Some("game".into())),
            Some(Destination::Game("game".into()))
        );
        assert_eq!(
            destination(&view, SidebarAction::Layout, Some("game".into())),
            None
        );
        assert!(page.field(key).unwrap().checked(""));
        assert!(page.field("layout-override").unwrap().checked("2"));
        assert!(page.field("profile").unwrap().checked("1"));
    }

    #[test]
    fn cursor_hints_only_select_the_same_row_in_the_matching_section() {
        let wifi = Page::new("device.wifi.network.2:abcd:sae:1.actions", "network");
        assert_eq!(
            device_cursor("wifi", &wifi).as_deref(),
            Some("device.wifi.network.2:abcd:sae:1")
        );
        assert_eq!(device_cursor("bluetooth", &wifi), None);
        assert_eq!(
            device_cursor("wifi", &Page::new("device.wifi.password", "bad")),
            None
        );
        let device = Page::new("device.bt.device.devAA.actions", "controller");
        assert_eq!(
            device_cursor("bluetooth", &device).as_deref(),
            Some("device.bt.device.devAA")
        );
        let mut display = Page::new("device.display", "显示");
        bottom_time_fields(&mut display, 60);
        project(&View::Device("display".into()), &mut display);
        assert_eq!(
            device_cursor("display", &display).as_deref(),
            Some("bottom.seconds")
        );
        assert_eq!(display.field(BOTTOM_TIMEOUT).unwrap().detail, "前往设置");
        assert!(display
            .fields
            .iter()
            .all(|field| !matches!(field.control, Control::Text { .. })));
    }

    #[test]
    fn sidebar_routes_explicit_destinations_without_home_fallback() {
        let target = View::Shelf(ShelfTab::System);
        assert_eq!(
            destination(&target, SidebarAction::Open, Some("g".into())),
            Some(Destination::Game("g".into()))
        );
        assert_eq!(destination(&target, SidebarAction::Layout, None), None);
        assert_eq!(
            destination(&View::Shelf(ShelfTab::System), SidebarAction::Open, None),
            None
        );
        assert_eq!(
            destination(
                &View::System(SettingsCategory::Display),
                SidebarAction::Open,
                None
            ),
            Some(Destination::Settings(View::System(
                SettingsCategory::Display
            )))
        );
    }

    #[test]
    fn covering_settings_can_keep_a_display_draft_without_a_device_capability() {
        let mut pages = Pages::default();
        let role = SETTINGS;
        let view = View::Device("display".into());
        let mut page = Page::new("device.display", "屏幕设置");
        bottom_time_fields(&mut page, 60);
        pages.stacks.insert(role, vec![view.clone()]);
        let scope = pages.scopes.entry(role).or_default().0.clone();
        let previous = pages.grant(role, view.clone(), page.clone());
        assert!(pages
            .authorize(role, previous.revision, "bottom.seconds", "45")
            .is_some());
        assert_eq!(pages.suspend_device(role), Some(previous.revision));
        assert!(!scope.live());
        assert!(pages.scope(role).is_none());
        assert!(pages
            .authorize(role, previous.revision, "bottom.seconds", "45")
            .is_none());

        let fresh = pages.grant(role, view.clone(), page.clone());
        assert_ne!(fresh.revision, previous.revision);
        assert!(previous.preserves_edit(&fresh, "bottom.seconds"));

        project(&view, &mut page);
        let timeout = page.field("bottom.timeout").unwrap();
        assert!(timeout.checked("120"));
        assert!(!timeout.checked("3"));
        assert!(page.field(BOTTOM_TIMEOUT).unwrap().checked(""));
        assert!(page.field("bottom.seconds").is_none());
    }
}
