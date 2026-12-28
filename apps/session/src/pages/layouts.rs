//! Layouts has one window and one active projection. The service keeps the
//! ordinary drafts. Only a one-shot call may complete a launch step.
use super::*;
use uuid::Uuid;

impl Pages {
    pub(super) fn layout_intent(&self, owner: &str) -> Option<(Uuid, Uuid)> {
        self.layout_call
            .filter(|(install, _)| Uuid::try_parse(owner).ok() == Some(*install))
    }

    fn take_layout_reply(
        &mut self,
        origin: &View,
        chosen: Option<&str>,
        foreground: bool,
    ) -> Option<(Uuid, Uuid, bool)> {
        let call = self.layout_call.take()?;
        let View::LaunchLayout(owner) = origin else {
            return None;
        };
        if !foreground || Uuid::try_parse(owner).ok() != Some(call.0) {
            return None;
        }
        Some((call.0, call.1, chosen == Some(owner.as_str())))
    }

    pub(crate) fn layout_editor_allowed(&self, revision: u64, key: &str) -> bool {
        self.permits.get(&LAYOUTS).is_some_and(|permit| {
            matches!(permit.view, View::Layout(_) | View::LaunchLayout(_))
                && self.view(LAYOUTS).as_ref() == Some(&permit.view)
                && permit.wire.revision == revision
                && permit.wire.field(key).is_some_and(|field| {
                    let Control::Text { limit, secret: false } = field.control else {
                        return false;
                    };
                    !field.disabled
                        && matches!((key, limit), ("layout.name", 64) | ("layout.binding.keys", 100))
                })
        })
    }
}

impl Core {
    pub(crate) fn open_layout(&mut self, owner: Option<String>) -> Result<()> {
        let view = View::Layout(owner);
        if !self.layout_target_live(&view) {
            self.inform("游戏已不可用，请重新选择");
            return Ok(());
        }
        self.open_management(ManagementKind::Layouts, None, Some(view))
    }

    pub(crate) fn open_launch_layout(&mut self, install: Uuid, intent: Uuid) -> Result<()> {
        ensure!(!intent.is_nil(), "missing launch intent");
        let call = (install, intent);
        if self.pages.layout_call == Some(call) {
            return Ok(());
        }
        let view = View::LaunchLayout(install.to_string());
        ensure!(self.layout_target_live(&view), "installation missing");
        // A cold client has no projection yet. A hot one may still show an
        // older call for the very same owner until the handoff completes.
        self.layout_focus_to(None);
        self.pages.layout_call = Some(call);
        if let Err(error) = self.open_management(ManagementKind::Layouts, None, Some(view)) {
            self.pages.layout_call = None;
            return Err(error);
        }
        Ok(())
    }

    pub(super) fn layout_target_live(&self, view: &View) -> bool {
        match view {
            View::Layout(None) | View::Sensitivity => true,
            View::Layout(Some(owner)) | View::LaunchLayout(owner) => {
                Uuid::try_parse(owner).is_ok_and(|id| self.games.iter().any(|g| g.install.id == id))
            }
            _ => false,
        }
    }

    pub(crate) fn refresh_layout_installations(&mut self) -> Result<()> {
        if let Some(view) = self.pages.view(LAYOUTS) {
            if !self.layout_target_live(&view) {
                self.retire_missing_layout()?;
            }
        }
        self.layouts
            .retain_installations(self.games.iter().map(|game| game.install.id));
        Ok(())
    }

    pub(super) fn retire_missing_layout(&mut self) -> Result<()> {
        self.inform("游戏已不可用，已返回全局布局");
        self.enter_layout(View::Layout(None))
    }

