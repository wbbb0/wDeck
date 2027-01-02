//! One projection for the settings page, an expanded card and the standalone sheet.
use super::*;
use crate::remote_input::{Command as Remote, Panel};

const SAFETY: &str = "同网设备可直接连接并先占用。明文可被读取或篡改，请勿输入重要密码。";

fn remote_dock(model: &Panel, title: &str) -> Field {
    hud::dock_field("remote.dock", title, model.dock).keep_edit()
}

fn page(model: &Panel, card: bool, popup: bool) -> Page {
    let mut p = Page::new("remote.input", "远程输入");
    p.revision = model.generation;
    if !card {
        p.push(Field::new("remote.enable", "远程输入").toggle(model.enabled));
    }
    let title = if !model.note.is_empty() {
        model.note.as_str()
    } else if model.connected {
        "已连接"
    } else if !model.url.is_empty() {
        "扫码连接"
    } else if model.busy {
        "正在启动…"
    } else {
        "仅在可信网络使用"
    };
    p.push(
        Field::new("remote.address", title)
            .glyph("access-code")
            .value(model.url.as_str())
            .note(SAFETY)
            .readonly(),
    );
    if model.enabled {
        if !model.networks.is_empty() {
            let selected = model.selected.filter(|i| *i < model.networks.len());
            let mut options = Vec::new();
            if selected.is_none() {
                options.push(("choose".into(), "请选择网络".to_owned()));
            }
            options.extend(
                model
                    .networks
                    .iter()
                    .enumerate()
                    .map(|(i, label)| (format!("{}-{i}", model.generation), label.clone())),
            );
            p.push(
                Field::new("remote.network", "网络")
                    .choice_with_values(options, selected.unwrap_or(0))
                    .keep_edit()
                    .off(model.busy),
            );
        }
        p.push(
            Field::new("remote.refresh", "重新检测网络")
                .action()
                .off(model.busy),
        );
    }
    p.push(
        Field::new("remote.speed", "指针速度")
            .choice(["慢", "标准", "快"], usize::from(model.speed))
            .default_value(1)
            .keep_edit(),
    );
    p.push(remote_dock(model, "停靠位置"));
    if popup && model.enabled {
        p.push(
            Field::new("remote.close", "关闭")
                .action()
                .footer(Nav::Y, Emphasis::Normal),
        );
    }
    p
}

impl Core {
    pub(crate) fn present_remote_input(&mut self) -> Result<()> {
        if self.focus.valid(self.focus.epoch, Role::Shell) {
            if self.pages.view_ref(Role::Shell) == Some(&View::RemoteInput) {
                return self.render_page(Role::Shell);
            }
            if self
                .pages
                .permits
                .get(&Role::Shell)
                .is_some_and(|p| p.wire.dialog())
            {
                return Ok(());
            }
            return self.open_shelf(Some(Reader::RemoteInput));
        }
        if self.focus.valid(self.focus.epoch, Role::Switcher) {
            self.switcher_sidebar(true)?;
            self.pages.pending_reader = Some((self.focus.epoch, Reader::RemoteInput));
            return Ok(());
        }
        self.open_reader(Reader::RemoteInput)
    }

    pub(crate) fn remote_panel_visible(&self) -> bool {
        self.focus
            .displayed_page()
            .and_then(|p| p.role)
            .is_some_and(|role| {
                matches!(role, SETTINGS | Role::Shell)
                    && self.pages.view_ref(role) == Some(&View::RemoteInput)
                    && self
                        .pages
                        .permits
                        .get(&role)
                        .is_some_and(|p| p.view == View::RemoteInput)
            })
    }

    pub(super) fn remote_page(&self, role: Role) -> Page {
        let shell = role == Role::Shell;
        let popup = shell && self.pages.reader_root();
        page(self.remote_panel(), shell && !popup, popup)
    }

    pub(super) fn floating_page(&self) -> Page {
        Page::new("floating", "悬浮窗").fields([
            hud::dock_field("hud.dock", "性能浮层", self.control.hud.dock),
            remote_dock(self.remote_panel(), "远程输入"),
        ])
    }

