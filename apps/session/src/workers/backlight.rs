//! Single owner for the bottom panel's transient brightness override.
//! All nonzero levels belong to the user. Never replace another writer's value.
use std::{
    fs,
    path::{Path, PathBuf},
};
use wdeck_device::{Backlight, Device};

/// The lease and the settings panel live on independent workers. Serialize
/// each complete compare/write/readback transaction for this physical panel.
pub(super) fn transaction() -> std::sync::MutexGuard<'static, ()> {
    static GATE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    GATE.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
pub(super) fn main_transaction() -> std::sync::MutexGuard<'static, ()> {
    static GATE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    GATE.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
pub(super) trait Panel {
    fn read(&self) -> Option<Backlight>;
    fn write(&self, expected: u32, level: u32) -> Option<Backlight>;
}

pub(super) struct MainPanel(pub Device);
impl Panel for MainPanel {
    fn read(&self) -> Option<Backlight> {
        self.0.main_backlight()
    }
    fn write(&self, expected: u32, level: u32) -> Option<Backlight> {
        self.0.set_main_backlight(expected, level).ok()
    }
}

impl Panel for Device {
    fn read(&self) -> Option<Backlight> {
        self.bottom_backlight()
    }
    fn write(&self, expected: u32, level: u32) -> Option<Backlight> {
        self.set_bottom_backlight(expected, level).ok()
    }
}

fn lit(light: &Backlight) -> bool {
    light.requested != 0 && light.actual != 0
}

pub(super) struct Lease<P> {
    panel: P,
    journal: PathBuf,
    prior: Option<u32>,
}

impl<P: Panel> Lease<P> {
    pub(super) fn owns_override(&self) -> bool {
        self.prior.is_some()
    }
    pub(super) fn open(panel: P, runtime: &Path) -> Self {
        Self::with_journal(panel, runtime.join("bottom.json"))
    }
    pub(super) fn with_journal(panel: P, journal: PathBuf) -> Self {
        let prior = fs::read_to_string(&journal)
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .filter(|&v| v > 0);
        Self {
            panel,
            journal,
            prior,
        }
    }
    /// Only report a usable surface on a verified, positive readback. A
    /// failed write can still have changed hardware before its readback.
    pub(super) fn restore(&mut self) -> bool {
        let Some(mut level) = self.panel.read() else {
            return false;
        };
        if level.requested == 0 {
            let Some(old) = self.prior else { return false };
            if level.write_blocked || level.max == 0 {
                return false;
            }
            let Some(after) = self
                .panel
                .write(0, old.min(level.max))
                .or_else(|| self.panel.read())
            else {
                return false;
            };
            level = after;
        }
        if !lit(&level) {
            return false;
        }
        if self.prior.take().is_some() {
            let _ = fs::remove_file(&self.journal);
        }
        true
    }

    /// True also covers an unknown or transitional level. In this state
    /// a tap can only ask for a fresh readback or wake the panel.
    pub(super) fn dimmed(&mut self) -> bool {
        let Some(before) = self.panel.read() else {
            return true;
        };
        if !lit(&before) || before.write_blocked {
            return !lit(&before);
        }
        let tmp = self.journal.with_extension("tmp");
        if fs::write(&tmp, before.requested.to_string())
            .and_then(|_| fs::rename(&tmp, &self.journal))
            .is_err()
        {
            return !self.panel.read().is_some_and(|v| lit(&v));
        }
        self.prior = Some(before.requested);
        if self
            .panel
            .write(before.requested, 0)
            .is_some_and(|level| level.actual == 0 && level.requested == 0)
        {
            return true;
        }
        !self.restore()
    }
}

