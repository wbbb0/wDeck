//! Only a committed change of base task can start automatic suspension.
//! Overlay focus, scheduling weights and termination rights are independent.
#[cfg(test)]
mod tests;
mod worker;
use super::*;
use db::PauseMode;
use focus::Phase;
use tasks::WindowIdentity;
use uuid::Uuid;
use wdeck_launcher::GameFreezer;

const GRACE: Duration = Duration::from_millis(500);
const WAIT: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Actual {
    Running,
    Paused,
    Recovering,
}

enum Close {
    Window(WindowIdentity, u64),
    Terminate,
}

#[derive(Default)]
struct Run {
    id: Uuid,
    intent: worker::Intent,
    acknowledged: u64,
    paused: bool,
    foreground: bool,
    visited: bool,
    manual: bool,
    returning: bool,
    due: Option<Instant>,
    close: Option<(Instant, Close)>,
}

impl Run {
    fn awake(&self) -> bool {
        !self.paused && self.acknowledged == self.intent.revision() && !self.intent.wants_pause()
    }
    fn wake(&mut self, worker: &worker::Worker) {
        self.due = None;
        self.manual = false;
        self.returning = false;
        self.intent.request(false, worker);
    }
    // Starting a handoff revokes the freeze immediately. Only committing
    // this game consumes its background policy. A superseding handoff to
    // another task will re-arm it after the new scene is safe.
    fn prepare(&mut self, worker: &worker::Worker) {
        self.returning |= self.intent.wants_pause() || self.due.is_some();
        self.due = None;
        self.intent.request(false, worker);
    }
    fn scene(&mut self, foreground: bool, now: Instant, automatic: bool, manual: bool) {
        let returning = std::mem::take(&mut self.returning);
        if foreground {
            self.manual = false;
            self.visited = true;
            self.due = None;
        } else if (returning || (self.foreground && (automatic || manual))) && self.close.is_none()
        {
            self.manual = manual || (returning && self.manual);
            self.due = Some(if manual { now } else { now + GRACE });
        }
        self.foreground = foreground;
    }
    fn accept(&mut self, reply: &worker::Reply) -> bool {
        if self.id != reply.run || reply.revision != self.intent.revision() {
            return false;
        }
        if reply.state != Actual::Recovering {
            self.acknowledged = reply.revision;
        }
        self.paused = reply.state == Actual::Paused;
        true
    }
}

struct Handoff {
    epoch: u64,
    run: Uuid,
    window: WindowIdentity,
    deadline: Instant,
}

pub(super) struct State {
    default: PauseMode,
    runs: HashMap<String, Run>,
    worker: worker::Worker,
    // Only the requested rebase under the original switcher may freeze this run.
    pending: Option<ManualPause>,
    handoff: Option<Handoff>,
    pub timer: Option<Receiver<Instant>>,
}

struct ManualPause {
    run: Uuid,
    epoch: u64,
    switcher: u32,
}