    pub(super) fn set_remote_enabled(&mut self, on: bool) -> Result<()> {
        if on && self.pages.view_ref(Role::Shell) == Some(&View::Shelf(ShelfTab::Controls)) {
            self.inform(SAFETY);
        }
        self.remote_command(Remote::Enable(on))
    }

    pub(super) fn remote_field(&mut self, generation: u64, key: &str, value: &str) -> Result<()> {
        let model = self.remote_panel();
        let cmd = match key {
            "hud.dock" => return self.hud_appearance(key, value),
            "remote.enable" => Remote::Enable(value == "true"),
            "remote.close" => Remote::Enable(false),
            "remote.speed" => Remote::Speed(value.parse()?),
            "remote.dock" => {
                let Some(dock) = hud::parse_dock(value)? else {
                    return Ok(());
                };
                Remote::Dock(dock)
            }
            "remote.refresh" if model.enabled && !model.busy => Remote::Refresh,
            "remote.network" if model.enabled && !model.busy && generation == model.generation => {
                let Some(index) = value
                    .strip_prefix(&format!("{generation}-"))
                    .and_then(|i| i.parse::<usize>().ok())
                else {
                    return Ok(());
                };
                if index >= model.networks.len() {
                    return Ok(());
                }
                Remote::Network(generation, index)
            }
            _ => return Ok(()),
        };
        self.remote_command(cmd)
    }

    pub(crate) fn remote_waiting(&mut self, revision: u64, waiting: bool) {
        if !waiting {
            self.pages.remote_waiting = None;
            self.revoke_remote_wait();
        } else if self.remote_wait_valid(revision) {
            self.pages.remote_waiting = Some((self.focus.epoch, revision));
        }
    }

    fn remote_wait_valid(&self, revision: u64) -> bool {
        self.focus.confirmed
            && self.focus.phase == crate::focus::Phase::Idle
            && !self.focus.nested_sidebar()
            && self.accepts_page_reply(Role::Shell, self.focus.epoch)
            && self.pages.view_ref(Role::Shell) == Some(&View::RemoteInput)
            && self.pages.permits.get(&Role::Shell).is_some_and(|p| {
                p.view == View::RemoteInput
                    && p.wire.revision == revision
                    && p.wire
                        .connection_code()
                        .is_some_and(|f| !f.value.is_empty() && f.value == self.remote_panel().url)
            })
    }

