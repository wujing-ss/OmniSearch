use super::shell_icon::{top_down_bgra_bmi, GdiObjGuard};
use windows_sys::Win32::Graphics::Gdi::{CreateBitmap, CreateDIBSection, DIB_RGB_COLORS, HGDIOBJ};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateIconIndirect, LoadIconW, HICON, ICONINFO, IDI_APPLICATION,
};

fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn sdf_rounded_box(px: f32, py: f32, bx: f32, by: f32, r: f32) -> f32 {
    let qx = px.abs() - bx + r;
    let qy = py.abs() - by + r;
    let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    let inside = qx.max(qy).min(0.0);
    outside + inside - r
}

fn sdf_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let pax = px - ax;
    let pay = py - ay;
    let bax = bx - ax;
    let bay = by - ay;
    let denom = bax * bax + bay * bay;
    let h = if denom > 0.0 {
        ((pax * bax + pay * bay) / denom).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let dx = pax - bax * h;
    let dy = pay - bay * h;
    (dx * dx + dy * dy).sqrt()
}

pub fn generate_icon_rgba(size: u32) -> Vec<u8> {
    render_logo(size, true, None)
}

pub fn search_mark(size: u32, colors: Option<[[u8; 3]; 3]>) -> Vec<u8> {
    render_logo(size, false, colors)
}

fn render_logo(size: u32, tile: bool, colors: Option<[[u8; 3]; 3]>) -> Vec<u8> {
    let [start, mid, end] = colors
        .unwrap_or([[21, 154, 245], [42, 109, 220], [93, 113, 233]])
        .map(|rgb| rgb.map(f32::from));
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    let aa = 2.0 / size as f32;

    for py_idx in 0..size {
        for px_idx in 0..size {
            let nx = ((px_idx as f32 + 0.5) / size as f32) * 2.0 - 1.0;
            let ny = ((py_idx as f32 + 0.5) / size as f32) * 2.0 - 1.0;

            // The search bar uses the same silhouette as the tray tile, with
            // the color on the lens itself instead of the background.
            let scale = if tile { 0.77 } else { 1. };
            let (x, y) = (nx / scale, ny / scale);
            let radius = (x + 0.14).hypot(y - 0.01);
            let ring = (radius - 0.51).abs() - 0.094;
            let handle = sdf_segment(x, y, 0.23, 0.38, 0.60, 0.75) - 0.107;
            // Four concave arcs form a glint in the opening of the ring.
            let (dx, dy) = ((x - 0.42).abs(), (y + 0.49).abs());
            let star = (0.41 - (0.41 - dx).hypot(0.41 - dy)).max(dx.max(dy) - 0.41);
            let cut = 0.48 - dx.hypot(dy);
            let distance = ring.max(cut).min(handle).min(star);
            let coverage = 1. - smoothstep(-aa, aa, distance * scale);

            let t = ((nx + 1.) * 0.5 - ny * 0.19).clamp(0., 1.);
            let u = (2. * t).min(1.);
            let v = (2. * t - 1.).max(0.);
            let channel = |i: usize| {
                let c = (start[i] * (1. - u) + mid[i] * u) * (1. - v) + end[i] * v;
                if tile {
                    c + (255. - c) * coverage
                } else {
                    c
                }
            };
            let [r, g, b] = [channel(0), channel(1), channel(2)];
            let bg_alpha = if tile {
                1. - smoothstep(-aa, aa, sdf_rounded_box(nx, ny, 0.94, 0.94, 0.47))
            } else {
                coverage
            };

            let offset = ((py_idx * size + px_idx) * 4) as usize;
            rgba[offset] = r.round().clamp(0.0, 255.0) as u8;
            rgba[offset + 1] = g.round().clamp(0.0, 255.0) as u8;
            rgba[offset + 2] = b.round().clamp(0.0, 255.0) as u8;
            rgba[offset + 3] = (bg_alpha * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }

    rgba
}

pub fn create_egui_icon() -> egui::IconData {
    let size = 64u32;
    egui::IconData {
        rgba: generate_icon_rgba(size),
        width: size,
        height: size,
    }
}

pub fn create_tray_hicon() -> HICON {
    try_create_tray_hicon(32)
        .unwrap_or_else(|| unsafe { LoadIconW(std::ptr::null_mut(), IDI_APPLICATION) })
}

fn try_create_tray_hicon(size: i32) -> Option<HICON> {
    let rgba = generate_icon_rgba(size as u32);
    let bmi = top_down_bgra_bmi(size, size);
    unsafe {
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let hbm_color = CreateDIBSection(
            std::ptr::null_mut(),
            &bmi,
            DIB_RGB_COLORS,
            &mut bits,
            std::ptr::null_mut(),
            0,
        );
        let _color_guard = GdiObjGuard(hbm_color as HGDIOBJ);
        if hbm_color.is_null() || bits.is_null() {
            return None;
        }

        let dst = std::slice::from_raw_parts_mut(bits as *mut u8, (size * size * 4) as usize);
        for (dst_px, src_px) in dst
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(rgba.as_chunks::<4>().0)
        {
            // RGBA -> BGRA
            dst_px.copy_from_slice(&[src_px[2], src_px[1], src_px[0], src_px[3]]);
        }

        let hbm_mask = CreateBitmap(size, size, 1, 1, std::ptr::null());
        let _mask_guard = GdiObjGuard(hbm_mask as HGDIOBJ);
        if hbm_mask.is_null() {
            return None;
        }

        let icon_info = ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: hbm_mask,
            hbmColor: hbm_color,
        };
        let hicon = CreateIconIndirect(&icon_info);
        (!hicon.is_null()).then_some(hicon)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_generate_icon_rgba_shape() {
        let size = 32u32;
        let rgba = generate_icon_rgba(size);
        assert_eq!(rgba.len(), (size * size * 4) as usize);

        // Top-left corner outside squircle must be transparent
        assert_eq!(rgba[3], 0);

        // Center-ish pixel should be opaque
        let center_idx = (((size / 2) * size + (size / 2)) * 4) as usize;
        assert_eq!(rgba[center_idx + 3], 255);

        // Should contain bright white magnifying glass pixels
        let has_white = rgba
            .as_chunks::<4>()
            .0
            .iter()
            .any(|p| p[0] > 240 && p[1] > 240 && p[2] > 240 && p[3] > 200);
        assert!(has_white);
    }
}
