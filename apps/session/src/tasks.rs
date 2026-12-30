//! Window IDs are presentation handles. A privileged action needs a current,
//! unambiguous process identity from both XRes and the launch tracker.
use crate::{db::Record, focus::Target};
use std::collections::{HashMap, HashSet};
use wdeck_browse::DesktopApp;
use wdeck_launcher::{ProcessIdentity as Process, SteamClientLease};
use wdeck_platform::{WindowInfo, WindowKind};
use wdeck_protocol::{Card, Role, TaskClose, WindowPreview};

/// Presentation metadata only. Window ownership and close permissions
/// still come from live process evidence.
pub(super) enum Identity<'a> {
    Steam,
    Desktop(&'a DesktopApp),
    Game(&'a Record),
    Unknown,
}

impl<'a> Identity<'a> {
    pub(super) fn resolve(key: &str, games: &'a [Record], apps: &'a [DesktopApp]) -> Self {
        if key == "steam" {
            return Self::Steam;
        }
        if let Some(id) = key.strip_prefix("app:") {
            return apps
                .iter()
                .find(|app| app.id == id)
                .map_or(Self::Unknown, Self::Desktop);
        }
        // Match Record::id exactly. UUID parsing also accepts compact,
        // uppercase, braced and URN spellings which were never task keys.
        if key.len() != uuid::fmt::Hyphenated::LENGTH || key.bytes().any(|b| b.is_ascii_uppercase())
        {
            return Self::Unknown;
        }
        let Ok(id) = uuid::Uuid::try_parse(key) else {
            return Self::Unknown;
        };
        games
            .iter()
            .find(|game| game.install.id == id)
            .map_or(Self::Unknown, Self::Game)
    }
}

pub(super) fn preview(w: &WindowInfo, blurred: bool) -> Option<WindowPreview> {
    task_preview(w, blurred, false)
}

fn task_preview(w: &WindowInfo, blurred: bool, local_game: bool) -> Option<WindowPreview> {
    if !w.previewable_with_implicit(local_game) {
        return None;
    }
    Some(WindowPreview {
        builtin: None,
        window: w.window,
        pid: w.pid,
        start_time: w.start_time?,
        blurred,
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct WindowIdentity {
    pub window: u32,
    pub pid: u32,
    pub start_time: Option<u64>,
}
impl From<&WindowInfo> for WindowIdentity {
    fn from(w: &WindowInfo) -> Self {
        Self {
            window: w.window,
            pid: w.pid,
            start_time: w.start_time,
        }
    }
}

// Bound to the currently observed run. Recheck at confirmation instead of
// trusting an old field, a task name, or even the fact that it had no window.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum BackgroundExit {
    Steam(Vec<Process>),
    Game(uuid::Uuid),
}

impl BackgroundExit {
    pub fn action(&self) -> TaskClose {
        match self {
            Self::Steam(_) => TaskClose::Steam,
            Self::Game(run) => TaskClose::EndGame {
                run: run.to_string(),
            },
        }
    }
}

#[derive(Default)]
pub struct Tasks {
    pub(super) pads: HashMap<String, crate::gamepads::Binding>,
    pub windows: Vec<WindowInfo>,
    pub groups: HashMap<String, Vec<Process>>,
    pub stoppable: HashMap<String, uuid::Uuid>,
    pub nested: HashMap<String, uuid::Uuid>,
    pub steam_games: HashSet<String>,
    /// Warning-only Steam identities without a reliable store AppID.
    pub(super) unassigned_steam: Vec<Process>,
    // Warning freshness is independent from the lifecycle of the last known
    // tasks. A missing census cannot clear Steam shutdown or file guards.
    pub(super) steam_census_current: bool,
    pub(super) local_census_lost: bool,
    pub steam_ready: bool,
    pub(super) steam_lease: Option<SteamClientLease>,
    pub(super) local_runs: HashMap<String, uuid::Uuid>,
    pub(super) desktop_runs: HashMap<String, crate::switch_tasks::DesktopRun>,
    selected: HashMap<String, WindowIdentity>,
    ephemeral: HashSet<WindowIdentity>,
    ids: HashMap<String, u32>,
    serial: u32,
}
fn active(w: &WindowInfo) -> bool {
    w.mapped && !w.overlay && w.window > 1
}
pub(super) fn untyped_popup(w: &WindowInfo) -> bool {
    w.kind == WindowKind::Unknown && !w.supports_delete && !w.dialog()
}
// Automated transitions must never turn a native menu or notification into
// the input owner, even after the launcher's process census catches up.
pub(super) fn application(w: &WindowInfo) -> bool {
    active(w)
        && w.pid_verified
        && w.pid != 0
        && w.start_time.is_some()
        && !w.override_redirect
        && !Role::reserved_app_id(w.app_id)
        && !matches!(
            w.kind,
            WindowKind::Menu | WindowKind::Tooltip | WindowKind::Other
        )
        && !untyped_popup(w)
}
impl Tasks {
    pub fn steam_busy(
        &self,
        games: &[Record],
        pending: &HashMap<String, std::time::Instant>,
    ) -> bool {
        !self.steam_games.is_empty()
            || pending.contains_key("steam")
            || pending
                .keys()
                .filter_map(|id| uuid::Uuid::try_parse(id).ok())
                .any(|id| {
                    games
                        .iter()
                        .any(|r| r.install.id == id && r.steam.is_some())
                })
    }
    // The shelf and the switcher use the same run. Steam controller
    // isolation by itself does not prove ownership of an entire container.
    // The launch worker rechecks the live process set before delivery.
    pub(super) fn game_run(
        &self,
        id: &str,
        game: &Record,
        window: Option<&WindowInfo>,
    ) -> Option<uuid::Uuid> {
        let Some(app) = &game.steam else {
            return self
                .stoppable
                .get(id)
                .copied()
                .filter(|_| !self.local_census_lost && !self.steam_games.contains(id));
        };
        let binding = self.pads.get(id)?;
        (self.steam_ready
            && self.steam_census_current
            && self.steam_games.contains(id)
            && crate::db::steam_id(app) == Some(game.install.id)
            && binding.can_freeze
            && window.is_none_or(|w| binding.owns(w)))
        .then_some(binding.run)
    }

    pub(super) fn background_exit(
        &self,
        id: &str,
        games: &[Record],
        pending: &HashMap<String, std::time::Instant>,
    ) -> Option<BackgroundExit> {
        let group = self.groups.get(id)?;
        if group.is_empty() {
            return None;
        }
        let window = self.owned_window(id);
        if id == "steam" {
            return (window.is_none() && self.steam_ready && !self.steam_busy(games, pending))
                .then(|| BackgroundExit::Steam(group.clone()));
        }
        let install = uuid::Uuid::try_parse(id).ok()?;
        let game = games.iter().find(|r| r.install.id == install)?;
        self.game_run(id, game, window).map(BackgroundExit::Game)
    }
    pub fn present(&self, id: &str) -> bool {
        self.groups.contains_key(id)
    }
    pub fn install<'a>(&self, id: &'a str) -> Option<&'a str> {
        if uuid::Uuid::try_parse(id).is_ok() {
            Some(id)
        } else {
            None
        }
    }
    pub fn bind(&mut self, id: &str, app: Option<u32>) {
        if self.ids.contains_key(id) {
            return;
        }
        self.serial += 1;
        self.ids
            .insert(id.into(), app.unwrap_or(903000 + self.serial));
    }
    pub(super) fn expire_steam_census(&mut self) {
        self.steam_census_current = false;
        self.unassigned_steam.clear();
    }
    pub fn remove(&mut self, id: &str) {
        self.pads.remove(id);
        self.local_runs.remove(id);
        self.desktop_runs.remove(id);
        self.groups.remove(id);
        self.stoppable.remove(id);
        self.nested.remove(id);
        self.selected.remove(id);
        self.steam_games.remove(id);
        if id == "steam" {
            self.steam_lease = None;
            self.expire_steam_census();
        }
        self.ids.remove(id);
    }
    pub fn owner(&self, w: &WindowInfo) -> Option<&str> {
        if !w.pid_verified || w.pid == 0 {
            return None;
        }
        let p = Process {
            pid: w.pid,
            start_ticks: w.start_time?,
        };
        let mut owners = self
            .groups
            .iter()
            .filter(|(_, group)| group.contains(&p))
            .map(|(id, _)| id.as_str());
        let id = owners.next()?;
        if owners.next().is_some() {
            return None;
        }
        if self.steam_games.contains(id) && w.app_id != 0 && self.ids.get(id) != Some(&w.app_id) {
            return None;
        }
        Some(id)
    }
    fn candidate(&self, w: &WindowInfo) -> Option<&str> {
        if !active(w) || self.ephemeral(w) {
            return None;
        }
        self.owner(w)
    }
    fn rank(&self, task: &str, w: &WindowInfo) -> (bool, bool, bool, bool, u32) {
        (
            w.dialog(),
            self.selected.get(task) == Some(&WindowIdentity::from(w)),
            !w.title.is_empty(),
            w.supports_delete,
            w.window,
        )
    }
    pub fn owned_window(&self, task: &str) -> Option<&WindowInfo> {
        self.ranked_window(task, |_| true)
    }
    fn ranked_window(
        &self,
        task: &str,
        accepts: impl Fn(&WindowInfo) -> bool,
    ) -> Option<&WindowInfo> {
        self.windows
            .iter()
            .filter(|w| accepts(w) && self.candidate(w) == Some(task))
            .max_by_key(|w| self.rank(task, w))
    }
    pub(super) fn launch_target(&self, task: &str) -> Option<Target> {
        self.ranked_window(task, application)
            .map(|w| self.window_target(task, w))
    }
    // Group live windows, not launch requests or past visits. A modal
    // replaces its parent's target without changing the card's identity.
    pub(super) fn visible_tasks(&self) -> HashMap<&str, &WindowInfo> {
        let mut targets: HashMap<&str, &WindowInfo> = HashMap::new();
        for window in &self.windows {
            let Some(task) = self.candidate(window) else {
                continue;
            };
            let best = targets.entry(task).or_insert(window);
            if self.rank(task, window) > self.rank(task, best) {
                *best = window;
            }
        }
        targets
    }
    pub fn steam_prompt(&self, w: &WindowInfo) -> bool {
        self.steam_ready
            && application(w)
            && !self.ephemeral(w)
            && self.ids.get("steam") == Some(&w.app_id)
            && self.owner(w) == Some("steam")
    }
    pub(super) fn dialogs<'a>(&'a self, task: &'a str) -> impl Iterator<Item = &'a WindowInfo> {
        self.windows
            .iter()
            .filter(move |w| w.dialog() && application(w) && self.candidate(w) == Some(task))
    }
    pub(super) fn sole_dialog<'a>(&'a self, task: &'a str) -> Option<&'a WindowInfo> {
        let mut dialogs = self.dialogs(task);
        let dialog = dialogs.next()?;
        dialogs.next().is_none().then_some(dialog)
    }
    pub fn close_dialog(&self, task: &str, parent: u32) -> Option<u32> {
        // WM_DELETE can map a confirmation without moving X keyboard focus.
        // A different task's dialog, a menu or an unrelated modal must not
        // receive the closing window's input.
        self.owned_window(task)
            .filter(|w| w.window != parent && w.dialog() && w.transient_for == Some(parent))
            .map(|w| w.window)
    }
    // Candidate for foreground handoff only. The update guard must still
    // detect blocking dialogs even when they cannot receive input.
    pub(super) fn direct_confirmation(&self, task: &str, parent: u32, w: &WindowInfo) -> bool {
        w.window != parent
            && w.transient_for == Some(parent)
            && application(w)
            && self.candidate(w) == Some(task)
    }
    pub fn ephemeral(&self, window: &WindowInfo) -> bool {
        window.ephemeral() || self.ephemeral.contains(&WindowIdentity::from(window))
    }
    pub fn remember_menu(&mut self, window: &WindowInfo) {
        self.ephemeral.insert(WindowIdentity::from(window));
    }
    pub fn prune_windows(&mut self) {
        let current: HashSet<_> = self.windows.iter().map(WindowIdentity::from).collect();
        self.ephemeral.retain(|w| current.contains(w));
        self.selected.retain(|_, w| current.contains(w));
    }
    pub(super) fn retire_windows(&mut self, retired: &[u32]) {
        self.ephemeral.retain(|w| !retired.contains(&w.window));
        self.selected.retain(|_, w| !retired.contains(&w.window));
    }
    pub fn select(&mut self, task: &str, window: u32) {
        if let Some(w) = self.windows.iter().find(|w| {
            w.window == window && !w.dialog() && !self.ephemeral(w) && self.owner(w) == Some(task)
        }) {
            self.selected.insert(task.into(), WindowIdentity::from(w));
        }
    }
    pub fn foreign_id(w: &WindowInfo) -> String {
        format!(
            "window:{}:{}:{}",
            w.window,
            w.pid,
            w.start_time.unwrap_or_default()
        )
    }
    pub fn external<'a>(
        &'a self,
        is_ui: impl Fn(&WindowInfo) -> bool + 'a,
    ) -> impl Iterator<Item = &'a WindowInfo> {
        self.windows
            .iter()
            .filter(move |w| self.is_external(w, &is_ui))
    }
    fn is_external(&self, w: &WindowInfo, is_ui: impl Fn(&WindowInfo) -> bool) -> bool {
        active(w)
            && !self.ephemeral(w)
            && !w.dialog()
            && !is_ui(w)
            && w.pid > 0
            && !w.title.is_empty()
            && self.owner(w).is_none()
            && w.transient_for.is_none()
            && w.supports_delete
            && !Role::reserved_app_id(w.app_id)
    }
    pub(super) fn mapped_target(
        &self,
        w: &WindowInfo,
        is_ui: impl Fn(&WindowInfo) -> bool,
    ) -> Option<Target> {
        if let Some(task) = self.candidate(w) {
            Some(self.window_target(task, w))
        } else {
            self.is_external(w, is_ui)
                .then(|| self.window_target(&Self::foreign_id(w), w))
        }
    }
    pub fn target(&self, id: &str, ui: impl Fn(&WindowInfo) -> bool) -> Option<Target> {
        let w = if id.starts_with("window:") {
            self.external(ui).find(|w| Self::foreign_id(w) == id)?
        } else {
            self.owned_window(id)?
        };
        Some(self.window_target(id, w))
    }
    fn window_target(&self, id: &str, w: &WindowInfo) -> Target {
        let app_id = if w.app_id != 0 {
            w.app_id
        } else {
            self.ids.get(id).copied().unwrap_or_default()
        };
        Target {
            task: id.into(),
            window: w.window,
            role: None,
            app_id,
        }
    }
    pub(super) fn window_close(w: &WindowInfo) -> Option<TaskClose> {
        (w.supports_delete && w.pid != 0).then_some(TaskClose::Window {
            window: w.window,
            pid: w.pid,
            start_time: w.start_time?,
        })
    }

    pub(super) fn steam_app_id(&self, task: &str) -> Option<u32> {
        self.steam_games
            .contains(task)
            .then(|| self.ids.get(task).copied())
            .flatten()
    }

    pub fn cards(
        &self,
        games: &[Record],
        apps: &[DesktopApp],
        blurred_apps: &HashSet<String>,
        pending: &HashMap<String, std::time::Instant>,
        ui: impl Fn(&WindowInfo) -> bool,
    ) -> Vec<Card> {
        let mut list = vec![];
        for (key, w) in self.visible_tasks() {
            let mut card = Card {
                id: key.into(),
                subtitle: "运行中".into(),
                ..Default::default()
            };
            card.close = Self::window_close(w);
            match Identity::resolve(key, games, apps) {
                Identity::Steam => {
                    card.title = "Steam".into();
                    card.preview = preview(w, blurred_apps.contains(":steam"));
                    let busy = self.steam_busy(games, pending);
                    if self.steam_ready && !busy {
                        card.close = Some(TaskClose::Steam)
                    } else {
                        card.close = None
                    }
                    if !self.steam_games.is_empty() {
                        card.subtitle = "游戏运行中".into();
                    } else if busy {
                        card.subtitle = "正在启动".into();
                    }
                }
                Identity::Game(r) => {
                    card.title = r.install.name.clone();
                    card.preview = task_preview(w, r.options.blur_task_preview, r.steam.is_none());
                    if let Some(run) = self.game_run(key, r, Some(w)) {
                        card.close = Some(BackgroundExit::Game(run).action());
                    }
                    card.art = r.install.art.cover.clone();
                    card.subtitle = wdeck_protocol::Game {
                        runner: r.install.runner,
                        ..Default::default()
                    }
                    .origin()
                    .into();
                }
                Identity::Desktop(app) => {
                    card.title = app.title.clone();
                    card.art = app.icon.clone();
                    card.preview = preview(w, blurred_apps.contains(&app.id));
                }
                Identity::Unknown => card.title = w.title.clone(),
            }
            list.push(card);
        }
        for w in self.external(ui).take(48) {
            list.push(Card {
                id: Self::foreign_id(w),
                title: w.title.chars().take(128).collect(),
                subtitle: "其他窗口".into(),
                ..Default::default()
            });
        }
        list
    }
}
#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    #[test]
    fn dispatch_does_not_create_a_gap_in_steam_shutdown_protection() {
        let mut tasks = Tasks {
            steam_ready: true,
            ..Default::default()
        };
        tasks.groups.insert("steam".into(), vec![process()]);
        tasks.windows.push(window());
        let record = steam_record();
        let key = record.id();
        let check = |t: &Tasks, pending: &HashMap<_, _>, busy| {
            let games = std::slice::from_ref(&record);
            assert_eq!(t.steam_busy(games, pending), busy);
            let c = t
                .cards(games, &[], &HashSet::new(), pending, |_| false)
                .into_iter()
                .find(|c| c.id == "steam")
                .unwrap();
            assert_eq!(c.close.is_none(), busy);
        };
        let mut pending = HashMap::new();
        check(&tasks, &pending, false);
        pending.insert(key.clone(), std::time::Instant::now());
        tasks.groups.insert(key.clone(), vec![]);
        check(&tasks, &pending, true);
        tasks.steam_games.insert(key.clone());
        pending.remove(&key);
        check(&tasks, &pending, true);
        tasks.remove(&key);
        pending.insert("app:files".into(), std::time::Instant::now());
        check(&tasks, &pending, false);
    }
    pub(crate) fn steam_record() -> Record {
        Record {
            install: wdeck_workflow::Installation {
                native_id: None,
                id: uuid::Uuid::new_v4(),
                name: "example".into(),
                developer: String::new(),
                root: "/unused".into(),
                origin: None,
                entry: Default::default(),
                runner: wdeck_protocol::Runner::Steam,
                art: Default::default(),
                vndb_work: None,
                vndb_release: None,
                category: "OTHER".into(),
                details: Default::default(),
                managed: None,
                position_version: 0,
            },
            steam: Some("42".into()),
            options: Default::default(),
            title_override: false,
            art_overrides: 0,
            favorite: false,
            hidden: false,
            last_played: 0,
            added: 0,
            available: true,
        }
    }

    fn process() -> Process {
        Process {
            pid: 12,
            start_ticks: 48,
        }
    }
    #[test]
    fn a_retiring_builtin_never_becomes_a_foreign_task() {
        let mut tasks = Tasks::default();
        for &role in Role::ALL {
            let id = role.app_id();
            let mut w = window();
            w.app_id = id;
            let task = Tasks::foreign_id(&w);
            tasks.windows = vec![w];
            assert!(tasks.external(|_| false).next().is_none(), "{id}");
            assert!(tasks.target(&task, |_| false).is_none());
        }
        tasks.windows[0].app_id = 42;
        assert_eq!(tasks.external(|_| false).count(), 1);
    }

    pub(crate) fn window() -> WindowInfo {
        WindowInfo {
            window: 501,
            pid: 12,
            pid_verified: true,
            start_time: Some(48),
            transient_for: None,
            kind: wdeck_platform::WindowKind::Normal,
            override_redirect: false,
            modal: false,
            app_id: 0,
            class: "example".into(),
            title: "test".into(),
            mapped: true,
            overlay: false,
            supports_delete: true,
        }
    }
    #[test]
    fn isolation_reports_follow_live_process_evidence_not_launch_intents() {
        let mut tasks = Tasks::default();
        let game = uuid::Uuid::new_v4().to_string();
        tasks.groups.insert("steam".into(), vec![process()]);
        tasks.groups.insert("app:demo".into(), vec![process()]);
        tasks.groups.insert(game.clone(), vec![]);
        assert!(!tasks.isolation_uncertain(&game));
        tasks.groups.insert(game.clone(), vec![process()]);
        assert!(tasks.isolation_uncertain(&game));
        tasks.local_census_lost = true;
        assert!(!tasks.isolation_uncertain(&game));
        tasks.steam_games.insert(game.clone());
        tasks.steam_census_current = true;
        assert!(tasks.isolation_uncertain(&game));
        tasks.expire_steam_census();
        assert!(!tasks.isolation_uncertain(&game));
        assert!(tasks.present(&game));
        tasks.steam_census_current = true;
        assert!(tasks.isolation_uncertain(&game));
        tasks.remove(&game);
        assert!(!tasks.isolation_uncertain(&game));
    }

    #[test]
    #[ignore = "requires isolated Linux uinput and WDECK_TEST_UINPUT=1"]
    fn kernel_xbox_isolation_and_freeze_are_independent() {
        if std::env::var("WDECK_TEST_UINPUT").as_deref() != Ok("1") {
            return;
        }
        let mut tasks = Tasks::default();
        let mut game = steam_record();
        game.install.id = crate::db::steam_id("42").unwrap();
        let active = game.id();
        tasks.steam_ready = true;
        let other = uuid::Uuid::new_v4().to_string();
        let pause = crate::pause::State::new(crate::db::PauseMode::Auto);
        let target = Target {
            task: active.clone(),
            role: None,
            window: 501,
            app_id: 0,
        };
        tasks.groups.insert(active.clone(), vec![process()]);
        tasks.steam_games.insert(active.clone());
        tasks.steam_census_current = true;
        tasks.windows.push(window());
        let eligible = |t: &Tasks| crate::pause::can_pause_window(t, &active);
        let terminate =
            |t: &Tasks| t.background_exit(&active, std::slice::from_ref(&game), &HashMap::new());
        assert!(!eligible(&tasks));
        let make = || crate::gamepads::Binding {
            run: uuid::Uuid::new_v4(),
            members: vec![process()],
            pad: wdeck_input::Gamepad::create().unwrap(),
            can_freeze: false,
        };
        tasks.pads.insert(active.clone(), make());
        assert!(tasks.pads[&active].owns(&window()));
        assert!(!eligible(&tasks));
        assert_eq!(terminate(&tasks), None);
        tasks.pads.get_mut(&active).unwrap().can_freeze = true;
        assert!(eligible(&tasks));
        tasks.groups.insert(other.clone(), vec![]);
        let run = tasks.pads[&active].run;
        assert_eq!(terminate(&tasks), Some(BackgroundExit::Game(run)));
        tasks.expire_steam_census();
        assert_eq!(terminate(&tasks), None);
        tasks.steam_census_current = true;
        tasks.steam_ready = false;
        assert_eq!(terminate(&tasks), None);
        tasks.steam_ready = true;
        let routed = |tasks: &Tasks| tasks.isolated_pad(&target, &pause).map(|pad| pad.run);
        assert_eq!(routed(&tasks), Ok(run));
        assert!(!tasks.isolation_uncertain(&other));
        let mut second = make();
        second.members[0].pid += 1;
        tasks.groups.insert(other.clone(), second.members.clone());
        assert!(tasks.isolation_uncertain(&other));
        assert_eq!(routed(&tasks), Ok(run));
        tasks.pads.insert(other.clone(), second);
        assert!(!tasks.isolation_uncertain(&other));
        tasks.pads.get_mut(&other).unwrap().members.clear();
        assert!(tasks.isolation_uncertain(&other));
        assert_eq!(routed(&tasks), Ok(run));
        // A second process with the same AppID and its own main window
        // should warn, but cannot acquire the first process's private pad.
        let mut peer = window();
        peer.kind = wdeck_platform::WindowKind::ImplicitNormal;
        peer.window += 1;
        peer.pid += 2;
        tasks.groups.get_mut(&active).unwrap().push(Process {
            pid: peer.pid,
            start_ticks: peer.start_time.unwrap(),
        });
        tasks.windows.push(peer);
        assert!(tasks.isolation_uncertain(&active));
        assert_eq!(routed(&tasks), Ok(run));
        let wrong = Target {
            window: 502,
            ..target.clone()
        };
        assert!(matches!(
            tasks.isolated_pad(&wrong, &pause),
            Err(crate::gamepads::Blocked::Window)
        ));
        tasks.windows.pop();
        assert!(!tasks.isolation_uncertain(&active));
        tasks.pads.get_mut(&active).unwrap().members[0].start_ticks += 1;
        assert!(routed(&tasks).is_err());
        assert!(!eligible(&tasks));
    }
    #[test]
    fn private_pad_requires_exact_mapped_process_instance() {
        use crate::gamepads::proven;
        let mut target = window();
        assert!(proven(&[process()], &target));
        target.pid_verified = false;
        assert!(!proven(&[process()], &target));
        target.pid_verified = true;
        target.start_time = Some(49);
        assert!(!proven(&[process()], &target));
        target.start_time = Some(48);
        target.mapped = false;
        assert!(!proven(&[process()], &target));
    }
    #[test]
    fn cards_require_live_surfaces_and_follow_the_same_selection_as_focus() {
        let mut t = Tasks::default();
        let cards = |t: &Tasks| t.cards(&[], &[], &HashSet::new(), &HashMap::new(), |_| false);
        t.groups.insert("pending".into(), vec![]);
        t.groups.insert("app".into(), vec![process()]);
        let main = WindowInfo {
            window: 512,
            title: "primary".into(),
            ..window()
        };
        let mut second = main.clone();
        second.window += 1;
        second.title = "second".into();
        let mut dialog = main.clone();
        dialog.window += 2;
        dialog.title = "modal".into();
        dialog.transient_for = Some(main.window);
        t.windows.push(WindowInfo {
            override_redirect: true,
            ..window()
        });
        t.windows.push(WindowInfo {
            overlay: true,
            window: 511,
            ..window()
        });
        assert!(cards(&t).is_empty());
        t.windows.extend([main.clone(), second.clone()]);
        t.select("app", second.window);
        let check = |w: &WindowInfo, t: &Tasks| {
            let visible = cards(t);
            assert_eq!(visible.len(), 1);
            assert_eq!(visible[0].id, "app");
            assert_eq!(visible[0].title, w.title);
            assert_eq!(t.target("app", |_| false).unwrap().window, w.window);
        };
        check(&second, &t);
        t.windows.push(dialog.clone());
        check(&dialog, &t);
        t.windows.pop();
        check(&second, &t);
        for w in &mut t.windows {
            w.mapped = false;
        }
        assert!(cards(&t).is_empty());
        assert!(t.present("app"));
    }

    #[test]
    fn presentation_matches_only_canonical_installations_and_exact_app_ids() {
        let mut game = steam_record();
        game.install.id = uuid::Uuid::from_u128(0xabcdef);
        game.install.art.cover = "cover".into();
        game.steam = None;
        game.install.runner = wdeck_protocol::Runner::Native;
        let id = game.id();
        let apps = [DesktopApp {
            id: id.clone(),
            title: "desktop".into(),
            icon: "icon".into(),
            comment: String::new(),
            path: Default::default(),
        }];
        let app_key = format!("app:{id}");
        let blurred = HashSet::from([id.clone()]);
        let card = |key: &str| {
            let mut t = Tasks::default();
            t.windows.push(window());
            t.groups.insert(key.into(), vec![process()]);
            t.stoppable.insert(key.into(), uuid::Uuid::nil());
            t.cards(
                std::slice::from_ref(&game),
                &apps,
                &blurred,
                &HashMap::new(),
                |_| false,
            )
            .pop()
            .unwrap()
        };
        let install = card(&id);
        assert_eq!(install.title, game.install.name);
        assert_eq!(install.art, "cover");
        assert_eq!(install.subtitle, game.game(true).origin());
        assert!(matches!(install.close, Some(TaskClose::EndGame { .. })));
        let desktop = card(&app_key);
        assert_eq!(desktop.title, "desktop");
        assert_eq!(desktop.art, "icon");
        assert!(desktop.preview.unwrap().blurred);
        assert!(matches!(
            desktop.close,
            Some(TaskClose::Window { window: 501, .. })
        ));
        for unknown in [
            id.to_uppercase(),
            id.replace('-', ""),
            format!("{{{id}}}"),
            format!("urn:uuid:{id}"),
            uuid::Uuid::nil().to_string(),
            "app:missing".into(),
            "files".into(),
        ] {
            let fallback = card(&unknown);
            assert_eq!(fallback.title, window().title);
            assert!(fallback.preview.is_none() && fallback.art.is_empty());
            assert_eq!(fallback.close, desktop.close);
        }
    }

    #[test]
    fn only_a_verified_run_replaces_window_close() {
        let mut t = Tasks::default();
        let mut record = steam_record();
        let id = record.id();
        let run = uuid::Uuid::new_v4();
        t.groups.insert(id.clone(), vec![process()]);
        t.windows.push(window());
        let action = |t: &Tasks, r: &Record| {
            t.cards(
                std::slice::from_ref(r),
                &[],
                &HashSet::new(),
                &HashMap::new(),
                |_| false,
            )[0]
            .close
            .clone()
        };
        let window_close = Some(TaskClose::Window {
            window: 501,
            pid: 12,
            start_time: 48,
        });
        t.stoppable.insert(id.clone(), run);
        assert_eq!(action(&t, &record), window_close);
        record.steam = None;
        record.install.runner = wdeck_protocol::Runner::Native;
        let end = Some(TaskClose::EndGame {
            run: run.to_string(),
        });
        assert_eq!(action(&t, &record), end);
        t.local_census_lost = true;
        assert_eq!(action(&t, &record), window_close);
        t.local_census_lost = false;
        t.windows[0].supports_delete = false;
        assert_eq!(action(&t, &record), end);
        t.stoppable.clear();
        assert_eq!(action(&t, &record), None);
        t.windows[0].supports_delete = true;
        assert_eq!(action(&t, &record), window_close);
        t.windows[0].window += 1;
        assert_ne!(action(&t, &record), window_close);
        t.windows[0].start_time = None;
        assert!(action(&t, &record).is_none());
    }
    #[test]
    fn background_exit_is_bound_to_the_current_headless_instance() {
        let mut t = Tasks {
            steam_ready: true,
            ..Default::default()
        };
        t.groups.insert("steam".into(), vec![process()]);
        let mut pending = HashMap::new();
        let first = t.background_exit("steam", &[], &pending);
        assert_eq!(first, Some(BackgroundExit::Steam(vec![process()])));
        t.windows.push(window());
        assert!(t.background_exit("steam", &[], &pending).is_none());
        t.windows.clear();
        pending.insert("steam".into(), std::time::Instant::now());
        assert!(t.background_exit("steam", &[], &pending).is_none());
        pending.clear();
        t.groups.get_mut("steam").unwrap()[0].start_ticks += 1;
        assert_ne!(first, t.background_exit("steam", &[], &pending));

        let mut games = [steam_record()];
        let id = games[0].id();
        t.groups.insert(id.clone(), vec![process()]);
        let run = uuid::Uuid::new_v4();
        t.stoppable.insert(id.clone(), run);
        assert!(t.background_exit(&id, &games, &pending).is_none());
        games[0].steam = None;
        games[0].install.runner = wdeck_protocol::Runner::Native;
        let offer = t.background_exit(&id, &games, &pending);
        assert_eq!(offer, Some(BackgroundExit::Game(run)));
        *t.stoppable.get_mut(&id).unwrap() = uuid::Uuid::new_v4();
        assert_ne!(offer, t.background_exit(&id, &games, &pending));
        let current = t.background_exit(&id, &games, &pending);
        t.windows.push(window());
        assert_eq!(current, t.background_exit(&id, &games, &pending));
        t.windows.clear();
        t.remove(&id);
        assert!(t.background_exit(&id, &games, &pending).is_none());
    }

    #[test]
    fn launch_prompts_require_a_ready_client_and_verified_visible_steam_window() {
        let mut tasks = Tasks::default();
        let mut prompt = window();
        prompt.app_id = 769;
        prompt.kind = wdeck_platform::WindowKind::Dialog;
        tasks.bind("steam", Some(prompt.app_id));
        let group = vec![Process {
            pid: prompt.pid,
            start_ticks: prompt.start_time.unwrap(),
        }];
        tasks.groups.insert("steam".into(), group.clone());
        assert!(!tasks.steam_prompt(&prompt));
        tasks.steam_ready = true;
        assert!(tasks.steam_prompt(&prompt));
        for invalid in [
            WindowInfo {
                mapped: false,
                ..prompt.clone()
            },
            WindowInfo {
                kind: wdeck_platform::WindowKind::Menu,
                ..prompt.clone()
            },
            WindowInfo {
                app_id: 0,
                ..prompt.clone()
            },
            WindowInfo {
                pid_verified: false,
                ..prompt.clone()
            },
        ] {
            assert!(!tasks.steam_prompt(&invalid));
        }
        tasks.groups.insert("other".into(), group);
        assert!(!tasks.steam_prompt(&prompt));
    }
    #[test]
    fn steam_close_and_dialog_focus_require_matching_window_identity() {
        let mut tasks = Tasks::default();
        let mut game = window();
        game.app_id = 42;
        let key = "installed";
        tasks.bind(key, Some(42));
        tasks.steam_games.insert(key.into());
        tasks.groups.insert(
            key.into(),
            vec![Process {
                pid: game.pid,
                start_ticks: game.start_time.unwrap(),
            }],
        );
        tasks.windows.push(game.clone());
        assert_eq!(tasks.target(key, |_| false).unwrap().window, game.window);
        let mut dialog = game.clone();
        dialog.window += 1;
        dialog.transient_for = Some(game.window);
        dialog.kind = wdeck_platform::WindowKind::Dialog;
        tasks.windows.push(dialog.clone());
        assert_eq!(tasks.close_dialog(key, game.window), Some(dialog.window));
        assert_eq!(tasks.close_dialog(key, 999), None);
        for invalid in [
            WindowInfo {
                app_id: 77,
                ..dialog.clone()
            },
            WindowInfo {
                pid_verified: false,
                ..dialog.clone()
            },
            WindowInfo {
                start_time: Some(49),
                ..dialog
            },
        ] {
            tasks.windows = vec![invalid];
            assert_eq!(tasks.close_dialog(key, game.window), None);
            assert!(tasks.target(key, |_| false).is_none());
        }
    }
    #[test]
    fn preview_requires_normal_owned_window() {
        for old in [
            r#"{}"#,
            r#"{"task_preview":false}"#,
            r#"{"task_preview":true}"#,
        ] {
            let options: crate::db::Options = serde_json::from_str(old).unwrap();
            assert!(
                !preview(&window(), options.blur_task_preview)
                    .unwrap()
                    .blurred
            );
        }
        assert!(preview(&window(), true).unwrap().blurred);
        assert!(window().previewable());
        for w in [
            WindowInfo {
                pid_verified: false,
                ..window()
            },
            WindowInfo {
                kind: wdeck_platform::WindowKind::Unknown,
                ..window()
            },
            WindowInfo {
                kind: wdeck_platform::WindowKind::Menu,
                ..window()
            },
            WindowInfo {
                transient_for: Some(18),
                ..window()
            },
            WindowInfo {
                modal: true,
                ..window()
            },
            WindowInfo {
                overlay: true,
                ..window()
            },
            WindowInfo {
                mapped: false,
                ..window()
            },
        ] {
            assert!(!w.previewable());
        }
    }
    #[test]
    fn unassigned_steam_observations_do_not_create_tasks_or_busy_state() {
        let mut tasks = Tasks::default();
        tasks.unassigned_steam.push(process());
        assert!(!tasks.present("steam"));
        assert!(!tasks.steam_busy(&[], &HashMap::new()));
        tasks.remove("a-game");
        assert_eq!(tasks.unassigned_steam, vec![process()]);
        tasks.remove("steam");
        assert!(tasks.unassigned_steam.is_empty());
    }

    #[test]
    fn only_local_games_can_offer_a_preview_of_an_implicit_main_window() {
        let mut game = steam_record();
        let mut tasks = Tasks::default();
        let mut main = window();
        main.kind = wdeck_platform::WindowKind::ImplicitNormal;
        tasks.windows.push(main.clone());
        tasks.groups.insert(game.id(), vec![process()]);
        let card_preview = |tasks: &Tasks, game: &Record| {
            tasks
                .cards(
                    std::slice::from_ref(game),
                    &[],
                    &HashSet::new(),
                    &HashMap::new(),
                    |_| false,
                )
                .pop()
                .unwrap()
                .preview
        };
        assert!(card_preview(&tasks, &game).is_none());
        game.steam = None;
        game.options.blur_task_preview = true;
        assert!(card_preview(&tasks, &game).unwrap().blurred);
        tasks.windows[0].overlay = true;
        assert!(tasks
            .cards(&[game], &[], &HashSet::new(), &HashMap::new(), |_| false)
            .is_empty());
        assert!(preview(&main, false).is_none());
    }

    #[test]
    fn menus_never_replace_stable_selection_or_create_cards_and_dialogs_return_to_parent() {
        let mut t = Tasks::default();
        t.groups.insert(
            "app".into(),
            vec![Process {
                pid: 12,
                start_ticks: 48,
            }],
        );
        let main = window();
        let mut document = main.clone();
        document.window += 1;
        let mut menu = main.clone();
        menu.window += 2;
        menu.kind = wdeck_platform::WindowKind::Menu;
        menu.override_redirect = true;
        let mut dialog = main.clone();
        dialog.window += 3;
        dialog.kind = wdeck_platform::WindowKind::Dialog;
        dialog.transient_for = Some(main.window);
        t.windows = vec![main.clone(), document, menu.clone()];
        t.select("app", main.window);
        t.select("app", menu.window);
        assert_eq!(t.owned_window("app").unwrap().window, main.window);
        t.windows.push(dialog.clone());
        assert_eq!(t.owned_window("app").unwrap().window, dialog.window);
        t.select("app", dialog.window);
        t.windows.retain(|w| w.window != dialog.window);
        assert_eq!(t.owned_window("app").unwrap().window, main.window);
        t.groups.clear();
        assert!(t.external(|_| false).all(|w| w.window != menu.window));
    }
    #[test]
    fn inferred_menu_identity_does_not_follow_reused_xid() {
        let mut t = Tasks::default();
        let mut w = window();
        w.kind = wdeck_platform::WindowKind::Unknown;
        t.remember_menu(&w);
        assert!(t.ephemeral(&w));
        w.start_time = Some(49);
        t.windows.push(w.clone());
        t.prune_windows();
        assert!(!t.ephemeral(&w));
    }
    #[test]
    fn pid_reuse_ambiguity_and_untrusted_windows() {
        let mut t = Tasks::default();
        let mut w = window();
        let p = Process {
            pid: 12,
            start_ticks: 48,
        };
        t.groups.insert("game".into(), vec![p]);
        assert_eq!(t.owner(&w), Some("game"));
        w.start_time = Some(49);
        assert!(t.owner(&w).is_none());
        w.start_time = Some(48);
        w.pid_verified = false;
        assert!(t.owner(&w).is_none());
        t.windows.push(w.clone());
        let cards = t.cards(&[], &[], &HashSet::new(), &HashMap::new(), |_| false);
        assert!(cards.iter().all(|c| c.close.is_none()));
        w.pid_verified = true;
        t.groups.insert("second".into(), vec![p]);
        assert!(t.owner(&w).is_none());
    }
}
