//! Read-only evidence of the last game route. A sidebar gets its own input
//! lease; inspecting this snapshot can never create or restore a lease.
use super::*;
use crate::tasks::WindowIdentity;

use wdeck_input::{OutputMode, PadState};

impl Route {
    pub(crate) fn quick_edge(&mut self, fn_held: bool) {
        // A modifier snapshot is not a backend suspension receipt.
        if self.active {
            return;
        }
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
        self.active = state.forwarding();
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
    Keyboard,
    Mouse,
    Waiting,
    Paused,
    LayoutUnavailable,
    Ready,
    Release,
    Pending,
    Preview,
}

impl Status {
    fn note(self) -> Option<&'static str> {
        Some(match self {
            Self::Unconfirmed => "窗口未确认",
            Self::Chassis => "机身按键服务不可用",
            Self::Offline => "手柄未连接",
            Self::Keyboard => "屏幕键盘接管中",
            Self::Waiting => "独立手柄未就绪",
            Self::Paused => "游戏已暂停",
            Self::LayoutUnavailable => "Xbox 输入已暂停",
            Self::Release => "请松开按键，让摇杆回中",
            Self::FunctionLayer => "Fn 层已按住",
            Self::Mouse | Self::Ready | Self::Pending | Self::Preview => return None,
        })
    }
}

#[derive(Default)]
pub(crate) struct History {
    snapshot: Option<(Subject, Option<LayoutSource>, Status)>,
    shown: Option<Status>,
    layout: Option<(OutputMode, LayoutSource)>,
}

impl History {
    pub(crate) fn invalidate(&mut self) {
        self.snapshot = None;
    }

    fn read(&self, subject: Subject) -> Option<Status> {
        self.snapshot
            .filter(|(key, source, _)| {
                *key == subject && self.layout == source.map(|s| (OutputMode::MappedXbox, s))
            })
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
        self.monitor.input_history.snapshot = self.input_subject(target).and_then(|subject| {
            let route = &self.monitor.route;
            if matches!(route.focus, Some(Preparation::LayoutUnavailable(epoch)) if epoch == self.focus.epoch) {
                return Some((subject, None, Status::LayoutUnavailable));
            }
            let source = route.source(self.focus.epoch)?;
            let status = if subject.run.is_none() || subject.run != route.desired {
                Status::Pending
            } else {
                match route.last {
                    Some(PadState::Forwarding) => Status::Ready,
                    Some(PadState::WaitingRelease) => Status::Release,
                    Some(PadState::FunctionLayer | PadState::MappedFunctionLayer) => {
                        Status::FunctionLayer
                    }
                    Some(PadState::Neutral) | None => Status::Pending,
                }
            };
            Some((subject, Some(source), status))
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
        let history = &self.monitor.input_history;
        let mode = history.layout.map(|(mode, _)| mode);
        Some(if self.pause.paused(&target.task) {
            Status::Paused
        } else if self.control.keyboard.busy() {
            Status::Keyboard
        } else if mode == Some(OutputMode::KeyboardMouse) {
            Status::Mouse
        } else if !mode.is_some_and(OutputMode::private_gamepad) {
            history.read(subject).unwrap_or(Status::Pending)
        } else {
            match self.tasks.isolated_pad(target, &self.pause) {
                Err(Blocked::Missing) => Status::Waiting,
                Err(Blocked::Window) => Status::Unconfirmed,
                Err(Blocked::Paused) => Status::Paused,
                Ok(_) => history.read(subject).unwrap_or(Status::Pending),
            }
        })
    }

    pub(crate) fn game_input_note(
        &mut self,
        layout: Option<(OutputMode, LayoutSource)>,
    ) -> Option<&'static str> {
        self.monitor.input_history.layout = layout;
        let state = self.game_input_status();
        self.monitor.input_history.shown = state;
        state.and_then(Status::note)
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
        route.quick_edge(true);
        assert!(route.active);
        assert_eq!(route.last, Some(PadState::Forwarding));
        assert!(route.receipt(request, PadState::MappedFunctionLayer));
        route.quick_edge(true);
        assert_eq!(route.last, Some(PadState::MappedFunctionLayer));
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
            snapshot: Some((subject, Some(LayoutSource::Installation), Status::Ready)),
            layout: Some((OutputMode::MappedXbox, LayoutSource::Installation)),
            ..Default::default()
        };
        assert_eq!(history.read(subject), Some(Status::Ready));
        history.layout = Some((
            OutputMode::MappedXbox,
            LayoutSource::Manual(wdeck_layouts::BuiltinLayout::Xbox),
        ));
        assert_eq!(history.read(subject), None);
        history.layout = Some((OutputMode::MappedXbox, LayoutSource::Installation));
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
