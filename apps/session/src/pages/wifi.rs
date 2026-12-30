//! A scan only signals completion. The device worker that owns the page
//! re-reads it after the foreground action or network menu has finished.
use super::*;
use wdeck_device::DeviceError;

pub(super) const SCAN: &str = "device.wifi.scan";
pub(super) const CANCEL: &str = "device.wifi.abort";
const REFRESH: &str = "device.wifi.refresh";
const MAX_OPERATIONS: usize = 4;

fn pending(page: &Page, original: u64, message: &str) -> Page {
    let mut page = page.clone().waiting(message);
    page.revision = original;
    page.push(
        Field::new(CANCEL, "取消操作")
            .action()
            .footer(Nav::Select, Emphasis::Warning),
    );
    page
}

#[derive(Default)]
pub(super) struct Scan {
    // Separate from the panel lifetime so powering off can cancel just the scan.
    token: DeviceViewScope,
    finished: Option<Result<(), DeviceError>>,
}

struct Refresh {
    revision: u64,
    key: &'static str,
    scope: audio::Scope,
    result: Result<(), DeviceError>,
}

impl Pages {
    pub(crate) fn can_switch_wifi(&self) -> bool {
        self.wifi_jobs.is_empty() && !self.quick_toggles.contains_key(&system::Setting::Wifi)
    }

    fn finish_scan(&mut self, role: Role, token: &audio::Scope, result: Result<(), DeviceError>) {
        if let Some(scan) = self.wifi_scans.get_mut(&role) {
            if scan.token.0 == *token && token.live() {
                scan.finished = Some(result);
            }
        }
    }

    fn take_scan(&mut self, role: Role) -> Option<Refresh> {
        let result = self.wifi_scans.get(&role)?.finished?;
        let permit = self.permits.get(&role)?;
        let key = REFRESH;
        if self.device.contains_key(&role)
            || permit.wire.id != "device.network"
            || self.scope(role)? != permit.scope.as_ref()?
            || self
                .authorize(role, permit.wire.revision, key, "")
                .is_none()
        {
            return None;
        }
        // Never publish a background snapshot behind the session's back.
        // The returned list may have a newer revision than the scanned list.
        let revision = permit.original;
        let scope = self.scope(role)?.clone();
        self.wifi_scans.remove(&role);
        Some(Refresh {
            revision,
            key,
            scope,
            result,
        })
    }

    // Only the short list read owns a foreground ticket. Keep the previous
    // controls for error recovery until the worker publishes a new revision.
    fn reading_wifi(&mut self, role: Role, ticket: u64) -> (View, Page) {
        let permit = &self.permits[&role];
        let mut page = permit.wire.clone();
        page.revision = permit.original;
        self.device.insert(role, ticket);
        self.busy
            .insert(role, (PendingAction::ScanNetworks, page.clone()));
        (permit.view.clone(), page.waiting("正在读取网络列表…"))
    }

    pub(super) fn scan_status(&self, role: Role, page: &mut Page) {
        if page.id == "device.network" {
            if let Some(field) = page.fields.iter_mut().find(|f| f.key == SCAN) {
                if self.wifi_scans.contains_key(&role) {
                    field.value = "正在扫描…".into();
                } else {
                    field.value.clear();
                }
            }
        }
    }
}

impl Core {
    pub(super) fn refresh_wifi_identity(&mut self, role: Role) {
        let Some(permit) = self.pages.permits.get(&role) else {
            return;
        };
        if self.pages.device.contains_key(&role)
            || self.pages.wifi_scans.contains_key(&role)
            || permit.wire.id != "device.network"
            || self
                .pages
                .authorize(role, permit.wire.revision, REFRESH, "")
                .is_none()
        {
            return;
        }
        let revision = permit.original;
        let Some(scope) = self.pages.scope(role).cloned() else {
            return;
        };
        let ticket = self.pages.next();
        if self.workers.queue(Work::Apply {
            role,
            ticket,
            revision,
            key: REFRESH.into(),
            value: String::new(),
            lane: workers::DeviceLane::Wireless,
            scope,
        }) {
            self.pages.device.insert(role, ticket);
        }
    }

