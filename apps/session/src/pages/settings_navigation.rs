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
    pub(super) menu_cursor: Option<String>,
    origin: Option<View>,
}

impl Pending {
    pub(super) fn profile_uuid(&self) -> Option<uuid::Uuid> {
        let row = self.cursor.as_deref()?;
        let id = row.strip_prefix("device.wifi.profile.").or_else(|| {
            row.strip_prefix("device.wifi.network.")?;
            let key = self.menu_cursor.as_deref()?;
            key.strip_prefix("device.wifi.proxy.")
                .or_else(|| key.strip_prefix("device.wifi.update."))
        })?;
        id.parse().ok()
    }
}

// Settings keeps one history entry for a category. Its device transaction
// still needs the same scope, ticket and checked writes as other device views.
pub(super) fn device_category(view: &View) -> Option<SettingsCategory> {
    let View::Device(section) = view else {
        return None;
    };
    match SettingsDevice::from_section(section)? {
        SettingsDevice::Display => Some(SettingsCategory::Display),
        SettingsDevice::Audio => Some(SettingsCategory::Audio),
        _ => None,
    }
}

fn settings_route(view: &View) -> Option<SettingsRoute> {
    Some(match view {
        View::System(category) => SettingsRoute::Category(*category),
        View::Device(section) => match device_category(view) {
            Some(category) => SettingsRoute::Category(category),
            None => SettingsRoute::Device(SettingsDevice::from_section(section)?),
        },
        View::Theme => SettingsRoute::Theme,
        View::Idle => SettingsRoute::Idle,
        View::QuickLayout => SettingsRoute::QuickLayout,
        View::Hud => SettingsRoute::Hud,
        View::HudEditor => SettingsRoute::HudEditor,
        View::Proxy => SettingsRoute::Proxy,
        View::Download(screen) if screen.shared_settings() => SettingsRoute::Downloads,
        View::SaveSync => SettingsRoute::SaveSync,
        View::FanCurve => SettingsRoute::FanCurve,
        _ => return None,
    })
}

fn settings_view(route: SettingsRoute) -> View {
    match route {
        SettingsRoute::Category(SettingsCategory::Display) => {
            View::Device(SettingsDevice::Display.section().into())
        }
        SettingsRoute::Category(SettingsCategory::Audio) => {
            View::Device(SettingsDevice::Audio.section().into())
        }
        SettingsRoute::Category(category) => View::System(category),
        SettingsRoute::Device(device) => View::Device(device.section().into()),
        SettingsRoute::Theme => View::Theme,
        SettingsRoute::Idle => View::Idle,
        SettingsRoute::QuickLayout => View::QuickLayout,
        SettingsRoute::Hud => View::Hud,
        SettingsRoute::HudEditor => View::HudEditor,
        SettingsRoute::Proxy => View::Proxy,
        SettingsRoute::Downloads => View::Download(download::Screen::Settings),
        SettingsRoute::SaveSync => View::SaveSync,
        SettingsRoute::FanCurve => View::FanCurve,
    }
}

impl Pages {
    pub(crate) fn settings_position(&self) -> Option<SettingsRoute> {
        settings_route(self.view_ref(SETTINGS)?)
    }

    pub(super) fn download_return_cursor(&self, view: &View) -> Option<String> {
        let pending = self.pending_settings.as_ref()?;
        let View::Download(child) = pending.origin.as_ref()? else {
            return None;
        };
        let (parent, key) = child.settings_parent()?;
        (pending.movement == SettingsMove::Back && view == &View::Download(parent)).then_some(key)
    }

