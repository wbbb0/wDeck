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
    entries: BTreeMap<Source, Entry>,
    generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ProxyAction {
    OpenSettings,
    Retry,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ProxyWarning {
    pub generation: u64,
    pub name: String,
    pub endpoint: String,
    pub reason: String,
    pub checked_at: String,
    pub checking: bool,
    pub actions: Vec<ProxyAction>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Source {
    Controller,
    Proxy,
    Components,
    Test,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Action {
    Switcher,
    Proxy(u64, ProxyAction),
    Components,
}

#[derive(Clone, PartialEq, Eq)]
struct Operation {
    key: String,
    label: String,
    action: Action,
    enabled: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct Entry {
    generation: u64,
    title: String,
    summary: String,
    body: String,
    operations: Vec<Operation>,
}

fn display(text: &str, limit: usize) -> String {
    text.chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .take(limit)
        .collect()
}

// The renderer consumes presentation data only; sources own detection and actions.
fn reader(entries: impl IntoIterator<Item = Entry>) -> Page {
    let entries: Vec<_> = entries.into_iter().collect();
    let mut page = Page::new("warnings", "全局警告").style(Style::Reader);
    if entries.is_empty() {
        page.body = "当前没有警告".into();
        return page;
    }
    let multiple = entries.len() > 1;
    if !multiple {
        page.note = entries[0].title.clone();
    }
    page.body = entries
        .iter()
        .map(|entry| {
            if multiple {
                format!("{}\n\n{}", entry.title, entry.body)
            } else {
                entry.body.clone()
            }
        })
        .collect::<Vec<_>>()
        .join("\n\n────────\n\n");
    for entry in entries {
        for operation in entry.operations {
            let label = if multiple {
                format!("{} · {}", entry.title, operation.label)
            } else {
                operation.label
            };
            let field = Field::new(operation.key, label).off(!operation.enabled);
            page.push(match operation.action {
                Action::Components | Action::Proxy(_, ProxyAction::OpenSettings) => field.jump(),
                Action::Switcher | Action::Proxy(_, ProxyAction::Retry) => field.action(),
            });
        }
    }
    page
}

pub(super) fn opener(role: Role) -> bool {
    role == Role::Shell || role.is_builtin_app()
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
        if changed {
            self.generation = self.generation.wrapping_add(1).max(1);
            let entry = self.active().next().map(|_| Entry {
                generation: self.generation,
                title: "手柄隔离未确认".into(),
                summary: "无法确认部分游戏的手柄隔离".into(),
                body: String::new(),
                operations: vec![Operation {
                    key: SWITCHER.into(),
                    label: "打开多任务".into(),
                    action: Action::Switcher,
                    enabled: true,
                }],
            });
            self.set(Source::Controller, entry);
        }
        changed
    }

    fn set(&mut self, source: Source, entry: Option<Entry>) -> bool {
        if self.entries.get(&source) == entry.as_ref() {
            return false;
        }
        if let Some(entry) = entry {
            self.entries.insert(source, entry);
        } else {
            self.entries.remove(&source);
        }
        true
    }

    pub(super) fn test_enabled(&self) -> bool {
        self.entries.contains_key(&Source::Test)
    }

    fn set_test(&mut self, enabled: bool) -> bool {
        self.set(
            Source::Test,
            enabled.then(|| Entry {
                generation: 0,
                title: "测试警告".into(),
                summary: "开发者设置中的测试警告已开启".into(),
                body: "这是一条测试警告，不代表设备或游戏发生故障。可在系统设置 → 开发者中关闭。"
                    .into(),
                operations: vec![],
            }),
        )
    }

    fn set_proxy(&mut self, warning: Option<ProxyWarning>) -> bool {
        self.set(
            Source::Proxy,
            warning.map(|warning| {
                let operations = warning
                    .actions
                    .into_iter()
                    .map(|action| Operation {
                        key: format!(
                            "warnings.proxy.{}.{}",
                            warning.generation,
                            match action {
                                ProxyAction::OpenSettings => "settings",
                                ProxyAction::Retry => "retry",
                            }
                        ),
                        label: match action {
                            ProxyAction::OpenSettings => "打开代理设置",
                            ProxyAction::Retry => "重新检测",
                        }
                        .into(),
                        action: Action::Proxy(warning.generation, action),
                        enabled: action != ProxyAction::Retry || !warning.checking,
                    })
                    .collect();
                Entry {
                    generation: warning.generation,
                    title: "代理连接异常".into(),
                    summary: display(&warning.reason, 256),
                    body: format!(
                        "{}\n{}\n\n{}\n\n上次检测：{}{}",
                        display(&warning.name, 128),
                        display(&warning.endpoint, 256),
                        display(&warning.reason, 2048),
                        display(&warning.checked_at, 128),
                        if warning.checking {
                            "\n正在检测…"
                        } else {
                            ""
                        }
                    ),
                    operations,
                }
            }),
        )
    }

    pub(super) fn action(&self, key: &str) -> Option<Action> {
        self.entries
            .values()
            .flat_map(|entry| &entry.operations)
            .find(|operation| operation.key == key && operation.enabled)
            .map(|operation| operation.action)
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
        !self.entries.is_empty()
    }

    pub(super) fn append_to_feed(&self, page: &mut Page) {
        if !self.visible() {
            return;
        }
        if page.fields.is_empty() {
            page.note.clear();
        }
        page.push(
            Field::new(OPEN, "全局警告")
                .note(
                    self.entries
                        .values()
                        .map(|entry| entry.summary.as_str())
                        .collect::<Vec<_>>()
                        .join("；"),
                )
                .child(),
        );
    }

    pub(super) fn page(&self, games: &[db::Record]) -> Page {
        let mut entries = self.entries.clone();
        if let Some(entry) = entries.get_mut(&Source::Controller) {
            entry.body = self.controller_details(games);
        }
        reader(entries.into_values())
    }

    fn controller_details(&self, games: &[db::Record]) -> String {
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
        format!("以下游戏或窗口可能同时响应其他游戏的手柄操作。\n\n{}\n\n其他游戏仍可正常操作。若出现误操作，请在多任务中关闭受影响的游戏，再从 wDeck 启动。", names.join("\n"))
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
        if changed {
            self.warning_changed()?;
        }
        Ok(())
    }

    pub(super) fn set_proxy_warning(&mut self, warning: Option<ProxyWarning>) -> Result<()> {
        if self.monitor.warnings.set_proxy(warning) {
            self.warning_changed()?;
        }
        Ok(())
    }

    pub(super) fn refresh_shortcut_warning(&mut self) -> Result<()> {
        use updater::shortcut::State;
        // A missing optional shortcut or a manually maintained one is not a fault.
        let missing = self.updater.shortcut == State::Incomplete;
        let entry = missing.then(|| Entry {
            generation: 0,
            title: "桌面入口不完整".into(),
            summary: "Plasma 桌面入口缺少文件".into(),
            body: "可在组件详情中补齐缺少的文件，已有快捷方式和开机设置会保留。".into(),
            operations: vec![Operation {
                key: "warnings.components".into(),
                label: "查看组件".into(),
                action: Action::Components,
                enabled: true,
            }],
        });
        if self.monitor.warnings.set(Source::Components, entry) {
            self.warning_changed()?;
        }
        Ok(())
    }

    pub(super) fn set_test_warning(&mut self, enabled: bool) -> Result<()> {
        if self.monitor.warnings.set_test(enabled) {
            self.warning_changed()?;
        }
        Ok(())
    }

    fn warning_changed(&mut self) -> Result<()> {
        self.status();
        if self.focus.valid(self.focus.epoch, Role::Shell)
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
        warnings.append_to_feed(&mut feed);
        assert_eq!(feed.fields[0].key, OPEN);
        assert_eq!(feed.fields[0].control, Control::Link);
        assert!(feed.note.is_empty());
        assert!(!feed.fields[0].notice_new);
        assert!(warnings.update([], start + 5 * GRACE));
        assert!(warnings.current.is_empty());
        assert!(warnings.page(&[]).fields.is_empty());
        assert!(!warnings.update([], start + 6 * GRACE));
    }

    fn proxy(generation: u64) -> ProxyWarning {
        ProxyWarning {
            generation,
            name: "同名代理".into(),
            endpoint: "代理终点".into(),
            reason: "无法连接代理服务器".into(),
            checked_at: "刚刚".into(),
            checking: false,
            actions: vec![ProxyAction::OpenSettings, ProxyAction::Retry],
        }
    }

    #[test]
    fn sources_are_independent_and_test_is_session_only() {
        let mut warnings = Warnings::default();
        let now = Instant::now();
        warnings.update([Warning::SteamWindow], now);
        warnings.update([Warning::SteamWindow], now + GRACE);
        assert!(warnings.set_test(true));
        assert!(!warnings.set_test(true));
        assert!(warnings.set_proxy(Some(proxy(1))));
        let page = warnings.page(&[]);
        assert!(page.body.contains("手柄隔离未确认"));
        assert!(page.body.contains("代理连接异常"));
        assert!(page.body.contains("测试警告"));
        assert_eq!(page.fields.len(), 3);
        assert_eq!(page.field(SWITCHER).unwrap().control, Control::Action);
        assert_eq!(
            page.field("warnings.proxy.1.settings").unwrap().control,
            Control::Jump
        );
        assert_eq!(
            page.field("warnings.proxy.1.retry").unwrap().control,
            Control::Action
        );
        assert!(warnings.update([], now + 2 * GRACE));
        assert!(warnings.visible());
        assert!(warnings.action(SWITCHER).is_none());
        assert!(warnings.set_test(false));
        assert!(!warnings.set_test(false));
        assert!(warnings.visible());
        assert!(warnings.set_proxy(None));
        assert_eq!(warnings.page(&[]).body, "当前没有警告");
        assert!(!Warnings::default().test_enabled());
    }

    #[test]
    fn proxy_identity_recovery_and_checking_revoke_actions() {
        let mut warnings = Warnings::default();
        assert!(warnings.set_proxy(Some(proxy(1))));
        let first = "warnings.proxy.1.retry";
        assert!(warnings.action(first).is_some());
        assert!(!warnings.set_proxy(Some(proxy(1))));
        assert!(warnings.set_proxy(Some(proxy(2))));
        assert!(warnings.action(first).is_none());
        let mut checking = proxy(2);
        checking.checking = true;
        assert!(warnings.set_proxy(Some(checking)));
        assert!(warnings.action("warnings.proxy.2.retry").is_none());
        assert!(warnings.action("warnings.proxy.2.settings").is_some());
        assert!(warnings.set_proxy(None));
        assert!(warnings.action("warnings.proxy.2.settings").is_none());
        assert!(warnings.set_proxy(Some(proxy(3))));
        assert!(warnings.action("warnings.proxy.2.retry").is_none());
    }

    #[test]
    fn reader_bounds_source_text_and_handles_no_operations() {
        let mut warnings = Warnings::default();
        let mut warning = proxy(1);
        warning.reason = "原因".repeat(5000);
        warning.actions.clear();
        warnings.set_proxy(Some(warning));
        let page = warnings.page(&[]);
        assert!(page.fields.is_empty());
        assert!(page.body.chars().count() < 2700);
        assert_eq!(page.style, Style::Reader);
        assert!(opener(pages::SETTINGS));
        assert!(opener(Role::Files));
        assert!(!opener(Role::Bottom));
        assert!(!opener(Role::Switcher));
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
            lifetime: 0,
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