impl State {
    pub fn new(default: PauseMode) -> Self {
        Self {
            default,
            runs: HashMap::new(),
            worker: worker::Worker::new(),
            pending: None,
            handoff: None,
            timer: None,
        }
    }
    pub fn register(&mut self, task: String, id: Uuid, freezer: Box<GameFreezer>) {
        let run = Run {
            id,
            ..Default::default()
        };
        if self.worker.register(id, freezer, &run.intent) {
            self.runs.insert(task, run);
        }
    }
    pub(super) fn registered(&self, task: &str) -> Option<Uuid> {
        self.runs.get(task).map(|r| r.id)
    }
    pub(super) fn observe_foreground(&mut self, task: &str) {
        if let Some(run) = self.runs.get_mut(task) {
            run.foreground = true;
            run.visited = true;
        }
    }
    pub fn awaiting_close(&self, task: &str) -> bool {
        self.runs.get(task).is_some_and(|r| r.close.is_some())
    }
    pub fn forget(&mut self, task: &str) {
        if self.runs.remove(task).is_some() {
            self.worker.signal();
        }
    }
    pub fn events(&self) -> &Receiver<worker::Reply> {
        &self.worker.events
    }
    fn schedule(&mut self) {
        self.timer = self
            .runs
            .values()
            .filter_map(|r| r.due)
            .min()
            .map(crossbeam_channel::at);
    }
    pub fn waiting_for_home(&self, epoch: u64, switcher: Option<u32>) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|p| p.epoch == epoch && Some(p.switcher) == switcher)
    }

    pub fn continue_home(&mut self, epoch: u64) {
        if let Some(pending) = &mut self.pending {
            pending.epoch = epoch;
        }
    }

    fn take_manual(&mut self, epoch: u64, scene: &focus::Scene) -> Option<Uuid> {
        let pending = self.pending.take()?;
        (pending.epoch == epoch
            && scene.base.role == Some(Role::Home)
            && scene.switcher() == Some(pending.switcher)
            && !scene.sidebar_over_switcher())
        .then_some(pending.run)
    }
    pub fn paused(&self, task: &str) -> bool {
        self.runs.get(task).is_some_and(|r| r.paused)
    }
    pub(super) fn awake(&self, task: &str) -> bool {
        self.runs.get(task).is_none_or(Run::awake)
    }
    pub fn verify_windows(&mut self, tasks: &Tasks) {
        for (task, run) in &mut self.runs {
            if run.intent.wants_pause() && !can_pause_window(tasks, task) {
                run.wake(&self.worker);
            }
        }
    }
    pub fn accepts_processes(&self, task: &str, id: Option<Uuid>) -> bool {
        self.runs.get(task).is_none_or(|run| Some(run.id) == id)
    }

    pub fn members_changed(&mut self, task: &str, tasks: &Tasks) {
        if let Some(run) = self
            .runs
            .get_mut(task)
            .filter(|run| run.intent.wants_pause())
        {
            if can_pause_window(tasks, task) {
                // The runtime's census can report a change the freezer has
                // already verified. Recheck against the live scope and run.
                run.intent.recheck(&self.worker);
            } else {
                run.wake(&self.worker);
            }
        }
    }
}

pub(super) fn can_pause_window(tasks: &Tasks, task: &str) -> bool {
    tasks.owned_window(task).is_some_and(|w| {
        !w.dialog()
            && (!tasks.steam_games.contains(task)
                || tasks
                    .pads
                    .get(task)
                    .is_some_and(|pad| pad.can_freeze && pad.owns(w)))
    })
}

fn policy(games: &[db::Record], default: PauseMode, id: &str) -> Option<PauseMode> {
    let id = Uuid::parse_str(id).ok()?;
    let game = games.iter().find(|g| g.install.id == id)?;
    Some(game.options.pause.unwrap_or(default))
}

impl Core {
    pub(super) fn pause_default(&self) -> PauseMode {
        self.pause.default
    }

    pub(super) fn set_pause_default(&mut self, mode: PauseMode) -> Result<()> {
        db::set(&self.db, "game-pause", &mode)?;
        self.pause.default = mode;
        self.pause_preferences_changed()
    }

    pub(super) fn pause_preferences_changed(&mut self) -> Result<()> {
        for (task, run) in &mut self.pause.runs {
            let mode = policy(&self.games, self.pause.default, task);
            if mode.is_none() || (!run.manual && mode != Some(PauseMode::Auto)) {
                run.wake(&self.pause.worker);
            }
        }
        self.pause.schedule();
        self.cards();
        Ok(())
    }

    pub(super) fn pause_card(&self, card: &mut Card) {
        let Some(run) = self.pause.runs.get(&card.id) else {
            return;
        };
        if run.close.is_some() {
            card.close = None;
            card.ending = true;
            card.windows = None;
            card.subtitle = "正在结束".into();
            return;
        }
        card.paused = run.paused;
        if card.paused {
            card.subtitle = "已暂停".into();
        }
        if run.visited
            && can_pause_window(&self.tasks, &card.id)
            && run.close.is_none()
            && !self.activity.closing(&card.id)
            && (run.awake() || run.paused && run.intent.wants_pause())
            && policy(&self.games, self.pause.default, &card.id).is_some()
        {
            card.pause_run = Some(run.id.to_string());
        }
    }

