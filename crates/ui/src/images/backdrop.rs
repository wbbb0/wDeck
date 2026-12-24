//! Generate a static wide background from color frequencies alone. No title,
//! face or other spatial detail from the source is projected onto the banner.
use super::Pixels;
use image::DynamicImage;

type Color = [f32; 3];

#[derive(Default, Clone, Copy)]
struct Bin {
    weight: f32,
    sum: Color,
}

fn distance(a: Color, b: Color) -> f32 {
    (a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)
}

fn palette(art: &DynamicImage) -> Option<[Color; 5]> {
    let mut bins = [Bin::default(); 512];
    let sample = art.thumbnail(80, 96).into_rgba8();
    for pixel in sample.pixels() {
        let [r, g, b, alpha] = pixel.0;
        if alpha < 32 {
            continue;
        }
        let index = ((r as usize >> 5) << 6) | ((g as usize >> 5) << 3) | (b as usize >> 5);
        let bin = &mut bins[index];
        bin.weight += alpha as f32;
        for (sum, channel) in bin.sum.iter_mut().zip([r, g, b]) {
            *sum += channel as f32 * alpha as f32;
        }
    }
    let mut candidates = bins
        .into_iter()
        .filter(|bin| bin.weight > 0.)
        .map(|bin| {
            let color = bin.sum.map(|v| v / bin.weight);
            let [r, g, b] = color;
            let chroma = r.max(g).max(b) - r.min(g).min(b);
            (color, bin.weight.sqrt() * (1. + chroma / 85.))
        })
        .collect::<Vec<_>>();
    // The first color sets the tone. Give later slots to distinct hues instead
    // of allowing neighboring shades of the most frequent bin to dominate.
    let mut colors = [[0.; 3]; 5];
    for i in 0..colors.len() {
        let score = |&(c, weight): &(Color, f32)| {
            let separation = colors[..i]
                .iter()
                .map(|&chosen| distance(c, chosen))
                .fold(195075., f32::min);
            weight * separation
        };
        let Some((index, _)) = candidates
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| score(a).total_cmp(&score(b)))
        else {
            if i == 0 {
                return None;
            }
            colors[i] = colors[0];
            continue;
        };
        colors[i] = candidates.swap_remove(index).0;
    }
    Some(colors)
}

pub(super) fn render(art: &DynamicImage) -> Option<Pixels> {
    let colors = palette(art)?;
    const W: u32 = 448;
    const H: u32 = 252;
    // Overlapping lobes of different widths on a warped surface. Make the
    // edges quieter than the luminous region beside the left-aligned title.
    let lobes = [
        (0.70, 0.34, 30., 3.4, 1.10),
        (0.27, 0.22, 8., 2.2, 0.80),
        (0.94, 0.86, 28., 3.2, 0.80),
        (0.51, 0.92, 35., 4.2, 1.10),
        (1.01, 0.04, 27., 5.6, 1.10),
        (0.19, 0.89, 11., 3.7, 0.38),
        (0.48, -0.19, 36., 6.1, 0.60),
    ];
    let mut rgba = Vec::with_capacity((W * H * 4) as usize);
    for row in 0..H {
        let y = row as f32 / H as f32;
        for col in 0..W {
            let x = col as f32 / W as f32;
            let u = x + 0.066 * (4.2 * y - 5.5 * x).sin();
            let v = y + 0.19 * (8.7 * x + 2.3 * y).sin() + 0.07 * (19. * x - 4.5 * y).cos();
            let mut sum = [0.; 3];
            let mut total = 0.;
            for (i, &(cx, cy, sx, sy, light)) in lobes.iter().enumerate() {
                let d = 1. + sx * (u - cx).powi(2) + sy * (v - cy).powi(2);
                let weight = 1. / (d * d * d);
                total += weight;
                for (s, channel) in sum.iter_mut().zip(colors[i % colors.len()]) {
                    *s += channel * light * weight;
                }
            }
            let mean = sum.iter().sum::<f32>() / 3.;
            rgba.extend(sum.map(|s| ((s + 0.15 * (s - mean)) / total + 0.5) as u8));
            rgba.push(255);
        }
    }
    Some(Pixels { w: W, h: H, rgba })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};

    #[test]
    fn transparency_and_flat_art_have_stable_results() {
        assert!(render(&DynamicImage::new_rgba8(3, 7)).is_none());
        let art = RgbaImage::from_pixel(1, 1, Rgba([196, 84, 29, 255]));
        let bg = render(&art.into()).unwrap();
        assert_eq!(bg.w * 9, bg.h * 16);
        let pixels = bg.rgba.as_chunks::<4>().0.iter();
        assert!(pixels
            .clone()
            .all(|p| p[0] > p[1] && p[1] > p[2] && p[3] == 255));
        assert!(
            pixels.clone().map(|p| p[0]).max().unwrap() - pixels.map(|p| p[0]).min().unwrap() > 50
        );
    }

    #[test]
    fn art_with_identical_colors_loses_its_original_layout() {
        let art = RgbaImage::from_fn(80, 96, |x, _| {
            if x < 50 {
                Rgba([231, 65, 77, 255])
            } else {
                Rgba([45, 97, 222, 255])
            }
        });
        let mirrored = image::imageops::flip_horizontal(&art);
        let a = render(&art.into()).unwrap();
        let b = render(&mirrored.into()).unwrap();
        assert_eq!(a.rgba, b.rgba);
        assert!(a.rgba.as_chunks::<4>().0.iter().any(|p| p[0] > p[2]));
        assert!(a.rgba.as_chunks::<4>().0.iter().any(|p| p[2] > p[0]));
    }
}
