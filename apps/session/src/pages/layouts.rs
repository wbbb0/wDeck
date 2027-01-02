//! Layouts has one window and one active projection. The service keeps the
//! ordinary drafts. Only a one-shot call may complete a launch step.
use super::*;
use crate::library::intent::Step;
use uuid::Uuid;

fn layout_reply(origin: &View, chosen: Option<&str>) -> Option<(Uuid, Uuid, bool)> {
    let View::LaunchLayout { install, intent } = origin else {
        return None;
    };
    let accepted = chosen.is_some_and(|owner| Uuid::try_parse(owner).ok() == Some(*install));
    Some((*install, *intent, accepted))
}

impl Pages {
    pub(crate) fn layout_editor_allowed(&self, revision: u64, key: &str) -> bool {
        self.permits.get(&LAYOUTS).is_some_and(|permit| {
            matches!(permit.view, View::Layout(_) | View::LaunchLayout { .. })
                && self.view(LAYOUTS).as_ref() == Some(&permit.view)
                && permit.wire.revision == revision
                && permit.wire.field(key).is_some_and(|field| {
                    let Control::Text {
                        limit,
                        secret: false,
                    } = field.control
                    else {
                        return false;
                    };
                    !field.disabled
                        && matches!(
                            (key, limit),
                            ("layout.name", 64) | ("layout.binding.keys", 100)
                        )
                })
        })
    }
}

impl Core {
    // Consume the same discovered desktop IDs and Steam availability as Home.
    // The picker needs neither launch commands nor the full icon catalog.
    pub(crate) fn refresh_layout_applications(&mut self) -> Result<()> {
        if self.pages.view_ref(LAYOUTS).is_none() {
            return Ok(());
        }
        let mut rows: Vec<_> = self
            .apps
            .iter()
            .map(|app| (app.id.clone(), app.title.clone()))
            .collect();
        if self.steam_icon.is_some() {
            let index = crate::applications::steam_position(&self.apps);
            rows.insert(index, (STEAM_APP_ID.into(), "Steam".into()));
        }
        match self.layouts.refresh_applications(&self.db, rows) {
            Ok(effect) => self.layout_result(effect),
            Err(error) => {
                self.inform(error.to_string());
                Ok(())
            }
        }
    }

    pub(crate) fn retire_temporary_layout(&mut self, owner: &str) -> Result<()> {
        if self.layouts.recording_directions()
            && matches!(self.pages.view_ref(LAYOUTS), Some(View::Layout(Some(id))) if id == owner)
        {
            self.stop_layout_observation()?;
        }
        self.layouts.clear_temporary(Some(owner))?;
        if matches!(self.pages.view_ref(LAYOUTS), Some(View::Layout(Some(id))) if id == owner)
            && self.layouts.retained_page(Some(owner), false).is_none()
        {
            if let Err(error) = self.repaint_layout(View::Layout(Some(owner.into()))) {
                self.inform(error.to_string());
            }
        }
        Ok(())
    }

    pub(crate) fn open_layout(&mut self, owner: Option<String>) -> Result<()> {
        let view = View::Layout(owner);
        if !self.layout_target_live(&view) {
            self.inform("游戏已不可用，请重新选择");
            return Ok(());
        }
        self.open_management(ManagementKind::Layouts, None, Some(view))
    }

    pub(crate) fn open_launch_layout(&mut self, install: Uuid, intent: Uuid) -> Result<()> {
        ensure!(
            !intent.is_nil() && self.planned_launch_step(install, intent, Step::Layout),
            "missing launch intent"
        );
        let view = View::LaunchLayout { install, intent };
        if self.launch_window_registered(intent) {
            return Ok(());
        }
        ensure!(self.layout_target_live(&view), "installation missing");
        self.open_management(ManagementKind::Layouts, None, Some(view))
    }