impl Lease<MainPanel> {
    pub(super) fn panel_active(&self, plugged: bool) -> bool {
        self.panel.0.active()
            && crate::idle::playing() == Some(false)
            && self.panel.0.local_status().power.plugged == Some(plugged)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    struct Fake {
        value: RefCell<Backlight>,
        fail_after_write: Cell<bool>,
        reads_fail: Cell<bool>,
        writes: Cell<u32>,
    }
    impl Fake {
        fn new(requested: u32, actual: u32) -> Self {
            Self {
                value: RefCell::new(Backlight {
                    requested,
                    actual,
                    max: 4095,
                    percent: 0,
                    write_blocked: false,
                }),
                fail_after_write: Cell::new(false),
                reads_fail: Cell::new(false),
                writes: Cell::new(0),
            }
        }
    }
    impl Panel for Fake {
        fn read(&self) -> Option<Backlight> {
            (!self.reads_fail.get()).then(|| self.value.borrow().clone())
        }
        fn write(&self, expected: u32, value: u32) -> Option<Backlight> {
            assert_eq!(self.value.borrow().requested, expected);
            self.writes.set(self.writes.get() + 1);
            self.value.borrow_mut().requested = value;
            self.value.borrow_mut().actual = value;
            self.reads_fail.set(self.fail_after_write.get());
            self.read()
        }
    }

    #[test]
    fn main_and_bottom_have_independent_recovery_records() {
        let dir = tempfile::tempdir().unwrap();
        let mut bottom = Lease::open(Fake::new(800, 800), dir.path());
        let mut main =
            Lease::with_journal(Fake::new(1700, 1700), dir.path().join("main-idle.json"));
        assert!(bottom.dimmed());
        assert!(main.dimmed());
        assert_eq!(fs::read_to_string(&bottom.journal).unwrap(), "800");
        assert_eq!(fs::read_to_string(&main.journal).unwrap(), "1700");
        assert!(main.restore());
        assert_eq!(main.panel.read().unwrap().requested, 1700);
        assert!(bottom.journal.exists());
        assert!(bottom.restore());
        assert_eq!(bottom.panel.read().unwrap().requested, 800);
    }

    #[test]
    fn dim_cannot_interleave_with_user_readback_and_restores_the_last_setting() {
        use std::{
            sync::{mpsc, Arc, Mutex},
            thread,
            time::Duration,
        };
        #[derive(Clone)]
        struct Shared(Arc<Mutex<Fake>>);
        impl Panel for Shared {
            fn read(&self) -> Option<Backlight> {
                self.0.lock().unwrap().read()
            }
            fn write(&self, expected: u32, level: u32) -> Option<Backlight> {
                self.0.lock().unwrap().write(expected, level)
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let panel = Shared(Arc::new(Mutex::new(Fake::new(900, 900))));
        let reader = panel.clone();
        let settings = transaction();
        let (tx, rx) = mpsc::sync_channel(1);
        let (ready, started) = mpsc::sync_channel(1);
        let thread = thread::spawn(move || {
            let mut lease = Lease::open(reader, temp.path());
            ready.send(()).unwrap();
            let _guard = transaction();
            assert!(lease.dimmed());
            assert_eq!(lease.panel.read().unwrap().actual, 0);
            assert!(lease.restore());
            tx.send(lease.panel.read().unwrap().actual).unwrap();
        });
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        panel.write(900, 1200).unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(30)).is_err());
        assert_eq!(panel.read().unwrap().actual, 1200);
        drop(settings);
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), 1200);
        thread.join().unwrap();
    }
    #[test]
    fn failed_readback_after_zero_keeps_touch_blocked_and_recovery_durable() {
        let dir = tempfile::tempdir().unwrap();
        let mut control = Lease::open(Fake::new(900, 900), dir.path());
        control.panel.fail_after_write.set(true);
        assert!(control.dimmed());
        assert_eq!(control.panel.value.borrow().actual, 0);
        assert!(!control.restore());
        assert_eq!(fs::read_to_string(&control.journal).unwrap(), "900");
        let mut retry = Lease::open(Fake::new(0, 0), dir.path());
        assert!(retry.restore());
        assert_eq!(retry.panel.value.borrow().actual, 900);
        assert!(!retry.journal.exists());
    }

    #[test]
    fn a_lit_request_alone_does_not_reenable_touch_or_override_an_external_change() {
        let dir = tempfile::tempdir().unwrap();
        for (requested, actual) in [(400, 0), (0, 0), (0, 2)] {
            let mut control = Lease::open(Fake::new(requested, actual), dir.path());
            assert!(control.dimmed());
            assert!(!control.restore());
            assert_eq!(control.panel.writes.get(), 0);
        }
        let mut control = Lease::open(Fake::new(550, 550), dir.path());
        assert!(control.dimmed());
        control.panel.value.borrow_mut().requested = 300;
        assert!(!control.restore());
        assert!(control.journal.is_file());
        control.panel.value.borrow_mut().actual = 300;
        assert!(control.restore());
        assert!(!control.journal.exists());
        assert_eq!(control.panel.writes.get(), 1);
    }
    #[test]
    fn failed_wake_needs_positive_readback_even_if_the_write_succeeded() {
        let dir = tempfile::tempdir().unwrap();
        let mut control = Lease::open(Fake::new(900, 900), dir.path());
        assert!(control.dimmed());
        control.panel.fail_after_write.set(true);
        assert!(!control.restore());
        assert!(control.journal.exists());
        control.panel.reads_fail.set(false);
        assert!(control.restore());
        assert_eq!(control.panel.writes.get(), 2);
        assert!(!control.journal.exists());
    }
}
