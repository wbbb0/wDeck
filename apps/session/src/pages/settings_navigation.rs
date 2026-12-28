//! Settings owns its history. Session retains one active service projection,
//! plus at most one unresolved navigation until its device read completes.
use super::*;

pub(super) struct Candidate {
    generation: u64,
    source: Option<View>,
}

pub(super) struct Pending {
    pub(super) movement: SettingsMove,
    pub(super) cursor: Option<String>,
    origin: Option<View>,
}

fn settings_route(view: &View) -> Option<SettingsRoute> {
    Some(match view {
        View::System(category) => SettingsRoute::Category(*category),
        View::Device(section) => SettingsRoute::Device(SettingsDevice::from_section(section)?),
        View::Theme => SettingsRoute::Theme,
        View::Idle => SettingsRoute::Idle,
        View::QuickLayout => SettingsRoute::QuickLayout,
        View::Hud => SettingsRoute::Hud,
        View::HudEditor => SettingsRoute::HudEditor,
        View::Proxy => SettingsRoute::Proxy,
        _ => return None,
    })
}

fn settings_view(route: SettingsRoute) -> View {
    match route {
        SettingsRoute::Category(category) => View::System(category),
        SettingsRoute::Device(device) => View::Device(device.section().into()),
        SettingsRoute::Theme => View::Theme,
        SettingsRoute::Idle => View::Idle,
        SettingsRoute::QuickLayout => View::QuickLayout,
        SettingsRoute::Hud => View::Hud,
        SettingsRoute::HudEditor => View::HudEditor,
        SettingsRoute::Proxy => View::Proxy,
    }
}

impl Pages {
    pub(crate) fn begin_settings_frame(&mut self, generation: u64) {
        let source = self
            .pending_settings
            .as_ref()
            .map_or_else(|| self.view(SETTINGS), |pending| pending.origin.clone());
        self.settings_candidate = Some(Candidate { generation, source });
    }

    pub(crate) fn settings_read_pending(&self) -> bool {
        matches!(self.view(SETTINGS), Some(View::Device(_)))
            && self.device.contains_key(&SETTINGS)
            && self.scope(SETTINGS).is_some_and(|scope| scope.live())
    }

    pub(crate) fn settings_projection_ready(&self, generation: u64) -> bool {
        self.settings_candidate
            .as_ref()
            .is_some_and(|c| c.generation == generation)
            && !self.retained_settings_device
            && self.pending_settings.is_none()
            && self.permits.get(&SETTINGS).is_some_and(|permit| {
                (!matches!(permit.view, View::Device(_)) || permit.scope.is_some())
                    && self.settings_permit(permit.wire.revision).is_some()
            })
    }

    pub(crate) fn finish_settings_frame(&mut self, generation: u64, committed: bool) {
        let Some(candidate) = self
            .settings_candidate
            .take_if(|c| c.generation == generation)
        else {
            return;
        };
        if committed {
            return;
        }
        // The source is a route, never a cached capability. Re-read it on
        // the next activation, even if it happened to use the same device.
        self.retire_device(SETTINGS);
        self.permits.remove(&SETTINGS);
        self.settings_back = None;
        self.settings_editor = None;
        self.pending_settings = None;
        self.retained_settings_device = false;
        if let Some(view) = candidate.source {
            self.stacks.insert(SETTINGS, vec![view]);
        } else {
            self.stacks.remove(&SETTINGS);
        }
    }

    pub(super) fn settings_wire(&self, p: &mut Page, movement: SettingsMove) {
        let Some(route) = self.view(SETTINGS).as_ref().and_then(settings_route) else {
            return;
        };
        p.settings_navigation = Some(SettingsNavigation { route, movement });
    }

    pub(super) fn projects_shared_settings(&self) -> bool {
        // Every category carries the other categories' instant previews.
        matches!(self.view(SETTINGS), Some(View::System(_) | View::Theme))
    }

    pub(crate) fn settings_current(&self, role: Role, view: &View) -> bool {
        role == SETTINGS
            && self
                .permits
                .get(&role)
                .is_some_and(|p| &p.view == view && self.settings_permit(p.wire.revision).is_some())
    }

