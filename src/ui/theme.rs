use egui::{
    pos2, vec2, Align2, Color32, FontId, Painter, Pos2, Rect, Response, Sense, Stroke, Ui,
    UiBuilder,
};

pub const INK: Color32 = Color32::from_rgb(29, 34, 41);
pub const SECONDARY: Color32 = Color32::from_rgb(67, 77, 93);
pub const MUTED: Color32 = Color32::from_rgb(96, 105, 119);
pub const LINE: Color32 = Color32::from_rgb(231, 236, 246);
pub const DANGER: Color32 = Color32::from_rgb(184, 53, 77);
pub const READY: Color32 = Color32::from_rgb(20, 161, 123);
pub const SWITCH_OFF: Color32 = Color32::from_rgb(168, 181, 205);

#[derive(Clone, Copy)]
pub struct Palette {
    pub seed: [u8; 3],
    pub surface: Color32,
    pub edge: Color32,
    pub hover: Color32,
    pub selected: Color32,
    pub accent: Color32,
    pub text: Color32,
    pub primary: Color32,
    pub highlight: Color32,
    pub matched: Color32,
    pub shadow: Color32,
}

impl Palette {
    pub fn new(seed: [u8; 3]) -> Self {
        if seed == crate::config::default_glow_color() {
            return Self {
                seed,
                surface: Color32::from_rgb(246, 249, 253),
                edge: Color32::from_rgb(218, 226, 241),
                hover: Color32::from_rgb(238, 245, 253),
                selected: Color32::from_rgb(219, 236, 255),
                accent: Color32::from_rgb(43, 110, 202),
                text: Color32::from_rgb(25, 80, 156),
                primary: Color32::from_rgb(32, 95, 185),
                highlight: Color32::from_rgb(203, 230, 255),
                matched: Color32::from_rgb(12, 68, 130),
                shadow: Color32::from_rgb(31, 70, 111),
            };
        }
        let (h, s, _) = egui::ecolor::hsv_from_rgb(seed.map(|c| c as f32 / 255.));
        // Soft fills and dark accents share a hue. Desaturate near-grays
        // instead of assigning an arbitrary hue to black or white.
        let strength = (s * 2.6).min(1.);
        let tone = |sat: f32, value: f32| {
            let [r, g, b] = egui::ecolor::rgb_from_hsv((h, sat * strength, value))
                .map(|v| (v * 255.).round() as u8);
            Color32::from_rgb(r, g, b)
        };
        let tint = |amount: f32| tone(amount, 1. - amount * (0.6 - strength * 0.52));
        let ink = |value, limit: f32| {
            let rgb = tone(0.84, value);
            let [r, g, b, _] = egui::Rgba::from(rgb).to_array();
            let luminance = 0.2126 * r + 0.7152 * g + 0.0722 * b;
            let scale = (limit / luminance).min(1.);
            Color32::from(egui::Rgba::from_rgb(r * scale, g * scale, b * scale))
        };
        Self {
            seed,
            surface: tint(0.027),
            edge: tone(0.09, 0.906),
            hover: tint(0.067),
            selected: tint(0.15),
            accent: ink(0.78, 0.245),
            text: ink(0.60, 0.101),
            primary: ink(0.72, 0.165),
            highlight: tint(0.21),
            matched: ink(0.51, 0.071),
            shadow: ink(0.43, 0.062),
        }
    }

    pub fn logo(self) -> egui::ColorImage {
        let colors = (self.seed != crate::config::default_glow_color())
            .then(|| [self.accent, self.primary, self.text].map(|c| [c.r(), c.g(), c.b()]));
        egui::ColorImage::from_rgba_unmultiplied(
            [96, 96],
            &crate::platform::icon::search_mark(96, colors),
        )
    }

    pub fn shadow_color(self, alpha: u8) -> Color32 {
        let [r, g, b, _] = self.shadow.to_array();
        Color32::from_rgba_unmultiplied(r, g, b, alpha)
    }
}

pub fn bold(size: f32) -> FontId {
    FontId::new(size, egui::FontFamily::Name("bold".into()))
}

