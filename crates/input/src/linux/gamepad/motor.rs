//! One physical effect per active route. Only this worker may block on the
//! controller; the uinput server always remains available to answer the game.
use super::{FFEffect, FFEffectData, Feedback, RawDevice, MAX_RUMBLE_MS, UPLOAD_WAIT};
use std::{
    fs::File,
    io,
    os::fd::{AsFd, OwnedFd},
    sync::atomic::Ordering,
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug)]
pub(super) struct Play {
    pub id: usize,
    data: FFEffectData,
    until: Instant,
}

impl Play {
    pub(super) fn new(id: usize, mut data: FFEffectData) -> Self {
        let until = Instant::now() + Duration::from_millis(u64::from(data.replay.length));
        // The actual deadline is enforced below, including on controllers
        // which ignore replay.length. Keep a hardware ceiling and avoid a
        // synchronous upload when only the requested duration changes.
        data.replay.length = MAX_RUMBLE_MS;
        Self { id, data, until }
    }
}

#[derive(Default)]
enum Playback {
    #[default]
    Idle,
    Playing(Instant),
    Failed(io::Error),
}

impl Playback {
    fn stop(&mut self, mut write: impl FnMut() -> io::Result<()>) {
        if !matches!(self, Self::Playing(_)) {
            return;
        }
        // A controller may ignore replay.length. Settle a missed stop now,
        // even if no further game events arrive. Only the motor thread waits,
        // never with a shared lock, and removal cannot benefit from retries.
        let mut result = write();
        for delay in [2, 4] {
            match &result {
                Ok(()) => break,
                Err(error) if error.raw_os_error() == Some(libc::ENODEV) => break,
                Err(_) => {
                    thread::sleep(Duration::from_millis(delay));
                    result = write();
                }
            }
        }
        *self = match result {
            Ok(()) => Self::Idle,
            Err(error) => Self::Failed(error),
        };
    }
}

#[derive(Default)]
struct Motor {
    effect: Option<(FFEffect, FFEffectData)>,
    playback: Playback,
    retry_after: Option<Instant>,
}

impl Motor {
    fn stop(&mut self) {
        self.playback
            .stop(|| self.effect.as_mut().unwrap().0.stop());
        if matches!(self.playback, Playback::Failed(_)) {
            // Erase the effect now as a final precaution. Preserve the
            // original stop failure for the route retirement receipt.
            self.effect = None;
        }
    }

    fn retire(&mut self) -> io::Result<()> {
        self.stop();
        match std::mem::take(&mut self.playback) {
            Playback::Failed(error) => Err(error),
            _ => Ok(()),
        }
    }

    fn upload(&mut self, source: &OwnedFd, data: FFEffectData) -> io::Result<()> {
        if let Some((effect, cached)) = &mut self.effect {
            effect.update(data)?;
            *cached = data;
        } else {
            let fd = source.as_fd().try_clone_to_owned()?;
            let mut device = RawDevice::try_from(File::from(fd))?;
            self.effect = Some((device.upload_ff_effect(data)?, data));
        }
        Ok(())
    }

