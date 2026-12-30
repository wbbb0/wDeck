use super::timestamp;
use std::time::Instant;
use wdeck_protocol::{GalleryViewer, Nav};
use wdeck_ui::gallery_image::{Loader, Media};
use wdeck_ui::gallery_video::Player;
use wdeck_ui::scroll::Pan;
use wdeck_ui::slint::Image;
use wdeck_ui::{Action, Context, ViewerData};

#[derive(Default)]
pub(super) struct Viewer {
    loader: Option<Loader>,
    loading: bool,
    player: Option<Player>,
    position: u64,
    duration: u64,
    preview: Option<f32>,
    shown_second: Option<u64>,
    shown_action: Option<&'static str>,
    error: Option<&'static str>,
    original: bool,
    hidden: bool,
    offset: [f32; 2],
    drag: Option<(Pan, [f32; 2])>,
}

impl Viewer {
    pub(super) fn reset(&mut self) {
        *self = Self {
            loader: self.loader.take(),
            ..Self::default()
        };
    }

    pub(super) fn cancel_gesture(&mut self) {
        self.drag = None;
        self.preview = None;
    }

    pub(super) fn pause(&mut self) {
        self.cancel_gesture();
        if self.loading {
            if let Some(loader) = &self.loader {
                loader.request(None);
            }
            self.loading = false;
        }
        self.shown_action = None;
        if let Some(player) = &mut self.player {
            player.play(false);
            self.position = player.position();
        }
    }

    pub(super) fn release(&mut self, c: &Context) {
        self.pause();
        self.player = None;
        self.shown_second = None;
        c.w.set_viewer_picture(Image::default());
        c.w.set_viewer(ViewerData::default());
    }

    fn clamp(&mut self, c: &Context) {
        let size = c.w.get_viewer_picture().size();
        let scale = c.w.get_gallery_scale();
        let bounds = [
            size.width as f32 - c.w.get_view_w() * scale,
            size.height as f32 - c.w.get_full_h() * scale,
        ];
        for (offset, excess) in self.offset.iter_mut().zip(bounds) {
            let limit = excess.max(0.) * 0.5;
            *offset = offset.clamp(-limit, limit);
        }
    }

    fn toggle(&mut self) {
        if self.hidden {
            self.hidden = false;
        } else if let Some(player) = &mut self.player {
            if !player.playing()
                && self.duration != 0
                && player.position().saturating_add(150) >= self.duration
            {
                player.seek(0);
            }
            player.play(!player.playing());
        } else if self.error.is_none() && !self.loading {
            self.original = !self.original;
            self.offset = [0.; 2];
        }
    }

    pub(super) fn handle(&mut self, c: &Context, event: Action) {
        match event {
            Action::Nav(Nav::A) => self.toggle(),
            Action::Nav(Nav::X) => self.hidden = !self.hidden,
            Action::Nav(nav @ (Nav::Left | Nav::Right)) if self.player.is_some() => {
                if let Some(player) = &mut self.player {
                    let to = if nav == Nav::Left {
                        player.position().saturating_sub(5000)
                    } else {
                        player.position().saturating_add(5000).min(self.duration)
                    };
                    player.seek(to);
                }
            }
            Action::Nav(nav) if self.original => {
                let step = 64. * c.w.get_gallery_scale();
                match nav {
                    Nav::Left => self.offset[0] += step,
                    Nav::Right => self.offset[0] -= step,
                    Nav::Up => self.offset[1] += step,
                    Nav::Down => self.offset[1] -= step,
                    _ => {}
                }
                self.clamp(c);
            }
            Action::Gesture(op, x, y) => match op.as_str() {
                "down" => self.drag = Some((Pan::new(x, y), [x, y])),
                "move" | "up" => {
                    let Some((mut pan, origin)) = self.drag.take() else {
                        return;
                    };
                    if pan.update(x, y).is_some() && self.original {
                        self.offset[0] += (x - origin[0]) * c.w.get_gallery_scale();
                        self.offset[1] += (y - origin[1]) * c.w.get_gallery_scale();
                        self.clamp(c);
                    }
                    if op == "move" {
                        self.drag = Some((pan, [x, y]));
                    } else if pan.tap(Instant::now()) {
                        self.toggle();
                    }
                }
                "seek-down" => self.preview = Some(x),
                "seek-move" if self.preview.is_some() => self.preview = Some(x),
                "seek-up" if self.preview.take().is_some() => {
                    if let Some(player) = &mut self.player {
                        player.seek((x * self.duration as f32).round() as u64);
                    }
                }
                _ => {
                    self.drag = None;
                    self.preview = None;
                }
            },
            _ => {}
        }
    }

    pub(super) fn render(&mut self, c: &mut Context, grant: &GalleryViewer, active: bool) {
        self.duration = grant.duration_ms;
        if !active {
            self.pause();
        } else if self.loading {
            if let Some(result) = self.loader.as_ref().and_then(Loader::take) {
                self.loading = false;
                match result {
                    Ok(Media::Image(pixels)) => c.w.set_viewer_picture(Image::from_rgba8(pixels)),
                    Ok(Media::Video(file)) => {
                        let mut player = Player::open(file);
                        if self.position != 0 {
                            player.seek(self.position);
                        }
                        self.player = Some(player);
                    }
                    Err(error) => self.error = Some(error),
                }
            }
        } else if self.player.is_none()
            && self.error.is_none()
            && c.w.get_viewer_picture().size().width == 0
        {
            self.loader
                .get_or_insert_with(Loader::default)
                .request(Some(grant.clone()));
            self.loading = true;
        }
        let mut playing = false;
        if let Some(player) = &mut self.player {
            if active {
                if let Some(image) = player.frame() {
                    c.w.set_viewer_picture(image);
                }
                self.position = player.position();
                self.error = player.error();
            }
            playing = player.playing();
        }
        self.clamp(c);
        let fraction = self
            .preview
            .unwrap_or_else(|| (self.position as f32 / self.duration.max(1) as f32).min(1.));
        let time = if grant.video && self.duration > 0 {
            let ms = self
                .preview
                .map_or(self.position, |part| (self.duration as f32 * part) as u64);
            let second = ms / 1000;
            if self.shown_second == Some(second) {
                c.w.get_viewer().time
            } else {
                self.shown_second = Some(second);
                format!("{}  /  {}", timestamp(ms), timestamp(self.duration)).into()
            }
        } else {
            Default::default()
        };
        let message = self
            .error
            .unwrap_or(if c.w.get_viewer_picture().size().width == 0 {
                "正在读取…"
            } else {
                ""
            });
        c.w.set_viewer(ViewerData {
            open: true,
            video: grant.video,
            original: self.original,
            hidden: self.hidden,
            offset_x: self.offset[0],
            offset_y: self.offset[1],
            fraction,
            time,
            message: message.into(),
        });
        let action = if self.error.is_some() {
            ""
        } else if grant.video {
            if playing {
                "暂停"
            } else {
                "播放"
            }
        } else if self.original {
            "适应屏幕"
        } else {
            "原尺寸"
        };
        if self.shown_action == Some(action) {
            return;
        }
        self.shown_action = active.then_some(action);
        wdeck_ui::hints(
            &c.w,
            &[
                (Nav::B, "返回"),
                (Nav::Lb, "上一项"),
                (Nav::Rb, "下一项"),
                (Nav::X, "隐藏控件"),
                (Nav::Y, "扫码下载"),
                (Nav::A, action),
            ],
        );
    }
}
