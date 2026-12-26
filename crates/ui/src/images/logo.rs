use super::{Decoded, Pixels};
use image::{
    imageops::{self, FilterType},
    GrayImage,
};

// Signed strength of the local backing. Transparent margins contribute
// nothing; alpha squared reduces the influence of soft drop shadows.
fn logo_contrast(rgba: &[u8]) -> f32 {
    let (mut total, mut sum) = (0u64, 0u64);
    for pixel in rgba
        .as_chunks::<4>()
        .0
        .iter()
        .step_by((rgba.len() / 4).div_ceil(8192).max(1))
    {
        let [r, g, b, a] = pixel.map(u64::from);
        let weight = a * a;
        total += weight;
        sum += weight * (54 * r + 183 * g + 19 * b);
    }
    if total == 0 {
        return 0.0;
    }
    let luma = sum as f32 / total as f32 / 256.0;
    ((122.0 - luma) / 62.0).clamp(-1.0, 1.0)
}

// Fit the alpha plane to a small, fixed-height working surface. The padding
// contains the blur tails and is also used to align the mask in the view.
pub(super) fn shade(p: &Pixels) -> (Option<Decoded>, f32) {
    let contrast = logo_contrast(&p.rgba);
    if contrast.abs() < 0.05 || p.rgba.as_chunks::<4>().0.iter().all(|px| px[3] >= 250) {
        return (None, 0.0);
    }
    let alpha = GrayImage::from_fn(p.w, p.h, |x, y| {
        image::Luma([p.rgba[((y * p.w + x) * 4 + 3) as usize]])
    });
    let w = (48 * p.w / p.h).clamp(1, 512);
    let scaled = imageops::resize(&alpha, w, 48, FilterType::Triangle);
    let mut mask = GrayImage::new(w + 40, 88);
    imageops::replace(&mut mask, &scaled, 20, 20);
    let near = imageops::fast_blur(&mask, 2.0);
    let far = imageops::fast_blur(&mask, 6.0);
    let mut shade = Decoded::new(mask.width(), mask.height());
    for ((px, &a), &b) in shade
        .make_mut_bytes()
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(near.as_raw())
        .zip(far.as_raw())
    {
        // Lift fine strokes without turning dense lettering into a flat plate.
        let strength = (u16::from(a) * 2).min(255) * 6 + u16::from(b) * 4;
        *px = [255, 255, 255, (strength / 10) as u8];
    }
    (Some(shade), contrast)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn logo_contrast_ignores_padding_and_faint_shadows() {
        assert_eq!(logo_contrast(&[0, 0, 0, 0]), 0.0);
        assert_eq!(logo_contrast(&[255, 255, 255, 0, 35, 18, 12, 255]), 1.0);
        assert_eq!(logo_contrast(&[0, 0, 0, 50, 240, 236, 230, 255]), -1.0);
        assert!(logo_contrast(&[122, 122, 122, 255]).abs() < 0.01);
    }

    #[test]
    fn opaque_rectangles_need_no_backing() {
        let p = Pixels {
            w: 2,
            h: 2,
            rgba: vec![255; 16],
        };
        assert!(shade(&p).0.is_none());
    }
}