    pub(super) fn enter_layout(&mut self, view: View) -> Result<()> {
        self.stop_layout_observation()?;
        if !self.layout_target_live(&view) {
            ensure!(
                matches!(view, View::Layout(_) | View::LaunchLayout(_)),
                "invalid layout page"
            );
            return self.retire_missing_layout();
        }
        let view = match view {
            View::LaunchLayout(id) if self.pages.layout_intent(&id).is_none() => {
                View::Layout(Some(id))
            }
            view => view,
        };
        if !matches!(view, View::LaunchLayout(_)) {
            self.pages.layout_call = None;
        }
        // Revoke the previous permit before switching the service. A failed
        // open must leave no way to send edits to either installation.
        self.pages.stacks.insert(LAYOUTS, vec![view.clone()]);
        self.pages.permits.remove(&LAYOUTS);
        let effect = match &view {
            View::LaunchLayout(id) => self.layouts.open_launch(&self.db, id),
            View::Layout(owner) => self.layouts.resume(&self.db, owner.as_deref()),
            View::Sensitivity => self.layouts.open_sensitivity(&self.db),
            _ => anyhow::bail!("invalid layout page"),
        };
        match effect {
            Ok(effect) => self.layout_result(effect),
            Err(error) => {
                self.pages.layout_call = None;
                let page = Page::new("layout.unavailable", "布局暂不可用").note(error.to_string());
                self.present(LAYOUTS, view, page);
                Ok(())
            }
        }
    }

    pub(super) fn repaint_layout(&mut self, view: View) -> Result<()> {
        let page = match &view {
            View::Layout(owner) => self.layouts.retained_page(owner.as_deref(), false),
            View::LaunchLayout(owner) => self.layouts.retained_page(Some(owner), true),
            _ => None,
        };
        if let Some(page) = page {
            self.present_layout(view, page);
            return Ok(());
        }
        self.enter_layout(view)
    }

    fn present_layout(&mut self, view: View, mut page: Page) {
        if let View::LaunchLayout(owner) = &view {
            if self.pages.layout_intent(owner).is_none() {
                if let Some(action) = page.fields.iter_mut().find(|f| f.key == "layout.launch") {
                    action.disabled = true;
                    action.unavailable = "启动已取消，请从游戏重新发起".into();
                    page.note.clone_from(&action.unavailable);
                }
            }
        }
        self.present(LAYOUTS, view, page);
    }

    pub(crate) fn layout_focus_to(&mut self, role: Option<Role>) {
        if role == Some(LAYOUTS) || self.pages.layout_call.take().is_none() {
            return;
        }
        // A passive banner never comes through here. On an actual departure,
        // retire the caller before republishing any pending editor.
        if let Some(view @ View::LaunchLayout(_)) = self.pages.view(LAYOUTS) {
            if let Some(permit) = self.pages.permits.remove(&LAYOUTS) {
                let mut page = permit.wire;
                page.revision = permit.original;
                self.present_layout(view, page);
            }
        }
    }

    fn finish_layout(&mut self, launch: Option<String>) -> Result<()> {
        let Some(origin) = self.pages.view(LAYOUTS) else {
            return Ok(());
        };
        // Consume the request before any callback can start another call.
        let reply = self.pages.take_layout_reply(
            &origin,
            launch.as_deref(),
            self.focus.confirmed && self.focus.valid(self.focus.epoch, LAYOUTS),
        );
        let resume = match origin {
            View::LaunchLayout(owner) => View::Layout(Some(owner)),
            view => view,
        };
        // The singleton remains switchable and must not replay a spent confirmation.
        self.enter_layout(resume)?;
        if let Some((install, intent, accepted)) = reply {
            return self.finish_launch_layout(install, intent, accepted);
        }
        self.return_from_management(LAYOUTS)
    }

    pub(crate) fn layout_observation_allowed(&self) -> bool {
        self.focus.confirmed
            && self
                .focus
                .current
                .as_ref()
                .is_some_and(|s| s.active_host() == Some(LAYOUTS))
            && matches!(
                self.pages.stacks.get(&LAYOUTS).and_then(|s| s.last()),
                Some(View::Layout(_))
            )
            && self.monitor.seat.accepts_input()
            && self.monitor.interactive(self.managed)
            && self.control.leaving.is_none()
            && !self.control.idle.input_blocked()
            && !self.control.idle.sleep_in_progress(Instant::now())
            && !self.control.keyboard.holds_surface()
            && !self.has_internal_editor()
    }

