use std::path::{Path, PathBuf};
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::Graphics::Gdi::{
    DeleteObject, GetDC, GetDIBits, GetObjectW, ReleaseDC, BITMAP, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, DIB_RGB_COLORS, HDC, HGDIOBJ,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
use windows_sys::Win32::UI::Shell::{
    SHGetFileInfoW, SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON, SHGFI_PIDL, SHGFI_USEFILEATTRIBUTES,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, HICON, ICONINFO};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum IconCacheKey {
    ByPath(PathBuf),
    Image(PathBuf),
    App(PathBuf),
    ByExt(String),
    Directory,
}

#[derive(Debug, Clone)]
pub struct RawRgbaIcon {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

struct IconGuard(HICON);

impl Drop for IconGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                DestroyIcon(self.0);
            }
        }
    }
}

pub(crate) struct GdiObjGuard(pub(crate) HGDIOBJ);

impl Drop for GdiObjGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                DeleteObject(self.0);
            }
        }
    }
}

struct DcGuard(HDC);

impl Drop for DcGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                ReleaseDC(std::ptr::null_mut() as HWND, self.0);
            }
        }
    }
}

/// Classify a search hit into a deduplicated Windows shell icon cache key.
/// `.lnk` / `.exe` / `.ico` / `.url` / `.appref-ms` carry per-file icons and must be keyed by path.
pub fn icon_key_for_hit(path: &Path, ext: &str, is_dir: bool) -> IconCacheKey {
    if is_dir {
        return IconCacheKey::Directory;
    }
    let normalized = if !ext.trim().is_empty() {
        ext.trim().trim_start_matches('.').to_ascii_lowercase()
    } else {
        path.extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase()
    };

    match normalized.as_str() {
        ext if crate::ocr::FORMATS.contains(&ext) => IconCacheKey::Image(path.to_owned()),
        "lnk" | "exe" | "ico" | "url" | "appref-ms" => IconCacheKey::ByPath(path.to_path_buf()),
        _ => IconCacheKey::ByExt(normalized),
    }
}

/// Extract a 32x32 Windows Shell icon for the given cache key and convert it to unmultiplied RGBA.
/// Must be called from a thread initialized with COM STA (`ComStaGuard::enter`) for `.lnk` resolution.
pub fn extract_icon_rgba(key: &IconCacheKey) -> Option<RawRgbaIcon> {
    let (wide_path, file_attrs, flags) = match key {
        IconCacheKey::Image(path) => return crate::ocr::pixels(path, 80).ok(),
        IconCacheKey::App(_) => (Vec::new(), 0, SHGFI_ICON | SHGFI_LARGEICON | SHGFI_PIDL),
        IconCacheKey::ByPath(path) => (
            super::to_wide_null(path),
            0u32,
            // Read the real file/shortcut target without shortcut overlay arrow.
            SHGFI_ICON | SHGFI_LARGEICON,
        ),
        IconCacheKey::ByExt(ext) => {
            let dummy = if ext.is_empty() {
                "file".to_string()
            } else {
                format!("file.{ext}")
            };
            (
                super::to_wide_null(&dummy),
                FILE_ATTRIBUTE_NORMAL,
                SHGFI_ICON | SHGFI_LARGEICON | SHGFI_USEFILEATTRIBUTES,
            )
        }
        IconCacheKey::Directory => (
            super::to_wide_null("folder"),
            FILE_ATTRIBUTE_DIRECTORY,
            SHGFI_ICON | SHGFI_LARGEICON | SHGFI_USEFILEATTRIBUTES,
        ),
    };

    let shell_id = match key {
        IconCacheKey::App(path) => Some(super::apps::ShellId::parse(path).ok()?),
        _ => None,
    };
    let mut sfi: SHFILEINFOW = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        SHGetFileInfoW(
            shell_id
                .as_ref()
                .map_or(wide_path.as_ptr(), |id| id.as_ptr()),
            file_attrs,
            &mut sfi,
            std::mem::size_of::<SHFILEINFOW>() as u32,
            flags,
        )
    };
    let icon_guard = IconGuard(sfi.hIcon);
    if ok == 0 || icon_guard.0.is_null() {
        return None;
    }

    hicon_to_rgba(icon_guard.0)
}

fn get_bitmap(hbm: HGDIOBJ) -> Option<BITMAP> {
    let mut bm: BITMAP = unsafe { std::mem::zeroed() };
    let got = unsafe {
        GetObjectW(
            hbm,
            std::mem::size_of::<BITMAP>() as i32,
            &mut bm as *mut _ as *mut _,
        )
    };
    (got != 0).then_some(bm)
}

pub(crate) fn top_down_bgra_bmi(width: i32, height: i32) -> BITMAPINFO {
    let mut bmi: BITMAPINFO = unsafe { std::mem::zeroed() };
    bmi.bmiHeader = BITMAPINFOHEADER {
        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: width,
        biHeight: -height, // negative height ensures top-down row order
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB,
        ..unsafe { std::mem::zeroed() }
    };
    bmi
}

