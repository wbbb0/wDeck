//! Check the rendered preview, including the clip, independently of animation timing.
use slint::platform::{
    software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    Platform, WindowAdapter,
};
use slint::{ComponentHandle, Image, Rgb8Pixel, SharedPixelBuffer};
use std::rc::Rc;

slint::slint! {
    #[edition = "1.19"]
    import {TaskArt} from "../ui/layers.slint";
    export component Host inherits Window {
        width:640px;height:360px;background:black;
        in property <image> picture;
        in property <float> progress;
        in property <bool> stationary;
        TaskArt {
            item:{snapshot:root.picture};
            decoration:root.progress;
            screen-width:root.stationary ? 0px : 640px;screen-height:root.stationary ? 0px : 360px;
            card-width:root.stationary ? 0px : 192px;card-height:root.stationary ? 0px : 112px;
            x:root.progress*64px;y:root.progress*48px;
            width:640px - root.progress*448px;height:360px - root.progress*248px;
        }
    }
}

struct Display(Rc<MinimalSoftwareWindow>);

impl Platform for Display {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
}

#[test]
fn preview_fits_the_output_then_fills_the_card_without_stretching() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Display(window.clone()))).unwrap();
    let host = Host::new().unwrap();
    host.window().set_size(slint::PhysicalSize::new(640, 360));
    host.show().unwrap();
    let mut frame = vec![Rgb8Pixel::default(); 640 * 360];
    for (w, h) in [(640, 480), (640, 360), (630, 270), (270, 480)] {
        let mut picture = SharedPixelBuffer::<Rgb8Pixel>::new(w, h);
        for (i, pixel) in picture.make_mut_slice().iter_mut().enumerate() {
            let x = i as u32 % w;
            let y = i as u32 / w;
            *pixel = Rgb8Pixel::new(255, (x * 255 / w) as u8, (y * 255 / h) as u8);
        }
        host.set_picture(Image::from_rgb8(picture));
        let (w, h) = (w as f32, h as f32);
        let fit = (640. / w).min(360. / h);
        let fill = (192. / w).max(112. / h);
        for step in [0, 1, 2, 3, 4, 3, 2, 1, 0] {
            let p = step as f32 / 4.;
            host.set_progress(p);
            window.draw_if_needed(|renderer| {
                renderer.render(&mut frame, 640);
            });
            if step == 0 || step == 4 {
                let mut stationary = vec![Rgb8Pixel::default(); frame.len()];
                host.set_stationary(true);
                window.draw_if_needed(|renderer| {
                    renderer.render(&mut stationary, 640);
                });
                assert!(frame == stationary, "endpoint mismatch at step {step}");
                host.set_stationary(false);
            }
            let scale = fit + p * (fill - fit);
            let (x, y) = (64. * p, 48. * p);
            let (width, height) = (640. - 448. * p, 360. - 248. * p);
            let left = x + (width - w * scale) / 2.;
            let top = y + (1. - p) * (360. - h * fit) / 2.;
            // The red channel marks the captured area. Green and blue encode
            // independent axes to expose a stretch or a double translation.
            for i in (0..frame.len()).step_by(97) {
                let (a, b) = ((i % 640) as f32 + 0.5, (i / 640) as f32 + 0.5);
                let edge = (a - x.max(left))
                    .min(x + width - a)
                    .min(left + w * scale - a)
                    .min(b - y.max(top))
                    .min(y + height - b)
                    .min(top + h * scale - b);
                if edge.abs() <= 2. {
                    continue;
                }
                let pixel = frame[i];
                assert_eq!(pixel.r > 240, edge > 0., "{w}x{h} step {step} at {a},{b}");
                if edge > 0. {
                    let u = 255. * (a - left) / (w * scale);
                    let v = 255. * (b - top) / (h * scale);
                    assert!(
                        (pixel.g as f32 - u).abs() < 4. && (pixel.b as f32 - v).abs() < 4.,
                        "{w}x{h} step {step} at {a},{b}: {pixel:?} vs {u},{v}"
                    );
                }
            }
        }
    }
}