    pub(super) fn abandon_settings_navigation(&mut self) {
        let Some(pending) = self.pending_settings.take() else {
            return;
        };
        let fallback = pending
            .origin
            .or_else(|| {
                self.view(SETTINGS)
                    .as_ref()
                    .and_then(settings_route)
                    .and_then(SettingsRoute::parent)
                    .map(settings_view)
            })
            .unwrap_or(View::System(SettingsCategory::Network));
        self.stacks.insert(SETTINGS, vec![fallback]);
    }

    fn settings_permit(&self, revision: u64) -> Option<&Permit> {
        self.permits.get(&SETTINGS).filter(|p| {
            p.wire.revision == revision
                && self.view(SETTINGS).as_ref() == Some(&p.view)
                && p.scope.as_ref().is_none_or(|scope| scope.live())
        })
    }

    fn accept_settings_back(&mut self, revision: u64) -> bool {
        if self.settings_back != Some(revision) {
            return false;
        }
        self.settings_back = None;
        self.settings_permit(revision).is_some()
    }

    pub(crate) fn claim_settings_editor(&mut self, token: u64, revision: u64, key: String) -> bool {
        if token == 0 || !self.settings_editor_allowed(revision, &key) {
            return false;
        }
        self.settings_editor = Some((token, revision, key));
        true
    }

    pub(crate) fn settings_editor_live(&self, token: u64) -> bool {
        self.settings_editor
            .as_ref()
            .is_some_and(|(issued, revision, key)| {
                token == *issued && self.settings_editor_allowed(*revision, key)
            })
    }

    pub(crate) fn release_settings_token(&mut self, token: u64) -> bool {
        if self
            .settings_editor
            .as_ref()
            .is_some_and(|(current, ..)| *current == token)
        {
            self.settings_editor = None;
            return true;
        }
        false
    }

    fn settings_editor_allowed(&self, revision: u64, key: &str) -> bool {
        let Some(p) = self.settings_permit(revision) else {
            return false;
        };
        let Some(field) = p.wire.field(key).filter(|field| !field.disabled) else {
            return false;
        };
        let Control::Text { secret, .. } = field.control else {
            return false;
        };
        match &p.view {
            View::Device(section) if p.scope.is_some() => matches!(
                (section.as_str(), key, secret),
                ("wifi", "device.wifi.password", true)
                    | ("bluetooth", "device.bt.pin", true)
                    | ("display", "bottom.seconds", false)
            ),
            View::Proxy => !secret && matches!(key, "name" | "url" | "address"),
            _ => false,
        }
    }
}

impl Core {
    pub(crate) fn enter_management_page(&mut self, role: Role, view: View) -> Result<()> {
        ensure!(role.is_management(), "management role required");
        if role != SETTINGS {
            return self.push(role, view);
        }
        self.navigate_settings(view, SettingsMove::Open)
    }

    pub(super) fn push_settings(&mut self, view: View) -> Result<()> {
        if settings_route(&view).is_some() {
            return self.navigate_settings(view, SettingsMove::Push);
        }
        // P6 will give these tools their own hosts. Until then they continue
        // in Home above its existing sheet, without extending Settings' grants.
        ensure!(
            matches!(
                view,
                View::Storage | View::Hidden | View::Sensitivity | View::Layout(None) | View::Power
            ),
            "unexpected settings destination"
        );
        if self.pages.layout.is_some() && matches!(view, View::Layout(_) | View::Sensitivity) {
            self.inform("请先完成当前布局编辑");
            return Ok(());
        }
        self.push(Role::Home, view)?;
        self.go("home")
    }