fn hicon_to_rgba(hicon: HICON) -> Option<RawRgbaIcon> {
    let mut icon_info: ICONINFO = unsafe { std::mem::zeroed() };
    if unsafe { GetIconInfo(hicon, &mut icon_info) } == 0 {
        return None;
    }
    let _color_guard = GdiObjGuard(icon_info.hbmColor as HGDIOBJ);
    let _mask_guard = GdiObjGuard(icon_info.hbmMask as HGDIOBJ);

    let hdc = DcGuard(unsafe { GetDC(std::ptr::null_mut() as HWND) });
    if hdc.0.is_null() {
        return None;
    }

    if !icon_info.hbmColor.is_null() {
        let bm = get_bitmap(icon_info.hbmColor as HGDIOBJ)?;
        let width = bm.bmWidth;
        let height = bm.bmHeight.abs();
        if !(1..=256).contains(&width) || !(1..=256).contains(&height) {
            return None;
        }

        let mut bgra =
            read_dib_top_down_32bpp(hdc.0, icon_info.hbmColor as HGDIOBJ, width, height)?;

        let mask_bgra =
            if !bgra.as_chunks::<4>().0.iter().any(|p| p[3] != 0) && !icon_info.hbmMask.is_null() {
                get_bitmap(icon_info.hbmMask as HGDIOBJ)
                    .filter(|m| m.bmWidth == width && m.bmHeight.abs() >= height)
                    .and_then(|m| {
                        let mh = m.bmHeight.abs().min(512);
                        read_dib_top_down_32bpp(hdc.0, icon_info.hbmMask as HGDIOBJ, width, mh)
                    })
            } else {
                None
            };

        apply_legacy_mask_if_all_alpha_zero(&mut bgra, mask_bgra.as_deref());

        for px in bgra.as_chunks_mut::<4>().0 {
            px.swap(0, 2); // BGRA -> RGBA
        }

        Some(RawRgbaIcon {
            width: width as usize,
            height: height as usize,
            rgba: bgra,
        })
    } else if !icon_info.hbmMask.is_null() {
        // Pure monochrome HICON: hbmMask stacks top AND mask + bottom XOR mask.
        let mask_bm = get_bitmap(icon_info.hbmMask as HGDIOBJ)?;
        let width = mask_bm.bmWidth;
        let mask_h = mask_bm.bmHeight.abs();
        let icon_h = if mask_h >= width * 2 {
            mask_h / 2
        } else {
            mask_h
        };
        if !(1..=256).contains(&width) || !(1..=256).contains(&icon_h) || mask_h > 512 {
            return None;
        }

        let mask_bgra =
            read_dib_top_down_32bpp(hdc.0, icon_info.hbmMask as HGDIOBJ, width, mask_h)?;
        let pixel_count = (width * icon_h) as usize;
        let mut rgba = vec![0u8; pixel_count * 4];
        let has_xor = mask_h >= icon_h * 2;
        for i in 0..pixel_count {
            let and_white = mask_bgra[i * 4] != 0;
            let xor_white = if has_xor {
                mask_bgra[(i + pixel_count) * 4] != 0
            } else {
                false
            };
            let px = &mut rgba[i * 4..(i + 1) * 4];
            match (and_white, xor_white) {
                (true, false) => px.copy_from_slice(&[0, 0, 0, 0]),
                (false, false) => px.copy_from_slice(&[0, 0, 0, 255]),
                (false, true) => px.copy_from_slice(&[255, 255, 255, 255]),
                (true, true) => px.copy_from_slice(&[32, 32, 32, 255]),
            }
        }
        Some(RawRgbaIcon {
            width: width as usize,
            height: icon_h as usize,
            rgba,
        })
    } else {
        None
    }
}

fn read_dib_top_down_32bpp(hdc: HDC, hbm: HGDIOBJ, width: i32, height: i32) -> Option<Vec<u8>> {
    let mut bmi = top_down_bgra_bmi(width, height);

    let mut buf = vec![0u8; (width as usize) * (height as usize) * 4];
    let lines = unsafe {
        GetDIBits(
            hdc,
            hbm as _,
            0,
            height as u32,
            buf.as_mut_ptr() as *mut _,
            &mut bmi,
            DIB_RGB_COLORS,
        )
    };
    if lines == 0 {
        None
    } else {
        Some(buf)
    }
}

