//! Local-seat hardware actions. Event parsing, output, and login handoff are
//! intentionally separate. Never transport arbitrary keys through this pipe.
use super::*;
use std::{
    io::{BufRead, BufReader},
    path::Path,
    process::{Child, Command as Process, Stdio},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Button {
    VolumePress(bool, Duration),
    VolumeRepeat(Duration),
    VolumeStop,
    VolumeLost,
    Power,
    PowerDown(Option<Duration>),
    PowerUp,
    PowerMenu,
    PowerCancel,
    PowerReady,
    PowerLost,
    Lid,
    StockPower,
    Disconnected,
    RecoveryFailed,
}
impl Button {
    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "volume-stop" => Self::VolumeStop,
            "volume-lost" => Self::VolumeLost,
            "power-down" => Self::PowerDown(None),
            "power-up" => Self::PowerUp,
            "power-menu" => Self::PowerMenu,
            "power-cancel" => Self::PowerCancel,
            "power-ready" => Self::PowerReady,
            "power-lost" => Self::PowerLost,
            "lid-close" => Self::Lid,
            "stock-power" => Self::StockPower,
            _ => {
                let (action, micros) = s.split_once(' ')?;
                if micros.len() > 20 || !micros.bytes().all(|byte| byte.is_ascii_digit()) {
                    return None;
                }
                let at = Duration::from_micros(micros.parse().ok()?);
                match action {
                    "power-down" => Self::PowerDown(Some(at)),
                    "volume-up" => Self::VolumePress(true, at),
                    "volume-down" => Self::VolumePress(false, at),
                    "volume-repeat" => Self::VolumeRepeat(at),
                    _ => return None,
                }
            }
        })
    }
}

pub struct Chassis {
    stop: crossbeam_channel::Sender<()>,
    worker: Option<thread::JoinHandle<()>>,
}
impl Chassis {
    pub fn start(paths: &Paths, tx: Sender<Signal>) -> Result<Self> {
        let script = paths.platform.join("buttons.py");
        ensure!(script.is_file(), "missing hardware adapter");
        let (stop, shutdown) = crossbeam_channel::bounded(1);
        let worker = thread::Builder::new()
            .name("wdeck-chassis".into())
            .spawn(move || monitor(&script, &shutdown, &tx))?;
        Ok(Self {
            stop,
            worker: Some(worker),
        })
    }
}
impl Drop for Chassis {
    fn drop(&mut self) {
        let _ = self.stop.try_send(());
        if let Some(worker) = self.worker.take() {
            let deadline = Instant::now() + Duration::from_secs(4);
            while !worker.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(40));
            }
            if worker.is_finished() {
                let _ = worker.join();
            }
        }
    }
}

fn monitor(script: &Path, stop: &crossbeam_channel::Receiver<()>, tx: &Sender<Signal>) {
    if !recover(script) {
        let _ = tx.send(Signal::Chassis(Button::RecoveryFailed));
        return;
    }
    for attempt in 0..2 {
        let stopping = run_bridge(script, stop, tx);
        let restored = recover(script) || recover(script);
        if stopping {
            if !restored {
                eprintln!("wDeck: chassis power recovery pending");
            }
            return;
        }
        if !restored || attempt == 1 {
            let button = if restored {
                Button::Disconnected
            } else {
                Button::RecoveryFailed
            };
            let _ = tx.send(Signal::Chassis(button));
            return;
        }
        if stop.recv_timeout(Duration::from_millis(300)).is_ok() {
            return;
        }
    }
}

