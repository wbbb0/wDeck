use super::*;
use crate::focus::{Layer, Phase, Scene, Target};
use platform::{Command as Display, Event as X, Shortcut};
use wdeck_input::{HomeAction, Navigation, Preset, Target as ReceiverTarget};

fn role_of(task: &str) -> Option<Role> {
    match task {
        "home" => Some(Role::Home),
        "files" => Some(Role::Files),
        "shell" => Some(Role::Shell),
        "switcher" => Some(Role::Switcher),
        s if s.starts_with("import:") => Some(Role::Import),
        _ => None,
    }
}
impl Core {
    fn send_x(&self, x: Display) -> Result<()> {
        self.services
            .display
            .send(x)
            .map_err(|_| anyhow::anyhow!("display closed"))
    }
    pub(super) fn send_input(&self, cmd: Input) -> Result<()> {
        self.services
            .input
            .send(cmd)
            .map_err(|_| anyhow::anyhow!("input closed"))
    }
    pub(super) fn owner_task(&self) -> Option<String> {
        self.focus.base().map(|b| b.task.clone())
    }
    pub(super) fn window_for(&self, role: Role) -> Option<u32> {
        let window = self.ui.window(role)?;
        self.tasks
            .verified(role, self.ui.pid(role)?, window)
            .then_some(window)
    }
    pub(super) fn known_task(&self, id: &str) -> bool {
        match role_of(id) {
            Some(Role::Home) => true,
            Some(Role::Files) => {
                self.ui.alive(Role::Files) && !self.remove_after.contains(&Role::Files)
            }
            Some(Role::Import) => self.workflow.cards().iter().any(|c| c.id == id),
            Some(_) => false,
            None => self.tasks.target(id, |w, p| self.ui.owns(w, p)).is_some(),
        }
    }
    pub(super) fn go(&mut self, id: &str) -> Result<()> {
        if let Some(role) = role_of(id) {
            if role == Role::Import && !self.known_task(id) {
                return Ok(());
            }
            if role.is_layer() {
                return self.layer(role, false);
            }
            if let Some(window) = self.window_for(role) {
                return self.request_focus(Scene {
                    base: Target::ui(role, window, id.into()),
                    layer: None,
                });
            }
            return self.wait_for(role, id, false);
        }
        if let Some(target) = self.tasks.target(id, |w, p| self.ui.owns(w, p)) {
            self.request_focus(Scene {
                base: target,
                layer: None,
            })
        } else {
            self.inform("尚未找到可切换的窗口");
            Ok(())
        }
    }
    fn wait_for(&mut self, role: Role, task: &str, passive: bool) -> Result<()> {
        self.waiting = Some((role, task.into(), passive, Instant::now()));
        self.focus.confirmed = false;
        self.focus.target = None;
        self.focus.epoch += 1;
        self.focus.phase = Phase::Release;
        self.focus.since = Some(Instant::now());
        self.send_input(Input::BeginFocus {
            generation: self.focus.epoch,
        })
    }
    pub(super) fn layer(&mut self, role: Role, passive: bool) -> Result<()> {
        let Some(base) = self.focus.base().cloned() else {
            return Ok(());
        };
        if let Some(window) = self.window_for(role) {
            self.request_focus(Scene {
                base,
                layer: Some(Layer {
                    role,
                    window,
                    passive,
                }),
            })
        } else {
            self.wait_for(role, role.task(), passive)
        }
    }
    pub(super) fn resume(&mut self) -> Result<()> {
        if let Some(base) = self.focus.base().cloned() {
            if self.known_task(&base.task) {
                return self.go(&base.task);
            }
        }
        self.go("home")
    }
    pub(super) fn toggle(&mut self, role: Role) -> Result<()> {
        if self.focus.active().is_some_and(|t| t.role == Some(role)) {
            return self.resume();
        }
        if role == Role::Shell {
            self.pages.shelf = 0;
            self.pages.detail = None;
        }
        self.layer(role, false)
    }
    fn request_focus(&mut self, scene: Scene) -> Result<()> {
        self.trace("request");
        self.waiting = None;
        let generation = self.focus.request(scene);
        self.send_input(Input::BeginFocus { generation })
    }
    pub(super) fn ready_window(&mut self) -> Result<()> {
        if self.waiting.is_none()
            && self.deferred_toast.is_some()
            && self.focus.confirmed
            && self.focus.overlay.is_none()
        {
            if let Some(w) = self.window_for(Role::Shell) {
                self.ui.emit(
                    Role::Shell,
                    Event::Activation {
                        generation: self.focus.epoch,
                        active: false,
                        visible: true,
                        task: "shell".into(),
                    },
                );
                if let Some(cmd) = self.focus.banner(w, true) {
                    self.send_x(cmd)?;
                }
            }
        }
        let Some((role, id, passive, _)) = self.waiting.clone() else {
            return Ok(());
        };
        if self.window_for(role).is_none() {
            return Ok(());
        }
        if role.is_layer() {
            self.layer(role, passive)
        } else {
            self.go(&id)
        }
    }
    fn released(&mut self) -> Result<()> {
        self.trace("output-stopped");
        if let Some((role, _, _, _)) = self.waiting.clone() {
            self.ui
                .start(&self.paths.bin, role, &self.theme, &self.status)?;
            if role == Role::Home {
                self.library();
            }
            self.send_x(Display::Scan)?;
            return self.ready_window();
        }
        let Some(scene) = &self.focus.target else {
            return self.go("home");
        };
        if self
            .control
            .applied
            .as_ref()
            .is_some_and(|(task, id, _)| *task != scene.base.task || *id != scene.base.app_id)
            || self
                .control
                .applying
                .as_ref()
                .is_some_and(|(_, task, id, _)| {
                    *task != scene.base.task || *id != scene.base.app_id
                })
        {
            self.focus.phase = Phase::Restore;
            self.restore_performance()?;
            return Ok(());
        }
        self.map()
    }
    pub(super) fn map(&mut self) -> Result<()> {
        if let Some(next) = &self.focus.target {
            if self.focus.current.as_ref().is_some_and(|s| {
                s.base.task != next.base.task || s.owner().role != next.owner().role
            }) {
                self.leave_layouts()?;
            }
        }
        for cmd in self.focus.commands() {
            self.send_x(cmd)?;
        }
        Ok(())
    }
    pub(super) fn display(&mut self, msg: X) -> Result<()> {
        match msg {
            X::Windows(windows) => {
                let procs = windows
                    .iter()
                    .filter(|w| w.mapped && w.pid_verified)
                    .filter_map(|w| {
                        Some(wdeck_launcher::ProcessIdentity {
                            pid: w.pid,
                            start_ticks: w.start_time?,
                        })
                    })
                    .collect();
                self.tasks.windows = windows;
                let _ = self.run.requests.try_send(run::Start::Windows(procs));
                self.ready_window()?;
                self.find_launch()?;
                if self.focus.confirmed {
                    if let Some(s) = &self.focus.current {
                        let missing = !self
                            .tasks
                            .windows
                            .iter()
                            .any(|w| w.mapped && w.window == s.base.window);
                        let conflicted = s.base.role.is_none()
                            && !s.base.task.starts_with("window:")
                            && self
                                .tasks
                                .windows
                                .iter()
                                .find(|w| w.window == s.base.window)
                                .is_some_and(|w| self.tasks.owner(w) != Some(s.base.task.as_str()));
                        if conflicted {
                            return self.go("home");
                        }
                        if missing && self.waiting.is_none() {
                            if s.base.role.is_some() {
                                // A UI process death is handled by its private pipe.
                                if let Some((role, epoch)) =
                                    s.base.role.and_then(|r| Some((r, self.ui.epoch(r)?)))
                                {
                                    self.lost(role, epoch)?;
                                }
                            } else if self.known_task(&s.base.task) {
                                self.resume()?;
                            } else {
                                self.go("home")?;
                            }
                        }
                    }
                }
                self.cards();
            }
            X::Focused { generation, window } => {
                if let Some(show) = self.focus.ack_banner(generation, window) {
                    if show {
                        if let Some(t) = self.deferred_toast.take() {
                            self.publish_toast(t)?;
                        } else {
                            self.hide_toast()?;
                        }
                    }
                    return Ok(());
                }
                if let Some(w) = self.focus.ack_window(generation, window) {
                    self.trace("compositor");
                    let target = if w.role.is_some() {
                        ReceiverTarget::Ui { window }
                    } else {
                        ReceiverTarget::Game { window }
                    };
                    let id = self.tasks.install(&w.task);
                    let preset = self
                        .layouts
                        .preset(&self.db, id)
                        .unwrap_or_else(|_| Preset::desktop());
                    self.send_input(Input::ConfirmFocus {
                        generation: self.focus.epoch,
                        target,
                        preset,
                    })?;
                }
            }
            X::Failed {
                generation,
                message,
            } if generation == self.focus.compositor => {
                eprintln!("wDeck focus failed: {message}");
                let time = Instant::now();
                self.monitor
                    .recently_failed
                    .retain(|t| t.elapsed() < Duration::from_secs(15));
                self.monitor.recently_failed.push_back(time);
                ensure!(
                    self.monitor.recently_failed.len() < 6,
                    "compositor failed to acknowledge Home"
                );
                self.go("home")?;
            }
            X::ExternalFocus { window } if self.focus.confirmed => {
                let Some(scene) = self.focus.current.clone() else {
                    return Ok(());
                };
                // External focus is untrusted until our own fresh observation and
                // a second compositor acknowledgement agree on the new owner.
                if scene.layer.is_none() && scene.base.role.is_none() {
                    if let Some(w) = self
                        .tasks
                        .windows
                        .iter()
                        .find(|w| Some(w.window) == window && w.mapped && !w.overlay)
                    {
                        if self.tasks.owner(w) == Some(&scene.base.task) {
                            let mut t = scene.base.clone();
                            t.window = w.window;
                            if w.app_id != 0 {
                                t.app_id = w.app_id;
                            }
                            self.tasks.selected.insert(t.task.clone(), w.window);
                            return self.request_focus(Scene {
                                base: t,
                                layer: None,
                            });
                        }
                    }
                }
                self.request_focus(scene)?;
            }
            X::Shortcut(action) if self.focus.confirmed => self.shortcut(action)?,
            X::Shortcut(action) => {
                // X11 can report the new focus just before the output thread
                // acknowledges it. Carry one global gesture over this gap.
                self.monitor.pending_shortcut = Some((self.focus.epoch, action, Instant::now()));
            }
            X::Error(message) => {
                if self.monitor.errors.insert("x11") {
                    eprintln!("X11: {message}");
                }
            }
            _ => {}
        }
        Ok(())
    }
    fn previous(&mut self) -> Result<()> {
        let key = self.focus.last(|k| self.known_task(k));
        self.go(&key)
    }
    fn shortcut(&mut self, action: Shortcut) -> Result<()> {
        match action {
            Shortcut::Quick => self.toggle(Role::Shell),
            Shortcut::Switcher => self.home_shortcut(),
            Shortcut::Home => self.go("home"),
            Shortcut::Previous => self.previous(),
        }
    }
    pub(super) fn home_shortcut(&mut self) -> Result<()> {
        if let Some(n) = self
            .notice
            .clone()
            .filter(|n| n.visible_until > Instant::now())
        {
            return self.open_notice(&n.id, n.generation);
        }
        self.toggle(Role::Switcher)
    }
    pub(super) fn input(&mut self, ev: InputEvent) -> Result<()> {
        match ev {
            InputEvent::Stopped { generation }
                if generation == self.focus.epoch && self.focus.phase == Phase::Release =>
            {
                self.released()?
            }
            InputEvent::FocusReady { generation } => {
                if let Some(s) = self.focus.commit(generation) {
                    self.activated(s)?;
                }
            }
            InputEvent::QuickAccess { generation }
                if generation == self.focus.epoch && self.focus.confirmed =>
            {
                self.toggle(Role::Shell)?
            }
            InputEvent::Home { generation, action }
                if generation == self.focus.epoch && self.focus.confirmed =>
            {
                match action {
                    HomeAction::ToggleSwitcher => self.toggle(Role::Switcher)?,
                    HomeAction::ShowHome => self.go("home")?,
                    HomeAction::PreviousTask => self.previous()?,
                    HomeAction::OpenNotice { id, generation } => {
                        self.open_notice(&id, generation)?
                    }
                }
            }
            InputEvent::Navigate {
                generation,
                action,
                pressed: true,
            } if generation == self.focus.epoch => {
                use Navigation::*;
                if let Some(role) = self.focus.active().and_then(|a| a.role) {
                    let nav = match action {
                        Confirm => Nav::A,
                        Back => Nav::B,
                        Menu => Nav::Y,
                        Options => Nav::X,
                        Up => Nav::Up,
                        Down => Nav::Down,
                        Left => Nav::Left,
                        Right => Nav::Right,
                        PreviousTab => Nav::Lb,
                        NextTab => Nav::Rb,
                        Top => Nav::Lt,
                    };
                    self.trace("nav");
                    self.ui.emit(role, Event::Navigate(nav));
                }
            }
            InputEvent::BottomIdle
                if self.ui.alive(Role::Bottom)
                    && self.control.bottom_lit
                    && !self.control.bottom_requested =>
            {
                self.control.bottom_requested = self.workers.queue(Work::SleepBottom);
            }
            InputEvent::BottomWake { request } => {
                if !self.workers.queue(Work::WakeBottom { request }) {
                    self.send_input(Input::BottomBrightness {
                        request,
                        restored: false,
                    })?;
                }
            }
            InputEvent::Error { message } => {
                if self.monitor.errors.insert("input") {
                    eprintln!("Input: {message}");
                    self.inform("输入设备暂不可用，正在重新连接");
                }
            }
            InputEvent::OutputLost { generation } if generation == self.focus.epoch => {
                self.monitor
                    .recently_failed
                    .retain(|at| at.elapsed() < Duration::from_secs(10));
                self.monitor.recently_failed.push_back(Instant::now());
                ensure!(
                    self.monitor.recently_failed.len() <= 6,
                    "input repeatedly unavailable"
                );
                if self.monitor.recently_failed.len() >= 3 {
                    self.go("home")?;
                } else if let Some((role, id, passive, _)) = self.waiting.clone() {
                    self.wait_for(role, &id, passive)?;
                } else if let Some(s) = self
                    .focus
                    .target
                    .clone()
                    .or_else(|| self.focus.current.clone())
                {
                    self.request_focus(s)?;
                } else {
                    self.go("home")?;
                }
            }
            InputEvent::DeviceAdded(_)
            | InputEvent::DeviceRemoved { .. }
            | InputEvent::PhysicalAxis { .. }
            | InputEvent::PhysicalButton { .. } => {
                if let InputEvent::DeviceAdded(d) = &ev {
                    eprintln!(
                        "wDeck input attached ({} buttons, {} axes)",
                        d.buttons.len(),
                        d.axes.len()
                    );
                }
                let effect = self.layouts.event(&self.db, &ev)?;
                self.layout_result(effect)?;
            }
            _ => {}
        }
        Ok(())
    }
    fn activated(&mut self, s: Scene) -> Result<()> {
        self.trace("active");
        let owner = s.owner();
        let generation = self.focus.epoch;
        if s.base.role.is_none() {
            self.tasks
                .selected
                .insert(s.base.task.clone(), s.base.window);
        }
        if !self.monitor.ready && owner.role == Some(Role::Home) {
            self.monitor.ready = true;
            self.checkpoint()?;
            eprintln!("wDeck ready");
            if self.managed && std::path::Path::new("/usr/bin/armada-run-bottom").is_file() {
                self.start_bottom();
            }
        }
        if !s.layer.as_ref().is_some_and(|l| l.passive) {
            self.notice = None;
            self.ui.emit(Role::Shell, Event::Toast(None));
            self.send_input(Input::SetNotice(None))?;
        }
        if self.remove_after.contains(&Role::Files) && s.base.role != Some(Role::Files) {
            self.ui.remove(Role::Files);
            self.remove_after.remove(&Role::Files);
            self.last_scene.remove(&Role::Files);
        }
        for role in [
            Role::Home,
            Role::Files,
            Role::Import,
            Role::Shell,
            Role::Switcher,
            Role::Bottom,
        ] {
            if self.ui.window(role).is_none() {
                continue;
            }
            let active = Some(role) == owner.role || role == Role::Bottom;
            let task = if Some(role) == s.base.role {
                s.base.task.clone()
            } else {
                self.last_scene
                    .get(&role)
                    .map(|p| p.1.clone())
                    .unwrap_or_else(|| role.task().into())
            };
            self.last_scene.insert(role, (active, task.clone()));
            self.ui.emit(
                role,
                Event::Activation {
                    generation,
                    active,
                    visible: active || Some(role) == s.base.role,
                    task,
                },
            );
        }
        self.send_input(Input::BottomContacts {
            generation,
            sequence: generation.saturating_mul(1 << 24),
            count: 0,
        })?;
        if s.layer.as_ref().is_some_and(|l| l.passive) {
            if let Some(t) = self.deferred_toast.take() {
                self.publish_toast(t)?;
            }
        } else {
            self.deferred_toast = None;
        }
        match owner.role {
            Some(Role::Home) => {
                self.replay(Role::Home);
            }
            Some(Role::Import) => {
                self.refresh_import()?;
                self.replay(Role::Import);
            }
            Some(Role::Files) => {
                if let Some((pick, path)) = self.pending_files.take() {
                    self.ui.emit(
                        Role::Files,
                        if let Some(purpose) = pick {
                            Event::Pick { purpose, path }
                        } else {
                            Event::OpenPath(path)
                        },
                    );
                }
            }
            Some(Role::Shell) => {
                self.open_shelf()?;
                if std::mem::take(&mut self.control.power_menu) {
                    self.open(Role::Shell, Route::Power)?;
                }
            }
            Some(Role::Switcher) => self.cards(),
            None => self.mark_played(&owner.task)?,
            _ => {}
        }
        self.update_performance()?;
        if let Some((epoch, close)) = self.control.close_after_focus.take() {
            if epoch == generation && self.focus.epoch == generation {
                self.send_x(close)?;
            }
        }
        if let Some((epoch, action, at)) = self.monitor.pending_shortcut.take() {
            if epoch == generation
                && self.focus.epoch == generation
                && at.elapsed() < Duration::from_millis(700)
            {
                self.shortcut(action)?;
            }
        }
        Ok(())
    }
    fn start_bottom(&mut self) {
        if self.control.bottom_disabled {
            return;
        }
        if self
            .ui
            .start(&self.paths.bin, Role::Bottom, &self.theme, &self.status)
            .is_err()
        {
            self.control.bottom_disabled = true;
            eprintln!("wDeck: secondary screen unavailable");
        }
    }
    pub(super) fn lost(&mut self, role: Role, epoch: u64) -> Result<()> {
        if !self.ui.lost(role, epoch) {
            return Ok(());
        }
        eprintln!("wDeck: lost {role:?} UI");
        self.last_scene.remove(&role);
        if role == Role::Bottom {
            self.send_input(Input::SetBottomState(wdeck_input::BottomState::Suspended))?;
            self.workers.queue(Work::WakeBottom { request: 0 });
            self.start_bottom();
            if self.focus.confirmed {
                self.resume()?;
            }
            return Ok(());
        }
        let waiting = self
            .waiting
            .as_ref()
            .filter(|p| p.0 == role)
            .map(|x| x.1.clone());
        let mut replace = None;
        for s in [&self.focus.target, &self.focus.current]
            .into_iter()
            .flatten()
        {
            if s.base.role == Some(role) {
                replace = Some(s.base.task.clone());
                break;
            }
        }
        if self.focus.overlay.as_ref().is_some_and(|l| l.role == role) {
            self.focus.overlay = None;
        }
        if role.is_layer() {
            if role == Role::Shell {
                self.deferred_toast = None;
                self.notice = None;
                self.send_input(Input::SetNotice(None))?;
            }
            if waiting.is_some()
                || self
                    .focus
                    .current
                    .as_ref()
                    .is_some_and(|s| s.layer.as_ref().is_some_and(|l| l.role == role))
                || self
                    .focus
                    .target
                    .as_ref()
                    .is_some_and(|s| s.layer.as_ref().is_some_and(|l| l.role == role))
            {
                self.resume()?;
            }
        } else if let Some(task) = waiting.or(replace) {
            self.go(&task)?;
        } else if role == Role::Home {
            self.ui
                .start(&self.paths.bin, role, &self.theme, &self.status)?;
            self.library();
        }
        Ok(())
    }
}