    /// Only the ordinary category projection is public. Deep links, prompts
    /// and stale device pages must not inherit a previous category's proof.
    pub(crate) fn capture_page(&self, role: Role) -> bool {
        match role {
            Role::Home => self.view_ref(role).is_none() && !self.permits.contains_key(&role),
            SETTINGS => {
                self.pending_settings.is_none()
                    && self.settings_back.is_none()
                    && self.permits.get(&role).is_some_and(|p| {
                        p.wire.settings.is_some()
                            && !p.wire.dialog()
                            && self.view_ref(role) == Some(&p.view)
                            && p.scope.as_ref().is_none_or(|scope| scope.live())
                    })
            }
            _ => false,
        }
    }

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
        self.forget_management_editor(SETTINGS);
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
        // Only synchronous projections can be rebuilt without invalidating
        // a live device transaction. Other previews never authorize edits.
        matches!(
            self.view(SETTINGS),
            Some(View::System(_) | View::Theme | View::Download(_))
        )
    }

    pub(super) fn can_select_category(&self, category: SettingsCategory) -> bool {
        // The user can pass through several categories before a device read
        // completes. Allow that read to be replaced, never a deep link,
        // confirmation or editor. This grants no operation on the pending page.
        if let Some(pending) = &self.pending_settings {
            return pending.movement == SettingsMove::Category && self.settings_read_pending();
        }
        self.permits.get(&SETTINGS).is_some_and(|permit| {
            self.settings_permit(permit.wire.revision).is_some()
                && permit
                    .wire
                    .settings
                    .as_ref()
                    .is_some_and(|page| page.categories.iter().any(|(id, _)| *id == category))
        })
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

    pub(super) fn settings_editor_allowed(&self, revision: u64, key: &str) -> bool {
        let Some(p) = self.settings_permit(revision) else {
            return false;
        };
        let Some(field) = p.wire.field(key).filter(|field| !field.disabled) else {
            return false;
        };
        let Control::Text { secret, limit } = field.control else {
            return false;
        };
        match &p.view {
            View::Device(section) if p.scope.is_some() => matches!(
                (section.as_str(), key, secret),
                ("wifi", "device.wifi.password", true)
                    | ("bluetooth", "device.bt.pin", true)
                    | ("display", "bottom.seconds", false)
            ),
            View::Proxy => !secret && matches!(key, "name" | "host-address" | "port" | "address"),
            View::Download(download::Screen::Rules) => {
                !secret && download::rule_editor(&p.wire, key, limit)
            }
            View::SaveSync => matches!((key, secret), ("device-name", false) | ("password", true)),
            _ => false,
        }
    }
}

impl Core {
    pub(crate) fn enter_management_page(&mut self, role: Role, view: View) -> Result<()> {
        ensure!(role.is_management(), "management role required");
        if let View::UpdateTarget(target) = view {
            ensure!(role == UPDATES, "wrong update target host");
            return self.enter_updates(target);
        }
        if role != SETTINGS {
            return self.open_tool_step(role, view);
        }
        self.navigate_settings(view, SettingsMove::Open)
    }

    pub(super) fn push_settings(&mut self, view: View) -> Result<()> {
        if settings_route(&view).is_some() {
            return self.navigate_settings(view, SettingsMove::Push);
        }
        ensure!(view == View::Power, "unexpected settings destination");
        let origin = self
            .focus
            .active()
            .filter(|a| self.focus.confirmed && a.role == Some(SETTINGS))
            .map(|a| a.task);
        self.open_home_sheet(view, origin)
    }

