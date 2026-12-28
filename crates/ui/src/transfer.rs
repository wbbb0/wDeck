//! The import progress sheet owns input locally. Keep at most one replacement
//! page while it is open, then apply that page before returning input.
use super::{hints, uri::bytes, Action, Context, Deck, Runtime, Surface, TransferView};
use slint::{ComponentHandle, Timer, TimerMode};
use std::time::Duration;
use wdeck_protocol::{Command, Event, ImportDownload, ImportHeader, ImportReread, Nav, Page, Role};

#[derive(Default)]
pub(super) struct State {
    header: Option<ImportHeader>,
    deferred: Option<Option<Box<Page>>>,
    stale: Timer,
}

fn duration(seconds: u64) -> String {
    match seconds {
        0..60 => format!("{seconds} 秒"),
        60..3600 => format!("{} 分 {} 秒", seconds / 60, seconds % 60),
        _ => format!("{} 小时 {} 分", seconds / 3600, seconds / 60 % 60),
    }
}

fn view(header: &ImportHeader) -> TransferView {
    let known = header
        .done
        .zip(header.total)
        .filter(|&(n, total)| n <= total);
    let remaining = known.map(|(n, total)| total - n);
    let speed = header
        .speed
        .filter(|&speed| speed > 0 && remaining != Some(0));
    let ratio = known.filter(|&(_, total)| total > 0);
    let size = |n: Option<u64>| n.map(bytes).unwrap_or_else(|| "—".into()).into();
    let (mut reused, mut fetched, mut note) = (None, None, "");
    let mut pending = None;
    match header.download {
        Some(ImportDownload::Active {
            retained,
            downloaded,
            restarted,
        }) => {
            if retained != 0 {
                reused = Some(retained);
                fetched = Some(downloaded);
            }
            note = match restarted {
                Some(ImportReread::NoCheckpoint) => "缺少续传记录，需重新读取",
                Some(ImportReread::Source) => "来源已变化，需重新读取变更的文件",
                Some(ImportReread::Local) => "暂存校验失败，需重新读取受影响的文件",
                Some(ImportReread::Unverified) => "无法核对文件版本，需重新读取",
                None => "",
            };
        }
        Some(ImportDownload::PendingCheck { durable }) => {
            pending = Some(durable);
            note = "重试时会先核对暂存文件";
        }
        None => {}
    }
    TransferView {
        visible: true,
        pending_check: pending.is_some(),
        reused: reused.map(bytes).unwrap_or_default().into(),
        fetched: fetched.map(bytes).unwrap_or_default().into(),
        note: note.into(),
        details: header.details,
        step: header.step.min(3) as i32,
        phase: header.phase.as_str().into(),
        percent: ratio
            .map(|(n, total)| format!("{}%", u128::from(n) * 100 / u128::from(total)))
            .unwrap_or_default()
            .into(),
        fraction: ratio.map_or(0., |(n, total)| n as f32 / total as f32),
        done: size(pending.or(header.done)),
        total: size(header.total),
        remaining: size(remaining),
        speed: speed
            .map(|n| format!("{}/s", bytes(n)))
            .unwrap_or_else(|| "—".into())
            .into(),
        eta: remaining
            .zip(speed)
            .map(|(left, speed)| duration(left.div_ceil(speed)))
            .unwrap_or_else(|| "—".into())
            .into(),
    }
}

impl State {
    pub(super) fn show(&mut self, w: &Deck, header: Option<&ImportHeader>) {
        if self.header.as_ref() == header {
            return;
        }
        self.stale.stop();
        self.header = header.cloned();
        let Some(header) = header else {
            w.set_transfer(Default::default());
            return;
        };
        let data = view(header);
        if data.speed != "—" {
            let weak = w.as_weak();
            // No periodic redraw. A stalled transfer loses its stale estimate once.
            self.stale
                .start(TimerMode::SingleShot, Duration::from_secs(5), move || {
                    if let Some(w) = weak.upgrade() {
                        let mut current = w.get_transfer();
                        current.speed = "—".into();
                        current.eta = "—".into();
                        w.set_transfer(current);
                    }
                });
        }
        w.set_transfer(data);
    }

    fn matches(&self, next: &ImportHeader) -> bool {
        self.header
            .as_ref()
            .is_some_and(|old| old.task == next.task)
    }
}

impl Context {
    pub(super) fn inspect_transfer(&mut self) -> bool {
        if self.role != Role::Import
            || self.local.is_some()
            || self.edit.is_some()
            || self.remote_suspended()
            || !self.remote.as_ref().is_some_and(|panel| {
                !panel.page.dialog() && panel.page.import.as_ref().is_some_and(|p| p.details)
            })
        {
            return false;
        }
        self.cancel_scroll(Surface::Sheet);
        self.invalidate_dialog_press();
        self.w.set_progress_open(true);
        true
    }
}