    pub(super) fn manual_pause(&mut self, task: &str, token: &str, paused: bool) -> Result<()> {
        if !self
            .card_list()
            .iter()
            .any(|c| c.id == task && c.pause_run.as_deref() == Some(token) && c.paused != paused)
        {
            self.cards();
            return Ok(());
        }
        let Some(run) = self.pause.runs.get_mut(task) else {
            return Ok(());
        };
        if !paused {
            run.wake(&self.pause.worker);
        } else if run.foreground {
            let id = run.id;
            let Some(host) = self.focus.current.as_ref().and_then(focus::Scene::switcher) else {
                return Ok(());
            };
            if self.window_for(Role::Switcher) != Some(host) {
                return Ok(());
            }
            self.home_under_switcher()?;
            self.pause.pending = Some(ManualPause {
                run: id,
                epoch: self.focus.epoch,
                switcher: host,
            });
        } else {
            run.due = None;
            run.manual = true;
            run.intent.request(true, &self.pause.worker);
        }
        self.cards();
        Ok(())
    }

    pub(super) fn pause_committed(&mut self, scene: &focus::Scene) {
        let now = Instant::now();
        let manual = self.pause.take_manual(self.focus.epoch, scene);
        for (task, run) in &mut self.pause.runs {
            let foreground = task == &scene.base.task;
            let automatic = run.foreground
                && !foreground
                && policy(&self.games, self.pause.default, task) == Some(PauseMode::Auto);
            run.scene(foreground, now, automatic, manual == Some(run.id));
        }
        self.pause.schedule();
    }

    pub(super) fn pause_due(&mut self) {
        self.pause.timer = None;
        if !self.focus.confirmed {
            // The next committed scene re-arms the timer.
            return;
        }
        let now = Instant::now();
        for (task, run) in &mut self.pause.runs {
            if !run.due.is_some_and(|t| t <= now) {
                continue;
            }
            run.due = None;
            if !run.foreground
                && run.close.is_none()
                && !self.activity.closing(task)
                && !self.pending_launch.contains_key(task)
                && can_pause_window(&self.tasks, task)
                && self.focus.base().is_some_and(|base| base.task != *task)
            {
                run.intent.request(true, &self.pause.worker);
            }
        }
        self.pause.schedule();
    }

    pub(super) fn pause_target(&mut self) {
        self.pause.handoff = None;
        let Some(base) = self.focus.target.as_ref().map(|s| &s.base) else {
            return;
        };
        let Some(run) = self.pause.runs.get_mut(&base.task) else {
            return;
        };
        run.prepare(&self.pause.worker);
        if !run.awake() {
            if let Some(window) = self.tasks.windows.iter().find(|w| w.window == base.window) {
                self.pause.handoff = Some(Handoff {
                    epoch: self.focus.epoch,
                    run: run.id,
                    window: window.into(),
                    deadline: Instant::now() + WAIT,
                });
            }
        }
    }

    // Called after output release and any performance restore, before giving
    // Gamescope or the input thread the new target.
    pub(super) fn wait_for_thaw(&mut self) -> Result<bool> {
        let Some(scene) = self.focus.target.as_ref() else {
            return Ok(false);
        };
        let task = &scene.base.task;
        let run = self.pause.runs.get(task);
        let handoff = self
            .pause
            .handoff
            .as_ref()
            .filter(|h| h.epoch == self.focus.epoch);
        if let Some(h) = handoff {
            if !run.is_some_and(|r| r.id == h.run)
                || !self.tasks.windows.iter().any(|w| {
                    WindowIdentity::from(w) == h.window
                        && w.mapped
                        && self.tasks.owner(w) == Some(task)
                })
                || Instant::now() >= h.deadline
            {
                self.pause.handoff = None;
                if let Some(run) = self.pause.runs.get_mut(task) {
                    run.wake(&self.pause.worker);
                }
                self.switcher_over("home")?;
                self.inform("游戏窗口尚未恢复，已返回多任务");
                return Ok(true);
            }
        }
        if run.is_some_and(|r| !r.awake()) {
            if handoff.is_none() {
                self.switcher_over("home")?;
            } else {
                self.focus.phase = Phase::Thaw;
            }
            return Ok(true);
        }
        self.pause.handoff = None;
        Ok(false)
    }

