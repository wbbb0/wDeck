//! Home owns the launch surface. The session decides when a verified
//! window can take focus and sends the corresponding exit token.
use super::*;

pub(super) struct GameLaunch {
    anchor: Option<String>,
    art: Artwork,
    origin: Option<(HomeEntry, LaunchRect)>,
    painted: bool,
}

impl Context {
    pub(super) fn sync_desktop_icons(
        &mut self,
        icons: &wdeck_protocol::DesktopIcons,
        apps: &[wdeck_protocol::Application],
    ) {
        if self.art.icon_revision == icons.revision {
            return;
        }
        self.art.icon_revision = icons.revision;
        let Some(launch) = self.game_launch.as_mut() else {
            return;
        };
        let Some(key) = launch
            .anchor
            .as_deref()
            .and_then(Self::application_entry_id)
        else {
            return;
        };
        launch.art.icon = if key == ":steam" {
            icons.steam.clone()
        } else {
            apps.iter()
                .find(|app| app.id == key)
                .map(|app| app.icon.clone())
                .unwrap_or_default()
        };
    }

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
                if !game.painted {
                    // A verified window arrived before the launch surface was
                    // shown. Acknowledge the existing Home frame.
                    self.w.set_launch_present(false);
                    self.w.set_launch_resetting(true);
                    self.set_game_launch_open(false);
                    self.w.set_launch_resetting(false);
                }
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
        let origin = if same {
            self.game_launch.as_ref().and_then(|game| game.origin)
        } else {
            self.clear_game_launch();
            let origin = spec
                .anchor
                .as_deref()
                .zip(spec.rect)
                .and_then(|(task, rect)| {
                    let (_, kind, _) = self
                        .launch_anchors
                        .iter()
                        .find(|(id, _, saved)| id == task && *saved == rect)?;
                    Self::entry_matches(&self.w, task, *kind, rect, false).then_some((*kind, rect))
                });
            self.w
                .set_launch_origin(origin.map_or_else(LaunchBounds::default, |(_, rect)| {
                    LaunchBounds {
                        x: f32::from(rect.x) / 1000.,
                        y: f32::from(rect.y) / 1000.,
                        width: f32::from(rect.width) / 1000.,
                        height: f32::from(rect.height) / 1000.,
                        visible: true,
                    }
                }));
            if let Some((kind, _)) = origin {
                let task = spec.anchor.as_deref().unwrap_or_default();
                let source = Self::application_entry_id(task).unwrap_or(task);
                self.w.set_launch_source(source.into());
                self.w.set_launch_source_kind(kind);
            }
            self.w.set_launch_detach_progress(0.);
            self.w
                .set_launch_context(self.w.get_launch_context().wrapping_add(1));
            origin
        };
        let mut frame = if same
            && self
                .game_launch
                .as_ref()
                .is_some_and(|game| game.art == art.art)
        {
            self.w.get_launch_art()
        } else {
            self.launch_art_from_entry(spec.anchor.as_deref().unwrap_or_default(), origin)
        };
        frame.title = art.title.as_str().into();
        frame.status = art.status.as_str().into();
        self.w.set_launch_art(frame);
        let painted = self.game_launch.as_ref().is_some_and(|game| game.painted);
        self.game_launch = Some(GameLaunch {
            anchor: spec.anchor.clone(),
            art: art.art.clone(),
            origin,
            painted,
        });
        if !self.w.get_launch_open() {
            self.w.set_launch_present(true);
            self.w.set_launch_can_back(true);
            self.set_game_launch_open(true);
        }
        self.refresh_game_launch_art();
    }

    fn launch_art_from_entry(
        &self,
        task: &str,
        origin: Option<(HomeEntry, LaunchRect)>,
    ) -> LaunchVisual {
        if let Some(id) = Self::application_entry_id(task) {
            let glyph = if task == "steam" { "steam" } else { "file" };
            let tile = self
                .w
                .get_application_items()
                .iter()
                .find(|item| item.id == id);
            return LaunchVisual {
                application: true,
                glyph: tile
                    .as_ref()
                    .map_or_else(|| glyph.into(), |tile| tile.icon.clone()),
                icon: tile.map_or_else(Default::default, |tile| tile.pix),
                ..Default::default()
            };
        }
        let tile = origin
            .and_then(|(kind, _)| Self::game_entry(&self.w, task, kind))
            .unwrap_or_default();
        LaunchVisual {
            tile,
            ..Default::default()
        }
    }

    pub(super) fn pending_launch_paint(&self) -> Option<i32> {
        (!self.game_launch.as_ref()?.painted
            && self.w.get_launch_visible()
            && self.w.get_launch_progress() > 0.)
            .then(|| self.w.get_launch_context())
    }

    pub(super) fn mark_launch_painted(&mut self, context: i32) {
        if self.w.get_launch_context() == context {
            if let Some(game) = &mut self.game_launch {
                game.painted = true;
            }
        }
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
        if frame.application {
            let current = self
                .art
                .desktop(&art.icon, game.anchor.as_deref() == Some("steam"));
            if frame.icon != current {
                frame.icon = current;
                self.w.set_launch_art(frame);
            }
            return;
        }
        if frame.hero.size().width == 0 {
            frame.hero = self.art.get(&art.hero, Size::Wide);
        }
        if frame.tile.pix.size().width == 0
            && (frame.hero.size().width == 0 || self.w.get_launch_origin().visible)
        {
            frame.tile.pix = self.art.get(&art.cover, Size::Cover);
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
        if let Some((task, (kind, rect))) = self
            .game_launch
            .as_ref()
            .and_then(|game| game.anchor.as_deref().zip(game.origin))
        {
            if !Self::entry_matches(&self.w, task, kind, rect, false)
                || !Self::entry_matches(&self.w, task, kind, rect, true)
            {
                // Let the current image fade in place if the card moved or
                // disappeared. The old rectangle no longer belongs to us.
                self.w.set_launch_source("".into());
                self.w
                    .set_launch_detach_progress(self.w.get_launch_progress());
            }
        }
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
            self.w.set_launch_source("".into());
            self.w.set_launch_art(LaunchVisual::default());
        }
        self.w.set_launch_handoff(false);
    }
}
