//! The expanded control is still a scoped device page. Only its first row
//! belongs to the control center. Menu, confirmation and worker ownership
//! stay with their original services.
use super::{
    system::{QuickControl, Setting},
    *,
};

impl QuickControl {
    pub(super) fn detail_view(self) -> Option<View> {
        if self.setting == Setting::Hud {
            Some(View::QuickHud)
        } else if self.setting == Setting::RemoteInput {
            Some(View::RemoteInput)
        } else {
            self.device_section().map(|id| View::Device(id.into()))
        }
    }
}

impl Pages {
    pub(super) fn expanded_control(&self) -> Option<QuickControl> {
        let [View::Shelf(ShelfTab::Controls), view] = self.stacks.get(&Role::Shell)?.as_slice()
        else {
            return None;
        };
        QuickControl::ALL.into_iter().find(|card| match view {
            View::QuickHud => card.setting == Setting::Hud,
            View::RemoteInput => card.setting == Setting::RemoteInput,
            View::Device(section) => card.device_section() == Some(section.as_str()),
            _ => false,
        })
    }
}

fn project_card(page: &mut Page, setting: Setting, header: Field, single_adapter: Option<&str>) {
    if page.dialog() {
        return;
    }
    // A refreshed wire page may already contain this presentation. Never
    // expose a second power/mute command for the same target.
    page.fields.retain(|f| {
        f.key != header.key
            && match setting {
                Setting::Wifi => f.key != "device.wifi.power",
                Setting::Mute => f.key != setting.key(),
                Setting::Bluetooth => single_adapter
                    .is_none_or(|id| f.key.strip_prefix("device.bt.power.") != Some(id)),
                _ => true,
            }
    });
    if page.id == "busy" && page.error.is_empty() {
        page.note.clone_from(&page.title);
    }
    page.style = Style::ControlDetail;
    page.fields.insert(0, header);
}

impl Core {
    fn control_header(&self, card: QuickControl) -> Field {
        self.quick_card(card)
            .unavailable_if(self.pages.scope(Role::Shell).is_none(), "暂不可用")
            .unavailable_if(
                self.pages.device.contains_key(&Role::Shell),
                "正在读取设备…",
            )
    }

    pub(super) fn project_control(&self, page: &mut Page) {
        if let Some(card) = self.pages.expanded_control() {
            project_card(
                page,
                card.setting,
                self.control_header(card),
                self.control.snapshot.bluetooth_switch.as_deref(),
            );
        }
    }

    pub(super) fn hud_control_page(&self) -> Page {
        Page::new("controls.hud", Setting::Hud.label())
            .fields(hud::appearance_fields(&self.control.hud))
    }

