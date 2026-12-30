//! Presentation of an issued feed. Session owns history, expansion, the
//! arrival boundary, the banner deadline and every business operation.
use super::*;

const HEADER: &str = "notices.open.";

pub(super) fn header(key: &str) -> bool {
    key.strip_prefix(HEADER).is_some_and(|id| !id.is_empty())
}

pub(super) fn action(key: &str) -> bool {
    key.starts_with("notices.action.")
        || matches!(key, "notices.task" | "notices.close" | "notices.gallery")
}

// A notice remains selected while reading its text or using any of its
// operations. Unrelated rows such as the warnings link have no owner.
fn owner_key(panel: &Panel) -> &str {
    let Some(field) = panel.page.fields.get(panel.index) else {
        return "";
    };
    if header(&field.key) {
        &field.key
    } else if action(&field.key) && header(&panel.page.notice_expanded) {
        &panel.page.notice_expanded
    } else {
        ""
    }
}

fn feed(page: &Page) -> bool {
    page.style == Style::Feed && page.id == "rail.notices"
}

/// An indexed action belongs to one expanded header and one version of
/// its ordered operations. Resolve a lost action through its owning group
/// instead of keeping the old slot. Explicit cursor requests take precedence.
pub(super) fn focus_target<'a>(old: &Page, index: usize, next: &'a Page) -> Option<&'a str> {
    if !feed(next) {
        return None;
    }
    if !next.notice_expanded.is_empty() && old.notice_expanded != next.notice_expanded {
        return Some(&next.notice_expanded);
    }
    if old.notice_expanded.is_empty() {
        return None;
    }
    let previous = old.fields.get(index).filter(|f| action(&f.key))?;
    if !next.notice_expanded.is_empty()
        && next
            .field(&previous.key)
            .is_some_and(|fresh| fresh.edit_generation == previous.edit_generation)
    {
        return None;
    }
    next.field(&old.notice_expanded)
        .map(|field| field.key.as_str())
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
    pub(super) ticket: u64,
    thumbnail: String,
    exit: slint::Timer,
    moving: Option<(String, u64)>,
    pending: Option<View>,
    painted: Option<View>,
    selected: String,
    cleared: Option<View>,
    dismissed: Option<View>,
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

    fn take_clear(&mut self, current: View) -> Option<u64> {
        let drawn = self.painted?;
        if drawn.generation != current.generation
            || drawn.revision > current.revision
            || self.cleared == Some(drawn)
        {
            return None;
        }
        self.cleared = Some(drawn);
        Some(drawn.revision)
    }

    fn take_dismiss(&mut self, current: View, key: &str) -> Option<Command> {
        if self.painted != Some(current)
            || self.dismissed == Some(current)
            || !header(key)
            || self.selected != key
        {
            return None;
        }
        self.dismissed = Some(current);
        Some(Command::Field {
            revision: current.revision,
            key: "notices.dismiss".into(),
            value: key.into(),
        })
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
    pub(super) fn set_notice_banner(&mut self, banner: Option<NoticeBanner>) {
        if let Some(b) = &banner {
            if b.ticket != 0
                && b.ticket == self.notices.ticket
                && b.remaining_ms != 0
                && self.notices.thumbnail != b.toast.thumbnail
                && self
                    .notices
                    .banner
                    .as_ref()
                    .is_some_and(|(id, gen)| id == &b.toast.id && *gen == b.toast.generation)
            {
                self.notices.thumbnail.clone_from(&b.toast.thumbnail);
                self.refresh_banner_image();
                return;
            }
        }
        self.notices.exit.stop();
        self.notices.ticket = 0;
        self.notices.thumbnail.clear();
        self.w.set_banner_image(Default::default());
        let Some(b) = banner.filter(|b| b.ticket != 0 && b.remaining_ms != 0) else {
            self.w.invoke_show_banner(Line::default(), false);
            return;
        };
        self.notices.ticket = b.ticket;
        let t = b.toast;
        self.notices.banner = Some((t.id.clone(), t.generation));
        self.notices.thumbnail = t.thumbnail;
        self.refresh_banner_image();
        self.w.invoke_show_banner(
            Line {
                id: t.id.into(),
                title: t.title.into(),
                note: t.body.into(),
                ..Default::default()
            },
            b.enter,
        );
        self.w.window().request_redraw();
        // Begin the slide before Session removes this host. A transfer or a
        // replacement cancels the timer and never extends the authorization.
        let weak = self.w.as_weak();
        self.notices.exit.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(u64::from(b.remaining_ms.saturating_sub(165))),
            move || {
                if let Some(w) = weak.upgrade() {
                    w.invoke_expire_banner();
                }
            },
        );
    }

    pub(super) fn refresh_banner_image(&mut self) {
        if !self.notices.thumbnail.is_empty() || self.w.get_banner_image().size().width != 0 {
            self.w
                .set_banner_image(self.art.get(&self.notices.thumbnail, Size::Thumbnail));
        }
    }

    pub(super) fn open_banner(&mut self) {
        if self.notices.ticket != 0 && self.w.get_banner_bounds().visible && !self.frame.pending() {
            self.send(Command::OpenBanner(self.notices.ticket));
        }
    }

    pub(super) fn notice_page(&mut self, next: Option<&Page>) {
        let landing = self.notices.page(next);
        self.w.set_notice_landing(landing);
        if landing {
            self.w.set_sidebar_focus(SidebarFocus::Content);
        } else if let Some(page) = next.filter(|p| feed(p) && !p.notice_expanded.is_empty()) {
            // Arm the input gate before the first paint can be acknowledged.
            if self.w.get_sidebar_progress() >= 1.
                && self
                    .notice_feed()
                    .is_some_and(|old| old.page.notice_expanded != page.notice_expanded)
            {
                self.w.invoke_disclose_notice();
            }
        }
    }

    pub(super) fn notice_feed(&self) -> Option<&Panel> {
        self.remote
            .as_ref()
            .filter(|p| self.active && self.sidebar() && self.local.is_none() && feed(&p.page))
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
            .map(owner_key)
            .unwrap_or_default()
    }

    pub(super) fn can_dismiss_notice(&self) -> bool {
        // Reading can temporarily hide the focused button and block A.
        // X still belongs to this notice, including its offscreen actions.
        !self.notice_key().is_empty()
            && self
                .notice_feed()
                .and_then(|p| p.page.fields.get(p.index))
                .is_some_and(|f| !f.disabled)
    }

    pub(super) fn notice_action_visible(&self) -> bool {
        self.w.get_notice_disclosure() >= 1.
            && self
                .notice_view()
                .is_some_and(|view| self.notices.painted == Some(view))
    }

    pub(super) fn dismiss_presented_notice(&mut self) {
        let Some(view) = self.notice_view() else {
            return;
        };
        if !self.can_dismiss_notice() {
            return;
        }
        let key = self.notice_key().to_owned();
        if let Some(cmd) = self.notices.take_dismiss(view, &key) {
            self.send(cmd);
        }
    }

    /// Called only for a draw of the live shelf. Finish after the render
    /// callback returns, and reject a pending receipt after any host change.
    pub(super) fn notice_painted(&mut self) {
        let Some(view) = self.notice_view() else {
            return;
        };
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
                let Some(current) = c.notice_view() else {
                    return;
                };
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
        let Some(view) = self.notice_view() else {
            return;
        };
        if self.notices.painted != Some(view) || self.notices.selected == self.notice_key() {
            return;
        }
        let key = self.notice_key().to_owned();
        self.report_notice(view, &key);
    }

    fn report_notice(&mut self, view: View, key: &str) {
        if let Some(cmd) = self.notices.acknowledge(view, key) {
            if let Some(panel) = self
                .remote
                .as_mut()
                .filter(|p| p.page.revision == view.revision)
            {
                if let Some(field) = panel
                    .page
                    .fields
                    .iter_mut()
                    .take(panel.index + 1)
                    .rev()
                    .find(|f| f.key == key)
                {
                    field.notice_new = false;
                }
            }
            self.send(cmd);
        }
    }

    pub(super) fn clear_presented_notices(&mut self) {
        // Only this one footer action can refer to an earlier revision.
        // notice_view checks the live host, frame gate, page and modal state.
        // Session separately verifies the exact receipt and arrival cutoff.
        let Some(current) = self.notice_view() else {
            return;
        };
        let Some(revision) = self.notices.take_clear(current) else {
            return;
        };
        if self.page_revoked(revision) {
            return;
        }
        self.link.send(Command::Field {
            revision,
            key: "notices.clear".into(),
            value: String::new(),
        });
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
        assert_eq!(panel.field().unwrap().key, "notices.action.0");
        assert_eq!(owner_key(&panel), "notices.open.b");
        let mut next = page("c");
        next.push(Field::new("notices.open.latest", "").action());
        next.cursor = "notices.open.latest".into();
        next.cursor_request = 2;
        panel.replace(next);
        assert_eq!(panel.field().unwrap().key, "notices.open.latest");
    }

    #[test]
    fn changed_actions_resolve_within_the_same_group() {
        let mut original = page("a");
        original.fields[1].label = "打开".into();
        original.fields[1].edit_generation = 1;
        original.push(Field::new("notices.close", "移除").action());
        original.push(Field::new("notices.open.b", "其他通知").action());
        let mut panel = Panel::new(original.clone());
        let action = "notices.action.0";
        assert!(panel.locate(action));
        let mut progress = original.clone();
        progress.revision = 2;
        progress.body = "50%".into();
        progress.push(Field::new("notices.open.c", "新到通知").action());
        panel.replace(progress.clone());
        assert_eq!(panel.field().unwrap().key, action);

        // The native key changed under the same caption and slot.
        let mut changed = progress.clone();
        changed.revision = 3;
        changed.fields[1].edit_generation = 3;
        panel.replace(changed.clone());
        assert_eq!(panel.field().unwrap().key, action);
        assert_eq!(owner_key(&panel), "notices.open.a");
        assert!(panel.locate(action));
        changed.fields.remove(1);
        changed.revision = 4;
        panel.replace(changed);
        assert_eq!(panel.field().unwrap().key, "notices.close");
        assert_eq!(owner_key(&panel), "notices.open.a");

        // Changes to an expanded item cannot steal focus from another header.
        assert!(panel.locate("notices.open.b"));
        progress.revision = 5;
        panel.replace(progress);
        assert_eq!(panel.field().unwrap().key, "notices.open.b");
    }

    #[test]
    fn expanded_header_redirects_to_an_enabled_action_and_never_receives_a_tap() {
        let mut p = page("a");
        p.cursor = p.notice_expanded.clone();
        p.fields[1].disabled = true;
        p.push(Field::new("notices.task", "").action());
        p.push(Field::new("notices.close", "").action());
        p.push(Field::new("notices.open.b", "").action());
        let mut panel = Panel::new(p);
        assert_eq!(panel.field().unwrap().key, "notices.task");
        assert!(!panel.locate("notices.open.a"));
        assert_eq!(owner_key(&panel), "notices.open.a");
        assert!(panel.step(Nav::Down));
        assert_eq!(panel.field().unwrap().key, "notices.close");
        assert_eq!(owner_key(&panel), "notices.open.a");
        assert!(panel.step(Nav::Down));
        assert_eq!(owner_key(&panel), "notices.open.b");
    }

    #[test]
    fn dismiss_requires_the_painted_owner_and_never_uses_an_older_selection() {
        let mut state = State::default();
        let view = View {
            generation: 3,
            revision: 19,
        };
        let key = "notices.open.a";
        assert!(state.take_dismiss(view, key).is_none());
        state.acknowledge(view, key);
        assert!(state.take_dismiss(view, "notices.open.b").is_none());
        assert!(state
            .take_dismiss(
                View {
                    revision: 20,
                    ..view
                },
                key
            )
            .is_none());
        assert!(
            matches!(state.take_dismiss(view, key), Some(Command::Field {
            revision: 19, key: action, value
        }) if action == "notices.dismiss" && value == key)
        );
        assert!(state.take_dismiss(view, key).is_none());
    }

    #[test]
    fn clear_uses_the_last_paint_once_not_the_newly_received_revision() {
        let mut state = State::default();
        let drawn = View {
            generation: 4,
            revision: 55,
        };
        let received = View {
            revision: 56,
            ..drawn
        };
        assert!(state.take_clear(drawn).is_none());
        assert!(state.acknowledge(drawn, "").is_some());
        state.pending = Some(received);
        assert!(state
            .take_clear(View {
                generation: 5,
                ..received
            })
            .is_none());
        assert_eq!(state.take_clear(received), Some(55));
        assert!(state.take_clear(received).is_none());
        assert!(state.acknowledge(received, "").is_some());
        assert!(state.take_clear(drawn).is_none());
        assert_eq!(state.take_clear(received), Some(56));
        assert!(state.take_clear(received).is_none());
        state.page(None);
        assert!(state
            .take_clear(View {
                revision: 57,
                ..received
            })
            .is_none());
    }

    #[test]
    fn report_once_per_visible_revision_selection_and_host_generation() {
        let mut state = State::default();
        let view = View {
            generation: 3,
            revision: 8,
        };
        assert!(matches!(
            state.acknowledge(view, ""),
            Some(Command::NoticePresented { revision: 8, key }) if key.is_empty()
        ));
        assert!(state.acknowledge(view, "").is_none());
        let key = "notices.open.a";
        assert!(state.acknowledge(view, key).is_some());
        assert!(state.acknowledge(view, key).is_none());
        let update = View {
            revision: 9,
            ..view
        };
        assert!(state.acknowledge(update, key).is_some());
        let handoff = View {
            generation: 4,
            ..update
        };
        assert!(state.acknowledge(handoff, key).is_some());
    }
}
