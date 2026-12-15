use super::*;
use crate::config::default_glow_color;
use crate::ui::liquid::Liquid;
use egui::ecolor::{hsv_from_rgb, rgb_from_hsv};

const PRESETS: [(&str, [u8; 3]); 7] = [
    ("冰蓝", default_glow_color()),
    ("薄荷", [125, 229, 204]),
    ("青柠", [194, 229, 125]),
    ("杏黄", [255, 207, 119]),
    ("珊瑚", [255, 163, 135]),
    ("樱粉", [255, 165, 205]),
    ("丁香", [193, 166, 255]),
];

pub(in crate::ui::app) struct Appearance {
    preview: Liquid,
    hsv: [f32; 3],
    hex: String,
}

fn to_rgb([h, s, v]: [f32; 3]) -> [u8; 3] {
    rgb_from_hsv((h, s, v)).map(|c| (c * 255.).round() as u8)
}

fn to_hsv(rgb: [u8; 3]) -> [f32; 3] {
    let (h, s, v) = hsv_from_rgb(rgb.map(|c| c as f32 / 255.));
    [h, s, v]
}

fn hex([r, g, b]: [u8; 3]) -> String {
    format!("#{r:02X}{g:02X}{b:02X}")
}

fn parse_hex(text: &str) -> Option<[u8; 3]> {
    let text = text.trim();
    let digits = text.strip_prefix('#').unwrap_or(text);
    if digits.len() != 6 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let [_, r, g, b] = u32::from_str_radix(digits, 16).ok()?.to_be_bytes();
    Some([r, g, b])
}

impl Appearance {
    pub(in crate::ui::app) fn new(color: [u8; 3]) -> Self {
        Self {
            preview: Liquid::default(),
            hsv: to_hsv(color),
            hex: hex(color),
        }
    }

    pub(in crate::ui::app) fn color(&self) -> [u8; 3] {
        to_rgb(self.hsv)
    }

    fn select(&mut self, color: [u8; 3]) {
        self.hsv = to_hsv(color);
        self.hex = hex(color);
    }

    pub(super) fn show(&mut self, ui: &mut Ui, compact: bool, palette: Palette) {
        let width = ui.available_width() - 6.;
        let (preview, _) = ui.allocate_exact_size(
            vec2(width, if compact { 58. } else { 112. }),
            Sense::hover(),
        );
        let (row, _) = ui.allocate_exact_size(vec2(width, 65.), Sense::hover());
        let step = width / PRESETS.len() as f32;
        for (i, (name, color)) in PRESETS.iter().copied().enumerate() {
            let rect = Rect::from_min_size(
                row.min + vec2(i as f32 * step, 0.),
                vec2(step, row.height()),
            );
            let resp = ui
                .interact(rect, ui.id().with(name), Sense::click())
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            if resp.clicked() {
                self.select(color);
            }
            let active = self.color() == color;
            let c = rect.center_top() + vec2(0., 21.);
            let p = ui.painter();
            p.circle_filled(c, 15., Color32::from_rgb(color[0], color[1], color[2]));
            if active || resp.hovered() || resp.has_focus() {
                p.circle_stroke(
                    c,
                    19.,
                    Stroke::new(1.6_f32, if active { palette.accent } else { palette.edge }),
                );
            }
            p.text(
                c + vec2(0., 33.),
                Align2::CENTER_CENTER,
                name,
                FontId::proportional(12.5),
                if active { palette.text } else { SECONDARY },
            );
        }
        if !compact {
            ui.add_space(6.);
        }
        let (tools, _) = ui.allocate_exact_size(vec2(width, 38.), Sense::hover());
        let label = tools.left_center();
        let [r, g, b] = self.color();
        let p = ui.painter();
        p.text(label, Align2::LEFT_CENTER, "自定义", bold(14.), INK);
        let field = Rect::from_center_size(label + vec2(134., 0.), vec2(140., 34.));
        p.rect_filled(field, 17., palette.surface);
        p.circle_filled(
            field.left_center() + vec2(19., 0.),
            10.,
            Color32::from_rgb(r, g, b),
        );
        p.circle_stroke(
            field.left_center() + vec2(19., 0.),
            10.,
            Stroke::new(1_f32, palette.edge),
        );
        let edit = ui.put(
            field.shrink2(vec2(4., 0.)).with_min_x(field.left() + 36.),
            egui::TextEdit::singleline(&mut self.hex)
                .frame(false)
                .font(FontId::monospace(14.))
                .vertical_align(egui::Align::Center)
                .margin(egui::Margin::ZERO),
        );
        let parsed = parse_hex(&self.hex);
        if edit.changed() {
            if let Some(color) = parsed {
                self.hsv = to_hsv(color);
            }
        }
        if edit.lost_focus() || (!edit.has_focus() && parsed.is_none()) {
            self.hex = hex(self.color());
        }
        let invalid = edit.has_focus() && parsed.is_none();
        let border = if invalid {
            DANGER
        } else if edit.has_focus() {
            palette.accent
        } else {
            palette.edge
        };
        ui.painter()
            .rect_stroke(field, 17., Stroke::new(1_f32, border));
        if invalid {
            ui.painter().text(
                field.right_center() + vec2(8., 0.),
                Align2::LEFT_CENTER,
                "例 #7DE5CC",
                FontId::proportional(12.),
                DANGER,
            );
        }
        let reset = Rect::from_center_size(tools.right_center() - vec2(45., 0.), vec2(90., 32.));
        if ui
            .put(
                reset,
                egui::Button::new(RichText::new("恢复默认").color(palette.text)).rounding(16.),
            )
            .clicked()
        {
            self.select(default_glow_color());
        }
        ui.add_space(4.);
        for (axis, label) in ["色相", "饱和度", "明度"].iter().enumerate() {
            if slider(ui, width, label, axis, &mut self.hsv, palette.accent) {
                self.hex = hex(self.color());
            }
        }
        // Keep the phase fixed while editing so only the chosen color changes.
        self.preview.paint(
            ui.painter(),
            preview,
            vec2(BAR_WIDTH, COMPACT_HEIGHT),
            self.color(),
            false,
        );
        let bar = preview.shrink2(if compact {
            vec2(24., 13.)
        } else {
            vec2(31., 33.)
        });
        let p = ui.painter();
        paint_card(
            p,
            bar,
            18.,
            Shadow {
                offset: vec2(0., 2.),
                blur: 9.,
                spread: 0.,
                color: palette.shadow_color(35),
            },
        );
        glyph(
            p,
            bar.left_center() + vec2(23., 0.),
            Glyph::Search,
            palette.accent,
        );
        p.text(
            bar.left_center() + vec2(44., 0.),
            Align2::LEFT_CENTER,
            "搜索应用、文件或正文",
            FontId::proportional(13.),
            MUTED,
        );
        glyph(
            p,
            bar.right_center() - vec2(24., 0.),
            Glyph::Sliders,
            SECONDARY,
        );
    }
}

