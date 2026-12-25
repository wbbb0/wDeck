use super::{system::QuickControl, *};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

const PREFERENCE: &str = "quick_layout";
const CARD_PREFIX: &str = "layout.card.";
const RESTORE: &str = "layout.restore";
const VISIBLE: &str = "layout.visible";
const POSITION: &str = "layout.position";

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
        let cards = saved
            .into_iter()
            .filter_map(|card| QuickControl::for_key(&card.id).map(|id| (id, card.visible)))
            .chain(QuickControl::ALL.map(|id| (id, true)))
            .filter(|(id, _)| seen.insert(*id))
            .collect();
        Self { cards }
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

    fn index(&self, card: QuickControl) -> usize {
        self.cards
            .iter()
            .position(|(id, _)| *id == card)
            .expect("every quick control has a position")
    }

    pub(super) fn page(&self) -> Page {
        let mut page = Page::new("controls.layout", "控制中心布局")
            .note("按列表顺序排列卡片，亮度和音量固定显示。");
        for &(card, visible) in &self.cards {
            let (id, label, icon, _) = card.definition();
            page.push(
                Field::new(format!("{CARD_PREFIX}{id}"), label)
                    .glyph(icon)
                    .value(if visible { "显示" } else { "隐藏" }),
            );
        }
        page.push(
            Field::new(RESTORE, "恢复默认布局")
                .action()
                .off(*self == Self::default()),
        );
        page
    }

    pub(super) fn card_page(&self, card: QuickControl) -> Page {
        let (id, label, icon, _) = card.definition();
        let index = self.index(card);
        Page::new(format!("controls.layout.{id}"), label).fields([
            Field::new(VISIBLE, "在控制中心显示")
                .glyph(icon)
                .toggle(self.cards[index].1),
            Field::new(POSITION, "排列位置").choice(
                (1..=self.cards.len()).map(|position| format!("第 {position} 位")),
                index,
            ),
        ])
    }

    fn edit(&mut self, card: Option<QuickControl>, key: &str, value: &str) {
        match (card, key) {
            (None, RESTORE) => *self = Self::default(),
            (Some(card), VISIBLE) => {
                if let Ok(visible) = value.parse() {
                    let index = self.index(card);
                    self.cards[index].1 = visible;
                }
            }
            (Some(card), POSITION) => {
                if let Some(position) = value
                    .parse::<usize>()
                    .ok()
                    .filter(|&n| n < self.cards.len())
                {
                    let index = self.index(card);
                    let entry = self.cards.remove(index);
                    self.cards.insert(position, entry);
                }
            }
            _ => {}
        }
    }
}

impl Core {
    pub(super) fn quick_layout_field(
        &mut self,
        role: Role,
        card: Option<QuickControl>,
        key: &str,
        value: &str,
    ) -> Result<()> {
        if let Some(card) = key
            .strip_prefix(CARD_PREFIX)
            .filter(|_| card.is_none())
            .and_then(QuickControl::for_key)
        {
            return self.push(role, View::QuickLayoutCard(card));
        }
        let mut next = self.control.quick_layout.clone();
        next.edit(card, key, value);
        if next != self.control.quick_layout {
            if let Err(error) = next.save(&self.db) {
                eprintln!("wDeck could not save control center layout: {error}");
                self.inform("无法保存控制中心布局");
                return Ok(());
            }
            self.control.quick_layout = next;
        }
        self.render_page(role)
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
        assert_eq!(layout.cards[0], (QuickControl::Mute, false));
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
        for card in QuickControl::ALL {
            layout.edit(Some(card), VISIBLE, "false");
        }
        assert_eq!(layout.visible().count(), 0);
        layout.edit(Some(QuickControl::Reduced), POSITION, "0");
        layout.edit(
            Some(QuickControl::Reduced),
            POSITION,
            &QuickControl::ALL.len().to_string(),
        );
        layout.save(&db)?;
        let mut layout = QuickLayout::load(&db)?;
        let page = layout.page();
        let card_key = "layout.card.reduced";
        assert_eq!(page.fields[0].key, card_key);
        assert_eq!(page.fields[0].value, "隐藏");
        assert_eq!(page.fields.len(), QuickControl::ALL.len() + 1);
        assert!(page.field("brightness").is_none());
        assert!(page.field("volume").is_none());

        let page = layout.card_page(QuickControl::Reduced);
        assert_eq!(page.field(VISIBLE).unwrap().control, Control::Toggle(false));
        assert!(matches!(
            &page.field(POSITION).unwrap().control,
            Control::Choice { index: 0, items } if items.len() == QuickControl::ALL.len()
        ));
        layout.edit(Some(QuickControl::Reduced), VISIBLE, "true");
        assert_eq!(
            layout.visible().collect::<Vec<_>>(),
            [QuickControl::Reduced]
        );
        layout.edit(None, RESTORE, "");
        layout.save(&db)?;
        assert_eq!(QuickLayout::load(&db)?, QuickLayout::default());
        Ok(())
    }
}