impl Runtime {
    pub(super) fn transfer_event(&mut self, event: Action) -> Option<Action> {
        let c = &mut self.c;
        if let Action::Receive(Event::ImportProgress(header)) = event {
            if c.transfer.matches(&header) {
                c.transfer.show(&c.w, Some(&header));
                if let Some(next) = &mut c.transfer.deferred {
                    if let Some(page) = next {
                        page.import = Some(header);
                    }
                } else if let Some(panel) = &mut c.remote {
                    panel.page.import = Some(header);
                } else {
                    // The file picker keeps the suspended remote page in the Wizard.
                    self.app
                        .handle(c, Action::Receive(Event::ImportProgress(header)));
                }
            }
            return None;
        }
        if !c.w.get_progress_open() {
            return Some(event);
        }
        let dismiss = match &event {
            Action::Receive(Event::Activation { task, .. }) if *task != c.task => {
                c.w.set_progress_open(false);
                c.transfer.deferred = None;
                return Some(event);
            }
            Action::Receive(Event::Page(page)) => {
                if let Some(header) = page.as_ref().and_then(|p| p.import.as_ref()) {
                    if !c.transfer.matches(header) {
                        c.w.set_progress_open(false);
                        c.transfer.deferred = None;
                        return Some(event);
                    }
                    c.transfer.show(&c.w, Some(header));
                }
                if let Action::Receive(Event::Page(next)) = event {
                    c.transfer.deferred = Some(next);
                }
                return None;
            }
            Action::Receive(Event::Navigate(n)) | Action::Nav(n) => Some(*n),
            Action::Custom(s) => crate::input::navigation(s),
            Action::Footer(s, version) if *version == c.w.get_footer_context() => {
                crate::input::navigation(s)
            }
            Action::Receive(_) | Action::Render | Action::Resize | Action::WindowBlur => {
                return Some(event)
            }
            _ => None,
        };
        if c.active && !c.w.get_motion_busy() {
            match dismiss {
                Some(Nav::B) => {
                    c.w.set_progress_open(false);
                    c.invalidate_dialog_press();
                    if let Some(next) = c.transfer.deferred.take() {
                        c.set_page(next.map(|p| *p));
                    }
                    self.invalidate_footer_press();
                    self.render();
                }
                Some(Nav::Home) => c.send(Command::Home),
                _ => {}
            }
        }
        None
    }

    pub(super) fn render_transfer(&self) -> bool {
        let open = self.c.w.get_progress_open();
        if open {
            hints(&self.c.w, &[(Nav::B, "关闭")]);
        }
        open
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_discloses_only_verified_reuse_and_never_promises_a_resume() {
        let mut h = ImportHeader {
            done: Some(3072),
            ..Default::default()
        };
        for (n, reason, explain) in [
            (0, None, ""),
            (1024, Some(ImportReread::Local), "暂存校验失败"),
            (0, Some(ImportReread::Source), "来源已变化"),
            (0, Some(ImportReread::NoCheckpoint), "缺少续传记录"),
            (0, Some(ImportReread::Unverified), "无法核对文件版本"),
        ] {
            h.download = Some(ImportDownload::Active {
                retained: n,
                downloaded: 3072 - n,
                restarted: reason,
            });
            let v = view(&h);
            assert_eq!(v.reused.is_empty(), n == 0);
            assert_eq!(v.fetched.is_empty(), n == 0);
            if n > 0 {
                assert_eq!(v.reused, "1.0 KiB");
                assert_eq!(v.fetched, "2.0 KiB");
            }
            assert!(v.note.starts_with(explain));
            assert_eq!(v.note.is_empty(), reason.is_none());
            assert_eq!(v.remaining, "—");
        }
        h.done = None;
        h.total = Some(1024);
        h.download = Some(ImportDownload::PendingCheck { durable: 1024 });
        let v = view(&h);
        assert!(v.pending_check && v.reused.is_empty());
        assert_eq!(v.done, "1.0 KiB");
        assert_eq!(v.percent, "");
        assert_eq!(v.eta, "—");
    }

    #[test]
    fn transfer_does_not_guess_totals_or_overflow_at_large_sizes() {
        let mut p = ImportHeader {
            done: Some(1),
            details: true,
            ..Default::default()
        };
        assert_eq!(view(&p).percent, "");
        assert_eq!(view(&p).eta, "—");
        p.total = Some(41);
        p.speed = Some(3);
        let v = view(&p);
        assert_eq!(v.percent, "2%");
        assert_eq!(v.eta, "14 秒");
        p.done = Some(u64::MAX - 1);
        assert_eq!(view(&p).percent, "");
        assert_eq!(view(&p).remaining, "—");
        p.total = Some(u64::MAX);
        assert_eq!(view(&p).percent, "99%");
        p.done = p.total;
        assert_eq!(view(&p).speed, "—");
        assert_eq!(view(&p).eta, "—");
        assert_eq!(view(&p).percent, "100%");
    }
}
