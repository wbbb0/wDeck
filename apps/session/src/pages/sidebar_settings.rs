//! The sidebar can point at a Settings object but never transfer authorization.
use super::*;

const SETTINGS_KEY: &str = "sidebar.settings.";
pub(super) const BOTTOM_TIMEOUT: &str = "sidebar.settings.display-timeout";

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum SidebarAction {
    Open,
    Layout,
    Proxy,
}

impl SidebarAction {
    pub(super) fn from_key(key: &str) -> Option<Self> {
        if key == "sidebar.settings.proxy" {
            return Some(Self::Proxy);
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
    Saves(String),
}

impl Destination {
    fn legacy_views(self) -> Option<(Option<View>, View)> {
        Some(match self {
            Self::Settings(_) => return None,
            Self::Game(id) => (None, View::Game(id)),
            Self::Layout(Some(id)) => (Some(View::Game(id.clone())), View::Layout(Some(id))),
            Self::Layout(None) => (None, View::Layout(None)),
            Self::Saves(id) => (Some(View::Game(id.clone())), View::Saves(id)),
        })
    }

    fn game(&self) -> Option<&str> {
        match self {
            Self::Game(id) | Self::Layout(Some(id)) | Self::Saves(id) => Some(id),
            _ => None,
        }
    }
}

fn replacement(view: &View, field: &Field, index: usize) -> Option<Field> {
    let key = field.key.as_str();
    let layout = matches!(
        (view, key),
        (View::Game(_), "layout") | (View::System(_), "layouts")
    );
    let game = matches!(
        (view, key),
        (View::Shelf(ShelfTab::System) | View::Details(_), "settings")
    );
    let proxy = matches!(view, View::System(SettingsCategory::Network)) && key == "proxy";
    // Open and OWE networks can create profiles without showing an editor.
    // Like a password or first pairing, creating that profile belongs in Settings.
    let new_connection = matches!(view, View::Device(section)
        if (section == "bluetooth" && key == "device.bt.pair")
            || (section == "wifi" && key == "device.wifi.connect"));
    if !matches!(field.control, Control::Text { .. }) && !layout && !game && !new_connection && !proxy {
        return None;
    }
    if proxy {
        return Some(
            Field::new("sidebar.settings.proxy", &field.label)
                .note("前往设置")
                .glyph(&field.icon)
                .off(field.disabled)
                .action(),
        );
    }
    let (key, label, note) = if key == "bottom.seconds" {
        (BOTTOM_TIMEOUT.into(), "自定义副屏熄灯时间", "前往设置")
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
    let mut action = Field::new(key, label).action().note(note);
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
    let prefix = match section {
        "wifi" => "device.wifi.network.",
        "bluetooth" => "device.bt.device.",
        _ => return None,
    };
    let key = page.id.strip_suffix(".actions")?;
    key.starts_with(prefix).then(|| key.to_owned())
}

fn destination(view: &View, action: SidebarAction, owner: Option<String>) -> Option<Destination> {
    Some(match (view, action) {
        (View::Shelf(ShelfTab::System), SidebarAction::Open) => Destination::Game(owner?),
        (View::Game(id) | View::Details(id), SidebarAction::Layout) => {
            Destination::Layout(Some(id.clone()))
        }
        (View::Game(id) | View::Details(id), SidebarAction::Open) => Destination::Game(id.clone()),
        (View::System(_), SidebarAction::Layout) => Destination::Layout(None),
        (View::System(category), SidebarAction::Open) => {
            Destination::Settings(View::System(*category))
        }
        (View::System(SettingsCategory::Network), SidebarAction::Proxy) => {
            Destination::Settings(View::Proxy)
        }
        (_, SidebarAction::Proxy) => return None,
        (View::Device(section), _) => Destination::Settings(View::SettingsTarget {
            device: SettingsDevice::from_section(section)?,
            cursor: None,
        }),
        (View::Layout(owner), _) => Destination::Layout(owner.clone()),
        (View::Saves(id), _) => Destination::Saves(id.clone()),
        _ => return None,
    })
}

impl Pages {
    pub(crate) fn cancel_sidebar_settings(&mut self) {
        self.sidebar_settings = None;
    }

    fn take_sidebar_settings(&mut self, epoch: u64) -> Option<Destination> {
        self.sidebar_settings
            .take()
            .filter(|(generation, _)| *generation == epoch)
            .map(|(_, destination)| destination)
    }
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
        if let Destination::Settings(mut target) = destination {
            if let View::SettingsTarget { device, cursor } = &mut target {
                *cursor = device_cursor(device.section(), &self.pages.permits[&role].wire);
            }
            return self.open_management(ManagementKind::Settings, None, Some(target));
        }
        if self.window_for(Role::Home).is_none() {
            self.inform("设置窗口尚未就绪，请稍后重试");
            return Ok(());
        }

        self.pages.permits.remove(&role);
        self.pages.retire_device(role);
        self.go("home")?;
        // Requesting focus cancels earlier handoffs and advances the epoch.
        self.pages.sidebar_settings = Some((self.focus.epoch, destination));
        Ok(())
    }

    pub(crate) fn enter_sidebar_settings(&mut self) -> Result<bool> {
        let epoch = self.focus.epoch;
        if !self.focus.valid(epoch, Role::Home) {
            return Ok(false);
        }
        let Some(destination) = self.pages.take_sidebar_settings(epoch) else {
            return Ok(false);
        };
        if destination.game().is_some_and(|id| self.game(id).is_err()) {
            self.inform("游戏已不可用，请重新选择");
            return Ok(false);
        }

        self.ui.emit(
            Role::Home,
            Event::HomeTab(if destination.game().is_some() {
                HomeTab::Library
            } else {
                HomeTab::System
            }),
        );
        // Preserve open editors and their outstanding requests across a handoff.
        let retained = self.file_requests.pending_for(Role::Home)
            || self.pages.stacks.get(&Role::Home).is_some_and(|stack| {
                stack.iter().any(|view| {
                    matches!(
                        view,
                        View::Repair(_)
                            | View::Saves(_)
                            | View::LibraryTransfer(_)
                            | View::SteamList
                    )
                })
            });
        if !retained {
            self.clear(Role::Home)?;
        }
        let Some((parent, target)) = destination.legacy_views() else {
            return Ok(false);
        };
        if let Some(parent) = parent.filter(|_| !retained) {
            self.pages.stacks.insert(Role::Home, vec![parent]);
        }
        if self.push(Role::Home, target).is_err() {
            if !retained {
                self.clear(Role::Home)?;
            }
            self.inform("无法打开设置，请稍后重试");
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
                    .action()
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
            ("wifi", "device.wifi.network.ap", "device.wifi.connect", "device.wifi.saved.profile"),
            ("bluetooth", "device.bt.device.pad", "device.bt.pair", "device.bt.connect"),
        ] {
            let view = View::Device(section.into());
            let mut menu = Page::new(format!("{row}.actions"), "").style(Style::Menu).fields([
                Field::new(create, "new").action().value("old"),
                Field::new(connect, "known").action(),
            ]);
            project(&view, &mut menu);
            assert!(menu.field(create).is_none());
            assert!(menu.fields[0].value.is_empty());
            assert!(menu.accepts(menu.revision, "sidebar.settings.open.0", ""));
            assert!(!menu.accepts(menu.revision, "sidebar.settings.open.0", "old"));
            assert!(menu.accepts(menu.revision, connect, ""));
            assert_eq!(device_cursor(section, &menu).as_deref(), Some(row));
        }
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
    fn settings_handoff_is_one_shot_and_accepts_only_its_focus_generation() {
        let mut pages = Pages::default();
        let display = || Destination::Layout(None);
        pages.sidebar_settings = Some((10, display()));
        assert_eq!(pages.take_sidebar_settings(11), None);
        assert_eq!(pages.take_sidebar_settings(10), None);
        pages.sidebar_settings = Some((12, display()));
        pages.cancel_sidebar_settings();
        assert_eq!(pages.take_sidebar_settings(12), None);
        pages.sidebar_settings = Some((13, display()));
        assert_eq!(
            pages.take_sidebar_settings(13).unwrap().legacy_views(),
            Some((None, View::Layout(None)))
        );
        assert_eq!(pages.take_sidebar_settings(13), None);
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
