//! Warnings are read-only, short-lived observations. Neither a warning nor
//! its absence grants a controller, a freeze operation, or a close request.
use super::*;
use std::collections::BTreeMap;
use uuid::Uuid;

pub(super) const OPEN: &str = "warnings.open";
pub(super) const SWITCHER: &str = "warnings.tasks";
// Allow one Steam census (normally 1.25 s) to catch up to the window list.
const GRACE: Duration = Duration::from_secs(2);
const MAX_NAMES: usize = 8;

#[derive(Clone, Copy, Ord, PartialOrd, PartialEq, Eq)]
enum Warning {
    Game(Uuid),
    SteamWindow,
}

struct Observation {
    since: Instant,
    visible: bool,
    seen: bool,
}

#[derive(Default)]
pub(super) struct Warnings {
    current: BTreeMap<Warning, Observation>,
}

impl Tasks {
    // This is an observation, not preview permission. Even an untyped
    // window can corroborate a process when the platform verified its hints.
    fn warning_window(&self, w: &platform::WindowInfo) -> bool {
        w.mapped
            && w.pid_verified
            && w.pid != 0
            && w.start_time.is_some()
            && !w.overlay
            && !w.override_redirect
            && !w.dialog()
            && !self.ephemeral(w)
            && w.transient_for.is_none()
            && w.app_id != 769
            && (w.kind == platform::WindowKind::Normal
                || w.kind == platform::WindowKind::ImplicitNormal && w.supports_delete)
    }

    // Skip the empty group created during dispatch. The Steam client, launch
    // choices and a pending URI do not establish that a game is running.
    pub(super) fn isolation_uncertain(&self, id: &str) -> bool {
        let valid = if self.steam_games.contains(id) {
            self.steam_census_current
        } else {
            !self.local_census_lost
        };
        if !valid {
            return false;
        }
        let Some(group) = self.groups.get(id).filter(|group| !group.is_empty()) else {
            return false;
        };
        let Some(binding) = self.pads.get(id).filter(|b| b.pad.is_live()) else {
            return true;
        };
        if !binding.members.iter().any(|member| group.contains(member)) {
            return true;
        }
        // A launcher and reaper may be outside the container. Check additional
        // *main windows*, not every helper. Another run may share this AppID.
        self.windows.iter().any(|w| {
            self.warning_window(w)
                && !binding.owns(w)
                && gamepads::proven(group, w)
                && self.owner(w) == Some(id)
        })
    }

    fn isolation_warnings(&self) -> impl Iterator<Item = Warning> + '_ {
        let games = self.groups.keys().filter_map(|id| {
            let install = Uuid::try_parse(id).ok()?;
            self.isolation_uncertain(id)
                .then_some(Warning::Game(install))
        });
        let other = self.steam_census_current
            && !self.unassigned_steam.is_empty()
            && self.windows.iter().any(|w| {
                self.warning_window(w)
                    && gamepads::proven(&self.unassigned_steam, w)
                    && self.owner(w).is_none()
            });
        games.chain(other.then_some(Warning::SteamWindow))
    }
}

impl Warnings {
    fn update(&mut self, observations: impl IntoIterator<Item = Warning>, now: Instant) -> bool {
        let mut changed = false;
        for key in observations {
            let sample = self.current.entry(key).or_insert(Observation {
                since: now,
                visible: false,
                seen: false,
            });
            sample.seen = true;
            if !sample.visible && now.duration_since(sample.since) >= GRACE {
                sample.visible = true;
                changed = true;
            }
        }
        self.current.retain(|_, sample| {
            let keep = std::mem::take(&mut sample.seen);
            changed |= sample.visible && !keep;
            keep
        });
        changed
    }

    #[cfg(test)]
    pub(super) fn confirm_for_test(&mut self, tasks: &Tasks) {
        let now = Instant::now();
        self.update(tasks.isolation_warnings(), now - GRACE);
        self.update(tasks.isolation_warnings(), now);
    }

    fn active(&self) -> impl Iterator<Item = Warning> + '_ {
        self.current
            .iter()
            .filter_map(|(key, sample)| sample.visible.then_some(*key))
    }

    pub(super) fn visible(&self) -> bool {
        self.active().next().is_some()
    }

    pub(super) fn prepend_to_feed(&self, page: &mut Page) {
        if !self.visible() {
            return;
        }
        if page.fields.is_empty() {
            page.note.clear();
        }
        page.fields.insert(
            0,
            Field::new(OPEN, "全局警告")
                .note("无法确认部分游戏的手柄隔离")
                .action(),
        );
    }

    pub(super) fn page(&self, games: &[db::Record]) -> Page {
        let mut page = Page::new("warnings", "全局警告").style(Style::Reader);
        if !self.visible() {
            page.body = "当前没有警告".into();
            return page;
        }
        let mut names = Vec::new();
        for key in self.active().take(MAX_NAMES) {
            let label = match key {
                Warning::Game(id) => games
                    .iter()
                    .find(|game| game.install.id == id)
                    .map(|game| game.install.name.as_str().trim())
                    .filter(|name| !name.is_empty())
                    .unwrap_or("未收录的游戏"),
                Warning::SteamWindow => "其他 Steam 窗口",
            };
            let name: String = label.chars().filter(|c| !c.is_control()).take(64).collect();
            names.push(format!("· {name}"));
        }
        let remaining = self.active().count().saturating_sub(MAX_NAMES);
        if remaining != 0 {
            names.push(format!("另有 {remaining} 项"));
        }
        page.note = "手柄隔离未确认".into();
        page.body = format!("以下游戏或窗口可能同时响应其他游戏的手柄操作。\n\n{}\n\n其他游戏仍可正常操作。若出现误操作，请在多任务中关闭受影响的游戏，再从 wDeck 启动。", names.join("\n"));
        page.push(Field::new(SWITCHER, "打开多任务").action());
        page
    }
}