    pub(super) fn submit_wifi(
        &mut self,
        role: Role,
        revision: u64,
        key: &str,
        value: String,
        scope: audio::Scope,
    ) {
        if self.share.hotspot.busy()
            || self.pages.wifi_jobs.len() >= MAX_OPERATIONS
            || self
                .pages
                .quick_toggles
                .contains_key(&system::Setting::Wifi)
        {
            self.inform("无线设备正忙，请稍后重试");
            return;
        }
        let ticket = self.pages.next();
        let grant = DeviceViewScope::default();
        let permit = &self.pages.permits[&role];
        if !scope.live()
            || !self.workers.queue(Work::WifiSubmit {
                role,
                ticket,
                revision,
                key: key.into(),
                value,
                scope,
                operation: grant.0.clone(),
            })
        {
            self.inform("无线设备正忙，请稍后重试");
            return;
        }
        let operation = permit
            .wire
            .field(key)
            .and_then(|field| field.pending)
            .unwrap_or(PendingAction::Apply);
        let waiting = pending(&permit.wire, revision, operation.label());
        let view = permit.view.clone();
        self.pages
            .busy
            .insert(role, (operation, permit.wire.clone()));
        self.pages.wifi_scans.remove(&role);
        self.pages.wifi_jobs.insert(ticket, grant);
        self.pages.device.insert(role, ticket);
        self.supersede_hotspot();
        self.present(role, view, waiting);
    }

    pub(super) fn cancel_wifi(&mut self, role: Role) {
        if let Some(job) = self
            .pages
            .device
            .get(&role)
            .and_then(|ticket| self.pages.wifi_jobs.get(ticket))
        {
            job.0.revoke();
            let permit = &self.pages.permits[&role];
            let mut page = permit.wire.clone().waiting("正在核实网络操作结果…");
            page.revision = permit.original;
            self.present(role, permit.view.clone(), page);
        }
    }

    pub(crate) fn wifi_completed(
        &mut self,
        role: Role,
        ticket: u64,
        result: Result<wdeck_device::WifiOutcome, DeviceError>,
    ) -> Result<()> {
        if self.pages.wifi_jobs.remove(&ticket).is_none() {
            return Ok(());
        }
        let message = match result {
            Ok(outcome) => outcome.to_string(),
            Err(error) => error.to_string(),
        };
        self.workers
            .queue(Work::Refresh(workers::DeviceLane::RadioStatus));
        if self.pages.device.get(&role) != Some(&ticket) {
            self.local_banner("Wi-Fi", &message);
            return Ok(());
        }
        self.inform(message);
        let Some(scope) = self.pages.scope(role).cloned() else {
            return Ok(());
        };
        if !self.workers.queue(Work::Devices {
            role,
            ticket,
            section: "wifi".into(),
            profile_uuid: None,
            pairing: None,
            scope,
        }) {
            self.device_page(
                role,
                ticket,
                Ok(Page::new("device.error", "Wi-Fi").note("请重新打开 Wi-Fi 设置")),
                None,
                false,
            )?;
        }
        Ok(())
    }

    pub(super) fn start_wifi_scan(&mut self, role: Role, automatic: bool) {
        // The list may finish loading between confirmation and power-off.
        if role == Role::Shell
            && self
                .pages
                .quick_toggles
                .contains_key(&system::Setting::Wifi)
        {
            return;
        }
        if self.pages.wifi_scans.contains_key(&role) {
            if !automatic {
                self.inform("正在扫描附近的网络");
            }
            return;
        }
        let scan = Scan::default();
        if self.workers.queue(Work::WifiScan {
            role,
            scan: scan.token.0.clone(),
            automatic,
        }) {
            self.pages.wifi_scans.insert(role, scan);
        } else {
            self.inform("设备正忙，请稍后重试");
        }
    }

    pub(crate) fn wifi_scanned(
        &mut self,
        role: Role,
        scan: audio::Scope,
        result: Result<(), DeviceError>,
    ) {
        self.pages.finish_scan(role, &scan, result);
        self.refresh_scanned_wifi(role);
    }

