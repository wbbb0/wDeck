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
    Up,
    Down,
    Power,
    Sleep,
    Lid,
    StockPower,
    Disconnected,
    RecoveryFailed,
}
impl Button {
    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "volume-up" => Self::Up,
            "volume-down" => Self::Down,
            "power-menu" => Self::Power,
            "suspend" => Self::Sleep,
            "lid-close" => Self::Lid,
            "stock-power" => Self::StockPower,
            _ => return None,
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
    });
    let stopping = loop {
        if stop.recv_timeout(Duration::from_millis(70)).is_ok() {
            finish(&mut child);
            break true;
        }
        match child.try_wait() {
            Ok(Some(_)) => break false,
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
        if self.control.leaving.is_some() {
            return Ok(());
        }
        if matches!(
            button,
            Button::Up | Button::Down | Button::Power | Button::Sleep | Button::Lid
        ) {
            self.idle_activity()?;
        }
        match button {
            Button::Disconnected => {
                eprintln!("wDeck: chassis input bridge stopped");
                self.inform("机身按键接管已停止，已恢复系统电源控制");
            }
            Button::StockPower => {
                self.inform("电源控制由原厂服务处理");
            }
            Button::RecoveryFailed => {
                eprintln!("wDeck: stock power handler recovery pending");
                self.inform("机身按键接管已停止，原厂电源服务恢复待确认");
            }
            Button::Up | Button::Down => {
                let target = self
                    .control
                    .snapshot
                    .output_volume
                    .as_ref()
                    .map(|reading| reading.target.clone());
                if target.is_some_and(|target| {
                    self.workers.queue(Work::VolumeStep {
                        target,
                        up: button == Button::Up,
                    })
                }) {
                    self.control.audio.seal();
                } else {
                    self.workers
                        .queue(Work::Refresh(crate::workers::DeviceLane::Audio));
                    self.inform("音量调节暂不可用");
                }
            }
            Button::Power => {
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
            Button::Sleep | Button::Lid => self.sleep_request(button == Button::Lid, false)?,
        }
        Ok(())
    }

    pub(super) fn sleep_request(&mut self, lid: bool, menu: bool) -> Result<()> {
        ensure!(self.managed, "requires managed seat");
        self.idle_activity()?;
        if self
            .control
            .suspended_at
            .is_some_and(|t| t.elapsed() < Duration::from_secs(2))
        {
            return Ok(());
        }
        if self.workers.queue(Work::Sleep { lid, menu }) {
            self.control.suspended_at = Some(Instant::now());
        } else {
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
        assert_eq!(Button::parse("volume-up"), Some(Button::Up));
        assert_eq!(Button::parse("stock-power"), Some(Button::StockPower));
        for raw in [
            "KEY_A",
            "shutdown",
            "sleep",
            "power-menu power-off",
            "lid-close\n",
        ] {
            assert_eq!(Button::parse(raw), None);
        }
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
    os.kill(os.getpid(), signal.SIGKILL)
"#,
        )
        .unwrap();
        let (_shutdown, stop) = crossbeam_channel::bounded(1);
        let (tx, events) = crossbeam_channel::unbounded();
        monitor(&script, &stop, &tx);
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