impl Core {
    pub(super) fn refresh_warnings(&mut self) -> Result<()> {
        if !self.managed {
            return Ok(());
        }
        let changed = self
            .monitor
            .warnings
            .update(self.tasks.isolation_warnings(), Instant::now());
        if changed
            && self.focus.valid(self.focus.epoch, Role::Shell)
            && matches!(
                self.pages.view(Role::Shell),
                Some(pages::View::Warnings | pages::View::Shelf(ShelfTab::Notices))
            )
        {
            self.render_page(Role::Shell)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_persistent_observations_appear_and_no_history_is_kept() {
        let mut warnings = Warnings::default();
        let start = Instant::now();
        let key = Warning::Game(Uuid::new_v4());
        let another = Warning::SteamWindow;
        assert!(!warnings.update([key], start));
        assert!(!warnings.update([], start + GRACE));
        assert!(!warnings.visible());
        assert!(!warnings.update([key], start + 2 * GRACE));
        assert!(!warnings.update([key], start + 3 * GRACE - Duration::from_millis(1)));
        assert!(warnings.update([key, key, another], start + 3 * GRACE));
        assert_eq!(warnings.active().count(), 1);
        assert!(!warnings.update([key, another], start + 3 * GRACE));
        // Replacing a warning changes the detail page even with the same count.
        assert!(warnings.update([another], start + 4 * GRACE));
        let page = warnings.page(&[]);
        assert!(page.body.contains("其他 Steam 窗口"));
        assert!(!page.body.contains("未收录"));
        assert!(page.field(SWITCHER).is_some());
        let mut feed = Page::new("notices", "通知").note("暂无通知");
        warnings.prepend_to_feed(&mut feed);
        assert_eq!(feed.fields[0].key, OPEN);
        assert!(feed.note.is_empty());
        assert!(!feed.fields[0].unread);
        assert!(warnings.update([], start + 5 * GRACE));
        assert!(warnings.current.is_empty());
        assert!(warnings.page(&[]).fields.is_empty());
        assert!(!warnings.update([], start + 6 * GRACE));
    }

    #[test]
    fn anonymous_process_needs_current_main_window_and_cannot_grant_ownership() {
        use platform::{WindowInfo, WindowKind};
        let mut tasks = Tasks::default();
        tasks.steam_census_current = true;
        tasks
            .unassigned_steam
            .push(wdeck_launcher::ProcessIdentity {
                pid: 3,
                start_ticks: 4,
            });
        let mut main = WindowInfo {
            window: 27,
            pid: 3,
            pid_verified: true,
            start_time: Some(4),
            class: String::new(),
            title: String::new(),
            mapped: true,
            app_id: 0,
            transient_for: None,
            kind: WindowKind::Normal,
            modal: false,
            override_redirect: false,
            supports_delete: true,
            overlay: false,
        };
        let check = |tasks: &Tasks| tasks.isolation_warnings().next();
        assert!(check(&tasks).is_none());
        for kind in [WindowKind::Normal, WindowKind::ImplicitNormal] {
            main.kind = kind;
            tasks.windows = vec![main.clone()];
            assert!(check(&tasks) == Some(Warning::SteamWindow));
            assert!(tasks.owner(&main).is_none());
            for bad in [
                WindowInfo {
                    app_id: 769,
                    ..main.clone()
                },
                WindowInfo {
                    modal: true,
                    ..main.clone()
                },
                WindowInfo {
                    transient_for: Some(42),
                    ..main.clone()
                },
                WindowInfo {
                    overlay: true,
                    ..main.clone()
                },
                WindowInfo {
                    start_time: Some(5),
                    ..main.clone()
                },
                WindowInfo {
                    kind: WindowKind::Menu,
                    ..main.clone()
                },
                WindowInfo {
                    pid_verified: false,
                    ..main.clone()
                },
            ] {
                tasks.windows = vec![bad];
                assert!(check(&tasks).is_none());
            }
        }
        tasks.windows = vec![main];
        tasks.expire_steam_census();
        assert!(check(&tasks).is_none());
    }

    #[test]
    fn details_bound_the_number_of_names_and_never_expose_internal_ids() {
        let mut warnings = Warnings::default();
        let start = Instant::now();
        let keys = (0..MAX_NAMES + 3)
            .map(|_| Warning::Game(Uuid::new_v4()))
            .collect::<Vec<_>>();
        warnings.update(keys.iter().copied(), start);
        warnings.update(keys.iter().copied(), start + GRACE);
        let page = warnings.page(&[]);
        assert_eq!(page.body.matches("未收录的游戏").count(), MAX_NAMES);
        assert!(page.body.contains("另有 3 项"));
        assert!(!page.body.contains('-'));
    }
}
