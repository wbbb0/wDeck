//! Read-only evidence of the last game route. A sidebar gets its own input
//! lease; inspecting this snapshot can never create or restore a lease.
use super::*;
use crate::tasks::WindowIdentity;

use wdeck_input::{OutputMode, PadState};

impl Route {
    pub(crate) fn quick_edge(&mut self, fn_held: bool) {
        if self.desired.is_some() && fn_held {
            self.last = Some(PadState::FunctionLayer);
        } else if self.last == Some(PadState::FunctionLayer) {
            self.clear_evidence();
        }
    }

    pub(crate) fn clear_evidence(&mut self) {
        self.last = None;
    }

    pub(crate) fn receipt(&mut self, request: u64, state: PadState) -> bool {
        if !self.accepts(request, state.forwarding()) {
            return false;
        }
        if self.desired.is_some() {
            // A system shortcut neutralizes the output before opening Quick.
            // Its stop report has no evidence about the stick position.
            if state != PadState::Neutral {
                self.last = Some(state);
            }
        }
        true
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Subject {
    install: Uuid,
    window: WindowIdentity,
    run: Option<Uuid>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Status {
    Unconfirmed,
    Offline,
    Chassis,
    FunctionLayer,
    MappedFunctionLayer,
    Mapped,
    Keyboard,
    Mouse,
    Waiting,
    Blocked,
    Paused,
    Ready,
    Release,
    Pending,
    Preview,
}

impl Status {
    fn field(self) -> Field {
        let (value, hint) = match self {
            Self::Unconfirmed => ("窗口未确认", "切回游戏主窗口后再试"),
            Self::Chassis => ("机身按键服务不可用", "保存进度后重新进入 wDeck"),
            Self::FunctionLayer => ("Fn 层接管", "松开 Fn 和其他按键，再让摇杆回中"),
            Self::MappedFunctionLayer => ("混合布局 · Fn 层", "此实例仍接收 Fn 层的映射"),
            Self::Mapped => ("混合输出已就绪", "手柄与键鼠映射已接管"),
            Self::Offline => ("手柄未连接", "等待机身手柄重新连接"),
            Self::Keyboard => ("屏幕键盘接管", "返回游戏后按 B 收起键盘"),
            Self::Mouse => ("键鼠布局", "需要原生手柄时请切换到 Xbox 布局"),
            Self::Waiting => ("独立手柄未就绪", "请稍候或切换到键鼠布局"),
            Self::Blocked => ("其他游戏未隔离", "关闭未隔离的游戏或切换到键鼠布局"),
            Self::Paused => ("游戏已暂停", "返回游戏时自动恢复"),
            Self::Ready => ("Xbox 输出已就绪", "若无响应，请检查游戏内手柄设置"),
            Self::Release => ("等待回中", "松开按键和扳机，让两根摇杆回中"),
            Self::Pending => ("等待游戏接管", "返回游戏后再检查输入状态"),
            Self::Preview => ("预览模式", "掌机会话中可查看游戏输入"),
        };
        Field::new("game.input", "游戏输入")
            .value(value)
            .note(hint)
            .readonly()
    }
}

#[derive(Default)]
pub(crate) struct History {
    snapshot: Option<(Subject, Option<OutputMode>, Status)>,
    shown: Option<Status>,
    layout: Option<OutputMode>,
}

impl History {
    pub(crate) fn invalidate(&mut self) {
        self.snapshot = None;
    }

    fn read(&self, subject: Subject) -> Option<Status> {
        self.snapshot
            .filter(|(key, mode, _)| *key == subject && *mode == self.layout)
            .map(|(_, _, state)| state)
    }
}

impl Core {
    fn input_subject(&self, target: &focus::Target) -> Option<Subject> {
        let install = Uuid::try_parse(&target.task).ok()?;
        if !scene::owns_target(&self.ui, &self.tasks, target, &self.tasks.windows) {
            return None;
        }
        let window = self
            .tasks
            .windows
            .iter()
            .find(|w| w.window == target.window)?;
        Some(Subject {
            install,
            window: window.into(),
            run: self.tasks.pads.get(&target.task).map(|b| b.run),
        })
    }

    pub(crate) fn remember_game_input(&mut self) {
        let Some(target) = self.focus.game_target(self.focus.epoch) else {
            return;
        };
        self.monitor.input_history.snapshot = self.input_subject(target).map(|subject| {
            let route = &self.monitor.route;
            let mode = if self.monitor.mapped_xbox_epoch == Some(self.focus.epoch) {
                Some(OutputMode::MappedXbox)
            } else if self.monitor.native_epoch == Some(self.focus.epoch) {
                Some(OutputMode::Native)
            } else {
                Some(OutputMode::KeyboardMouse)
            };
            let status = if self.monitor.native_epoch != Some(self.focus.epoch) {
                Status::Mouse
            } else if subject.run.is_none() || subject.run != route.desired {
                Status::Pending
            } else {
                match route.last {
                    Some(PadState::Forwarding) if mode == Some(OutputMode::MappedXbox) => {
                        Status::Mapped
                    }
                    Some(PadState::Forwarding) => Status::Ready,
                    Some(PadState::MappedFunctionLayer) => Status::MappedFunctionLayer,
                    Some(PadState::WaitingRelease) => Status::Release,
                    Some(PadState::FunctionLayer) => Status::FunctionLayer,
                    Some(PadState::Neutral) | None => Status::Pending,
                }
            };
            (subject, mode, status)
        });
    }

    fn game_input_status(&self) -> Option<Status> {
        let target = self.focus.base()?;
        self.tasks.install(&target.task)?;
        if !self.managed {
            return Some(Status::Preview);
        }
        if self.monitor.power_failed {
            return Some(Status::Chassis);
        }
        if !self.monitor.controls_ready() {
            return Some(Status::Offline);
        }
        let Some(subject) = self.input_subject(target) else {
            return Some(Status::Unconfirmed);
        };
        let before = self.monitor.input_history.read(subject);
        Some(if self.pause.paused(&target.task) {
            Status::Paused
        } else if self.control.keyboard.busy() {
            Status::Keyboard
        } else if self.monitor.input_history.layout == Some(OutputMode::KeyboardMouse) {
            Status::Mouse
        } else if !self
            .monitor
            .input_history
            .layout
            .is_some_and(OutputMode::private_gamepad)
            || before == Some(Status::Mouse)
        {
            Status::Pending
        } else {
            match self
                .tasks
                .isolated_pad(target, &self.pause, &self.pending_launch)
            {
                Err(Blocked::Missing) => Status::Waiting,
                Err(Blocked::Other(_)) => Status::Blocked,
                Err(Blocked::Window) => Status::Unconfirmed,
                Err(Blocked::Paused) => Status::Paused,
                Ok(_) => before.unwrap_or(Status::Pending),
            }
        })
    }

    pub(crate) fn game_input_field(&mut self, mode: Option<OutputMode>) -> Option<Field> {
        self.monitor.input_history.layout = mode;
        let state = self.game_input_status();
        self.monitor.input_history.shown = state;
        state.map(|state| {
            let mut field = state.field();
            if matches!(
                state,
                Status::Ready
                    | Status::Release
                    | Status::FunctionLayer
                    | Status::Mapped
                    | Status::MappedFunctionLayer
            ) {
                field.label = "接管前输入".into();
            }
            field
        })
    }

    pub(crate) fn refresh_game_input(&mut self) -> Result<()> {
        if self.pages.showing_game_input()
            && !self.monitor.motion.closing(self.focus.epoch)
            && self.focus.valid(self.focus.epoch, Role::Shell)
            && self.monitor.input_history.shown != self.game_input_status()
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
    fn quick_access_neutral_does_not_replace_last_evidence_or_authorize_an_old_run() {
        let mut route = Route::default();
        let request = route.change(Some(Uuid::new_v4())).unwrap();
        assert!(route.receipt(request, PadState::Neutral));
        assert_eq!(route.last, None);
        assert!(route.receipt(request, PadState::WaitingRelease));
        assert_eq!(route.last, Some(PadState::WaitingRelease));
        assert!(route.receipt(request, PadState::Forwarding));
        assert!(route.receipt(request, PadState::Neutral));
        assert_eq!(route.last, Some(PadState::Forwarding));
        route.quick_edge(true);
        assert_eq!(route.last, Some(PadState::FunctionLayer));
        route.quick_edge(false);
        assert_eq!(route.last, None);
        assert!(route.receipt(request, PadState::FunctionLayer));
        assert!(route.receipt(request, PadState::Neutral));
        assert_eq!(route.last, Some(PadState::FunctionLayer));
        route.change(Some(Uuid::new_v4()));
        assert!(!route.receipt(request, PadState::Forwarding));
        assert_eq!(route.last, None);
    }

    #[test]
    fn previous_window_process_and_launch_are_required_even_when_the_id_is_reused() {
        let subject = Subject {
            install: Uuid::new_v4(),
            window: WindowIdentity {
                window: 9,
                pid: 10,
                start_time: Some(11),
            },
            run: Some(Uuid::new_v4()),
        };
        let mut history = History {
            snapshot: Some((subject, None, Status::Ready)),
            ..Default::default()
        };
        assert_eq!(history.read(subject), Some(Status::Ready));
        assert_eq!(
            history.read(Subject {
                run: Some(Uuid::new_v4()),
                ..subject
            }),
            None
        );
        let mut next = subject;
        next.window.start_time = Some(12);
        assert_eq!(history.read(next), None);
        history.invalidate();
        assert_eq!(history.read(subject), None);
    }
}
