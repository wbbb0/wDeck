use super::{system::QuickControl, *};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use wdeck_protocol::ListDrop;

const PREFERENCE: &str = "quick_layout";
const CARD_PREFIX: &str = "layout.card.";
const RESTORE: &str = "layout.restore";
fn card_key(card: QuickControl) -> String {
    format!("{CARD_PREFIX}{}", card.key)
}

fn parse_card(key: &str) -> Option<QuickControl> {
    key.strip_prefix(CARD_PREFIX)
        .and_then(QuickControl::for_key)
}

#[derive(Deserialize, Serialize)]
struct SavedCard {
    id: String,
    visible: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct QuickLayout {
    cards: Vec<(QuickControl, bool)>,
}

impl Default for QuickLayout {
    fn default() -> Self {
        Self::from_saved(Vec::new())
    }
}

impl QuickLayout {
    fn from_saved(saved: Vec<SavedCard>) -> Self {
        let mut seen = HashSet::new();
        let enabled: Vec<_> = saved
            .into_iter()
            .filter_map(|card| QuickControl::for_key(&card.id).map(|id| (id, card.visible)))
            .chain(QuickControl::ALL.map(|id| (id, true)))
            .filter(|(id, _)| seen.insert(*id))
            .filter_map(|(id, visible)| visible.then_some(id))
            .collect();
        Self {
            cards: catalog(&enabled, &QuickControl::ALL).collect(),
        }
    }

    pub(crate) fn load(db: &Connection) -> Result<Self> {
        match db::preference(db, PREFERENCE) {
            Ok(saved) => Ok(Self::from_saved(saved.unwrap_or_default())),
            Err(error) if error.is::<serde_json::Error>() => {
                eprintln!("wDeck could not read saved control center layout: {error}");
                Ok(Self::default())
            }
            Err(error) => Err(error),
        }
    }

    fn save(&self, db: &Connection) -> Result<()> {
        let saved: Vec<_> = self
            .cards
            .iter()
            .map(|(card, visible)| SavedCard {
                id: card.key.to_owned(),
                visible: *visible,
            })
            .collect();
        db::set(db, PREFERENCE, &saved)
    }

    pub(super) fn visible(&self) -> impl Iterator<Item = QuickControl> + '_ {
        self.cards
            .iter()
            .filter_map(|(id, visible)| visible.then_some(*id))
    }

    pub(super) fn page(&self, debug_dark: bool) -> Page {
        let supported = |card: &QuickControl| card.supported(debug_dark);
        let mut page = Page::new("controls.layout", "控制中心布局").catalog_list(
            self.visible().filter(supported).count(),
            QuickControl::ALL
                .into_iter()
                .filter(supported)
                .map(card_key)
                .collect(),
        );
        for &(card, _) in self.cards.iter().filter(|(id, _)| supported(id)) {
            page.push(card.setting.field_as(card_key(card)).action());
        }
        page.push(
            Field::new(RESTORE, "恢复默认布局")
                .action()
                .off(*self == Self::default())
                .footer(Nav::Y, Emphasis::Normal),
        );
        page
    }

    fn edit(&mut self, key: &str, value: &str) {
        if key == RESTORE && value.is_empty() {
            *self = Self::default();
            return;
        }
        let Some(card) = parse_card(key) else { return };
        let mut visible: Vec<_> = self.visible().collect();
        edit_catalog(&mut visible, card, value, parse_card);
        self.cards = catalog(&visible, &QuickControl::ALL).collect();
    }
}

// Both editors keep a user-ordered prefix and a catalog-ordered hidden column.
pub(super) fn catalog<'a, T: Copy + Eq>(
    enabled: &'a [T],
    all: &'a [T],
) -> impl Iterator<Item = (T, bool)> + 'a {
    enabled.iter().map(|&id| (id, true)).chain(
        all.iter()
            .filter(move |id| !enabled.contains(id))
            .map(|&id| (id, false)),
    )
}