    pub(crate) fn stop_layout_observation(&mut self) -> Result<()> {
        if self.layouts.observing_device() {
            // Revoke the local token and page before issuing the matching stop.
            let effect = self.layouts.stop_observation(&self.db)?;
            self.layout_result(effect)?;
        }
        Ok(())
    }

    pub(crate) fn layout_result(&mut self, effect: LayoutEffect) -> Result<()> {
        for cmd in effect.commands {
            self.send_input(cmd)?;
        }
        if let Some(observation) = effect.start_observation {
            if !self.layout_observation_allowed() {
                return self.stop_layout_observation();
            }
            self.send_input(Input::StartObservation {
                generation: self.focus.epoch,
                observation,
            })?;
        }
        if effect.changed {
            self.library();
        }
        if effect.changed || effect.speed_changed {
            // Changing output mode must renew the route and the X11 menu
            // policy together, including Native -> Native preset edits.
            if let Some(scene) = self
                .focus
                .current
                .clone()
                .filter(|scene| self.focus.confirmed && scene.owner().role.is_none())
            {
                self.request_focus(scene)?;
            }
        }
        if effect.back {
            return self.finish_layout(effect.launch);
        }
        if let Some(page) = effect.page {
            if let Some(view) = self.pages.view(LAYOUTS) {
                self.present_layout(view, page);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_editor_permits_are_plain_bounded_and_scoped_to_the_current_owner() {
        let mut pages = Pages::default();
        let a = View::Layout(Some(Uuid::new_v4().to_string()));
        let b = View::Layout(Some(Uuid::new_v4().to_string()));
        pages.stacks.insert(LAYOUTS, vec![a.clone()]);
        let name = "layout.name";
        let keys = "layout.binding.keys";
        let grant = pages.grant(
            LAYOUTS,
            a.clone(),
            Page::new("layout.create", "编辑").fields([
                Field::new(name, "名称").edit(64),
                Field::new(keys, "组合键").edit(100),
                Field::new("other", "其他").edit(64),
            ]),
        );
        assert!(pages.layout_editor_allowed(grant.revision, name));
        assert!(pages.layout_editor_allowed(grant.revision, keys));
        assert!(!pages.layout_editor_allowed(grant.revision, "other"));
        pages.stacks.insert(LAYOUTS, vec![b.clone()]);
        assert!(!pages.layout_editor_allowed(grant.revision, name));
        for field in [
            Field::new(name, "名称").password(),
            Field::new(name, "名称").edit(65),
            Field::new(name, "名称").edit(64).off(true),
            Field::new(name, "名称").readonly(),
        ] {
            let next = pages.grant(
                LAYOUTS,
                b.clone(),
                Page::new("layout.create", "编辑").fields([field]),
            );
            assert!(!pages.layout_editor_allowed(next.revision, name));
            assert!(!pages.layout_editor_allowed(grant.revision, name));
        }
    }

    #[test]
    fn only_the_requested_installation_can_answer_a_launch_step() {
        let install = Uuid::new_v4();
        let intent = Uuid::new_v4();
        let mut pages = Pages {
            layout_call: Some((install, intent)),
            ..Default::default()
        };
        assert_eq!(pages.layout_intent(&Uuid::new_v4().to_string()), None);
        let id = install.to_string();
        let view = View::LaunchLayout(id.clone());
        assert_eq!(pages.layout_intent(&id), Some((install, intent)));
        assert_eq!(
            pages.take_layout_reply(&view, Some(&id), true),
            Some((install, intent, true))
        );
        assert_eq!(pages.take_layout_reply(&view, Some(&id), true), None);
        pages.layout_call = Some((install, intent));
        assert_eq!(
            pages.take_layout_reply(&view, None, true),
            Some((install, intent, false))
        );
        for (origin, foreground) in [
            (view, false),
            (View::Layout(Some(id.clone())), true),
            (View::LaunchLayout(Uuid::new_v4().to_string()), true),
        ] {
            pages.layout_call = Some((install, intent));
            assert_eq!(pages.take_layout_reply(&origin, Some(&id), foreground), None);
            assert_eq!(pages.layout_intent(&id), None);
        }
    }
}
