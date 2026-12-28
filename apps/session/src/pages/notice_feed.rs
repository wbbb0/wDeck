//! Both sidebar hosts address this projection as Role::Shell. The route
//! validates the press, generation and deadline before opening the sidebar.
//! A handoff or a change of tab does not close the sidebar.
use super::*;

impl Core {
    /// Called by the banner route while preparing the validated sidebar.
    pub(crate) fn open_notice_feed(&mut self, id: &str, generation: u64) -> Result<()> {
        if !self.notices.promote(id, generation) {
            return Ok(());
        }
        self.pages.shelf = ShelfTab::Notices;
        self.emit_page(
            Role::Shell,
            Event::Tabs {
                tab: ShelfTab::Notices,
            },
        );
        self.open_shelf(None)
    }

    /// Called on a committed exit from the sidebar, never on page teardown.
    pub(crate) fn notice_shelf_closed(&mut self) {
        self.pages.notice_paint = None;
        self.notices.close_shelf();
    }

    pub(super) fn revoke_notice_feed(&mut self) {
        self.pages.notice_paint = None;
        self.notices.revoke_feed();
    }

    /// A real paint may precede the compositor's final focus confirmation.
    /// Stage that receipt only for the exact candidate host and grant.
    pub(crate) fn notice_presented(&mut self, host: Role, epoch: u64, revision: u64, key: String) {
        if self.focus.epoch != epoch
            || self.focus.page_host(Role::Shell) != host
            || !self
                .focus
                .displayed_page()
                .is_some_and(|t| t.role == Some(Role::Shell))
            || self.monitor.motion.closing(epoch)
            || self.pages.view(Role::Shell) != Some(View::Shelf(ShelfTab::Notices))
            || !self.notices.issued_here(epoch, revision)
        {
            return;
        }
        if self.focus.page_receiver(epoch, host) == Some(Role::Shell) {
            self.apply_notice_paint(epoch, revision, &key);
        } else if self
            .pages
            .notice_paint
            .as_ref()
            .is_none_or(|(old, rev, _)| *old != epoch || *rev <= revision)
        {
            self.pages.notice_paint = Some((epoch, revision, key));
        }
    }

    pub(crate) fn commit_notice_paint(&mut self) {
        if let Some((epoch, revision, key)) = self.pages.notice_paint.take() {
            if self.focus.valid(epoch, Role::Shell) {
                self.apply_notice_paint(epoch, revision, &key);
            }
        }
    }

    fn apply_notice_paint(&mut self, epoch: u64, revision: u64, key: &str) {
        if !self.notices.presented(epoch, revision, key) {
            return;
        }
        // Selection already hides the marker locally. Keep replay in
        // sync without sending a full page or revoking a concurrent A.
        if let Some(permit) = self.pages.permits.get_mut(&Role::Shell) {
            permit.wire.notice_banner = 0;
            if let Some(field) = permit.wire.fields.iter_mut().find(|field| field.key == key) {
                field.notice_new = false;
            }
        }
    }

