//! Animated light behind the search surface. The GPU interpolates
//! one small texture, independent of the window's size or monitor DPI.
use egui::{Color32, ColorImage, Painter, Rect, TextureHandle, TextureOptions, Vec2};
use std::time::Duration;

const WIDTH: usize = 120;
const HEIGHT: usize = 64;
const PERIOD: f64 = 10.0;

#[derive(Default)]
pub(super) struct Liquid {
    texture: Option<TextureHandle>,
    updated_at: f64,
    size: Vec2,
    color: [u8; 3],
}

impl Liquid {
    pub fn paint(&mut self, p: &Painter, rect: Rect, size: Vec2, color: [u8; 3], moving: bool) {
        let ctx = p.ctx();
        let (time, focused) = ctx.input(|i| (i.time, i.focused));
        let phase = if moving { time } else { 0. };
        let interval = if focused { 1. / 30. } else { 1. / 12. };
        let dirty = self.size != size || self.color != color;
        let texture = if let Some(texture) = &mut self.texture {
            if dirty || (moving && time - self.updated_at >= interval) {
                texture.set(frame(phase, size, color), TextureOptions::LINEAR);
                self.updated_at = time;
            }
            texture
        } else {
            self.updated_at = time;
            self.texture.insert(ctx.load_texture(
                "search-light",
                frame(phase, size, color),
                TextureOptions::LINEAR,
            ))
        };
        self.color = color;
        self.size = size;
        if moving {
            let wait = (interval - (time - self.updated_at)).clamp(0.001, interval);
            ctx.request_repaint_after(Duration::from_secs_f64(wait));
        }
        crate::ui::theme::paint_image(p, texture.id(), rect);
    }
}

// Soft, overlapping lobes move through a warped coordinate field, so the
// light changes shape as it travels. All components loop at the same seam.
fn frame(time: f64, size: Vec2, color: [u8; 3]) -> ColorImage {
    let [red, green, blue] = color.map(f32::from);
    let t = (time.rem_euclid(PERIOD) / PERIOD) as f32 * std::f32::consts::TAU;
    let mut image = ColorImage::new([WIDTH, HEIGHT], Color32::WHITE);
    let drift = 0.28 * t.sin();
    let upper = 0.55 + 0.32 * (t + 0.95).cos();
    let lower = 0.45 + 0.36 * (t - 0.3).sin();
    let ripple = 0.09 * (2. * t).cos();
    // Measure in UI points so the falloff stays soft as the result list grows.
    // The outermost texels must be transparent, even with linear filtering.
    let edge = |uv: f32, length: f32| {
        let distance = uv.min(1. - uv) * length;
        (1. - distance / 98.).max(0.).powi(2)
    };
    let waves: [_; WIDTH] = std::array::from_fn(|i| {
        let x = i as f32 / (WIDTH - 1) as f32;
        (
            x,
            edge(x, size.x),
            0.12 * (6. * x - t).sin() + 0.055 * (10. * x + 2. * t).cos(),
        )
    });
    for (j, row) in image
        .pixels
        .as_chunks_mut::<WIDTH>()
        .0
        .iter_mut()
        .enumerate()
    {
        let v = j as f32 / (HEIGHT - 1) as f32;
        let fade_y = edge(v, size.y);
        let bend = 0.08 * (4. * v + t).sin() + 0.035 * (7. * v - 2. * t).sin();
        for (pixel, &(u, fade_x, wave)) in row.iter_mut().zip(&waves) {
            let x = u + bend;
            let y = v + wave;
            let glow = |dx: f32, dy: f32| {
                let d = 1. + dx * dx + dy * dy;
                1. / (d * d)
            };
            let base = glow((x - 0.49 - drift * 0.4) * 1.55, (y - 0.64) * 1.25);
            let a = glow((x - upper) * 3.3, (y - 0.32 - ripple) * 1.95);
            let b = glow((x - lower) * 2.55, (y - 0.81 + ripple) * 1.75);
            let light = (0.41 * base + 0.52 * a + 0.66 * b).min(1.);
            // Combine both axes before easing to round off the corners.
            let fade = (1. - fade_x - fade_y).max(0.).powi(3);
            // Glow and the Windows compositor blend premultiplied sRGB.
            // Keep RGB below alpha to avoid a white fringe over dark windows.
            let opacity = fade * (0.45 + 0.55 * light);
            let channel = |c: f32| (c * opacity).round() as u8;
            // Preserve the original ice-blue highlights. For custom colors
            // use a neutral base so even grayscale choices stay neutral.
            let [r, g, b] = if color == crate::config::default_glow_color() {
                [
                    248. - 63. * light,
                    249. - 28. * light + 2. * a,
                    251. + 4. * light.sqrt(),
                ]
            } else {
                [red, green, blue].map(|c| 249. + (c - 249.) * light)
            };
            *pixel =
                Color32::from_rgba_premultiplied(channel(r), channel(g), channel(b), channel(255.));
        }
    }
    image
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::default_glow_color;
    use crate::ui::app::{BAR_WIDTH, COMPACT_HEIGHT, EXPANDED_HEIGHT, PREVIEW_BAR_WIDTH};

    #[test]
    fn glow_fades_to_clear_on_all_sides() {
        for size in [
            Vec2::new(BAR_WIDTH, COMPACT_HEIGHT),
            Vec2::new(PREVIEW_BAR_WIDTH, EXPANDED_HEIGHT),
        ] {
            let image = frame(2.5, size, default_glow_color());
            assert!(image
                .pixels
                .iter()
                .all(|c| c.r().max(c.g()).max(c.b()) <= c.a()));
            for x in 0..WIDTH {
                assert_eq!(image[(x, 0)], Color32::TRANSPARENT);
                assert_eq!(image[(x, HEIGHT - 1)], Color32::TRANSPARENT);
            }
            for y in 0..HEIGHT {
                assert_eq!(image[(0, y)], Color32::TRANSPARENT);
                assert_eq!(image[(WIDTH - 1, y)], Color32::TRANSPARENT);
            }
            let alpha = |y| image[(WIDTH / 2, y)].a();
            assert!(alpha(1) < 5);
            assert!(alpha(3) < alpha(6));
            assert!(alpha(HEIGHT / 2) > 100);
        }
    }

    #[test]
    fn light_moves_and_loops_without_a_jump() {
        let compact = |t| {
            frame(
                t,
                Vec2::new(BAR_WIDTH, COMPACT_HEIGHT),
                default_glow_color(),
            )
        };
        let first = compact(0.);
        assert_eq!(first.pixels, compact(PERIOD).pixels);
        let next = compact(1. / 30.);
        let later = compact(2.5);
        let delta = |other: &ColorImage| {
            first
                .pixels
                .iter()
                .zip(&other.pixels)
                .map(|(a, b)| a.r().abs_diff(b.r()))
                .max()
                .unwrap()
        };
        assert!(delta(&next) <= 5);
        assert!(delta(&later) >= 20);
    }

    #[test]
    fn tint_changes_the_light_without_changing_the_fade() {
        let size = Vec2::new(BAR_WIDTH, COMPACT_HEIGHT);
        let blue = frame(0., size, default_glow_color());
        let pink = frame(0., size, [255, 132, 192]);
        assert!(blue
            .pixels
            .iter()
            .zip(&pink.pixels)
            .all(|(a, b)| a.a() == b.a()));
        assert!(pink.pixels.iter().any(|c| c.r() > c.b() && c.a() > 180));
        assert_eq!(pink.pixels, frame(PERIOD, size, [255, 132, 192]).pixels);
    }
}