    pub(super) fn navigate_settings(&mut self, view: View, movement: SettingsMove) -> Result<()> {
        let (view, cursor) = match view {
            View::SettingsTarget { device, cursor } => {
                (View::Device(device.section().into()), cursor)
            }
            view => (view, None),
        };
        ensure!(settings_route(&view).is_some(), "not a settings page");
        let old = self.pages.view(SETTINGS);
        if old.as_ref() == Some(&view)
            && cursor.is_none()
            && self.pages.permits.contains_key(&SETTINGS)
        {
            self.replay(SETTINGS);
            return Ok(());
        }
        if old == Some(View::Proxy) && view != View::Proxy {
            if self.pages.proxy.exclusive() && movement == SettingsMove::Open {
                self.inform("请先完成当前代理确认");
                self.replay(SETTINGS);
                return Ok(());
            }
            if movement == SettingsMove::Back {
                self.pages.proxy.release();
            }
        }
        let origin = match self.pages.pending_settings.take() {
            Some(previous) => previous.origin,
            None => old,
        };
        self.pages.settings_back = None;
        self.pages.retire_device(SETTINGS);
        self.pages.permits.remove(&SETTINGS);
        self.pages.retained_settings_device = false;
        self.pages.pending_settings = Some(Pending {
            movement,
            cursor,
            origin,
        });
        self.pages.stacks.insert(SETTINGS, vec![view.clone()]);
        if view == View::Proxy && self.pages.proxy.needs_load() {
            self.proxy_request(proxy::Request::Load);
        }
        if view == View::Idle {
            self.read_startup();
        }
        if let Err(error) = self.render_page(SETTINGS) {
            self.cancel_settings_target();
            return Err(error);
        }
        Ok(())
    }

    /// A missing row must never select the next device at that position or
    /// leave an empty temporary navigation segment above the previous draft.
    pub(super) fn cancel_settings_target(&mut self) {
        self.pages.abandon_settings_navigation();
        self.pages.retire_device(SETTINGS);
        self.pages.permits.remove(&SETTINGS);
        if self.render_page(SETTINGS).is_err() {
            self.inform("无法恢复原设置页面");
        }
    }

    pub(super) fn request_settings_back(&mut self) -> Result<()> {
        if self.pages.pending_settings.is_some() {
            self.cancel_settings_target();
            return Ok(());
        }
        if let Some(permit) = self.pages.permits.get(&SETTINGS) {
            let revision = permit.wire.revision;
            self.pages.settings_back = Some(revision);
            self.emit_page(SETTINGS, Event::SettingsBack { revision });
        }
        Ok(())
    }

    pub(crate) fn settings_return(
        &mut self,
        revision: u64,
        target: Option<SettingsRoute>,
    ) -> Result<()> {
        if !self.pages.accept_settings_back(revision) {
            return Ok(());
        }
        match target {
            Some(route) => self.navigate_settings(settings_view(route), SettingsMove::Back),
            None => self.return_from_management(SETTINGS),
        }
    }