    pub(super) fn layout_target_live(&self, view: &View) -> bool {
        match view {
            View::Layout(None) => true,
            View::Layout(Some(owner)) => {
                Uuid::try_parse(owner).is_ok_and(|id| self.games.iter().any(|g| g.install.id == id))
            }
            View::LaunchLayout { install, .. } => self
                .games
                .iter()
                .any(|g| g.install.id == *install && !g.hidden),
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

    pub(crate) fn enter_layout(&mut self, view: View) -> Result<()> {
        self.stop_layout_observation()?;
        if let Some(old @ View::LaunchLayout { install, intent }) = self.pages.view(LAYOUTS) {
            if old != view {
                self.cancel_launch_step(install, intent, Step::Layout);
            }
        }
        if !self.layout_target_live(&view) {
            ensure!(
                matches!(view, View::Layout(_) | View::LaunchLayout { .. }),
                "invalid layout page"
            );
            return self.retire_missing_layout();
        }
        let view = match view {
            View::LaunchLayout { install, intent }
                if !self.planned_launch_step(install, intent, Step::Layout) =>
            {
                View::Layout(Some(install.to_string()))
            }
            view => view,
        };
        // Revoke the previous permit before switching the service. A failed
        // open must leave no way to send edits to either installation.
        self.pages.replace_tool_root(LAYOUTS, view.clone())?;
        if self.layouts.needs_application_catalog() {
            self.refresh_layout_applications()?;
        }
        let effect = match &view {
            View::LaunchLayout { install, .. } => {
                self.layouts.open_launch(&self.db, &install.to_string())
            }
            View::Layout(owner) => self.layouts.resume(&self.db, owner.as_deref()),
            _ => anyhow::bail!("invalid layout page"),
        };
        match effect {
            Ok(effect) => self.layout_result(effect),
            Err(error) => {
                if let View::LaunchLayout { install, intent } = &view {
                    self.cancel_launch_step(*install, *intent, Step::Layout);
                }
                let page = Page::new("layout.unavailable", "布局暂不可用").note(error.to_string());
                self.present(LAYOUTS, view, page);
                Ok(())
            }
        }
    }

    pub(super) fn repaint_layout(&mut self, view: View) -> Result<()> {
        let page = match &view {
            View::Layout(owner) => self.layouts.retained_page(owner.as_deref(), false),
            View::LaunchLayout { install, .. } => {
                self.layouts.retained_page(Some(&install.to_string()), true)
            }
            _ => None,
        };
        if let Some(page) = page {
            self.present_layout(view, page);
            return Ok(());
        }
        self.enter_layout(view)
    }

    fn present_layout(&mut self, view: View, mut page: Page) {
        if let View::LaunchLayout { install, intent } = &view {
            if !self.planned_launch_step(*install, *intent, Step::Layout) {
                if let Some(action) = page.fields.iter_mut().find(|f| f.key == "layout.launch") {
                    action.disabled = true;
                    action.unavailable = "启动已取消，请从游戏重新发起".into();
                    page.note.clone_from(&action.unavailable);
                }
            }
        }
        self.present(LAYOUTS, view, page);
    }

    pub(crate) fn retire_launch_layout(&mut self, install: Uuid, intent: Uuid) {
        let view = View::LaunchLayout { install, intent };
        if self.pages.view(LAYOUTS).as_ref() == Some(&view) {
            // Revocation can precede the next focus transition or input sample.
            // Stopping the recorder already presents the retained editor.
            if self.layouts.recording_directions() && self.stop_layout_observation().is_ok() {
                return;
            }
            if let Some(permit) = self.pages.permits.remove(&LAYOUTS) {
                let mut page = permit.wire;
                page.revision = permit.original;
                self.present_layout(view, page);
            }
        }
    }

    // Layouts.edit stores the selection before returning its effect. Check
    // the live call before that write, and consume it only on the resulting
    // successful back/launch effect.
    pub(super) fn layout_launch_allowed(&mut self, view: &View) -> Result<bool> {
        let View::LaunchLayout { install, intent } = *view else {
            return Ok(false);
        };
        if !self.launch_step_foreground(install, intent, Step::Layout) {
            return Ok(false);
        }
        let id = install.to_string();
        if self.known_task(&id) {
            self.cancel_launch_step(install, intent, Step::Layout);
            self.open_task(&id)?;
            return Ok(false);
        }
        if !self.current_launch_step(install, intent, Step::Layout)
            || !self
                .game(&id)
                .is_ok_and(|game| self.launch_step_available(&game))
            || !self.layouts.needs_choice(&self.db, &id)?
            || !self.admit_task()
        {
            self.cancel_launch_step(install, intent, Step::Layout);
            self.inform("游戏或布局状态已变化，请重新启动");
            return Ok(false);
        }
        Ok(true)
    }

    fn finish_layout(&mut self, launch: Option<String>) -> Result<()> {
        let Some(origin) = self.pages.view(LAYOUTS) else {
            return Ok(());
        };
        if let Some((install, intent, accepted)) = layout_reply(&origin, launch.as_deref()) {
            if self.current_launch_step(install, intent, Step::Layout) {
                return self.finish_launch_layout(install, intent, accepted);
            }
            self.enter_layout(View::Layout(Some(install.to_string())))?;
        } else {
            self.enter_layout(origin)?;
        }
        if launch.is_some() {
            self.return_from_management(LAYOUTS)
        } else {
            self.back_from_app(LAYOUTS)
        }
    }

    pub(crate) fn layout_observation_allowed(&self) -> bool {
        self.focus.confirmed
            && self
                .focus
                .current
                .as_ref()
                .is_some_and(|s| s.active_host() == Some(LAYOUTS))
            && match self.pages.view_ref(LAYOUTS) {
                Some(View::Layout(_)) => true,
                Some(View::LaunchLayout { install, intent }) => {
                    self.layouts.recording_directions()
                        && self.current_launch_step(*install, *intent, Step::Layout)
                }
                _ => false,
            }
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
            let generation = self.focus.epoch;
            self.send_input(if self.layouts.recording_directions() {
                Input::StartDirectionRecording {
                    generation,
                    observation,
                }
            } else {
                Input::StartObservation {
                    generation,
                    observation,
                }
            })?;
        }
        if effect.changed {
            self.library();
        }
        // Re-entering focus while completing the launch chooser revokes its
        // pending handoff. Only changed defaults affect built-in clients.
        if effect.default_changed {
            self.refresh_shortcut_route()?;
        } else if effect.changed || effect.speed_changed {
            // Renew the route and X11 menu policy even for same-mode edits.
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
        pages.bind_tool(LAYOUTS, "app:layouts", None);
        pages.replace_tool_root(LAYOUTS, a.clone()).unwrap();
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
        pages.replace_tool_root(LAYOUTS, b.clone()).unwrap();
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
    #[ignore = "requires isolated X11 and built Home"]
    fn sidebar_actor_directions_record_into_the_active_draft_only() -> Result<()> {
        record_in_layout(false)
    }

    #[test]
    #[ignore = "requires isolated X11 and built Home"]
    fn sidebar_actor_directions_revoke_sampling_when_the_launch_step_ends() -> Result<()> {
        record_in_layout(true)
    }

    fn record_in_layout(launch: bool) -> Result<()> {
        use wdeck_input::{Button, DeviceSample, PhysicalEvent, SystemKeys};
        ensure!(enabled("WD_ISOLATED"));
        let temp = tempfile::tempdir()?;
        let (tx, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(fixture_paths(temp.path())?, false, tx, updates)?;
        present_actor(&mut core, Role::Home)?;
        core.layouts = wdeck_layouts::Layouts::default().with_device(DeviceKind::PocketDs);
        if launch {
            let game = crate::pages::disk_tests::publish(&mut core)?;
            core.game_action(&game.id(), GameAction::Play)?;
            present_actor(&mut core, LAYOUTS)?;
            core.activated(core.focus.current.clone().unwrap())?;
        } else {
            core.open(Role::Home, Route::Layouts)?;
            present_actor(&mut core, LAYOUTS)?;
        }
        let (worker, physical, _output) =
            wdeck_input::spawn_simulated_with_keys(SystemKeys::PocketDs)?;
        crate::scene::directions::tests::pair(&mut core, &worker, &physical)?;
        let original = std::mem::replace(&mut core.services.input, worker.commands.clone());
        let press = |core: &mut Core, key: &str| -> Result<()> {
            let page = &core.pages.permits[&LAYOUTS].wire;
            ensure!(
                page.field(key).is_some_and(|f| !f.disabled),
                "missing {key} on {}",
                page.id
            );
            core.field(LAYOUTS, page.revision, key, String::new())
        };
        if launch {
            press(&mut core, "layout.new")?;
            let revision = core.pages.permits[&LAYOUTS].wire.revision;
            core.field(LAYOUTS, revision, "layout.name", "Demo".into())?;
        } else {
            press(&mut core, "layout.preset.desktop")?;
        }
        for key in [
            "layout.options",
            "layout.directions",
            "layout.directions.0",
            "layout.instruction.record",
        ] {
            press(&mut core, key)?;
        }
        assert!(core.layouts.recording_directions());
        // The sampled A/B also go through the real worker, never through
        // page navigation. Ordinary calibration would deliver releases too.
        let sample = |sample| {
            physical
                .send(PhysicalEvent::Timed {
                    device: 1,
                    at: Instant::now(),
                    sample,
                })
                .unwrap()
        };
        let tap = |button| -> Result<InputEvent> {
            for pressed in [true, false] {
                sample(DeviceSample::Button { button, pressed });
            }
            let event = worker.events.recv_timeout(Duration::from_secs(2))?;
            ensure!(
                matches!(event,InputEvent::Observed {sample:DeviceSample::Button {button:key,pressed:true}, ..} if key==button),
                "{event:?}"
            );
            Ok(event)
        };
        let before = core.theme.quiet;
        for key in [Button::Down, Button::Left, Button::Up, Button::East] {
            core.input(tap(key)?)?;
        }
        assert_eq!(core.theme.quiet, before);
        assert_eq!(core.pages.permits[&LAYOUTS].wire.id, "layout.instruction");
        assert!(!core.layouts.observing_device());
        press(&mut core, "layout.instruction.record")?;
        for key in [Button::Right, Button::Right, Button::South] {
            core.input(tap(key)?)?;
        }
        assert_eq!(core.pages.permits[&LAYOUTS].wire.id, "layout.instruction");
        assert!(!core.layouts.observing_device());
        press(&mut core, "layout.instruction.apply")?;
        let row = &core.pages.permits[&LAYOUTS]
            .wire
            .field("layout.directions.0")
            .unwrap()
            .value;
        assert_eq!(row.matches('→').count(), 2, "{row}");
        press(&mut core, "layout.directions.0")?;
        press(&mut core, "layout.instruction.record")?;
        let late = tap(Button::Left)?;
        if launch {
            assert!(core.monitor.launch_intent.is_some());
            core.cancel_launch_intent();
        } else {
            core.stop_layout_observation()?;
        }
        assert!(!core.layouts.observing_device());
        core.input(late)?;
        assert!(!core.layouts.observing_device());
        assert_eq!(core.pages.permits[&LAYOUTS].wire.id, "layout.instruction");
        core.services.input = original;
        worker.send(Input::Shutdown).unwrap();
        worker.thread.join().unwrap();
        Ok(())
    }

    #[test]
    #[ignore = "requires isolated X11 and built Home"]
    fn sidebar_actor_shortcut_selection_follows_catalog_and_instance() -> Result<()> {
        ensure!(enabled("WD_ISOLATED"));
        let temp = tempfile::tempdir()?;
        let (tx, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(fixture_paths(temp.path())?, false, tx, updates)?;
        present_actor(&mut core, Role::Home)?;
        let desktop = |id: &str| wdeck_browse::DesktopApp {
            id: id.into(),
            title: "Demo".into(),
            comment: String::new(),
            icon: String::new(),
            path: "fixture.desktop".into(),
        };
        core.apps = vec![desktop("one.desktop")];
        core.steam_icon = Some(String::new());
        core.refresh_layout_applications()?;
        assert!(core.layouts.needs_application_catalog());
        let press = |core: &mut Core, key: &str| {
            let revision = core.pages.permits[&LAYOUTS].wire.revision;
            core.field(LAYOUTS, revision, key, String::new())
        };
        let open = |core: &mut Core| -> Result<String> {
            core.open(Role::Home, Route::Layouts)?;
            let task = present_actor(core, LAYOUTS)?;
            for key in [
                "layout.preset.desktop",
                "layout.layer",
                "layout.button.Down",
                "layout.binding.tab.system",
                "layout.binding.system.SwitchApplication",
            ] {
                press(core, key)?;
            }
            Ok(task)
        };
        let task = open(&mut core)?;
        let first = core.pages.permits[&LAYOUTS].wire.clone();
        let steam = format!("layout.app.{STEAM_APP_ID}");
        assert!(first.field(&steam).is_some());
        assert!(first.field("layout.app.one.desktop").is_some());
        core.apps = vec![desktop("two.desktop")];
        core.steam_icon = None;
        core.refresh_layout_applications()?;
        let second = core.pages.permits[&LAYOUTS].wire.clone();
        assert!(second.field(&steam).unwrap().disabled);
        assert!(second.field("layout.app.one.desktop").unwrap().disabled);
        assert!(second.field("layout.app.two.desktop").is_none());
        core.field(
            LAYOUTS,
            first.revision,
            "layout.app.one.desktop",
            String::new(),
        )?;
        assert_eq!(core.pages.permits[&LAYOUTS].wire.id, "layout.applications");
        core.go("home")?;
        present_actor(&mut core, Role::Home)?;
        core.lost_management(LAYOUTS)?;
        assert!(core.layouts.needs_application_catalog());
        assert_ne!(task, open(&mut core)?);
        let key = "layout.app.two.desktop";
        core.field(LAYOUTS, second.revision, key, String::new())?;
        assert_eq!(core.pages.permits[&LAYOUTS].wire.id, "layout.applications");
        press(&mut core, key)?;
        let factory = core.layouts.preset(&core.db, None)?;
        let editing_epoch = core.focus.epoch;
        press(&mut core, "layout.save")?;
        assert_eq!(core.focus.epoch, editing_epoch);
        let library = &core.pages.permits[&LAYOUTS].wire;
        assert_eq!(library.id, "layout.library");
        assert_eq!(core.layouts.preset(&core.db, None)?, factory);
        let copy = library
            .cursor
            .strip_prefix("layout.preset.")
            .context("saved copy")?;
        let choose = format!("layout.default.{copy}");
        press(&mut core, &choose)?;
        assert_eq!(
            core.ui_layout()?.preset.fn_bindings[&wdeck_input::Button::Down],
            wdeck_input::Binding::SwitchApplication {
                id: "two.desktop".into()
            }
        );
        Ok(())
    }

    #[test]
    fn only_the_requested_installation_can_answer_a_launch_step() {
        let install = Uuid::new_v4();
        let intent = Uuid::new_v4();
        let id = install.to_string();
        let view = View::LaunchLayout { install, intent };
        assert_eq!(
            layout_reply(&view, Some(&id)),
            Some((install, intent, true))
        );
        assert_eq!(layout_reply(&view, None), Some((install, intent, false)));
        assert_eq!(
            layout_reply(&view, Some(&Uuid::new_v4().to_string())),
            Some((install, intent, false))
        );
        assert_eq!(
            layout_reply(&View::Layout(Some(id.clone())), Some(&id)),
            None
        );

        // Reopening the same owner for a new intent must invalidate even
        // identical controls issued for an earlier choice.
        let mut pages = Pages::default();
        pages.bind_tool(LAYOUTS, "app:layouts", None);
        pages.replace_tool_root(LAYOUTS, view.clone()).unwrap();
        let wire = pages.grant(
            LAYOUTS,
            view,
            Page::new("layout.launch", "选择游戏按键布局").fields([Field::new(
                "layout.launch",
                "保存并启动",
            )
            .confirm(Emphasis::Primary)]),
        );
        assert!(pages
            .authorize(LAYOUTS, wire.revision, "layout.launch", "")
            .is_some());
        pages
            .replace_tool_root(
                LAYOUTS,
                View::LaunchLayout {
                    install,
                    intent: Uuid::new_v4(),
                },
            )
            .unwrap();
        assert!(pages
            .authorize(LAYOUTS, wire.revision, "layout.launch", "")
            .is_none());
    }
}
