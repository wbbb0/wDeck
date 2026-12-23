//! Local-seat hardware actions. Event parsing, output, and login handoff are
//! intentionally separate. Never transport arbitrary keys through this pipe.
use super::*;
use std::{
    io::{BufRead, BufReader},
    process::{Child, Command as Process, Stdio},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Button {
    Up,
    Down,
    Power,
    Sleep,
    Lid,
    Disconnected,
}
impl Button {
    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "volume-up" => Self::Up,
            "volume-down" => Self::Down,
            "power-menu" => Self::Power,
            "suspend" => Self::Sleep,
            "lid-close" => Self::Lid,
            _ => return None,
        })
    }
}

pub struct Chassis {
    child: Child,
}
impl Chassis {
    pub fn start(paths: &Paths, tx: Sender<Signal>) -> Result<Self> {
        let script = paths.platform.join("buttons.py");
        ensure!(script.is_file(), "missing hardware adapter");
        let mut child = Process::new("/usr/bin/python3")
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
            .spawn()?;
        let reader = BufReader::new(child.stdout.take().unwrap());
        thread::spawn(move || {
            for line in reader.lines().map_while(Result::ok) {
                if let Some(b) = Button::parse(&line) {
                    if tx.send(Signal::Chassis(b)).is_err() {
                        return;
                    }
                }
            }
            let _ = tx.send(Signal::Chassis(Button::Disconnected));
        });
        Ok(Self { child })
    }
}
impl Drop for Chassis {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        for _ in 0..55 {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            thread::sleep(Duration::from_millis(40));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Core {
    pub(super) fn chassis(&mut self, button: Button) -> Result<()> {
        match button {
            Button::Disconnected => {
                eprintln!("wDeck: chassis input bridge stopped");
                self.inform("机身按键服务已停止");
            }
            Button::Up | Button::Down => {
                if !self.workers.queue(Work::VolumeStep(button == Button::Up)) {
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
    use super::Button;
    #[test]
    fn rejects_arbitrary_key_actions() {
        assert_eq!(Button::parse("lid-close"), Some(Button::Lid));
        assert_eq!(Button::parse("volume-up"), Some(Button::Up));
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
}