    pub(super) fn wake_for_switch_close(&mut self, task: &str) -> bool {
        let Some(run) = self.pause.runs.get_mut(task) else {
            return true;
        };
        run.wake(&self.pause.worker);
        run.awake()
    }

    pub(super) fn wake_before_close(&mut self, task: &str, window: Option<u32>) -> bool {
        let Some(run) = self.pause.runs.get_mut(task) else {
            return false;
        };
        run.wake(&self.pause.worker);
        if run.awake() {
            return false;
        }
        let close = match window {
            Some(xid) => {
                let Some(w) = self
                    .tasks
                    .owned_window(task)
                    .filter(|w| w.window == xid && w.supports_delete)
                else {
                    return true;
                };
                Close::Window(w.into(), self.tasks.life(w))
            }
            None => Close::Terminate,
        };
        run.close = Some((Instant::now() + WAIT, close));
        true
    }

    pub(super) fn pause_tick(&mut self) -> Result<()> {
        let now = Instant::now();
        if self.focus.phase == Phase::Thaw
            && self
                .pause
                .handoff
                .as_ref()
                .is_none_or(|h| h.deadline <= now)
        {
            self.map()?;
        }
        let mut expired = false;
        for run in self.pause.runs.values_mut() {
            if run
                .close
                .as_ref()
                .is_some_and(|(deadline, _)| *deadline <= now)
            {
                run.close = None;
                expired = true;
            }
        }
        if expired {
            self.cards();
            self.inform("游戏仍在恢复，已取消退出请求");
        }
        Ok(())
    }

    fn deliver_close(&mut self, task: &str, run: Uuid, action: Close) -> Result<()> {
        match action {
            Close::Terminate => self.stop_game_run(task, run),
            Close::Window(identity, life) => {
                let w = self
                    .tasks
                    .owned_window(task)
                    .filter(|w| WindowIdentity::from(*w) == identity && w.supports_delete)
                    .context("changed close target")?;
                self.send_close(
                    library::CloseRequest::Window {
                        life,
                        task: task.into(),
                        window: w.window,
                        pid: w.pid,
                        start_time: w.start_time.context("missing process identity")?,
                    },
                    false,
                )
            }
        }
    }

    pub(super) fn pause_reply(&mut self, reply: worker::Reply) -> Result<()> {
        let Some((task, run)) = self.pause.runs.iter_mut().find(|(_, r)| r.id == reply.run) else {
            return Ok(());
        };
        if !run.accept(&reply) {
            return Ok(());
        }
        let failed = run.intent.wants_pause() && !run.paused;
        if run.paused && !can_pause_window(&self.tasks, task) {
            run.wake(&self.pause.worker);
        }
        if failed {
            run.wake(&self.pause.worker);
        }
        let task = task.clone();
        let close = if run.awake() { run.close.take() } else { None };
        if failed {
            self.inform("无法保持暂停，正在恢复后台运行");
        }
        if let Some((deadline, action)) = close {
            if Instant::now() >= deadline || self.deliver_close(&task, reply.run, action).is_err() {
                self.inform("退出请求未送达，请检查游戏窗口");
            }
        }
        if self.focus.phase == Phase::Thaw
            && self
                .pause
                .handoff
                .as_ref()
                .is_some_and(|h| h.run == reply.run && h.epoch == self.focus.epoch)
        {
            self.map()?;
        }
        self.cards();
        Ok(())
    }
}