    pub(crate) fn refresh_remote_panel(&mut self, first_connection: bool) -> Result<()> {
        if first_connection
            && self
                .pages
                .remote_waiting
                .take()
                .is_some_and(|(epoch, revision)| {
                    epoch == self.focus.epoch
                        && self.remote_panel().connected
                        && self.remote_wait_valid(revision)
                })
        {
            return self.return_from_layer();
        }
        if matches!(
            self.pages.view_ref(SETTINGS),
            Some(View::RemoteInput | View::Floating)
        ) && self.pages.pending_settings.is_none()
            && self.pages.settings_back.is_none()
        {
            self.render_page(SETTINGS)?;
        }
        if self
            .focus
            .displayed_page()
            .is_some_and(|p| p.role == Some(Role::Shell))
            && matches!(
                self.pages.view_ref(Role::Shell),
                Some(View::RemoteInput | View::Shelf(ShelfTab::Controls))
            )
        {
            self.render_page(Role::Shell)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wdeck_protocol::{Control, SettingsMove, SettingsNavigation, SettingsRoute};

    #[test]
    #[ignore = "requires isolated X11 and built Home"]
    fn sidebar_actor_remote_navigation_respects_card_and_popup_ownership() -> Result<()> {
        use crate::focus::{Layer, Scene, Target};
        ensure!(enabled("WD_ISOLATED"), "isolated checks only");
        remote_controls_share_settings_and_do_not_claim_old_networks()?;
        let temp = tempfile::tempdir()?;
        let (tx, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(fixture_paths(temp.path())?, false, tx, updates)?;
        let shell = Role::Shell;
        core.focus.current = Some(Scene {
            base: Target::ui(Role::Home, 1, "home".into()),
            layer: Some(Layer::new(shell, 2, false)),
        });
        core.focus.confirmed = true;
        core.pages.shelf = ShelfTab::Controls;
        core.open_shelf(None)?;
        let grid = core.pages.permits[&shell].wire.revision;
        core.quick_details(shell, grid, "quick.remote")?;
        assert!(core.remote_panel_visible());
        assert!(!core.pages.reader_root());
        let detail = &core.pages.permits[&shell].wire;
        assert_eq!(detail.fields[0].key, "quick.remote");
        assert!(!detail.floating_reader());
        assert_eq!(detail.style, Style::ControlDetail);
        let revision = detail.revision;
        core.remote_waiting(revision, true);
        assert!(core.pages.remote_waiting.is_none());
        core.back(shell)?;
        assert!(!core.remote_panel_visible());
        core.quick_details(shell, grid, "quick.remote")?;
        assert!(!core.remote_panel_visible());
        core.present_remote_input()?;
        assert!(core.remote_panel_visible());
        assert!(core.pages.reader_root());
        assert!(core.pages.permits[&shell].wire.floating_reader());
        Ok(())
    }

    #[test]
    fn remote_controls_share_settings_and_do_not_claim_old_networks() -> Result<()> {
        let mut model = Panel {
            generation: 45,
            speed: 1,
            ..Default::default()
        };
        let off = page(&model, false, false);
        assert!(off.accepts(45, "remote.enable", "true"));
        assert!(off.field("remote.network").is_none());
        assert!(off.field("remote.refresh").is_none());
        model.enabled = true;
        model.networks = vec!["Wi-Fi".into(), "有线网络".into()];
        let selection = page(&model, true, false);
        assert!(selection.accepts(45, "remote.network", "45-0"));
        assert!(selection.accepts(45, "remote.network", "45-1"));
        assert!(!selection.accepts(44, "remote.network", "45-1"));
        assert!(!selection.accepts(45, "remote.network", "45-2"));
        model.busy = true;
        assert!(!page(&model, false, false).accepts(45, "remote.network", "45-0"));
        assert!(page(&model, false, true).accepts(45, "remote.close", ""));
        model.busy = false;
        model.url = "http://192.0.2.1:8081/".into();
        model.note = "等待连接".into();
        model.selected = Some(0);
        let mut settings = page(&model, false, false);
        settings.settings_navigation = Some(SettingsNavigation {
            route: SettingsRoute::RemoteInput,
            movement: SettingsMove::Open,
        });
        let mut popup = page(&model, false, true);
        popup.id = format!("popup.{}", popup.id);
        assert!(popup.floating_reader());
        let mut card = page(&model, true, false);
        card.style = Style::ControlDetail;
        let header = system::Setting::RemoteInput
            .field_as("quick.remote")
            .details("remote.input")
            .toggle(true)
            .value("已开启")
            .span(1);
        card.fields.insert(0, header.clone());
        assert!(card.field("remote.enable").is_none());
        for key in [
            "remote.speed",
            "remote.dock",
            "remote.network",
            "remote.address",
        ] {
            assert_eq!(settings.field(key), card.field(key));
            assert_eq!(settings.field(key), popup.field(key));
        }
        assert!(matches!(
            card.field("remote.speed").unwrap().control,
            Control::Choice { index: 1, .. }
        ));
        assert!(card.field("remote.address").unwrap().access_code());
        assert!(!card.accepts(45, "remote.address", ""));
        if let Some(path) = std::env::var_os("WD_REMOTE_PANEL_FIXTURE") {
            let grid = Page::new("rail.controls", "控制中心")
                .style(Style::ControlCenter)
                .fields([header]);
            std::fs::write(
                path,
                serde_json::to_vec(&serde_json::json!({
                    "grid":grid,"settings":settings,"popup":popup,"detail":card,"off":off,
                }))?,
            )?;
        }
        Ok(())
    }
}