pub(super) fn edit_catalog<T: Copy + Eq>(
    enabled: &mut Vec<T>,
    item: T,
    value: &str,
    parse: fn(&str) -> Option<T>,
) {
    let origin = enabled.iter().position(|&id| id == item);
    let target = if value.is_empty() {
        if origin.is_some() {
            ListDrop::Disable
        } else {
            ListDrop::End
        }
    } else if let Some(drop) = ListDrop::parse(value) {
        drop
    } else {
        return;
    };
    let next = match target {
        ListDrop::Disable => {
            if let Some(index) = origin {
                enabled.remove(index);
            }
            return;
        }
        ListDrop::End => enabled.len(),
        ListDrop::Before(key) => {
            let Some(other) = parse(key).filter(|&id| id != item) else {
                return;
            };
            let Some(index) = enabled.iter().position(|&id| id == other) else {
                return;
            };
            index
        }
    };
    if let Some(index) = origin {
        enabled.remove(index);
    }
    enabled.insert(next - usize::from(origin.is_some_and(|i| i < next)), item);
}

impl Core {
    pub(super) fn quick_layout_field(&mut self, role: Role, key: &str, value: &str) -> Result<()> {
        let mut next = self.control.quick_layout.clone();
        if next
            .page(self.control.debug_dark.supported())
            .accepts(0, key, value)
        {
            next.edit(key, value);
        }
        if next != self.control.quick_layout {
            if let Err(error) = next.save(&self.db) {
                eprintln!("wDeck could not save control center layout: {error}");
                self.inform("无法保存控制中心布局");
                self.replay(role);
                return Ok(());
            }
            self.control.quick_layout = next;
            return self.render_page(role);
        }
        self.replay(role);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pages::system::Setting;

    #[test]
    fn stored_ids_keep_first_occurrence_and_new_cards_use_defaults() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db::configure(&db)?;
        assert_eq!(QuickLayout::load(&db)?, QuickLayout::default());
        db::set(
            &db,
            PREFERENCE,
            &serde_json::json!([
                {"id": "quick.mute", "visible": false},
                {"id": "brightness", "visible": false},
                {"id": "quick.mute", "visible": true},
                {"id": "reduced", "visible": true},
                {"id": "removed", "visible": true}
            ]),
        )?;
        let layout = QuickLayout::load(&db)?;
        assert_eq!(
            layout.cards.last().map(|(card, on)| (card.setting, *on)),
            Some((Setting::Mute, false))
        );
        assert_eq!(
            layout
                .visible()
                .map(|card| card.setting)
                .collect::<Vec<_>>(),
            [
                Setting::Reduced,
                Setting::Wifi,
                Setting::Bluetooth,
                Setting::Quiet,
                Setting::Light,
                Setting::AutoKeyboard,
                Setting::DebugDark,
                Setting::Hud,
                Setting::RemoteInput,
            ]
        );
        db::set(&db, PREFERENCE, &"malformed preference")?;
        assert_eq!(QuickLayout::load(&db)?, QuickLayout::default());
        Ok(())
    }