fn slider(
    ui: &mut Ui,
    width: f32,
    label: &str,
    axis: usize,
    hsv: &mut [f32; 3],
    accent: Color32,
) -> bool {
    let (row, _) = ui.allocate_exact_size(vec2(width, 32.), Sense::hover());
    let area = row
        .with_min_x(row.left() + 55.)
        .with_max_x(row.right() - 48.);
    let resp = ui
        .interact(area, ui.id().with(label), Sense::click_and_drag())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    let track = area.shrink2(vec2(10., 11.));
    let old = hsv[axis];
    if let Some(pos) = resp.interact_pointer_pos() {
        hsv[axis] = egui::remap_clamp(pos.x, track.x_range(), 0.0..=1.0);
    }
    if resp.has_focus() {
        let delta = ui.input(|i| {
            i.key_pressed(egui::Key::ArrowRight) as i32 - i.key_pressed(egui::Key::ArrowLeft) as i32
        });
        let steps = if axis == 0 { 360. } else { 100. };
        hsv[axis] = (hsv[axis] + delta as f32 / steps).clamp(0., 1.);
    }
    let p = ui.painter();
    let [h, s, _] = *hsv;
    let color = |x| {
        let [r, g, b] = to_rgb(match axis {
            0 => [x, 1., 1.],
            1 => [h, x, 1.],
            _ => [h, s, x],
        });
        Color32::from_rgb(r, g, b)
    };
    let mut mesh = egui::Mesh::default();
    let steps = if axis == 0 { 6 } else { 1 };
    for i in 0..=steps {
        let t = i as f32 / steps as f32;
        let x = track.left() + t * track.width();
        mesh.colored_vertex(pos2(x, track.top()), color(t));
        mesh.colored_vertex(pos2(x, track.bottom()), color(t));
        if i > 0 {
            let k = i * 2;
            mesh.add_triangle(k - 2, k - 1, k);
            mesh.add_triangle(k, k - 1, k + 1);
        }
    }
    p.circle_filled(track.left_center(), 5., color(0.));
    p.circle_filled(track.right_center(), 5., color(1.));
    p.add(mesh);
    let thumb = track.left_center() + vec2(hsv[axis] * track.width(), 0.);
    p.circle_filled(thumb, 9., Color32::WHITE);
    p.circle_stroke(
        thumb,
        9.,
        Stroke::new(
            1_f32,
            if resp.hovered() || resp.dragged() || resp.has_focus() {
                accent
            } else {
                MUTED
            },
        ),
    );
    p.circle_filled(thumb, 6., color(hsv[axis]));
    p.text(
        row.left_center(),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(13.),
        SECONDARY,
    );
    let value = if axis == 0 {
        format!("{:.0}°", h * 360.)
    } else {
        format!("{:.0}%", hsv[axis] * 100.)
    };
    p.text(
        row.right_center(),
        Align2::RIGHT_CENTER,
        value,
        FontId::proportional(12.5),
        MUTED,
    );
    hsv[axis] != old
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_input_keeps_exact_rgb_and_rejects_partial_edits() {
        for (_, color) in PRESETS {
            assert_eq!(parse_hex(&hex(color)), Some(color));
            assert_eq!(Appearance::new(color).color(), color);
        }
        assert_eq!(parse_hex(" 09afFF "), Some([9, 175, 255]));
        for bad in ["#12", "中文", "##FFFFFF", "#00000000", "+abcde", "zzzzzz"] {
            assert_eq!(parse_hex(bad), None);
        }
    }
}