fn recover(script: &Path) -> bool {
    Process::new("/usr/bin/timeout")
        .args([
            "--foreground",
            "--kill-after=1s",
            "14s",
            "/usr/bin/python3",
            "-I",
            "-B",
        ])
        .arg(script)
        .arg("--recover-lease")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn run_bridge(script: &Path, stop: &crossbeam_channel::Receiver<()>, tx: &Sender<Signal>) -> bool {
    if stop.try_recv().is_ok() {
        return true;
    }
    let Ok(mut child) = Process::new("/usr/bin/python3")
        .args(["-I", "-B", "-u"])
        .arg(script)
        .args([
            "--parent-pid",
            &std::process::id().to_string(),
            "--power",
            "--volume",
            "--lease",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
    else {
        return false;
    };
    let Some(stdout) = child.stdout.take() else {
        finish(&mut child);
        return false;
    };
    let tx = tx.clone();
    let reader = thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Some(button) = Button::parse(&line) {
                if tx.send(Signal::Chassis(button)).is_err() {
                    return;
                }
            }
        }
        // A broken pipe retires the source even if the child is still
        // restoring the lease. An explicit power-lost is idempotent.
        let _ = tx.send(Signal::Chassis(Button::PowerLost));
    });
    let stopping = loop {
        if stop.recv_timeout(Duration::from_millis(70)).is_ok() {
            finish(&mut child);
            break true;
        }
        match child.try_wait() {
            Ok(Some(_)) => break false,
            Ok(None) if reader.is_finished() => {
                // A live child with a closed request pipe is not a wake path.
                finish(&mut child);
                break false;
            }
            Ok(None) => {}
            Err(_) => {
                finish(&mut child);
                break false;
            }
        }
    };
    let _ = reader.join();
    stopping
}

fn finish(child: &mut Child) {
    drop(child.stdin.take());
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if child.try_wait().is_ok_and(|status| status.is_some()) {
            return;
        }
        thread::sleep(Duration::from_millis(40));
    }
    let _ = child.kill();
    let _ = child.wait();
}

impl Core {
    pub(super) fn chassis(&mut self, button: Button) -> Result<()> {
        use crate::idle::PowerPress;
        match button {
            Button::PowerReady => self.control.idle.power_key = true,
            Button::PowerLost
            | Button::StockPower
            | Button::Disconnected
            | Button::RecoveryFailed => {
                self.control.audio.retire_steps();
                if std::mem::take(&mut self.control.idle.power_key) {
                    self.control.idle.reset();
                }
                self.control.idle.finish_power_press();
                if self.control.leaving.is_some() {
                    return Ok(());
                }
                match button {
                    Button::Disconnected => {
                        eprintln!("wDeck: chassis input bridge stopped");
                        self.inform("机身按键接管已停止，已恢复系统电源控制");
                    }
                    Button::StockPower => self.inform("电源控制由原厂服务处理"),
                    Button::RecoveryFailed => {
                        eprintln!("wDeck: stock power handler recovery pending");
                        self.inform("机身按键接管已停止，原厂电源服务恢复待确认");
                    }
                    _ => (),
                }
            }
            _ if self.control.leaving.is_some() => {
                self.control.audio.retire_steps();
                self.control.idle.finish_power_press();
            }
            Button::PowerDown(pressed_at) => {
                self.control.audio.stop_hold();
                // Classify before activity can wake the panel or cancel blanking.
                self.control.idle.power_down(Instant::now(), pressed_at);
                self.idle_activity();
            }
            Button::PowerUp => match self.control.idle.finish_power_press() {
                Some(PowerPress::Lit) => {
                    eprintln!("wDeck chassis power short=suspend-request");
                    self.sleep_request(false, None)?;
                }
                Some(PowerPress::WakeOnly) => {
                    eprintln!("wDeck chassis power short=wake-only");
                    self.idle_activity();
                }
                Some(PowerPress::SleepInProgress) | None => (),
            },
            Button::PowerCancel => {
                self.control.idle.finish_power_press();
            }
            Button::VolumeStop => self.control.audio.stop_hold(),
            Button::VolumeLost => self.control.audio.retire_steps(),
            Button::VolumeRepeat(at) => {
                if self.control.idle.input_blocked()
                    || self.control.idle.sleep_in_progress(Instant::now())
                {
                    self.control.audio.retire_steps();
                    return Ok(());
                }
                if idle::clock_time(libc::CLOCK_BOOTTIME)
                    .and_then(|now| now.checked_sub(at))
                    .is_none_or(|age| age >= Duration::from_millis(120))
                {
                    return Ok(());
                }
                let current = self
                    .control
                    .snapshot
                    .output_volume
                    .as_ref()
                    .map(|reading| &reading.target);
                if let Some((target, up, repeat)) = self.control.audio.repeat(current) {
                    self.idle_activity();
                    self.workers.queue(Work::VolumeStep {
                        target,
                        up,
                        permit: Some(repeat),
                    });
                }
            }
            Button::VolumePress(up, pressed_at) => {
                self.control.audio.stop_hold();
                let Some(seat) = self.monitor.seat.power_seat() else {
                    return Ok(());
                };
                if self.control.idle.volume_needs_wake(pressed_at)
                    || self.control.idle.sleep_in_progress(Instant::now())
                {
                    self.idle_activity();
                    return Ok(());
                }
                self.volume_step(up, Some(seat));
            }
            Button::Power | Button::PowerMenu => {
                if button == Button::PowerMenu
                    && !matches!(
                        self.control.idle.finish_power_press(),
                        Some(PowerPress::Lit | PowerPress::WakeOnly)
                    )
                {
                    return Ok(());
                }
                self.idle_activity();
                if self
                    .focus
                    .active()
                    .is_some_and(|s| s.role == Some(Role::Shell))
                {
                    self.open(Role::Shell, Route::Power)?;
                } else if self.focus.confirmed {
                    self.control.power_menu = true;
                    self.toggle(Role::Shell)?;
                }
            }
            Button::Lid => self.sleep_request(true, None)?,
        }
        Ok(())
    }