    #[test]
    fn retired_keyboard_card_preserves_saved_order_and_visibility() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db::configure(&db)?;
        let mut expected = QuickLayout::default();
        expected.edit("layout.card.quick.hud", "before:layout.card.quick.wifi");
        expected.edit("layout.card.quick.auto_keyboard", "disable");
        for visible in [true, false] {
            db::set(
                &db,
                PREFERENCE,
                &serde_json::json!([
                    {"id": "quick.hud", "visible": true},
                    {"id": "quick.keyboard", "visible": visible},
                    {"id": "quick.wifi", "visible": true},
                    {"id": "quick.auto_keyboard", "visible": false}
                ]),
            )?;
            let layout = QuickLayout::load(&db)?;
            assert_eq!(layout, expected);
            let page = layout.page(true);
            assert!(page.field("layout.card.quick.keyboard").is_none());
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires isolated X11 and built Home"]
    fn sidebar_actor_hidden_cards_leave_settings_live_and_share_keyboard_state() -> Result<()> {
        use crate::focus::{Layer, Scene, Target};

        ensure!(enabled("WD_ISOLATED"), "isolated checks only");
        let temp = tempfile::tempdir()?;
        let (tx, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(fixture_paths(temp.path())?, false, tx, updates)?;
        let revision = |core: &Core, role| core.pages.permits[&role].wire.revision;
        let apply = |core: &mut Core, key: &str, value: &str| {
            core.field(SETTINGS, revision(core, SETTINGS), key, value.into())
        };
        let appearance = View::System(SettingsCategory::Appearance);
        core.navigate_settings(appearance.clone(), SettingsMove::Open)?;
        apply(&mut core, "quick_layout", "")?;
        let layout = core.pages.permits[&SETTINGS].wire.clone();
        for card in QuickControl::ALL {
            let key = card_key(card);
            if layout.field(&key).is_some() {
                apply(&mut core, &key, "")?;
            }
        }
        let hidden = core.quick_page();
        assert!(QuickControl::ALL
            .iter()
            .all(|c| hidden.field(c.key).is_none()));
        assert_eq!(QuickLayout::load(&core.db)?, core.control.quick_layout);

        core.navigate_settings(appearance, SettingsMove::Open)?;
        let page = &core.pages.permits[&SETTINGS].wire;
        for key in ["quiet", "reduced"] {
            assert!(page.accepts(page.revision, key, "true"));
        }
        apply(&mut core, "theme", "")?;
        let page = &core.pages.permits[&SETTINGS].wire;
        for value in ["light", "dark"] {
            assert!(page.accepts(page.revision, "mode", value));
        }
        assert!(page.accepts(page.revision, "tint:15", ""));
        core.navigate_settings(View::System(SettingsCategory::Network), SettingsMove::Open)?;
        let page = &core.pages.permits[&SETTINGS].wire;
        for key in ["wifi", "bluetooth"] {
            assert!(page.accepts(page.revision, key, ""));
        }
        core.settings_category(SETTINGS, SettingsCategory::Display)?;
        let ticket = core.pages.device[&SETTINGS];
        core.device_page(SETTINGS, ticket, Err("读取失败".into()), None, false)?;
        apply(&mut core, "hud", "")?;
        let page = &core.pages.permits[&SETTINGS].wire;
        assert!(page.accepts(page.revision, "hud.enabled", "true"));

        let input = View::System(SettingsCategory::Input);
        core.navigate_settings(input.clone(), SettingsMove::Open)?;
        let before = core.control.keyboard.auto;
        let stale = revision(&core, SETTINGS);
        apply(&mut core, "keyboard.auto", &(!before).to_string())?;
        core.field(SETTINGS, stale, "keyboard.auto", before.to_string())?;
        apply(&mut core, "keyboard.auto", "invalid")?;
        apply(&mut core, "quick.auto_keyboard", &before.to_string())?;
        assert_eq!(core.control.keyboard.auto, !before);
        assert_eq!(
            db::preference::<bool>(&core.db, "auto_keyboard")?,
            Some(!before)
        );

        core.settings_category(SETTINGS, SettingsCategory::Appearance)?;
        apply(&mut core, "quick_layout", "")?;
        apply(&mut core, "layout.card.quick.auto_keyboard", "")?;
        core.navigate_settings(input, SettingsMove::Open)?;
        let old_input = revision(&core, SETTINGS);
        let shell = Role::Shell;
        core.focus.current = Some(Scene {
            base: Target::ui(SETTINGS, 1, SETTINGS.task().into()),
            layer: Some(Layer::new(shell, 2, false)),
        });
        core.focus.confirmed = true;
        core.pages.shelf = ShelfTab::Controls;
        core.open_shelf(None)?;
        let toggle = |core: &Core, role, key: &str, on| {
            let page = &core.pages.permits[&role].wire;
            assert_eq!(page.field(key).unwrap().control, Control::Toggle(on));
        };
        let card = "quick.auto_keyboard";
        toggle(&core, shell, card, !before);
        let old_card = revision(&core, shell);
        core.field(shell, old_card, card, before.to_string())?;
        core.field(shell, old_card, card, (!before).to_string())?;
        core.field(
            shell,
            revision(&core, shell),
            "keyboard.auto",
            (!before).to_string(),
        )?;
        core.field(SETTINGS, old_input, "keyboard.auto", (!before).to_string())?;
        toggle(&core, shell, card, before);
        toggle(&core, SETTINGS, "keyboard.auto", before);
        assert_eq!(
            db::preference::<bool>(&core.db, "auto_keyboard")?,
            Some(before)
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires isolated X11 and built Home"]
    fn sidebar_actor_developer_can_disable_hidden_dark_mode_without_a_helper() -> Result<()> {
        use crate::workers::debug_dark;
        ensure!(enabled("WD_ISOLATED"), "isolated checks only");
        let temp = tempfile::tempdir()?;
        let (tx, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(fixture_paths(temp.path())?, false, tx, updates)?;
        let dev = SettingsCategory::Developer;
        assert!(core.system_page(dev)?.field(debug_dark::SETTING).is_none());
        core.managed = true;
        core.control.debug_dark = debug_dark::State::missing_helper();
        db::set(&core.db, "debug_dark_on_usb", &true)?;
        let card = "sidebar.debug-dark";
        assert_eq!(
            core.quick_page().field(card).unwrap().control,
            Control::Toggle(true)
        );
        core.control
            .quick_layout
            .edit("layout.card.sidebar.debug-dark", "");
        assert!(core.quick_page().field(card).is_none());
        core.navigate_settings(View::System(dev), SettingsMove::Open)?;
        let page = &core.pages.permits[&SETTINGS].wire;
        let rev = page.revision;
        assert!(page.accepts(rev, debug_dark::SETTING, "false"));
        assert!(!page.accepts(rev, card, "false"));
        core.field(SETTINGS, rev, debug_dark::SETTING, "false".into())?;
        let page = &core.pages.permits[&SETTINGS].wire;
        assert_ne!(page.revision, rev);
        assert!(!page.accepts(page.revision, debug_dark::SETTING, "true"));
        assert_eq!(
            db::preference::<bool>(&core.db, "debug_dark_on_usb")?,
            Some(false)
        );
        core.control
            .quick_layout
            .edit("layout.card.sidebar.debug-dark", "");
        assert_eq!(
            core.quick_page().field(card).unwrap().control,
            Control::Toggle(false)
        );
        Ok(())
    }

    #[test]
    fn edit_all_cards_then_reload_and_restore() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db::configure(&db)?;
        let mut layout = QuickLayout::default();
        for card in QuickControl::ALL.into_iter().rev() {
            layout.edit(&card_key(card), "");
        }
        assert_eq!(layout.visible().count(), 0);
        assert_eq!(layout.cards, QuickControl::ALL.map(|c| (c, false)));
        layout.save(&db)?;
        let mut layout = QuickLayout::load(&db)?;
        let page = layout.page(true);
        let debug = "layout.card.sidebar.debug-dark";
        assert!(page.field(debug).is_some());
        assert!(layout.page(false).field(debug).is_none());
        assert_eq!(page.fields.len(), QuickControl::ALL.len() + 1);
        assert!(page.field("brightness").is_none());
        assert!(page.field("volume").is_none());
        layout.edit("layout.card.reduced", "");
        layout.edit("layout.card.quick.wifi", "before:layout.card.reduced");
        layout.edit("layout.card.quick.mute", "end");
        layout.edit("layout.card.quick.wifi", "end");
        assert_eq!(
            layout
                .visible()
                .map(|card| card.setting)
                .collect::<Vec<_>>(),
            [Setting::Reduced, Setting::Mute, Setting::Wifi]
        );
        let previous = layout.clone();
        layout.edit("layout.card.reduced", "before:layout.card.quick.hud");
        assert_eq!(layout, previous);
        layout.edit("layout.card.quick.mute", "disable");
        assert_eq!(
            layout
                .visible()
                .map(|card| card.setting)
                .collect::<Vec<_>>(),
            [Setting::Reduced, Setting::Wifi]
        );
        layout.save(&db)?;
        assert_eq!(QuickLayout::load(&db)?, layout);
        layout.edit(RESTORE, "");
        layout.save(&db)?;
        assert_eq!(QuickLayout::load(&db)?, QuickLayout::default());
        Ok(())
    }
}