    pub(super) fn refresh_scanned_wifi(&mut self, role: Role) {
        let Some(Refresh {
            revision,
            key,
            scope,
            result,
        }) = self.pages.take_scan(role)
        else {
            return;
        };
        if let Err(error) = result {
            self.inform(match error {
                DeviceError::Timeout => "Wi-Fi 扫描超时，正在重新读取网络列表".to_owned(),
                _ => format!("Wi-Fi 扫描失败，{error}"),
            });
        }
        let ticket = self.pages.next();
        if self.workers.queue(Work::Apply {
            role,
            ticket,
            revision,
            key: key.into(),
            value: String::new(),
            lane: workers::DeviceLane::Wireless,
            scope,
        }) {
            let (view, pending) = self.pages.reading_wifi(role, ticket);
            self.present(role, view, pending);
        } else {
            let permit = &self.pages.permits[&role];
            let mut page = permit.wire.clone();
            page.revision = permit.original;
            page.error = "设备正忙，请刷新网络列表".into();
            self.present(role, permit.view.clone(), page);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list() -> Page {
        Page::new("device.network", "Wi-Fi").fields([
            Field::new(SCAN, "扫描网络").action(),
            Field::new(REFRESH, "刷新连接状态").action(),
            Field::new("device.wifi.network.cached", "缓存网络").action(),
        ])
    }

    fn enter(pages: &mut Pages, role: Role) -> audio::Scope {
        let view = View::Device("wifi".into());
        pages.stacks.insert(role, vec![view.clone()]);
        pages.scopes.entry(role).or_default();
        pages.grant(role, view, list());
        pages.wifi_scans.entry(role).or_default().token.0.clone()
    }

    #[test]
    fn hotspot_cannot_bypass_the_quick_radio_lane_or_an_outstanding_wifi_job() {
        let mut pages = Pages::default();
        assert!(pages.can_switch_wifi());
        pages
            .quick_toggles
            .insert(system::Setting::Wifi, (5, false, audio::Scope::default()));
        assert!(!pages.can_switch_wifi());
        pages.quick_toggles.clear();
        pages.wifi_jobs.insert(7, DeviceViewScope::default());
        assert!(!pages.can_switch_wifi());
        pages.wifi_jobs.clear();
        assert!(pages.can_switch_wifi());
    }

    #[test]
    fn wifi_submission_outlives_its_panel_and_only_explicit_cancellation_revokes_it() {
        let mut pages = Pages::default();
        let role = SETTINGS;
        let scan = enter(&mut pages, role);
        let job = DeviceViewScope::default();
        let control = job.0.clone();
        pages.wifi_jobs.insert(7, job);
        pages.device.insert(role, 7);
        let view = pages.view(role).unwrap();
        let menu = Page::new("device.wifi.network.ap.actions", "Lab")
            .style(Style::Menu)
            .fields([
                Field::new("device.wifi.password", "密码").password(),
                Field::new("device.cancel", "返回").cancel(),
            ]);
        let wire = pages.grant(role, view, pending(&menu, 1, "正在连接"));
        assert!(wire.accepts(wire.revision, CANCEL, ""));
        assert!(wire.accepts(wire.revision, "device.cancel", ""));
        assert!(!wire.accepts(wire.revision, "device.wifi.password", "resubmit"));
        pages.retire_device(role);
        assert!(!scan.live());
        assert!(control.live());
        assert!(pages.device.is_empty());
        enter(&mut pages, role);
        assert!(control.live());
        pages.wifi_jobs.remove(&7);
        assert!(!control.live());
    }

    #[test]
    fn scan_defers_to_foreground_and_uses_the_returned_list_revision_once() {
        for role in [Role::Home, Role::Shell, SETTINGS] {
            let mut pages = Pages::default();
            let token = enter(&mut pages, role);
            let mut cached = list();
            pages.scan_status(role, &mut cached);
            assert!(!cached.field(SCAN).unwrap().value.is_empty());
            assert!(cached
                .field("device.wifi.network.cached")
                .unwrap()
                .checked(""));

            pages.device.insert(role, 42);
            pages.finish_scan(role, &token, Ok(()));
            assert!(pages.take_scan(role).is_none());
            pages.device.remove(&role);
            let view = pages.view(role).unwrap();
            pages.grant(
                role,
                view.clone(),
                Page::new("device.wifi.network.cached.actions", "网络").fields([Field::new(
                    "device.wifi.password",
                    "密码",
                )
                .edit(63)]),
            );
            assert!(pages.take_scan(role).is_none());
            assert!(pages.permits[&role]
                .wire
                .field("device.wifi.password")
                .is_some());
            cached.revision = 73;
            cached.push(Field::new("device.wifi.first", "刷新并返回首批网络").action());
            pages.grant(role, view, cached.clone());
            let refresh = pages.take_scan(role).unwrap();
            assert_eq!(refresh.result, Ok(()));
            assert_eq!(refresh.revision, 73);
            assert_eq!(refresh.key, REFRESH);
            assert_eq!(&refresh.scope, pages.scope(role).unwrap());
            assert!(pages.take_scan(role).is_none());
            pages.scan_status(role, &mut cached);
            assert!(cached.field(SCAN).unwrap().value.is_empty());
        }
    }

    #[test]
    fn list_read_disables_conflicting_actions_and_keeps_a_retryable_page() {
        let mut pages = Pages::default();
        let role = Role::Home;
        let token = enter(&mut pages, role);
        pages.finish_scan(role, &token, Ok(()));
        let refresh = pages.take_scan(role).unwrap();
        let (view, waiting) = pages.reading_wifi(role, 99);
        assert_eq!(pages.device[&role], 99);
        assert!(!waiting.progress.is_empty());
        let wire = pages.grant(role, view, waiting);
        assert!(pages.authorize(role, wire.revision, SCAN, "").is_none());
        let (_, previous) = &pages.busy[&role];
        assert!(previous.accepts(refresh.revision, SCAN, ""));
        assert!(previous.accepts(refresh.revision, REFRESH, ""));
    }

    #[test]
    fn closing_and_reopening_a_wireless_card_retires_the_previous_scan() {
        let mut pages = Pages::default();
        let role = Role::Shell;
        let enter_card = |pages: &mut Pages| {
            let scan = enter(pages, role);
            pages
                .stacks
                .get_mut(&role)
                .unwrap()
                .insert(0, View::Shelf(ShelfTab::Controls));
            assert_eq!(
                pages.expanded_control().map(|card| card.setting),
                Some(system::Setting::Wifi)
            );
            scan
        };
        let old = enter_card(&mut pages);
        pages.retire_device(role);
        pages.stacks.get_mut(&role).unwrap().pop();
        assert!(!old.live());
        pages.finish_scan(role, &old, Ok(()));
        assert!(pages.take_scan(role).is_none());
        assert_eq!(pages.expanded_control(), None);
        let current = enter_card(&mut pages);
        pages.finish_scan(role, &old, Ok(()));
        assert!(pages.take_scan(role).is_none());
        pages.finish_scan(role, &current, Ok(()));
        assert!(pages.take_scan(role).is_some());
    }

    #[test]
    fn stale_scan_cannot_replace_a_new_scan_or_another_surface() {
        let mut pages = Pages::default();
        let home = Role::Home;
        let old = enter(&mut pages, home);
        let shell = enter(&mut pages, Role::Shell);
        pages.retire_device(home);
        assert!(!old.live());
        let current = enter(&mut pages, home);
        for late in [old, shell] {
            pages.finish_scan(home, &late, Ok(()));
            assert!(pages.take_scan(home).is_none());
        }
        pages.finish_scan(home, &current, Err(DeviceError::Timeout));
        assert_eq!(
            pages.take_scan(home).unwrap().result,
            Err(DeviceError::Timeout)
        );
        assert!(!current.live());
        assert!(pages.take_scan(Role::Shell).is_none());
    }
}
