use super::{system::QuickControl, *};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use wdeck_protocol::ListDrop;

const PREFERENCE: &str = "quick_layout";
const CARD_PREFIX: &str = "layout.card.";
const RESTORE: &str = "layout.restore";
fn card_key(card: QuickControl) -> String {
    format!("{CARD_PREFIX}{}", card.definition().0)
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
                id: card.definition().0.to_owned(),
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
        let supported = |card: &QuickControl| *card != QuickControl::DebugDark || debug_dark;
        let mut page = Page::new("controls.layout", "控制中心布局").catalog_list(
            self.visible().filter(supported).count(),
            QuickControl::ALL
                .into_iter()
                .filter(supported)
                .map(card_key)
                .collect(),
        );
        for &(card, _) in self.cards.iter().filter(|(id, _)| supported(id)) {
            let (_, label, icon, _) = card.definition();
            page.push(Field::new(card_key(card), label).glyph(icon).action());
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
        assert_eq!(layout.cards.last(), Some(&(QuickControl::Mute, false)));
        assert_eq!(
            layout.visible().collect::<Vec<_>>(),
            [
                QuickControl::Reduced,
                QuickControl::Wifi,
                QuickControl::Bluetooth,
                QuickControl::Quiet,
                QuickControl::Light,
                QuickControl::Keyboard,
                QuickControl::AutoKeyboard,
                QuickControl::DebugDark,
                QuickControl::Hud,
            ]
        );
        db::set(&db, PREFERENCE, &"malformed preference")?;
        assert_eq!(QuickLayout::load(&db)?, QuickLayout::default());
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
        let debug = card_key(QuickControl::DebugDark);
        assert!(page.field(&debug).is_some());
        assert!(layout.page(false).field(&debug).is_none());
        assert_eq!(page.fields.len(), QuickControl::ALL.len() + 1);
        assert!(page.field("brightness").is_none());
        assert!(page.field("volume").is_none());
        layout.edit("layout.card.reduced", "");
        layout.edit("layout.card.quick.wifi", "before:layout.card.reduced");
        layout.edit("layout.card.quick.mute", "end");
        layout.edit("layout.card.quick.wifi", "end");
        assert_eq!(
            layout.visible().collect::<Vec<_>>(),
            [
                QuickControl::Reduced,
                QuickControl::Mute,
                QuickControl::Wifi
            ]
        );
        let previous = layout.clone();
        layout.edit("layout.card.reduced", "before:layout.card.quick.keyboard");
        assert_eq!(layout, previous);
        layout.edit("layout.card.quick.mute", "disable");
        assert_eq!(
            layout.visible().collect::<Vec<_>>(),
            [QuickControl::Reduced, QuickControl::Wifi]
        );
        layout.save(&db)?;
        assert_eq!(QuickLayout::load(&db)?, layout);
        layout.edit(RESTORE, "");
        layout.save(&db)?;
        assert_eq!(QuickLayout::load(&db)?, QuickLayout::default());
        Ok(())
    }
}
