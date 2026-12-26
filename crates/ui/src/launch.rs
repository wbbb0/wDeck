//! Home owns the launch surface. Only the session decides when a verified
//! game window can take focus. Entrance animations never acknowledge an exit.
use super::*;

pub(super) struct GameLaunch {
    anchor: Option<String>,
    art: Artwork,
}

impl Context {
    pub(super) fn game_transition(
        &mut self,
        visual: Option<&TransitionSpec>,
        token: u64,
        direction: i8,
    ) -> bool {
        if let Some((spec, art)) = visual
            .filter(|spec| spec.kind == MotionKind::LaunchWaiting)
            .and_then(|spec| spec.launch.as_deref().map(|art| (spec, art)))
        {
            if self.w.get_launch_handoff() {
                self.w.set_launch_handoff(false);
                self.w.set_launch_can_back(true);
            }
            self.w.set_motion_reversing(false);
            self.w.set_motion_mode(MotionPhase::Idle);
            self.exit_token = None;
            self.layer_state(true, false, i32::from(direction));
            self.show_game_launch(spec, art);
            return true;
        }
        if let Some(game) = self.game_launch.as_ref() {
            let handoff = visual.is_some_and(|spec| {
                spec.kind == MotionKind::ExpandFromHome
                    && spec.anchor.is_some()
                    && spec.anchor == game.anchor
            });
            if handoff && token != 0 && self.w.get_launch_open() {
                self.exit_token = Some(token);
                self.w.set_launch_handoff(true);
                self.w.set_motion_mode(MotionPhase::ExpandFromHome);
                self.layer_state(true, true, i32::from(direction));
                // The held image may have no dirty bindings before the paint acknowledgment.
                self.w.window().request_redraw();
                return true;
            }
            if token == 0 && (handoff || visual.is_none()) {
                self.exit_token = None;
                self.w.set_launch_handoff(false);
                self.w.set_motion_mode(MotionPhase::Idle);
                self.layer_state(true, false, i32::from(direction));
                self.dismiss_game_launch();
                return true;
            }
            self.clear_game_launch();
        }
        false
    }

    fn show_game_launch(&mut self, spec: &TransitionSpec, art: &LaunchArt) {
        let same = self
            .game_launch
            .as_ref()
            .is_some_and(|game| game.anchor == spec.anchor);
        if !same {
            self.clear_game_launch();
            let entry = self
                .launch_anchors
                .iter()
                .find(|(task, _, _)| Some(task.as_str()) == spec.anchor.as_deref())
                .map(|(_, entry, _)| *entry);
            let recent = match entry {
                Some(HomeEntry::Recent | HomeEntry::Play) => true,
                None => self.w.get_tab() == 1 && self.w.get_top(),
                _ => false,
            };
            let origin = spec.rect.filter(|rect| rect.fits() && !recent).map_or_else(
                LaunchBounds::default,
                |rect| LaunchBounds {
                    x: f32::from(rect.x) / 1000.,
                    y: f32::from(rect.y) / 1000.,
                    width: f32::from(rect.width) / 1000.,
                    height: f32::from(rect.height) / 1000.,
                    visible: true,
                },
            );
            self.w.set_launch_origin(origin);
            self.w.set_launch_recent(recent);
            self.w
                .set_launch_context(self.w.get_launch_context().wrapping_add(1));
        }
        let mut frame = if same
            && self
                .game_launch
                .as_ref()
                .is_some_and(|game| game.art == art.art)
        {
            self.w.get_launch_art()
        } else {
            LaunchVisual::default()
        };
        frame.title = art.title.as_str().into();
        frame.status = art.status.as_str().into();
        self.w.set_launch_art(frame);
        self.game_launch = Some(GameLaunch {
            anchor: spec.anchor.clone(),
            art: art.art.clone(),
        });
        if !self.w.get_launch_open() {
            self.w.set_launch_present(true);
            self.w.set_launch_can_back(true);
            self.set_game_launch_open(true);
        }
        self.refresh_game_launch_art();
    }

    pub(super) fn refresh_game_launch_art(&mut self) {
        let Some(game) = self.game_launch.as_ref() else {
            return;
        };
        if !self.w.get_launch_open() {
            return;
        }
        let art = &game.art;
        let mut frame = self.w.get_launch_art();
        if frame.hero.size().width == 0 {
            frame.hero = self.art.get(&art.hero, Size::Wide);
        }
        if frame.cover.size().width == 0
            && (frame.hero.size().width == 0 || self.w.get_launch_origin().visible)
        {
            frame.cover = self.art.get(&art.cover, Size::Cover);
        }
        let (logo, shade) = self.art.game_logo(
            game.anchor.as_deref().unwrap_or_default(),
            &art.logo,
            self.theme.light,
        );
        frame.logo = logo;
        frame.shade = shade;
        self.w.set_launch_art(frame);
    }

    fn set_game_launch_open(&self, open: bool) {
        // A conditional component has not yet sampled its initial progress
        // when the launch message arrives. Preserve the current endpoint.
        let _ = self.w.get_launch_progress();
        self.w.set_launch_open(open);
        let _ = self.w.get_launch_progress();
    }

    fn dismiss_game_launch(&mut self) {
        self.w.set_launch_can_back(false);
        self.set_game_launch_open(false);
        if !self.w.get_launch_visible() {
            self.clear_game_launch();
        }
    }

    pub(super) fn clear_game_launch(&mut self) {
        if self.game_launch.take().is_some() {
            self.w.set_launch_present(false);
            self.w.set_launch_resetting(true);
            // Reset even when a retraction already targets zero.
            self.set_game_launch_open(true);
            self.set_game_launch_open(false);
            self.w.set_launch_resetting(false);
            self.w.set_launch_can_back(false);
            self.w.set_launch_art(LaunchVisual::default());
        }
        self.w.set_launch_handoff(false);
    }
}