pub fn apply(ctx: &egui::Context, palette: Palette) {
    let mut v = egui::Visuals::light();
    v.panel_fill = Color32::TRANSPARENT;
    v.window_fill = Color32::WHITE;
    v.window_rounding = 16.0.into();
    v.extreme_bg_color = Color32::WHITE;
    v.override_text_color = Some(INK);
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, LINE);
    v.widgets.noninteractive.fg_stroke.color = MUTED;
    v.widgets.inactive.bg_fill = palette.hover;
    v.widgets.inactive.weak_bg_fill = palette.hover;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, palette.edge);
    v.widgets.hovered.bg_fill = palette.selected;
    v.widgets.hovered.weak_bg_fill = palette.selected;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, palette.accent);
    v.widgets.active.bg_fill = palette.selected;
    v.widgets.active.bg_stroke = Stroke::new(1.0_f32, palette.accent);
    v.widgets.active.weak_bg_fill = palette.selected;
    v.hyperlink_color = palette.text;
    v.selection.bg_fill = palette.highlight;
    v.selection.stroke = Stroke::new(1.45_f32, palette.text);
    v.text_cursor.stroke = Stroke::new(1.6_f32, palette.accent);
    ctx.set_visuals(v);
    ctx.style_mut(|s| {
        s.spacing.button_padding = vec2(10.0, 5.0);
        s.spacing.item_spacing = vec2(8.0, 6.0);
        s.spacing.scroll.bar_width = 6.0;
        s.spacing.scroll.floating_width = 3.0;
        s.interaction.selectable_labels = false;
    });
}

pub fn region(ui: &mut Ui, id: &str, rect: Rect) -> Ui {
    let mut child = ui.new_child(
        UiBuilder::new()
            .id_salt(id)
            .max_rect(rect)
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    child.set_clip_rect(rect.intersect(ui.clip_rect()));
    child
}

pub fn rule(p: &Painter, a: Pos2, b: Pos2) {
    p.line_segment([a, b], Stroke::new(1.0_f32, LINE));
}

pub fn paint_image(p: &Painter, tex: egui::TextureId, rect: Rect) {
    p.image(
        tex,
        rect,
        Rect::from_min_max(Pos2::ZERO, pos2(1., 1.)),
        Color32::WHITE,
    );
}

pub fn paint_card(p: &Painter, rect: Rect, rounding: f32, shadow: egui::Shadow) {
    p.add(shadow.as_shape(rect, rounding));
    p.rect_filled(rect, rounding, Color32::WHITE);
}

pub fn badge(
    p: &Painter,
    rect: Rect,
    rounding: f32,
    bg: Color32,
    text: &str,
    font: FontId,
    fg: Color32,
) {
    p.rect_filled(rect, rounding, bg);
    p.text(rect.center(), Align2::CENTER_CENTER, text, font, fg);
}

pub fn primary_button(palette: Palette, label: &str, min_width: f32) -> egui::Button<'static> {
    egui::Button::new(egui::RichText::new(label).size(13.).color(Color32::WHITE))
        .min_size(vec2(min_width, 34.))
        .fill(palette.primary)
        .rounding(17.)
}

pub fn key(p: &Painter, rect: Rect, label: &str) {
    p.rect(
        rect,
        6.0,
        Color32::WHITE,
        Stroke::new(1.0_f32, Color32::from_gray(224)),
    );
    p.text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        FontId::proportional(11.5),
        MUTED,
    );
}

pub fn line_text(p: &Painter, rect: Rect, text: &str, font: FontId, color: Color32) {
    let job = egui::text::LayoutJob::simple_singleline(text.to_owned(), font, color);
    paint_line(p, rect, job);
}

pub fn paint_line(p: &Painter, rect: Rect, mut job: egui::text::LayoutJob) {
    job.wrap.max_width = rect.width().max(1.0);
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    let galley = p.layout_job(job);
    p.galley(
        pos2(rect.left(), rect.center().y - galley.size().y * 0.5),
        galley,
        INK,
    );
}

#[derive(Copy, Clone)]
pub enum Glyph {
    Pin,
    Sliders,
    Palette,
    Close,
    Preview,
    Folder,
    Document,
    Copy,
    Exclude,
    Back,
    Search,
    Enter,
}