/// Some legacy `.exe` icons store valid RGB in `hbmColor` with all alpha bytes = 0.
/// When that happens, reconstruct transparency from `hbmMask` (mask black = opaque, white = transparent).
pub fn apply_legacy_mask_if_all_alpha_zero(bgra: &mut [u8], mask_bgra: Option<&[u8]>) {
    if bgra.as_chunks::<4>().0.iter().any(|p| p[3] != 0) {
        return;
    }

    if let Some(mask) = mask_bgra {
        if mask.len() >= bgra.len() {
            for (px, m) in bgra
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(mask.as_chunks::<4>().0)
            {
                let is_opaque = m[0] == 0 && m[1] == 0 && m[2] == 0;
                if is_opaque {
                    px[3] = 255;
                } else {
                    px.copy_from_slice(&[0, 0, 0, 0]);
                }
            }
            return;
        }
    }

    for px in bgra.as_chunks_mut::<4>().0 {
        px[3] = 255;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetGuiResources, GR_GDIOBJECTS,
    };

    static SHELL_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn test_icon_key_classification() {
        assert_eq!(
            icon_key_for_hit(Path::new(r"C:\Dir"), "", true),
            IconCacheKey::Directory
        );
        assert_eq!(
            icon_key_for_hit(Path::new(r"C:\Users\Desktop\WeChat.lnk"), "LNK", false),
            IconCacheKey::ByPath(PathBuf::from(r"C:\Users\Desktop\WeChat.lnk"))
        );
        assert_eq!(
            icon_key_for_hit(Path::new(r"D:\App\foo.EXE"), "", false),
            IconCacheKey::ByPath(PathBuf::from(r"D:\App\foo.EXE"))
        );
        assert_eq!(
            icon_key_for_hit(Path::new(r"D:\Docs\report.DOCX"), "DOCX", false),
            IconCacheKey::ByExt("docx".to_string())
        );
        assert_eq!(
            icon_key_for_hit(Path::new(r"D:\Docs\notes.txt"), "", false),
            IconCacheKey::ByExt("txt".to_string())
        );
    }

    #[test]
    fn test_legacy_zero_alpha_mask_fallback() {
        // 2 pixels: both have alpha=0; first mask pixel is black (opaque), second is white (transparent).
        let mut bgra = vec![10, 20, 30, 0, 40, 50, 60, 0];
        let mask = vec![0, 0, 0, 0, 255, 255, 255, 0];
        apply_legacy_mask_if_all_alpha_zero(&mut bgra, Some(&mask));
        assert_eq!(&bgra[0..4], &[10, 20, 30, 255]);
        assert_eq!(&bgra[4..8], &[0, 0, 0, 0]);

        // Modern 32-bit icon with non-zero alpha must remain untouched.
        let mut modern = vec![10, 20, 30, 128, 40, 50, 60, 0];
        apply_legacy_mask_if_all_alpha_zero(&mut modern, Some(&mask));
        assert_eq!(&modern[0..4], &[10, 20, 30, 128]);
        assert_eq!(&modern[4..8], &[40, 50, 60, 0]);
    }

    #[test]
    fn test_extract_system_icons_dir_ext_and_real_exe() {
        let _guard = SHELL_TEST_LOCK.lock().unwrap();
        let _com = crate::platform::ComStaGuard::enter();

        for key in [
            IconCacheKey::Directory,
            IconCacheKey::ByExt("txt".to_string()),
            IconCacheKey::ByExt("docx".to_string()),
            IconCacheKey::ByPath(std::env::current_exe().expect("current_exe")),
        ] {
            let raw = extract_icon_rgba(&key)
                .unwrap_or_else(|| panic!("system icon should extract for {key:?}"));
            assert!(raw.width >= 16 && raw.height >= 16);
            assert_eq!(raw.rgba.len(), raw.width * raw.height * 4);
            let has_visible_pixel = raw.rgba.as_chunks::<4>().0.iter().any(|p| p[3] > 0);
            assert!(has_visible_pixel, "icon for {key:?} must not be blank");
        }
    }

    #[test]
    fn test_zero_gdi_handle_leak_over_hundreds_of_extractions() {
        let _guard = SHELL_TEST_LOCK.lock().unwrap();
        let _com = crate::platform::ComStaGuard::enter();
        let exe = std::env::current_exe().expect("current_exe");

        // Warm up Shell's process-wide icon cache once before baseline snapshot.
        let _ = extract_icon_rgba(&IconCacheKey::Directory);
        let _ = extract_icon_rgba(&IconCacheKey::ByExt("txt".to_string()));
        let _ = extract_icon_rgba(&IconCacheKey::ByPath(exe.clone()));

        let before = unsafe { GetGuiResources(GetCurrentProcess(), GR_GDIOBJECTS) };
        for i in 0..300 {
            let key = match i % 4 {
                0 => IconCacheKey::Directory,
                1 => IconCacheKey::ByExt("txt".to_string()),
                2 => IconCacheKey::ByExt("pdf".to_string()),
                _ => IconCacheKey::ByPath(exe.clone()),
            };
            let _ = extract_icon_rgba(&key);
        }
        let after = unsafe { GetGuiResources(GetCurrentProcess(), GR_GDIOBJECTS) };

        assert!(
            after <= before + 4,
            "GDI handle count grew after 300 icon extractions: before={before}, after={after}"
        );
    }
}