    pub(super) fn navigate_settings(&mut self, view: View, movement: SettingsMove) -> Result<()> {
        let mut menu_cursor = None;
        let wired = view == View::WiredTarget;
        let (view, mut cursor) = match view {
            View::SettingsTarget {
                device,
                cursor,
                menu_cursor: item,
            } => {
                menu_cursor = item;
                (View::Device(device.section().into()), cursor)
            }
            View::WiredTarget => (View::Proxy, None),
            View::CategoryTarget(category, key) => (
                settings_view(SettingsRoute::Category(category)),
                Some(key.into()),
            ),
            View::System(category) => (settings_view(SettingsRoute::Category(category)), None),
            view => (view, None),
        };
        ensure!(settings_route(&view).is_some(), "not a settings page");
        let old = self.pages.view(SETTINGS);
        if movement != SettingsMove::Back {
            let blocked = match old.as_ref() {
                Some(View::Proxy)
                    if movement == SettingsMove::Open && self.pages.proxy.exclusive() =>
                {
                    Some("请先完成当前代理确认")
                }
                Some(View::Download(_))
                    if movement == SettingsMove::Open
                        && self.pages.browser_rule_drafts.contains_key(&SETTINGS) =>
                {
                    Some("请先处理当前下载规则")
                }
                Some(View::FanCurve) if self.fan_has_edits() && view != View::FanCurve => {
                    Some("请先处理风扇曲线的更改")
                }
                _ => None,
            };
            if let Some(reason) = blocked {
                self.inform(reason);
                self.management.decline_destination(SETTINGS);
                return self.resume_settings_page();
            }
        }
        if old.as_ref() == Some(&view)
            && cursor.is_none()
            && !wired
            && movement != SettingsMove::Open
        {
            if self.pages.permits.contains_key(&SETTINGS) {
                self.replay(SETTINGS);
                return Ok(());
            }
            if movement == SettingsMove::Category && self.pages.settings_read_pending() {
                return Ok(());
            }
        }
        if old == Some(View::Proxy) && view != View::Proxy && movement == SettingsMove::Back {
            if matches!(&view, View::Device(section) if section=="wifi") {
                if let Some((row, item)) = self.pages.proxy.return_wifi() {
                    cursor = Some(row);
                    menu_cursor = Some(item);
                }
            }
            self.pages.proxy.release();
        }
        if old == Some(View::SaveSync) && view != View::SaveSync {
            self.close_save_picker();
        }
        if old == Some(View::FanCurve) && view != View::FanCurve {
            self.cancel_fan_preview();
        }
        if view == View::FanCurve && self.pages.fan.is_none() {
            return Ok(());
        }
        if wired {
            if self.pages.proxy.has_draft() {
                self.inform("请先完成网络代理编辑");
                self.management.decline_destination(SETTINGS);
                return self.resume_settings_page();
            }
            self.pages.proxy = proxy::State::wired();
        }
        let download_settings = View::Download(download::Screen::Settings);
        if old == Some(View::Download(download::Screen::ReviewRule)) {
            self.pages.browser_rule_drafts.remove(&SETTINGS);
        }
        if old.as_ref() == Some(&download_settings) && view != download_settings {
            self.withdraw_file_view(SETTINGS, &download_settings);
            self.pages.settings_download_location = None;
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
            menu_cursor,
            origin,
        });
        self.pages.stacks.insert(SETTINGS, vec![view.clone()]);
        if view == View::Proxy && self.pages.proxy.needs_load() {
            self.proxy_request(self.pages.proxy.load_request());
        }
        if view == View::System(SettingsCategory::Power) {
            self.read_startup();
            self.retry_fan();
        }
        if let Err(error) = self.render_page(SETTINGS) {
            self.cancel_settings_target();
            return Err(error);
        }
        if view != View::FanCurve {
            self.pages.fan = None;
        }
        Ok(())
    }

    /// A missing row must never select the next device at that position or
    /// leave an empty temporary navigation segment above the previous draft.
    pub(super) fn cancel_settings_target(&mut self) {
        self.management.decline_destination(SETTINGS);
        self.pages.abandon_settings_navigation();
        self.pages.retire_device(SETTINGS);
        self.pages.permits.remove(&SETTINGS);
        if self.render_page(SETTINGS).is_err() {
            self.inform("无法恢复原设置页面");
        }
    }

    pub(super) fn request_settings_back(&mut self) -> Result<()> {
        if self.pages.view_ref(SETTINGS) == Some(&View::FanCurve) && self.fan_back()? {
            return Ok(());
        }
        self.send_settings_back()
    }

    pub(super) fn send_settings_back(&mut self) -> Result<()> {
        if self.pages.pending_settings.is_some() {
            self.cancel_settings_target();
            return Ok(());
        }
        if let Some(permit) = self.pages.permits.get(&SETTINGS) {
            let revision = permit.wire.revision;
            // A late directory result must not replace this Back revision.
            self.pages.settings_download_location = None;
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
        if self.at_management_landing(SETTINGS) {
            return self.return_from_management(SETTINGS);
        }
        match target {
            Some(route) => self.navigate_settings(settings_view(route), SettingsMove::Back),
            None => match self.pages.view_ref(SETTINGS).and_then(settings_route) {
                Some(SettingsRoute::Category(_)) => self.back_from_app(SETTINGS),
                _ => Ok(()),
            },
        }
    }

    // A blocked deep link resumes the same draft as an ordinary activation.
    // Suspension may have retired the previous permit while keeping the view.
    pub(crate) fn resume_settings_page(&mut self) -> Result<()> {
        if self.pages.projects_shared_settings()
            || (self.pages.view(SETTINGS).is_some()
                && !self.pages.permits.contains_key(&SETTINGS)
                && !self.pages.device.contains_key(&SETTINGS))
        {
            self.render_page(SETTINGS)?;
        } else if self.pages.pending_settings.is_none() {
            self.refresh_display(SETTINGS);
        }
        self.replay(SETTINGS);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wifi_menu_targets_reopen_the_matching_batch_without_handing_off_a_grant() {
        let id = "b36f73fd-a5d3-4166-a580-4bb998aacd63";
        let mut p = Pending {
            origin: None,
            movement: SettingsMove::Back,
            cursor: Some(format!("device.wifi.profile.{id}")),
            menu_cursor: None,
        };
        assert_eq!(p.profile_uuid().unwrap().to_string(), id);
        p.cursor = Some("device.wifi.network.card:group".into());
        assert!(p.profile_uuid().is_none());
        p.menu_cursor = Some(format!("device.wifi.proxy.{id}"));
        assert_eq!(p.profile_uuid().unwrap().to_string(), id);
        p.menu_cursor = Some(format!("device.wifi.update.{id}"));
        assert_eq!(p.profile_uuid().unwrap().to_string(), id);
        p.cursor = Some("device.bt.device.pad".into());
        assert!(p.profile_uuid().is_none());
    }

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
                SettingsRoute::Device(SettingsDevice::Wifi),
                SettingsRoute::Device(SettingsDevice::Bluetooth),
                SettingsRoute::Device(SettingsDevice::Power),
                SettingsRoute::Theme,
                SettingsRoute::Idle,
                SettingsRoute::QuickLayout,
                SettingsRoute::Hud,
                SettingsRoute::HudEditor,
                SettingsRoute::Proxy,
                SettingsRoute::SaveSync,
                SettingsRoute::FanCurve,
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
    fn flat_devices_have_one_route_even_when_opened_from_an_old_device_target() {
        for (device, category) in [
            (SettingsDevice::Display, SettingsCategory::Display),
            (SettingsDevice::Audio, SettingsCategory::Audio),
        ] {
            let view = View::Device(device.section().into());
            let route = SettingsRoute::Category(category);
            assert_eq!(settings_view(SettingsRoute::Device(device)), view);
            assert_eq!(settings_view(route), view);
            assert_eq!(settings_route(&view), Some(route));
            assert_eq!(route.parent(), None);
        }
        assert_eq!(
            SettingsRoute::Hud.parent(),
            Some(SettingsRoute::Category(SettingsCategory::Display))
        );
    }

    #[test]
    #[ignore = "requires isolated X11 and built Home"]
    fn sidebar_actor_category_selection_retires_reads_but_never_authorizes_a_preview() -> Result<()>
    {
        use SettingsCategory::*;
        ensure!(enabled("WD_ISOLATED"), "isolated checks only");
        let temp = tempfile::tempdir()?;
        let (tx, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(fixture_paths(temp.path())?, false, tx, updates)?;
        core.navigate_settings(View::System(Network), SettingsMove::Open)?;
        let original = core.pages.permits[&SETTINGS].wire.revision;
        core.settings_category(Role::Shell, Display)?;
        assert_eq!(core.pages.permits[&SETTINGS].wire.revision, original);
        core.settings_category(SETTINGS, Display)?;
        let display = core.pages.device[&SETTINGS];
        let scope = core.pages.scope(SETTINGS).unwrap().clone();
        assert!(core
            .pages
            .authorize(SETTINGS, original, "wifi", "")
            .is_none());
        core.settings_category(SETTINGS, Display)?;
        core.settings_category(Role::Shell, Developer)?;
        assert_eq!(core.pages.device[&SETTINGS], display);
        core.settings_category(SETTINGS, Audio)?;
        let audio = core.pages.device[&SETTINGS];
        assert_ne!(display, audio);
        assert!(!scope.live());
        core.device_page(
            SETTINGS,
            display,
            Ok(Page::new("device.display", "显示")),
            None,
            false,
        )?;
        assert!(!core.pages.permits.contains_key(&SETTINGS));
        core.device_page(SETTINGS, audio, Err("读取失败".into()), None, false)?;
        let failed = &core.pages.permits[&SETTINGS].wire;
        assert_eq!(failed.settings.as_ref().unwrap().active, Audio);
        assert!(failed
            .settings
            .as_ref()
            .unwrap()
            .categories
            .iter()
            .all(|(_, preview)| preview.is_empty()));
        core.settings_category(SETTINGS, Input)?;
        assert_eq!(core.pages.view(SETTINGS), Some(View::System(Input)));
        core.settings_category(SETTINGS, Display)?;
        core.request_settings_back()?;
        assert_eq!(core.pages.view(SETTINGS), Some(View::System(Input)));
        assert!(!core.pages.device.contains_key(&SETTINGS));
        Ok(())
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
        for view in [View::System(SettingsCategory::Power), View::Proxy] {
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
            menu_cursor: None,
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
            (View::Proxy, "host-address", false),
            (View::Proxy, "port", false),
            (View::Proxy, "address", false),
            (View::SaveSync, "device-name", false),
            (View::SaveSync, "password", true),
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
        assert!(!pages.settings_editor_allowed(first.revision, "device.bt.pin"));
        let mut disabled = challenge.clone();
        disabled.fields[0].disabled = true;
        let next = pages.grant(SETTINGS, view.clone(), disabled);
        assert!(!pages.settings_editor_allowed(first.revision, key));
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