    pub(super) fn volume_step(&mut self, up: bool, physical: Option<scene::PowerSeat>) {
        self.idle_activity();
        if let Some(reading) = &self.control.snapshot.output_volume {
            let target = reading.target.clone();
            let permit =
                physical.map(|seat| self.control.audio.begin_hold(target.clone(), up, seat));
            if self.workers.queue(Work::VolumeStep { target, up, permit }) {
                self.control.audio.seal();
                return;
            }
            self.control.audio.stop_hold();
        }
        self.workers
            .queue(Work::Refresh(crate::workers::DeviceLane::Audio));
        self.inform("音量调节暂不可用");
    }

    pub(super) fn sleep_request(
        &mut self,
        lid: bool,
        menu: Option<pages::SleepDialog>,
    ) -> Result<()> {
        self.control.audio.retire_steps();
        let Some(seat) = self.monitor.seat.power_seat() else {
            return Ok(());
        };
        if lid && wdeck_launcher::gamescope_x86() {
            return Ok(());
        }
        if self.control.power_exit.is_some() {
            self.inform("正在准备关机或重启，暂时无法休眠");
            return Ok(());
        }
        if self.switching.exclusive() || self.run.steam_starting || self.updater.prevent_sleep() {
            self.inform("正在更新，暂时无法休眠");
            return Ok(());
        }
        ensure!(self.managed, "requires managed seat");
        if self.control.idle.explicit_sleep_pending(Instant::now())
            || self
                .control
                .suspended_at
                .is_some_and(|t| t.elapsed() < Duration::from_secs(2))
        {
            return Ok(());
        }
        if !self.control.idle.claim_explicit_sleep() {
            if menu.is_some() {
                self.inform("正在休眠");
            }
            return Ok(());
        }
        self.control.idle.reset();
        self.stop_layout_observation()?;
        self.control.idle.begin_explicit_sleep();
        if self.workers.queue(Work::Sleep { lid, menu, seat }) {
            self.control.suspended_at = Some(Instant::now());
        } else {
            self.control.idle.finish_explicit_sleep(false);
            self.inform("暂时无法休眠");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_arbitrary_key_actions() {
        assert_eq!(Button::parse("lid-close"), Some(Button::Lid));
        let at = Duration::from_micros(123);
        assert_eq!(
            Button::parse("volume-up 123"),
            Some(Button::VolumePress(true, at))
        );
        assert_eq!(
            Button::parse("volume-down 123"),
            Some(Button::VolumePress(false, at))
        );
        assert_eq!(
            Button::parse("volume-repeat 123"),
            Some(Button::VolumeRepeat(at))
        );
        assert_eq!(Button::parse("volume-stop"), Some(Button::VolumeStop));
        assert_eq!(Button::parse("volume-lost"), Some(Button::VolumeLost));
        assert_eq!(Button::parse("stock-power"), Some(Button::StockPower));
        assert_eq!(Button::parse("power-down"), Some(Button::PowerDown(None)));
        assert_eq!(
            Button::parse("power-down 1234567"),
            Some(Button::PowerDown(Some(Duration::from_micros(1_234_567))))
        );
        assert_eq!(Button::parse("power-up"), Some(Button::PowerUp));
        assert_eq!(Button::parse("power-cancel"), Some(Button::PowerCancel));
        assert_eq!(Button::parse("power-ready"), Some(Button::PowerReady));
        assert_eq!(Button::parse("power-lost"), Some(Button::PowerLost));
        for raw in [
            "KEY_A",
            "volume-up",
            "volume-down -1",
            "volume-repeat 11 22",
            "shutdown",
            "sleep",
            "suspend",
            "power-menu power-off",
            "power-down ",
            "power-down +12",
            "power-down -12",
            "power-down 12.5",
            "power-down 12 34",
            "power-down 18446744073709551616",
            "lid-close\n",
        ] {
            assert_eq!(Button::parse(raw), None);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn power_source_is_retired_before_the_child_finishes_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fixture.py");
        fs::write(
            &script,
            r#"
import sys
print("power-ready")
print("power-lost")
sys.stdin.read()
"#,
        )
        .unwrap();
        let (shutdown, stop) = crossbeam_channel::bounded(1);
        let (tx, events) = crossbeam_channel::unbounded();
        let worker = thread::spawn(move || run_bridge(&script, &stop, &tx));
        let next = || events.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(matches!(next(), Signal::Chassis(Button::PowerReady)));
        assert!(matches!(next(), Signal::Chassis(Button::PowerLost)));
        assert!(!worker.is_finished());
        shutdown.send(()).unwrap();
        assert!(worker.join().unwrap());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn killed_bridge_can_restart_once_after_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fixture.py");
        fs::write(
            &script,
            r#"
import os
import pathlib
import signal
import sys

with pathlib.Path(__file__).with_name("log").open("a") as output:
    output.write("recover\n" if "--recover-lease" in sys.argv else "start\n")
if "--lease" in sys.argv:
    print("power-ready", flush=True)
    os.kill(os.getpid(), signal.SIGKILL)
"#,
        )
        .unwrap();
        let (_shutdown, stop) = crossbeam_channel::bounded(1);
        let (tx, events) = crossbeam_channel::unbounded();
        monitor(&script, &stop, &tx);
        for _ in 0..2 {
            assert!(matches!(
                events.try_recv().unwrap(),
                Signal::Chassis(Button::PowerReady)
            ));
            assert!(matches!(
                events.try_recv().unwrap(),
                Signal::Chassis(Button::PowerLost)
            ));
        }
        assert!(matches!(
            events.try_recv().unwrap(),
            Signal::Chassis(Button::Disconnected)
        ));
        assert!(events.try_recv().is_err());
        assert_eq!(
            fs::read_to_string(dir.path().join("log")).unwrap(),
            "recover\nstart\nrecover\nstart\nrecover\n"
        );
    }
}
