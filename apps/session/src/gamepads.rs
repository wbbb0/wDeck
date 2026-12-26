//! One controller per launch. Permission follows the verified window process,
//! never a title, a Steam AppID alone, or a previous run of the same install.
use super::*;
use std::sync::Arc;
use uuid::Uuid;
use wdeck_input::Gamepad;
use wdeck_launcher::ProcessIdentity;
use wdeck_platform::WindowInfo;

pub(super) struct Binding {
    pub run: Uuid,
    pub pad: Arc<Gamepad>,
    pub members: Vec<ProcessIdentity>,
    pub can_freeze: bool,
}

impl Binding {
    pub fn owns(&self, window: &WindowInfo) -> bool {
        proven(&self.members, window)
    }
}

pub(super) fn proven(members: &[ProcessIdentity], w: &WindowInfo) -> bool {
    w.pid_verified
        && w.mapped
        && w.pid != 0
        && w.start_time.is_some_and(|start_ticks| {
            members.contains(&ProcessIdentity {
                pid: w.pid,
                start_ticks,
            })
        })
}

#[derive(Default)]
pub(super) struct Route {
    request: u64,
    desired: Option<Uuid>,
    warning: Option<(Instant, bool)>,
}

impl Route {
    pub fn reset(&mut self) {
        // BeginFocus closes the last route before acknowledging Stopped.
        self.desired = None;
        self.warning = None;
    }

    fn change(&mut self, next: Option<Uuid>) -> Option<u64> {
        if self.desired == next {
            return None;
        }
        self.desired = next;
        self.request = self.request.wrapping_add(1).max(1);
        Some(self.request)
    }

    pub fn accepts(&self, request: u64, active: bool) -> bool {
        self.request == request && (!active || self.desired.is_some())
    }

    fn notify(&mut self, blocked: bool, now: Instant) -> bool {
        if !blocked {
            self.warning = None;
            return false;
        }
        // Don't report short-lived launch, dialogue or exit transitions.
        let (since, sent) = self.warning.get_or_insert((now, false));
        if !*sent && now.duration_since(*since) >= Duration::from_secs(3) {
            *sent = true;
            return true;
        }
        false
    }
}

impl Core {
    pub(super) fn steam_bindings(&mut self, isolated: Vec<wdeck_launcher::SteamRun>) {
        // Revoke missing evidence immediately. Keep a registered guard during
        // transient scan failures so the worker can thaw and revalidate it.
        self.tasks
            .pads
            .retain(|id, _| !self.tasks.steam_games.contains(id));
        for r in isolated {
            let Some(install) = db::steam_id(&r.app_id) else {
                continue;
            };
            let id = install.to_string();
            if !self.tasks.steam_games.contains(&id) {
                continue;
            }
            if self
                .pause
                .registered(&id)
                .is_some_and(|prev| prev != r.run_id)
            {
                self.pause.forget(&id);
            }
            if let Some(freezer) = r.freezer {
                self.pause.register(id.clone(), r.run_id, Box::new(freezer));
            }
            let binding = Binding {
                run: r.run_id,
                pad: r.pad,
                members: r.members,
                can_freeze: r.can_freeze,
            };
            if self.focus.confirmed
                && self.focus.base().is_some_and(|target| {
                    target.task == id
                        && self
                            .tasks
                            .windows
                            .iter()
                            .any(|w| w.window == target.window && binding.owns(w))
                })
            {
                self.pause.observe_foreground(&id);
            }
            self.tasks.pads.insert(id, binding);
        }
    }

    pub(super) fn sync_native(&mut self) -> Result<()> {
        let Some(generation) = self.monitor.native_epoch else {
            return Ok(());
        };
        if generation != self.focus.epoch {
            self.monitor.native_epoch = None;
            self.monitor.native_active = false;
            self.monitor.route.reset();
            return Ok(());
        }
        let target = self
            .focus
            .current
            .as_ref()
            .filter(|s| {
                self.managed
                    && self.focus.confirmed
                    && self.monitor.controls_ready()
                    && self.control.leaving.is_none()
                    && !self.done
                    && s.base.role.is_none()
                    && s.layer.as_ref().is_none_or(|l| l.passive())
                    && scene::owns_target(&self.ui, &self.tasks, &s.base, &self.tasks.windows)
            })
            .map(|s| &s.base);
        let mut blocker = None;
        let binding = target.and_then(|target| {
            let binding = self.tasks.pads.get(&target.task)?;
            let window = self
                .tasks
                .windows
                .iter()
                .find(|w| w.window == target.window)?;
            if !binding.pad.is_live() || !binding.owns(window) || self.pause.paused(&target.task) {
                return None;
            }
            blocker = self
                .tasks
                .unisolated_game(&target.task, &self.pending_launch);
            blocker.is_none().then_some(binding)
        });
        if let Some(request) = self.monitor.route.change(binding.map(|b| b.run)) {
            self.send_input(Input::RouteGamepad {
                generation,
                request,
                pad: binding.map(|b| b.pad.clone()),
            })?;
        }
        if self
            .monitor
            .route
            .notify(target.is_some() && binding.is_none(), Instant::now())
        {
            let message = if let Some(other) = blocker {
                let name = self
                    .games
                    .iter()
                    .find(|r| r.id() == other)
                    .map_or("其他游戏", |r| r.install.name.as_str());
                format!("无法确认「{name}」的手柄隔离，Xbox 输入已暂停")
            } else {
                "未能确认当前游戏的独立手柄，可在侧栏切换到键鼠布局".to_owned()
            };
            self.inform(message);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn revocation_and_reentry_drop_stale_receipts() {
        let mut route = Route::default();
        let id = Uuid::new_v4();
        let first = route.change(Some(id)).unwrap();
        assert!(route.accepts(first, true));
        assert_eq!(route.change(Some(id)), None);
        let stop = route.change(None).unwrap();
        assert!(!route.accepts(first, true));
        assert!(!route.accepts(stop, true));
        assert!(route.accepts(stop, false));
        let again = route.change(Some(id)).unwrap();
        assert!(!route.accepts(stop, false));
        assert!(route.accepts(again, true));
        route.reset();
        assert!(!route.accepts(again, true));
    }
    #[test]
    fn only_sustained_unverified_routes_notify() {
        let mut route = Route::default();
        let now = Instant::now();
        assert!(!route.notify(true, now));
        assert!(!route.notify(false, now + Duration::from_secs(1)));
        assert!(!route.notify(true, now + Duration::from_secs(3)));
        assert!(route.notify(true, now + Duration::from_secs(6)));
        assert!(!route.notify(true, now + Duration::from_secs(9)));
    }
}
