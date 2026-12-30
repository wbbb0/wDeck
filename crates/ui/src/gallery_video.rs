//! One cancellable decode worker per open viewer. The last unread frame wins.
use slint::{Image, Rgb8Pixel, SharedPixelBuffer};
use std::{
    fs::File,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
};

#[derive(Default)]
struct Shared {
    serial: AtomicU64,
    command: Mutex<Option<(u64, u64, bool)>>,
    playing: AtomicBool,
    position: AtomicU64,
    frame: Mutex<Option<(u64, wdeck_video::Frame)>>,
    error: AtomicBool,
    redraw: AtomicBool,
}
impl Shared {
    fn wake(&self) {
        if !self.redraw.swap(true, Ordering::AcqRel) {
            let _ = slint::invoke_from_event_loop(crate::request_render);
        }
    }
}

pub struct Player {
    state: Arc<Shared>,
    wake: crossbeam_channel::Sender<()>,
}

impl Player {
    pub fn open(file: File) -> Self {
        let state = Arc::new(Shared::default());
        let (wake, read) = crossbeam_channel::bounded(1);
        let worker = state.clone();
        if std::thread::Builder::new()
            .name("gallery-movie".into())
            .spawn(move || {
                // A replacement cannot start audio before the previous decoder exits.
                static DECODER: Mutex<()> = Mutex::new(());
                let Ok(_lock) = DECODER.lock() else { return };
                let s = worker;
                let ended = || s.serial.load(Ordering::Acquire) == u64::MAX;
                if ended() {
                    return;
                }
                let mut known = None;
                while read.recv().is_ok() {
                    if ended() {
                        break;
                    }
                    let Some((generation, target, play)) = s.command.lock().unwrap().take() else {
                        continue;
                    };
                    let stale = || s.serial.load(Ordering::Acquire) != generation;
                    let result = (|| {
                        if stale() {
                            return Ok(());
                        }
                        let info = match known {
                            Some(info) => info,
                            None => wdeck_video::probe(&file, &stale)?,
                        };
                        known = Some(info);
                        let start = target.min(info.duration_ms.saturating_sub(100));
                        wdeck_video::decode(
                            &file,
                            info,
                            start,
                            play,
                            false,
                            &stale,
                            |image, pos| {
                                if stale() {
                                    return;
                                }
                                if let Ok(mut data) = s.frame.lock() {
                                    if stale() {
                                        return;
                                    }
                                    *data = Some((generation, image));
                                    s.position.store(pos, Ordering::Release);
                                }
                                s.wake();
                            },
                        )
                    })();
                    let _guard = s.command.lock().unwrap();
                    if !stale() {
                        s.error.store(result.is_err(), Ordering::Release);
                        if play {
                            s.playing.store(false, Ordering::Release);
                        }
                        s.wake();
                    }
                }
            })
            .is_err()
        {
            state.error.store(true, Ordering::Release);
        }
        let mut this = Self { state, wake };
        this.seek(0);
        this
    }
    pub fn play(&mut self, play: bool) {
        if play != self.playing() {
            self.submit(self.position(), play, play);
        }
    }
    pub fn seek(&mut self, ms: u64) {
        self.submit(ms, self.playing(), true);
    }
    fn submit(&self, ms: u64, play: bool, decode: bool) {
        let mut cmd = self.state.command.lock().unwrap();
        let generation = self.state.serial.fetch_add(1, Ordering::AcqRel) + 1;
        self.state.frame.lock().unwrap().take();
        self.state.position.store(ms, Ordering::Release);
        self.state.playing.store(play, Ordering::Release);
        *cmd = decode.then_some((generation, ms, play));
        if decode {
            let _ = self.wake.try_send(());
        }
    }
    pub fn frame(&mut self) -> Option<Image> {
        self.state.redraw.store(false, Ordering::Release);
        let (serial, frame) = self.state.frame.lock().ok()?.take()?;
        if serial != self.state.serial.load(Ordering::Acquire) {
            return None;
        }
        Some(Image::from_rgb8(
            SharedPixelBuffer::<Rgb8Pixel>::clone_from_slice(&frame.rgb, frame.width, frame.height),
        ))
    }
    pub fn position(&self) -> u64 {
        self.state.position.load(Ordering::Acquire)
    }
    pub fn playing(&self) -> bool {
        self.state.playing.load(Ordering::Acquire)
    }
    pub fn error(&self) -> Option<&'static str> {
        self.state
            .error
            .load(Ordering::Acquire)
            .then_some("视频无法播放，请检查文件或系统解码器")
    }
}
impl Drop for Player {
    fn drop(&mut self) {
        self.state.serial.store(u64::MAX, Ordering::Release);
    }
}