    pub(crate) fn clear_notice_snapshot(
        &mut self,
        source: notices::Clear,
        value: &str,
    ) -> Result<()> {
        let role = Role::Shell;
        let Some(current) = self.pages.permits.get(&role) else {
            return Ok(());
        };
        if current.view == View::Shelf(ShelfTab::Notices)
            && self.pages.view(role).as_ref() == Some(&current.view)
            && current
                .wire
                .accepts(current.wire.revision, "notices.clear", value)
            && self.notices.clear_snapshot(self.focus.epoch, source)
        {
            self.update_notices()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::focus::{Layer, Phase, Scene, Target};
    use wdeck_input::{InputLayer, InputOwner, InputPhase, Navigation, RoutedAction};

    #[test]
    #[ignore = "requires isolated X11 and built Home"]
    fn sidebar_actor_notice_grants_follow_the_painted_host_and_selected_row() -> Result<()> {
        ensure!(enabled("WD_ISOLATED"), "isolated checks only");
        let temp = tempfile::tempdir()?;
        let (tx, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(fixture_paths(temp.path())?, false, tx, updates)?;
        let shell = Role::Shell;
        let base = Target::ui(Role::Home, 1, "home".into());
        core.focus.epoch = 8;
        core.focus.target = Some(Scene {
            base: base.clone(),
            layer: Some(Layer::new(shell, 2, false)),
        });
        core.focus.phase = Phase::Frame;
        let a = core.notices.push_local("甲", "第一条");
        let b = core.notices.push_local("乙", "第二条");
        let first = format!("notices.open.{}", a.id);
        let second = format!("notices.open.{}", b.id);
        core.open_notice_feed(&a.id, a.generation)?;
        let page = &core.pages.permits[&shell].wire;
        let revision = page.revision;
        assert!(page.shelf_root());
        assert!(!page.floating_reader());
        assert_eq!(page.notice_expanded, first);
        assert_eq!(page.fields[0].key, first);
        core.notice_presented(shell, 8, revision, first.clone());
        assert!(core.notices.page(false).fields[0].notice_new);
        core.focus.current = core.focus.target.take();
        core.focus.phase = Phase::Idle;
        core.focus.confirmed = true;
        core.commit_notice_paint();
        assert!(!core.pages.permits[&shell].wire.fields[0].notice_new);
        core.field(shell, revision, &second, String::new())?;
        assert_eq!(core.pages.permits[&shell].wire.notice_expanded, second);
        core.field(shell, revision, "notices.close", String::new())?;
        assert!(core.notices.contains(&b.id));
        let expanded = core.pages.permits[&shell].wire.revision;
        core.field(shell, expanded, &second, String::new())?;
        assert_eq!(core.pages.permits[&shell].wire.notice_expanded, second);
        core.field(shell, expanded, "notices.dismiss", first.clone())?;
        assert!(core.notices.contains(&a.id));

        let grid = Scene {
            base,
            layer: Some(Layer::new(Role::Switcher, 3, false)),
        };
        core.focus.current = grid.with_sidebar(true);
        core.focus.epoch += 1;
        core.render_page(shell)?;
        let nested = core.pages.permits[&shell].wire.revision;
        core.notice_presented(shell, 9, nested, second.clone());
        core.notice_presented(Role::Switcher, 8, nested, second.clone());
        assert!(core.notices.page(false).field(&second).unwrap().notice_new);
        core.notice_presented(Role::Switcher, 9, nested, second.clone());
        assert!(!core.notices.page(false).field(&second).unwrap().notice_new);
        core.field(shell, nested, "notices.dismiss", first.clone())?;
        core.field(shell, expanded, "notices.dismiss", second.clone())?;
        assert!(core.notices.contains(&b.id));
        core.field(shell, revision, "notices.clear", String::new())?;
        core.field(shell, nested, "notices.clear", "invalid".into())?;
        assert!(core.notices.contains(&a.id));
        let late = core.notices.push_local("丙", "稍后到达");
        core.update_notices()?;
        core.field(shell, nested, "notices.clear", String::new())?;
        assert!(!core.notices.contains(&a.id));
        assert!(!core.notices.contains(&b.id));
        assert!(core.notices.contains(&late.id));
        core.notice_shelf_closed();
        assert!(core.notices.page(false).fields[0].notice_new);

        // A physical Y can wait on the controller channel while both a
        // notification and the nested host's next paint reach Session.
        core.focus.epoch += 1;
        let generation = core.focus.epoch;
        core.render_page(shell)?;
        core.refresh_pad_routes(None)?;
        core.input(InputEvent::RoutesReady {
            generation,
            revision: core.monitor.pad_routes.revision(),
        })?;
        let drawn = core.pages.permits[&shell].wire.revision;
        core.notice_presented(Role::Switcher, generation, drawn, String::new());
        let pressed = Instant::now();
        let latest = core.notices.push_local("丁", "按下后才显示");
        core.update_notices()?;
        let newer = core.pages.permits[&shell].wire.revision;
        assert_ne!(drawn, newer);
        core.notice_presented(Role::Switcher, generation, newer, String::new());
        let edge = |action, phase, pressed_at| InputEvent::Routed {
            generation,
            owner: InputOwner {
                layer: InputLayer::Sidebar,
                instance: generation,
            },
            action: RoutedAction::Navigation(action),
            phase,
            pressed_at,
        };
        let dismiss = |phase, at| edge(Navigation::Options, phase, at);
        core.input(dismiss(InputPhase::Press, Some(Instant::now())))?;
        core.input(dismiss(InputPhase::Release, None))?;
        let clear = |phase, at| edge(Navigation::Menu, phase, at);
        core.input(clear(InputPhase::Press, None))?;
        core.input(clear(InputPhase::Release, None))?;
        assert!(core.notices.contains(&late.id));
        core.input(clear(InputPhase::Press, Some(pressed)))?;
        assert!(!core.notices.contains(&late.id));
        let remaining = core.pages.permits[&shell].wire.revision;
        core.notice_presented(Role::Switcher, generation, remaining, String::new());
        core.input(clear(InputPhase::Repeat, Some(Instant::now())))?;
        core.input(clear(InputPhase::Release, None))?;
        assert!(core.notices.contains(&latest.id));
        let key = format!("notices.open.{}", latest.id);
        core.notice_presented(Role::Switcher, generation, remaining, key);
        core.input(dismiss(InputPhase::Press, None))?;
        core.input(dismiss(InputPhase::Release, None))?;
        core.input(dismiss(InputPhase::Press, Some(pressed)))?;
        core.input(dismiss(InputPhase::Release, None))?;
        assert!(core.notices.contains(&latest.id));
        core.input(dismiss(InputPhase::Press, Some(Instant::now())))?;
        assert!(!core.notices.contains(&latest.id));

        let fresh = core.notices.push_local("戊", "按住 X 时到达");
        core.update_notices()?;
        let revision = core.pages.permits[&shell].wire.revision;
        let key = format!("notices.open.{}", fresh.id);
        core.notice_presented(Role::Switcher, generation, revision, key.clone());
        core.input(dismiss(InputPhase::Repeat, Some(Instant::now())))?;
        core.input(dismiss(InputPhase::Release, None))?;
        assert!(core.notices.contains(&fresh.id));
        core.field(shell, revision, "notices.dismiss", key)?;
        assert!(!core.notices.contains(&fresh.id));
        Ok(())
    }
}