    fn play(&mut self, feedback: &Feedback, revision: u64, source: &OwnedFd, play: Play) {
        if matches!(self.playback, Playback::Failed(_))
            || self.retry_after.is_some_and(|time| Instant::now() < time)
        {
            return;
        }
        if self
            .effect
            .as_ref()
            .is_none_or(|(_, data)| *data != play.data)
        {
            self.stop();
            if matches!(self.playback, Playback::Failed(_)) {
                return;
            }
            {
                let mut request = feedback.request.lock().unwrap();
                if feedback.done.load(Ordering::Acquire)
                    || request.revision != revision
                    || Instant::now() >= play.until
                {
                    return;
                }
                request.uploading = true;
            }
            let start = Instant::now();
            let result = self.upload(source, play.data);
            if result.is_err() {
                // An unsuccessful update leaves the device slot uncertain.
                // Erasure can block too; never do it with the request locked.
                self.effect = None;
            }
            feedback.request.lock().unwrap().uploading = false;
            if result.is_err() || start.elapsed() >= UPLOAD_WAIT {
                self.retry_after = Some(Instant::now() + UPLOAD_WAIT);
                return;
            }
        }
        // The call above can complete long after the game stopped the effect,
        // changed it, or lost the foreground. Never replay a delayed request.
        if feedback.request.lock().unwrap().revision != revision
            || feedback.done.load(Ordering::Acquire)
            || Instant::now() >= play.until
        {
            return;
        }
        if self.effect.as_mut().unwrap().0.play(1).is_ok() {
            self.playback = Playback::Playing(play.until);
        } else {
            self.stop();
            self.retry_after = Some(Instant::now() + UPLOAD_WAIT);
        }
    }
}

pub(super) fn run(feedback: &Feedback) {
    let mut motor = Motor::default();
    let mut revision = 0;
    let mut serial = 0;
    loop {
        let mut request = feedback.request.lock().unwrap();
        while request.revision == revision && !feedback.done.load(Ordering::Acquire) {
            request = if let Playback::Playing(until) = motor.playback {
                let remaining = until.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                feedback.motor.wait_timeout(request, remaining).unwrap().0
            } else {
                feedback.motor.wait(request).unwrap()
            };
        }
        let done = feedback.done.load(Ordering::Acquire);
        let next = request.serial;
        let source = request.source.clone();
        let play = request
            .play
            .filter(|p| request.revision != revision && Instant::now() < p.until);
        revision = request.revision;
        drop(request);

        if done || serial != next {
            feedback.finish_stop(next, motor.retire());
            // Erasure may itself emit a stop. Complete it before handing
            // this controller to a different route or acknowledging cleanup.
            motor = Motor::default();
            serial = next;
            feedback.settled.store(next, Ordering::Release);
            feedback.notify_input();
            if done {
                return;
            }
        }
        if let (Some(source), Some(play)) = (source, play) {
            motor.play(feedback, revision, &source, play);
        } else {
            motor.stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_stop_retries_without_another_game_event() {
        let mut playback = Playback::Playing(Instant::now());
        let mut calls = 0;
        playback.stop(|| {
            calls += 1;
            if calls == 1 {
                Err(io::Error::from_raw_os_error(libc::EAGAIN))
            } else {
                Ok(())
            }
        });
        assert_eq!(calls, 2);
        assert!(matches!(playback, Playback::Idle));
        playback.stop(|| panic!("a confirmed stop must not repeat"));
    }

    #[test]
    fn failed_stop_fences_playback_and_survives_until_retirement() {
        for (errno, attempts) in [(libc::ENODEV, 1), (libc::EIO, 3)] {
            let mut motor = Motor {
                playback: Playback::Playing(Instant::now()),
                ..Default::default()
            };
            let mut calls = 0;
            motor.playback.stop(|| {
                calls += 1;
                Err(io::Error::from_raw_os_error(errno))
            });
            assert_eq!(calls, attempts);
            motor.stop();
            assert!(matches!(motor.playback, Playback::Failed(_)));
            let feedback = Feedback::new().unwrap();
            let source = File::open("/dev/null").unwrap().into();
            let data = FFEffectData {
                direction: 0,
                trigger: Default::default(),
                replay: super::super::FFReplay {
                    length: 300,
                    delay: 0,
                },
                kind: super::super::FFEffectKind::Rumble {
                    strong_magnitude: 1,
                    weak_magnitude: 0,
                },
            };
            motor.play(&feedback, 0, &source, Play::new(0, data));
            assert!(
                motor.retry_after.is_none(),
                "no new upload after a terminal stop failure"
            );
            assert_eq!(motor.retire().unwrap_err().raw_os_error(), Some(errno));
        }
    }
}