    pub(crate) fn restore_settings_device_view(&mut self) -> Result<()> {
        if self.pages.projects_shared_settings()
            || (self.pages.view(SETTINGS).is_some()
                && !self.pages.permits.contains_key(&SETTINGS)
                && !self.pages.device.contains_key(&SETTINGS))
        {
            self.render_page(SETTINGS)?;
        } else if self.pages.pending_settings.is_none() {
            self.refresh_display(SETTINGS);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_cancel_restores_the_service_route_but_never_its_prior_grant() {
        let mut pages = Pages::default();
        let source = View::System(SettingsCategory::Appearance);
        pages.stacks.insert(SETTINGS, vec![source.clone()]);
        let original = pages.grant(SETTINGS, source.clone(), Page::new("appearance", "外观"));
        pages.begin_settings_frame(13);
        let target = View::Device("wifi".into());
        pages.stacks.insert(SETTINGS, vec![target.clone()]);
        let lease = pages.scopes.entry(SETTINGS).or_default().0.clone();
        pages.device.insert(SETTINGS, 30);
        assert!(!pages.settings_projection_ready(13));
        assert!(pages.settings_read_pending());
        pages.device.remove(&SETTINGS);
        let projected = pages.grant(SETTINGS, target.clone(), Page::new("wifi", "网络"));
        assert!(pages.settings_projection_ready(13));
        assert!(!pages.settings_projection_ready(12));
        pages.finish_settings_frame(12, false);
        assert_eq!(pages.view(SETTINGS), Some(target.clone()));
        pages.finish_settings_frame(13, false);
        assert!(!lease.live());
        assert_eq!(pages.view(SETTINGS), Some(source));
        assert!(pages.settings_permit(original.revision).is_none());
        assert!(pages.settings_permit(projected.revision).is_none());
        pages.begin_settings_frame(14);
        pages.stacks.insert(SETTINGS, vec![target.clone()]);
        pages.scopes.entry(SETTINGS).or_default();
        pages.grant(SETTINGS, target.clone(), Page::new("wifi", "网络"));
        assert!(pages.settings_projection_ready(14));
        pages.finish_settings_frame(14, true);
        pages.finish_settings_frame(14, false);
        assert_eq!(pages.view(SETTINGS), Some(target));
    }

    #[test]
    fn a_pending_device_read_cannot_confirm_an_empty_or_revoked_frame() {
        let mut pages = Pages::default();
        pages.begin_settings_frame(21);
        assert!(!pages.settings_projection_ready(21));
        let view = View::Device("display".into());
        pages.stacks.insert(SETTINGS, vec![view.clone()]);
        pages.grant(SETTINGS, view.clone(), Page::new("busy", "设备繁忙"));
        assert!(!pages.settings_projection_ready(21));
        pages.device.insert(SETTINGS, 50);
        let lease = pages.scopes.entry(SETTINGS).or_default().0.clone();
        assert!(pages.settings_read_pending());
        pages.grant(SETTINGS, view, Page::new("display", "显示"));
        pages.retained_settings_device = true;
        assert!(!pages.settings_projection_ready(21));
        pages.retained_settings_device = false;
        lease.revoke();
        assert!(!pages.settings_read_pending());
        assert!(!pages.settings_projection_ready(21));
        pages.finish_settings_frame(21, false);
        assert!(pages.view(SETTINGS).is_none());
        assert!(!pages.device.contains_key(&SETTINGS));
    }

    #[test]
    fn only_public_settings_routes_can_be_returned_by_the_app() {
        for route in SettingsCategory::ALL
            .into_iter()
            .map(SettingsRoute::Category)
            .chain([
                SettingsRoute::Device(SettingsDevice::Audio),
                SettingsRoute::Theme,
                SettingsRoute::Idle,
                SettingsRoute::QuickLayout,
                SettingsRoute::Hud,
                SettingsRoute::HudEditor,
                SettingsRoute::Proxy,
            ])
        {
            assert_eq!(settings_route(&settings_view(route)), Some(route));
        }
        for invalid in [
            View::Device("private".into()),
            View::Storage,
            View::Power,
            View::Confirm("shutdown".into()),
            View::Layout(None),
        ] {
            assert_eq!(settings_route(&invalid), None);
        }
    }

    #[test]
    fn shared_settings_include_inactive_category_previews_and_skip_editors() {
        let mut pages = Pages::default();
        for view in [
            View::System(SettingsCategory::Appearance),
            View::System(SettingsCategory::Network),
            View::Theme,
        ] {
            pages.stacks.insert(SETTINGS, vec![view]);
            assert!(pages.projects_shared_settings());
        }
        for view in [
            View::Device("wifi".into()),
            View::Proxy,
            View::QuickLayout,
            View::Idle,
        ] {
            pages.stacks.insert(SETTINGS, vec![view]);
            assert!(!pages.projects_shared_settings());
        }
        pages.stacks.remove(&SETTINGS);
        assert!(!pages.projects_shared_settings());
    }

    #[test]
    fn only_settings_can_use_its_current_startup_or_proxy_grant() {
        let mut pages = Pages::default();
        for view in [View::Idle, View::Proxy] {
            pages.stacks.insert(SETTINGS, vec![view.clone()]);
            pages.grant(SETTINGS, view.clone(), Page::new("settings", "设置"));
            assert!(pages.settings_current(SETTINGS, &view));
            assert!(!pages.settings_current(Role::Home, &view));
            assert!(!pages.settings_current(Role::Shell, &view));
            pages.stacks.insert(SETTINGS, vec![View::Theme]);
            assert!(!pages.settings_current(SETTINGS, &view));
        }
    }

    #[test]
    fn suspending_a_pending_deep_link_forgets_its_target_not_the_origin() {
        let mut pages = Pages::default();
        pages
            .stacks
            .insert(SETTINGS, vec![View::Device("wifi".into())]);
        pages.pending_settings = Some(Pending {
            origin: Some(View::Device("display".into())),
            movement: SettingsMove::Open,
            cursor: Some("device.wifi.network.lost".into()),
        });
        let scope = pages.scopes.entry(SETTINGS).or_default().0.clone();
        pages.device.insert(SETTINGS, 41);
        assert!(pages.suspend_device(SETTINGS).is_none());
        assert!(pages.pending_settings.is_none());
        assert_eq!(pages.view(SETTINGS), Some(View::Device("display".into())));
        assert!(!scope.live() && !pages.device.contains_key(&SETTINGS));
    }

    #[test]
    fn settings_back_ack_is_one_shot_and_bound_to_the_current_grant() {
        let mut pages = Pages::default();
        let view = View::System(SettingsCategory::Network);
        pages.stacks.insert(SETTINGS, vec![view.clone()]);
        let grant = pages.grant(SETTINGS, view.clone(), Page::new("system", "设置"));
        assert!(!pages.accept_settings_back(grant.revision));
        pages.settings_back = Some(grant.revision);
        assert!(pages.accept_settings_back(grant.revision));
        assert!(!pages.accept_settings_back(grant.revision));
        pages.settings_back = Some(grant.revision);
        pages.grant(SETTINGS, view, Page::new("system", "设置"));
        assert!(!pages.accept_settings_back(grant.revision));
    }

    #[test]
    fn proxy_pin_and_timeout_editors_cannot_exchange_field_types() {
        for (view, key, private) in [
            (View::Proxy, "name", false),
            (View::Proxy, "url", false),
            (View::Proxy, "address", false),
            (View::Device("bluetooth".into()), "device.bt.pin", true),
            (View::Device("display".into()), "bottom.seconds", false),
        ] {
            let mut pages = Pages::default();
            pages.stacks.insert(SETTINGS, vec![view.clone()]);
            if matches!(view, View::Device(_)) {
                pages.scopes.entry(SETTINGS).or_default();
            }
            for secret in [true, false] {
                let field = Field::new(key, "输入");
                let field = if secret {
                    field.password()
                } else {
                    field.edit(24)
                };
                let page = Page::new("settings", "设置").fields([field]);
                let issued = pages.grant(SETTINGS, view.clone(), page);
                assert_eq!(
                    pages.settings_editor_allowed(issued.revision, key),
                    private == secret
                );
            }
        }
    }

    #[test]
    fn settings_keyboard_requires_the_exact_live_field_and_privacy_contract() {
        let mut pages = Pages::default();
        let view = View::Device("wifi".into());
        pages.stacks.insert(SETTINGS, vec![view.clone()]);
        pages.scopes.entry(SETTINGS).or_default();
        let key = "device.wifi.password";
        let challenge =
            Page::new("device.wifi.password", "连接").fields([Field::new(key, "密码").password()]);
        let first = pages.grant(SETTINGS, view.clone(), challenge.clone());
        assert!(pages.settings_editor_allowed(first.revision, key));
        assert!(pages.claim_settings_editor(17, first.revision, key.into()));
        assert!(pages.settings_editor_live(17));
        assert!(pages.claim_settings_editor(18, first.revision, key.into()));
        assert!(!pages.release_settings_token(17));
        assert!(!pages.settings_editor_live(17));
        assert!(pages.settings_editor_live(18));
        assert!(!pages.settings_editor_allowed(first.revision, "device.bt.pin"));
        let mut disabled = challenge.clone();
        disabled.fields[0].disabled = true;
        let next = pages.grant(SETTINGS, view.clone(), disabled);
        assert!(!pages.settings_editor_allowed(first.revision, key));
        assert!(!pages.settings_editor_live(18));
        assert!(!pages.settings_editor_allowed(next.revision, key));
        let plain = pages.grant(
            SETTINGS,
            view.clone(),
            Page::new("device.wifi", "网络").fields([Field::new(key, "密码").edit(16)]),
        );
        assert!(!pages.settings_editor_allowed(plain.revision, key));
        let last = pages.grant(SETTINGS, view, challenge);
        assert_eq!(pages.suspend_device(SETTINGS), Some(last.revision));
        assert!(!pages.settings_editor_allowed(last.revision, key));
        assert!(pages.retained_settings_device);
    }
}