pub fn glyph(p: &Painter, c: Pos2, kind: Glyph, color: Color32) {
    let stroke = Stroke::new(1.55_f32, color);
    let at = |x, y| c + vec2(x, y);
    let line = |x, y, u, v| {
        p.line_segment([at(x, y), at(u, v)], stroke);
    };
    let path = |points: &[(f32, f32)]| {
        p.add(egui::Shape::line(
            points.iter().map(|&(x, y)| at(x, y)).collect(),
            stroke,
        ));
    };
    match kind {
        Glyph::Pin => {
            path(&[
                (1., -8.),
                (8., -1.),
                (6., -1.),
                (2., 3.),
                (2., 6.),
                (-6., -2.),
                (-3., -2.),
                (1., -6.),
                (1., -8.),
            ]);
            line(-2., 2., -7., 7.);
        }
        Glyph::Palette => {
            p.circle_stroke(c, 8., stroke);
            for (x, y) in [(-4., 0.), (-1., -4.), (4., -2.)] {
                p.circle_filled(at(x, y), 1.4, color);
            }
            p.circle_stroke(at(2., 3.), 1.6, stroke);
        }
        Glyph::Sliders => {
            for (x, y) in [(3., -5.0), (-3., 0.), (2., 5.)] {
                line(-8., y, x - 1.8, y);
                line(x + 1.8, y, 8., y);
                p.circle_stroke(at(x, y), 1.8, stroke);
            }
        }
        Glyph::Close => {
            line(-4., -4., 4., 4.);
            line(-4., 4., 4., -4.);
        }
        Glyph::Preview => {
            p.rect_stroke(Rect::from_center_size(c, vec2(16., 13.)), 2.5, stroke);
            line(1.5, -6., 1.5, 6.);
        }
        Glyph::Folder => {
            path(&[
                (-8., -3.),
                (-8., -5.),
                (-7., -6.),
                (-2., -6.),
                (0., -4.),
                (7., -4.),
                (8., -3.),
                (8., 5.),
                (7., 6.),
                (-7., 6.),
                (-8., 5.),
                (-8., -3.),
            ]);
            line(-8., -1.5, 8., -1.5);
        }
        Glyph::Document => {
            path(&[
                (-6., -8.),
                (2., -8.),
                (6., -4.),
                (6., 8.),
                (-6., 8.),
                (-6., -8.),
            ]);
            line(-3., 0., 3., 0.);
            line(-3., 3.5, 1., 3.5);
        }
        Glyph::Copy => {
            p.rect_stroke(Rect::from_min_max(at(-3., -3.), at(7., 7.)), 2., stroke);
            path(&[
                (-6., 3.),
                (-7., 2.),
                (-7., -6.),
                (-6., -7.),
                (2., -7.),
                (3., -6.),
            ]);
        }
        Glyph::Exclude => {
            p.circle_stroke(c, 7.5, stroke);
            line(-5., -5., 5., 5.);
        }
        Glyph::Back => {
            line(-7., 0., 7., 0.);
            path(&[(-1., -6.), (-7., 0.), (-1., 6.)]);
        }
        Glyph::Enter => {
            path(&[(6., -5.), (6., 0.), (5., 1.), (4., 2.), (-6., 2.)]);
            path(&[(-2., -2.), (-6., 2.), (-2., 6.)]);
        }
        Glyph::Search => {
            p.circle_stroke(at(-1.5, -1.5), 5.8, stroke);
            line(2.7, 2.7, 7., 7.);
        }
    }
}

pub fn action(ui: &mut Ui, id: &str, rect: Rect, icon: Glyph, tip: &str, active: bool) -> Response {
    let resp = ui
        .interact(rect, ui.id().with(id), Sense::click())
        .on_hover_text(tip)
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    if active || resp.hovered() {
        ui.painter().rect_filled(
            rect,
            rect.height() / 2.,
            if active {
                ui.visuals().widgets.active.bg_fill
            } else {
                ui.visuals().widgets.inactive.bg_fill
            },
        );
    }
    glyph(
        ui.painter(),
        rect.center(),
        icon,
        if active {
            ui.visuals().selection.stroke.color
        } else {
            SECONDARY
        },
    );
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mint_recolors_the_logo_selection_and_controls() {
        let mint = Palette::new([125, 229, 204]);
        let ctx = egui::Context::default();
        apply(&ctx, mint);
        let style = ctx.style();
        assert_eq!(style.visuals.widgets.active.bg_fill, mint.selected);
        assert_eq!(style.visuals.text_cursor.stroke.color, mint.accent);
        for c in [
            mint.accent,
            mint.selected,
            mint.text,
            mint.primary,
            mint.highlight,
        ] {
            assert!(c.g() > c.b() && c.b() > c.r());
        }
        let logo = mint.logo();
        let opaque: Vec<_> = logo.pixels.iter().filter(|p| p.a() == 255).collect();
        assert!(!opaque.is_empty());
        assert!(opaque.iter().all(|p| p.g() > p.b() && p.b() > p.r()));
        let ice = Palette::new(crate::config::default_glow_color());
        apply(&ctx, ice);
        assert_eq!(ctx.style().visuals.widgets.active.bg_fill, ice.selected);
        assert_ne!(mint.selected, ice.selected);
    }

    #[test]
    fn contrasting_foregrounds_for_arbitrary_theme_colors() {
        let lum = |c| {
            let [r, g, b, _] = egui::Rgba::from(c).to_array();
            0.2126 * r + 0.7152 * g + 0.0722 * b
        };
        let contrast = |fg, bg| (lum(bg) + 0.05) / (lum(fg) + 0.05);
        for r in (0..=255).step_by(17) {
            for g in (0..=255).step_by(17) {
                for b in (0..=255).step_by(17) {
                    let p = Palette::new([r, g, b]);
                    assert!(contrast(p.text, p.selected) >= 4.5);
                    assert!(contrast(p.matched, p.highlight) >= 4.5);
                    assert!(contrast(p.primary, Color32::WHITE) >= 4.5);
                    assert!(contrast(p.accent, Color32::WHITE) >= 3.);
                }
            }
        }
    }
}
