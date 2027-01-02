//! Recovery of browser handoffs owned by Downloads.
use super::*;
use crate::downloads::firefox::model::{Action, Intent};
use std::path::Path;

pub(super) fn intent_row(i: &Intent) -> Field {
    Field::new(format!("intent.{}", i.id), &i.name)
        .glyph(glyph(&i.name))
        .note(format!("来自 Firefox · {}", i.origin))
        .value("待确认")
        .download_with_navigation(0, 0, "查看", Some(Navigation::Child))
}

impl Core {
    pub(super) fn browser_row_field(&mut self, key: &str) -> Result<()> {
        let Some((kind, id)) = key.split_once('.') else {
            return Ok(());
        };
        let Ok(id) = id.parse::<Uuid>() else {
            return Ok(());
        };
        if kind == "intent"
            && !self.download_ui.completed
            && self.browser_downloads.intents().iter().any(|i| i.id == id)
        {
            return self.push(DOWNLOADS, View::Download(Screen::Intent(id)));
        }
        self.render_page(DOWNLOADS)
    }
    pub(super) fn browser_intent_page(&self, id: Uuid, s: Screen) -> Page {
        let Some(i) = self.browser_downloads.intents().iter().find(|i| i.id == id) else {
            return browser::expired();
        };
        if matches!(s, Screen::Discard(_)) {
            return confirm(
                "放弃待确认下载？",
                "此请求将从 wDeck 移除，不会开始下载。",
                "放弃",
            );
        }
        let mut p = Page::new(format!("downloads.intent.{id}"), "待确认下载");
        p.path("name", "文件名", Path::new(&i.name));
        p.path("origin", "来自 Firefox", Path::new(&i.origin));
        p.push(Field::new("recover", "确认保存位置").jump().primary());
        p.push(Field::new("discard", "放弃下载").danger());
        p
    }

    pub(super) fn browser_intent_field(
        &mut self,
        id: Uuid,
        screen: Screen,
        key: &str,
    ) -> Result<()> {
        if !self.browser_downloads.intents().iter().any(|i| i.id == id) {
            return self.render_page(DOWNLOADS);
        }
        match (screen, key) {
            (Screen::Intent(_), "recover") => self.browser_action(DOWNLOADS, Action::Recover(id)),
            (Screen::Intent(_), "discard") => {
                self.push(DOWNLOADS, View::Download(Screen::Discard(id)))
            }
            (Screen::Discard(_), "ok") => {
                self.browser_action(DOWNLOADS, Action::Discard(id))?;
                self.show_list()
            }
            _ => Ok(()),
        }
    }
}
