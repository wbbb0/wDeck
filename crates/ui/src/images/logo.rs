pub(super) mod assets;
use super::{Decoded, Pixels};
use image::{
    imageops::{self, FilterType},
    GrayImage,
};

// Separate the original pixels before downsampling. Adjacent black and
// white strokes must not average to grey. Alpha suppresses transparent RGB
// and soft, already embedded drop shadows.
type Masks = [Option<GrayImage>; 2];

pub(super) fn shades(id: uuid::Uuid, path: &str, p: &Pixels) -> [Option<Decoded>; 2] {
    assets::read(id, path, p)
        .unwrap_or_else(|| generate(p))
        .map(|mask| {
            mask.map(|plane| {
                let mut rgba = Decoded::new(plane.width(), plane.height());
                for (px, &a) in rgba
                    .make_mut_bytes()
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(plane.as_raw())
                {
                    *px = [255, 255, 255, a];
                }
                rgba
            })
        })
}

fn generate(p: &Pixels) -> Masks {
    let mut dark = GrayImage::new(p.w, p.h);
    let mut light = GrayImage::new(p.w, p.h);
    let mut transparent = false;
    for ((rgba, d), l) in p
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .zip(dark.as_mut())
        .zip(light.as_mut())
    {
        let [r, g, b, a] = rgba.map(i32::from);
        transparent |= a < 250;
        let luma = (54 * r + 183 * g + 19 * b) / 256;
        let contrast = (122 - luma).clamp(-62, 62);
        let weight = (contrast.abs() * a * a / (62 * 255)) as u8;
        if contrast > 0 {
            *d = weight;
        } else {
            *l = weight;
        }
    }
    if !transparent {
        return [None, None];
    }
    [dark, light].map(|plane| plane.as_raw().iter().any(|&v| v > 0).then(|| blur(&plane)))
}

fn dimensions(w: u32, h: u32) -> (u32, u32) {
    ((48 * w / h).clamp(1, 512) + 40, 88)
}

fn blur(alpha: &GrayImage) -> GrayImage {
    let (width, height) = dimensions(alpha.width(), alpha.height());
    let w = width - 40;
    let scaled = imageops::resize(alpha, w, 48, FilterType::Triangle);
    let mut mask = GrayImage::new(width, height);
    imageops::replace(&mut mask, &scaled, 20, 20);
    let near = imageops::fast_blur(&mask, 2.0);
    let far = imageops::fast_blur(&mask, 6.0);
    for ((px, &a), &b) in mask
        .as_mut()
        .iter_mut()
        .zip(near.as_raw())
        .zip(far.as_raw())
    {
        let strength = (u16::from(a) * 2).min(255) * 6 + u16::from(b) * 4;
        *px = (strength / 10) as u8;
    }
    mask
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_logo_only_backs_the_low_contrast_strokes() {
        let mut p = Pixels {
            w: 180,
            h: 48,
            rgba: vec![0; 180 * 48 * 4],
        };
        for (i, px) in p.rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            *px = match i % 180 {
                0..=39 => [0, 0, 0, 255],
                140..=179 => [255, 255, 255, 255],
                _ => [255, 255, 255, 0],
            };
        }
        let [dark, light] = generate(&p);
        for (mask, near, far) in [(dark, 60, 159), (light, 159, 60)] {
            let mask = mask.unwrap();
            let alpha = |x: usize| mask.as_raw()[44 * 220 + x];
            assert!(alpha(near) > 80);
            assert_eq!(alpha(far), 0);
            assert_eq!(alpha(110), 0);
        }
    }

    #[test]
    fn opaque_and_invisible_images_need_no_backing() {
        for a in [0, 255] {
            let p = Pixels {
                w: 2,
                h: 2,
                rgba: vec![a; 16],
            };
            assert!(generate(&p).iter().all(Option::is_none));
        }
    }
}
