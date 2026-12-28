//! Presentation of an issued feed. Session owns history, expansion, the
//! arrival boundary, the banner deadline and every business operation.
use super::*;

const HEADER: &str = "notices.open.";

pub(super) fn header(key: &str) -> bool {
    key.strip_prefix(HEADER).is_some_and(|id| !id.is_empty())
}

fn feed(page: &Page) -> bool {
    page.style == Style::Feed && page.id == "rail.notices"
}

/// Action keys like notices.action.0 are meaningful only inside their
/// original header. Explicit positioning still wins over fallback selection.
pub(super) fn focus_target<'a>(old: &'a Page, index: usize, next: &'a Page) -> Option<&'a str> {
    if !feed(next) || old.notice_expanded == next.notice_expanded {
        return None;
    }
    if !next.notice_expanded.is_empty() {
        return Some(&next.notice_expanded);
    }
    if !old.notice_expanded.is_empty()
        && old.fields.get(index).is_some_and(|f| !header(&f.key))
        && next.field(&old.notice_expanded).is_some()
    {
        return Some(&old.notice_expanded);
    }
    None
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct View {
    generation: u64,
    revision: u64,
}

#[derive(Default)]
pub(super) struct State {
    // Toast(None) can precede Page. Keep only one identity for matching
    // the transfer, never the expired body or a second countdown.
    banner: Option<(String, u64)>,
    moving: Option<(String, u64)>,
    pending: Option<View>,
    painted: Option<View>,
    selected: String,
    cleared: Option<View>,
}

impl State {
    fn page(&mut self, next: Option<&Page>) -> bool {
        let Some(page) = next.filter(|page| feed(page)) else {
            self.moving = None;
            self.painted = None;
            self.pending = None;
            return false;
        };
        let target = &page.notice_expanded;
        let matches = |(id, generation): &(String, u64)| {
            *generation == page.notice_banner && target.strip_prefix(HEADER) == Some(id.as_str())
        };
        if page.notice_banner == 0
            || !header(target)
            || page.fields.first().is_none_or(|field| field.key != *target)
        {
            self.moving = None;
        } else if self.banner.as_ref().is_some_and(matches) {
            self.moving = self.banner.take();
        } else if !self.moving.as_ref().is_some_and(matches) {
            self.moving = None;
        }
        self.moving.is_some()
    }

    fn acknowledge(&mut self, view: View, key: &str) -> Option<Command> {
        if self.painted == Some(view) && self.selected == key {
            return None;
        }
        self.painted = Some(view);
        self.selected.clear();
        self.selected.push_str(key);
        Some(Command::NoticePresented {
            revision: view.revision,
            key: key.to_owned(),
        })
    }
}

impl Context {
    pub(super) fn set_notice_banner(&mut self, toast: Option<Toast>) {
        let line = toast.map_or_else(Line::default, |t| {
            self.notices.banner = Some((t.id.clone(), t.generation));
            Line {
                id: t.id.into(),
                title: t.title.into(),
                note: t.body.into(),
                ..Default::default()
            }
        });
        self.w.set_toast(line);
    }

    pub(super) fn notice_page(&mut self, next: Option<&Page>) {
        let landing = self.notices.page(next);
        self.w.set_notice_landing(landing);
        if landing {
            self.w.set_sidebar_focus(SidebarFocus::Content);
        }
    }

    pub(super) fn notice_feed(&self) -> Option<&Panel> {
        self.remote.as_ref().filter(|p| {
            self.active && self.sidebar() && self.local.is_none() && feed(&p.page)
        })
    }

    fn notice_view(&self) -> Option<View> {
        let panel = self.notice_feed()?;
        if self.frame.pending()
            || self.remote_suspended()
            || !self.w.get_scene_visible()
            || self.w.get_closing()
            || self.w.get_modal()
            || self.w.get_sidebar_progress() < 1.
        {
            return None;
        }
        Some(View {
            generation: self.link.generation,
            revision: panel.page.revision,
        })
    }

    fn notice_key(&self) -> &str {
        self.remote
            .as_ref()
            .filter(|_| !self.w.get_on_rail())
            .and_then(Panel::field)
            .map(|f| f.key.as_str())
            .filter(|key| header(key))
            .unwrap_or_default()
    }

    /// Called only for a draw of the live shelf. Finish after the render
    /// callback returns, and reject a pending receipt after any host change.
    pub(super) fn notice_painted(&mut self) {
        let Some(view) = self.notice_view() else { return };
        if self.notices.painted == Some(view) || self.notices.pending == Some(view) {
            return;
        }
        self.notices.pending = Some(view);
        let key = self.notice_key().to_owned();
        slint::Timer::single_shot(Duration::ZERO, move || {
            RT.with(|slot| {
                let mut runtime = slot.borrow_mut();
                let Some(rt) = runtime.as_mut() else { return };
                let c = &mut rt.c;
                if c.notices.pending != Some(view) {
                    return;
                }
                c.notices.pending = None;
                // An arrival between draw and callback has not itself been
                // displayed. Acknowledge only the revision actually drawn.
                let Some(current) = c.notice_view() else { return };
                if current.generation != view.generation || current.revision < view.revision {
                    return;
                }
                if current == view {
                    c.notices.moving = None;
                    c.w.set_notice_landing(false);
                }
                c.report_notice(view, &key);
                c.notice_selection();
            });
        });
    }

    /// Once this precise projection is visible, report each selection
    /// immediately, including a tap which may itself change the projection.
    pub(super) fn notice_selection(&mut self) {
        let Some(view) = self.notice_view() else { return };
        if self.notices.painted != Some(view) || self.notices.selected == self.notice_key() {
            return;
        }
        let key = self.notice_key().to_owned();
        self.report_notice(view, &key);
    }

    fn report_notice(&mut self, view: View, key: &str) {
        if let Some(cmd) = self.notices.acknowledge(view, key) {
            if let Some(panel) = self.remote.as_mut().filter(|p| p.page.revision == view.revision) {
                if let Some(field) = panel.page.fields.get_mut(panel.index).filter(|f| f.key == key) {
                    field.notice_new = false;
                }
            }
            self.send(cmd);
        }
    }

    pub(super) fn clear_notice_once(&mut self, revision: u64) -> bool {
        let view = View {
            generation: self.link.generation,
            revision,
        };
        self.notices.cleared.replace(view) != Some(view)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(id: &str) -> Page {
        let mut page = Page::new("rail.notices", "").style(Style::Feed);
        page.notice_expanded = format!("{HEADER}{id}");
        page.notice_banner = 10;
        page.push(Field::new(page.notice_expanded.clone(), "").action());
        page.push(Field::new("notices.action.0", "").action());
        page
    }

    #[test]
    fn only_the_matching_banner_can_enter_the_first_row_once() {
        let mut state = State {
            banner: Some(("a".into(), 10)),
            ..Default::default()
        };
        let mut a = page("a");
        assert!(!state.page(Some(&page("b"))));
        a.notice_banner = 9;
        assert!(!state.page(Some(&a)));
        a.notice_banner = 10;
        a.fields.swap(0, 1);
        assert!(!state.page(Some(&a)));
        a.fields.swap(0, 1);
        assert!(state.page(Some(&a)));
        assert!(state.page(Some(&a)));
        a.notice_banner = 11;
        assert!(!state.page(Some(&a)));
        a.notice_banner = 10;
        assert!(!state.page(None));
        assert!(!state.page(Some(&a)));
    }

    #[test]
    fn reusing_a_native_action_index_never_selects_another_senders_action() {
        let old = page("a");
        let new = page("b");
        assert_eq!(focus_target(&old, 1, &new), Some("notices.open.b"));
        assert_eq!(focus_target(&old, 1, &old), None);
        let mut closed = old.clone();
        closed.notice_expanded.clear();
        closed.fields.pop();
        assert_eq!(focus_target(&old, 1, &closed), Some("notices.open.a"));
    }

    #[test]
    fn explicit_cursor_wins_and_refresh_preserves_the_action_for_the_same_notice() {
        let mut panel = Panel::new(page("a"));
        assert!(panel.locate("notices.action.0"));
        panel.replace(page("a"));
        assert_eq!(panel.field().unwrap().key, "notices.action.0");
        panel.replace(page("b"));
        assert_eq!(panel.field().unwrap().key, "notices.open.b");
        let mut next = page("c");
        next.push(Field::new("notices.open.latest", "").action());
        next.cursor = "notices.open.latest".into();
        next.cursor_request = 2;
        panel.replace(next);
        assert_eq!(panel.field().unwrap().key, "notices.open.latest");
    }

    #[test]
    fn report_once_per_visible_revision_selection_and_host_generation() {
        let mut state = State::default();
        let view = View { generation: 3, revision: 8 };
        assert!(matches!(
            state.acknowledge(view, ""),
            Some(Command::NoticePresented { revision: 8, key }) if key.is_empty()
        ));
        assert!(state.acknowledge(view, "").is_none());
        let key = "notices.open.a";
        assert!(state.acknowledge(view, key).is_some());
        assert!(state.acknowledge(view, key).is_none());
        let update = View { revision: 9, ..view };
        assert!(state.acknowledge(update, key).is_some());
        let handoff = View { generation: 4, ..update };
        assert!(state.acknowledge(handoff, key).is_some());
    }
}