    // Repaint the header from the shared state without restarting a scan,
    // renewing the backend permit or replacing the device menu.
    pub(super) fn refresh_control_header(&mut self) {
        let role = Role::Shell;
        let Some(card) = self.pages.expanded_control() else {
            return;
        };
        let Some(p) = self.pages.permits.get(&role) else {
            return;
        };
        if p.wire.style != Style::ControlDetail
            || p.wire.fields.first() == Some(&self.control_header(card))
        {
            return;
        }
        let mut page = p.wire.clone();
        page.revision = p.original;
        self.present(role, p.view.clone(), page);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wdeck_protocol::{HudDock, HudLayout};

    #[test]
    fn only_an_expanded_card_projects_a_header_and_its_menu_keeps_the_original_owner() {
        let mut pages = Pages::default();
        let wifi = QuickControl::for_key("quick.wifi").unwrap();
        let section = wifi.detail_view().unwrap();
        pages.stacks.insert(Role::Shell, vec![section.clone()]);
        assert_eq!(pages.expanded_control(), None);
        pages
            .stacks
            .insert(Role::Shell, vec![View::Shelf(ShelfTab::Controls), section]);
        assert_eq!(pages.expanded_control(), Some(wifi));
        let header = Field::new("quick.wifi", "Wi-Fi")
            .toggle(true)
            .details("wifi");
        let mut page = Page::new("device.network", "Wi-Fi").fields([
            Field::new("device.wifi.power", "Wi-Fi").toggle(true),
            Field::new("device.wifi.scan", "扫描").action(),
        ]);
        for _ in 0..2 {
            project_card(&mut page, wifi.setting, header.clone(), None);
            assert_eq!(page.style, Style::ControlDetail);
            assert_eq!(page.fields.len(), 2);
            assert_eq!(page.fields[0], header);
            assert!(page.field("device.wifi.power").is_none());
            assert!(page.field("device.wifi.scan").is_some());
        }
        let mut menu = Page::new("device.wifi.network.ap.actions", "网络").style(Style::Menu);
        let original = menu.clone();
        project_card(&mut menu, wifi.setting, header, None);
        assert_eq!(menu, original);
        pages.stacks.get_mut(&Role::Shell).unwrap().pop();
        assert_eq!(pages.expanded_control(), None);
    }

    #[test]
    fn one_audio_mute_and_each_distinct_adapter_remain_reachable() {
        let mut audio = Page::new("device.audio", "声音").fields([
            Field::new("device.audio.output.mute", "输出静音").toggle(true),
            Field::new("device.audio.input.mute", "输入静音").toggle(false),
            Field::new("device.audio.output.volume", "音量").range(0, 100, 5, 50),
        ]);
        project_card(
            &mut audio,
            Setting::Mute,
            Field::new("quick.mute", "静音").toggle(true),
            None,
        );
        assert!(audio.field("device.audio.output.mute").is_none());
        assert!(audio.field("device.audio.input.mute").is_some());
        assert!(audio.field("device.audio.output.volume").is_some());

        let mut devices = Page::new("device.bluetooth", "蓝牙").fields([
            Field::new("device.bt.power.one", "蓝牙").toggle(true),
            Field::new("device.bt.power.two", "蓝牙").toggle(false),
        ]);
        let header = Field::new("quick.bluetooth", "蓝牙");
        project_card(&mut devices, Setting::Bluetooth, header.clone(), None);
        assert_eq!(devices.fields.len(), 3);
        project_card(
            &mut devices,
            Setting::Bluetooth,
            header.clone(),
            Some("gone"),
        );
        assert!(devices.field("device.bt.power.one").is_some());
        assert!(devices.field("device.bt.power.two").is_some());
        project_card(&mut devices, Setting::Bluetooth, header, Some("one"));
        assert!(devices.field("device.bt.power.one").is_none());
        assert!(devices.field("device.bt.power.two").is_some());
    }

    #[test]
    #[ignore = "requires isolated X11 and built Home"]
    fn sidebar_actor_expands_only_live_cards_and_preselects_a_layout_while_off() -> Result<()> {
        use crate::focus::{Layer, Scene, Target};

        ensure!(enabled("WD_ISOLATED"), "isolated checks only");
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
        core.control.snapshot.wifi = Some(true);
        core.control.snapshot.bluetooth = Some(false);
        core.open_shelf(None)?;
        let first = core.pages.permits[&shell].wire.revision;
        core.quick_details(shell, first, "quiet")?;
        core.quick_details(shell, first, "brightness")?;
        core.quick_details(shell, first + 1, "quick.hud")?;
        assert_eq!(core.pages.expanded_control(), None);

        core.quick_details(shell, first, "quick.hud")?;
        let detail = &core.pages.permits[&shell].wire;
        assert_eq!(detail.style, Style::ControlDetail);
        assert_eq!(detail.fields[0].key, "quick.hud");
        assert_eq!(detail.fields.len(), 4);
        let settings = hud::settings_page(&core.control.hud);
        for quick in &detail.fields[1..] {
            let field = settings.field(&quick.key).unwrap();
            assert_eq!(quick.control, field.control);
            assert_eq!(quick.default_value, field.default_value);
        }
        let revision = detail.revision;
        assert!(!core.hud_enabled());
        core.field(shell, first, "quick.hud", "true".into())?;
        for (key, value) in [
            ("hud.layout.2", ""),
            ("hud.layout", "3"),
            ("hud.dock", "4"),
            ("hud.transparency", "101"),
            ("hud.transparency", "71"),
            ("hud.transparency", "-1"),
            ("hud.editor", ""),
        ] {
            core.field(shell, revision, key, value.into())?;
        }
        assert_eq!(core.control.hud, HudConfig::default());
        core.field(shell, revision, "hud.layout", "2".into())?;
        assert!(!core.hud_enabled());
        assert_eq!(core.hud_layout(), HudLayout::Vertical);
        let updated = &core.pages.permits[&shell].wire;
        assert!(matches!(
            updated.field("hud.layout").unwrap().control,
            Control::Choice { index: 2, .. }
        ));
        core.field(shell, updated.revision, "hud.dock", "3".into())?;
        let moved = &core.pages.permits[&shell].wire;
        let generation = moved.field("hud.transparency").unwrap().control_generation;
        core.adjust_range(
            shell,
            moved.revision,
            generation,
            "hud.transparency",
            "70".into(),
        )?;
        assert_eq!(core.control.hud.dock, HudDock::BottomRight);
        assert_eq!(core.control.hud.transparency, 70);
        assert!(!core.hud_enabled());
        assert_eq!(hud::load(&core.db)?, core.control.hud);
        let latest = core.pages.permits[&shell].wire.revision;
        core.field(shell, revision, "hud.layout", "1".into())?;
        assert_eq!(core.hud_layout(), HudLayout::Vertical);
        core.device_surface(None)?;
        core.field(shell, latest, "hud.layout", "1".into())?;
        core.device_surface(Some(shell))?;
        assert_eq!(core.hud_layout(), HudLayout::Vertical);
        assert_ne!(core.pages.permits[&shell].wire.revision, latest);
        core.back(shell)?;
        assert_eq!(
            core.pages.view(shell),
            Some(View::Shelf(ShelfTab::Controls))
        );
        core.quick_details(shell, first, "quick.hud")?;
        assert_eq!(core.pages.expanded_control(), None);

        let controls = &core.pages.permits[&shell].wire;
        for key in ["quick.wifi", "quick.bluetooth", "quick.mute"] {
            let field = controls.field(key).unwrap();
            assert_eq!(field.control, Control::Read);
            assert!(!field.disabled && !field.details.is_empty());
            for value in ["", "true", "false"] {
                assert!(!controls.accepts(controls.revision, key, value));
            }
        }
        core.quick_details(shell, controls.revision, "quick.wifi")?;
        assert_eq!(core.pages.view(shell), Some(View::Device("wifi".into())));
        Ok(())
    }

    #[test]
    fn card_capabilities_are_not_inferred_from_toggle_state() {
        let mut settings = HashSet::new();
        for card in QuickControl::ALL {
            assert_eq!(QuickControl::for_key(card.key), Some(card));
            assert!(settings.insert(card.setting));
            assert_eq!(card.detail_view().is_some(), !card.details().is_empty());
        }
        let view = |key| QuickControl::for_key(key).unwrap().detail_view();
        assert_eq!(view("quick.hud"), Some(View::QuickHud));
        assert_eq!(view("quick.mute"), Some(View::Device("audio".into())));
        assert_eq!(view("quick.auto_keyboard"), None);
        assert_eq!(QuickControl::for_key("quick.keyboard"), None);
    }
}
