//! Animated light behind the search surface. The GPU interpolates
//! one small texture, independent of the window's size or monitor DPI.
use egui::{Color32, ColorImage, ImageData, Painter, Rect, TextureHandle, TextureOptions, Vec2};
use std::sync::Arc;
use std::time::Duration;

const WIDTH: usize = 120;
const HEIGHT: usize = 64;
const PERIOD: f64 = 10.0;
const ACTIVE_INTERVAL: f64 = 1.0 / 30.0;

pub(super) struct Liquid {
    texture: Option<TextureHandle>,
    buffer: Arc<ColorImage>,
    phase: f64,
    last_anim_time: Option<f64>,
    updated_at: f64,
    size: Vec2,
    color: [u8; 3],
}

impl Default for Liquid {
    fn default() -> Self {
        Self {
            texture: None,
            buffer: Arc::new(ColorImage::new([WIDTH, HEIGHT], Color32::TRANSPARENT)),
            phase: 0.0,
            last_anim_time: None,
            updated_at: 0.0,
            size: Vec2::ZERO,
            color: [0; 3],
        }
    }
}

impl Liquid {
    pub fn paint(&mut self, p: &Painter, rect: Rect, size: Vec2, color: [u8; 3], moving: bool) {
        let ctx = p.ctx();
        let (time, focused) = ctx.input(|i| (i.time, i.focused));
        let active = moving && focused;
        let dirty = self.size != size || self.color != color;

        if !active {
            self.last_anim_time = None;
        }

        let due = active && (time - self.updated_at >= ACTIVE_INTERVAL || time < self.updated_at);
        if self.texture.is_none() || dirty || due {
            if active {
                if let Some(prev) = self.last_anim_time {
                    let dt = (time - prev).max(0.0);
                    self.phase = (self.phase + dt).rem_euclid(PERIOD);
                }
                self.last_anim_time = Some(time);
            } else if !moving {
                self.phase = 0.0;
            }
            fill_frame(Arc::make_mut(&mut self.buffer), self.phase, size, color);
            let data = ImageData::Color(Arc::clone(&self.buffer));
            match &mut self.texture {
                Some(texture) => texture.set(data, TextureOptions::LINEAR),
                None => {
                    self.texture =
                        Some(ctx.load_texture("search-light", data, TextureOptions::LINEAR));
                }
            }
            self.updated_at = time;
            self.color = color;
            self.size = size;
        } else if active && self.last_anim_time.is_none() {
            self.last_anim_time = Some(time);
        }

        if active {
            let elapsed = (time - self.updated_at).max(0.0);
            let wait = (ACTIVE_INTERVAL - elapsed).clamp(0.001, ACTIVE_INTERVAL);
            ctx.request_repaint_after(Duration::from_secs_f64(wait));
        }
        if let Some(texture) = &self.texture {
            crate::ui::theme::paint_image(p, texture.id(), rect);
        }
    }
}

// Soft, overlapping lobes move through a warped coordinate field, so the
// light changes shape as it travels. All components loop at the same seam.
fn fill_frame(image: &mut ColorImage, time: f64, size: Vec2, color: [u8; 3]) {
    debug_assert_eq!(image.size, [WIDTH, HEIGHT]);
    let [red, green, blue] = color.map(f32::from);
    let t = (time.rem_euclid(PERIOD) / PERIOD) as f32 * std::f32::consts::TAU;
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
}

#[cfg(test)]
fn frame(time: f64, size: Vec2, color: [u8; 3]) -> ColorImage {
    let mut image = ColorImage::new([WIDTH, HEIGHT], Color32::WHITE);
    fill_frame(&mut image, time, size, color);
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

    #[test]
    fn reuses_pixel_buffer_and_sleeps_at_zero_fps_when_unfocused() {
        let ctx = egui::Context::default();
        let mut liquid = Liquid::default();
        let initial_ptr = liquid.buffer.pixels.as_ptr();
        let size = Vec2::new(BAR_WIDTH, COMPACT_HEIGHT);
        let rect = Rect::from_min_size(egui::Pos2::ZERO, size);

        let run_frame = |liquid: &mut Liquid, time: f64, focused: bool| -> Duration {
            let raw = egui::RawInput {
                screen_rect: Some(rect),
                time: Some(time),
                focused,
                ..Default::default()
            };
            let out = ctx.run(raw, |ctx| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::none())
                    .show(ctx, |ui| {
                        liquid.paint(ui.painter(), rect, size, default_glow_color(), true);
                    });
            });
            out.viewport_output
                .get(&egui::ViewportId::ROOT)
                .map_or(Duration::MAX, |v| v.repaint_delay)
        };

        // Focused frame animates (~33ms wake) and reuses preallocated pixel Vec once uploaded.
        let focused_delay = run_frame(&mut liquid, 0.0, true);
        assert!(focused_delay <= Duration::from_millis(40));
        let ptr_after_first = liquid.buffer.pixels.as_ptr();
        assert_eq!(initial_ptr, ptr_after_first);

        let focused_delay_2 = run_frame(&mut liquid, 0.05, true);
        assert!(focused_delay_2 <= Duration::from_millis(40));
        assert_eq!(ptr_after_first, liquid.buffer.pixels.as_ptr());
        let paused_phase = liquid.phase;
        assert!(paused_phase > 0.0);

        // Unfocused (e.g. pinned search bar on desktop): 0 FPS wakeups (`Duration::MAX`).
        let unfocused_delay = run_frame(&mut liquid, 0.10, false);
        assert_eq!(unfocused_delay, Duration::MAX);
        assert_eq!(liquid.phase, paused_phase);

        // Regaining focus 4 seconds later resumes from paused_phase without teleporting.
        let refocused_delay = run_frame(&mut liquid, 4.10, true);
        assert!(refocused_delay <= Duration::from_millis(40));
        assert_eq!(liquid.phase, paused_phase);
    }
}
