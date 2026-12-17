use std::ffi::c_void;
use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, POINT, SIZE};
use windows_sys::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_TRANSITIONS_FORCEDISABLED};
use windows_sys::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, SelectObject, AC_SRC_ALPHA,
    AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS, HBITMAP, HDC,
    HGDIOBJ,
};
use windows_sys::Win32::System::Threading::{
    AttachThreadInput, GetCurrentProcessId, GetCurrentThread, GetCurrentThreadId,
    SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, EnumWindows, GetForegroundWindow, GetWindowLongW, GetWindowTextW,
    GetWindowThreadProcessId, IsWindowVisible, SetForegroundWindow, SetWindowLongW, SetWindowPos,
    ShowWindow, UpdateLayeredWindow, GWL_EXSTYLE, HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_HIDE, ULW_ALPHA, WS_EX_LAYERED,
};

struct EnumState {
    target_pid: u32,
    found_hwnd: isize,
}

unsafe extern "system" fn enum_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let state = &mut *(lparam as *mut EnumState);
    let mut pid: u32 = 0;
    GetWindowThreadProcessId(hwnd, &mut pid);
    if pid == state.target_pid {
        let mut buf = [0u16; 64];
        let len = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        if len > 0 {
            let title = String::from_utf16_lossy(&buf[..len as usize]);
            if title == "OmniSearch" {
                state.found_hwnd = hwnd as isize;
                return 0;
            }
        }
    }
    1
}

pub fn find_omnisearch_hwnd() -> isize {
    unsafe {
        let mut state = EnumState {
            target_pid: GetCurrentProcessId(),
            found_hwnd: 0,
        };
        EnumWindows(
            Some(enum_windows_proc),
            (&mut state as *mut EnumState) as LPARAM,
        );
        state.found_hwnd
    }
}

pub fn window_level(pinned: bool) -> egui::WindowLevel {
    if pinned {
        egui::WindowLevel::AlwaysOnTop
    } else {
        egui::WindowLevel::Normal
    }
}

pub fn configure_layered_window(hwnd_raw: isize) {
    if hwnd_raw == 0 {
        return;
    }
    let hwnd = hwnd_raw as HWND;
    unsafe {
        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if ex & WS_EX_LAYERED == 0 {
            SetWindowLongW(hwnd, GWL_EXSTYLE, (ex | WS_EX_LAYERED) as i32);
        }
        // Disable DWM show/hide transition animations so they never fight or
        // ghost against our own UpdateLayeredWindow reveal fade.
        let disable: BOOL = 1;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_TRANSITIONS_FORCEDISABLED as u32,
            (&disable as *const BOOL).cast::<c_void>(),
            std::mem::size_of::<BOOL>() as u32,
        );
    }
}

pub fn is_window_visible(hwnd_raw: isize) -> bool {
    if hwnd_raw == 0 {
        return false;
    }
    unsafe { IsWindowVisible(hwnd_raw as HWND) != 0 }
}

/// Updates Z-order directly via SetWindowPos instead of winit's `set_window_level`,
/// because winit rewrites GWL_EXSTYLE and strips WS_EX_LAYERED on every change.
pub fn set_window_topmost(hwnd_raw: isize, pinned: bool) {
    if hwnd_raw == 0 {
        return;
    }
    let hwnd = hwnd_raw as HWND;
    let insert_after = if pinned { HWND_TOPMOST } else { HWND_NOTOPMOST };
    unsafe {
        SetWindowPos(
            hwnd,
            insert_after,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

pub fn show_and_focus_window(hwnd_raw: isize, pinned: bool) {
    if hwnd_raw == 0 {
        return;
    }
    let hwnd = hwnd_raw as HWND;
    unsafe {
        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if ex & WS_EX_LAYERED == 0 {
            SetWindowLongW(hwnd, GWL_EXSTYLE, (ex | WS_EX_LAYERED) as i32);
        }

        let show_flag = if IsWindowVisible(hwnd) != 0 {
            0
        } else {
            SWP_SHOWWINDOW
        };
        if pinned {
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | show_flag,
            );
        } else {
            // Momentarily raise to topmost then drop back to normal so Windows
            // reliably brings an unpinned launcher above other windows without
            // stripping WS_EX_LAYERED.
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | show_flag,
            );
            SetWindowPos(hwnd, HWND_NOTOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
        }

        let fg_hwnd = GetForegroundWindow();
        let fg_tid = if !fg_hwnd.is_null() {
            GetWindowThreadProcessId(fg_hwnd, std::ptr::null_mut())
        } else {
            0
        };
        let cur_tid = GetCurrentThreadId();

        let attached = fg_tid != 0 && fg_tid != cur_tid;
        if attached {
            AttachThreadInput(cur_tid, fg_tid, 1);
        }
        SetForegroundWindow(hwnd);
        BringWindowToTop(hwnd);
        if attached {
            AttachThreadInput(cur_tid, fg_tid, 0);
        }
    }
}

#[cfg(test)]
pub fn wake_and_focus_window(hwnd_raw: isize) {
    if hwnd_raw == 0 {
        return;
    }
    let pinned = unsafe {
        GetWindowLongW(hwnd_raw as HWND, GWL_EXSTYLE) as u32
            & windows_sys::Win32::UI::WindowsAndMessaging::WS_EX_TOPMOST
            != 0
    };
    show_and_focus_window(hwnd_raw, pinned);
}

pub fn set_current_thread_below_normal_priority() {
    unsafe {
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

/// Reusable bottom-up DIB for Windows' premultiplied BGRA compositor.
pub struct LayeredSurface {
    mem_dc: HDC,
    bitmap: HBITMAP,
    old_bitmap: HGDIOBJ,
    bits: *mut u8,
    width: u32,
    height: u32,
}

impl Default for LayeredSurface {
    fn default() -> Self {
        Self {
            mem_dc: std::ptr::null_mut(),
            bitmap: std::ptr::null_mut(),
            old_bitmap: std::ptr::null_mut(),
            bits: std::ptr::null_mut(),
            width: 0,
            height: 0,
        }
    }
}

impl LayeredSurface {
    fn release_bitmap(&mut self) {
        unsafe {
            if !self.mem_dc.is_null() && !self.old_bitmap.is_null() {
                SelectObject(self.mem_dc, self.old_bitmap);
                self.old_bitmap = std::ptr::null_mut();
            }
            if !self.bitmap.is_null() {
                DeleteObject(self.bitmap as HGDIOBJ);
                self.bitmap = std::ptr::null_mut();
            }
        }
        self.bits = std::ptr::null_mut();
        self.width = 0;
        self.height = 0;
    }

    fn ensure_surface(&mut self, width: u32, height: u32) -> bool {
        if width == 0 || height == 0 || width > i32::MAX as u32 || height > i32::MAX as u32 {
            return false;
        }
        if self.width == width && self.height == height && !self.bits.is_null() {
            return true;
        }
        self.release_bitmap();
        unsafe {
            if self.mem_dc.is_null() {
                self.mem_dc = CreateCompatibleDC(std::ptr::null_mut());
                if self.mem_dc.is_null() {
                    return false;
                }
            }
            let mut bmi: BITMAPINFO = std::mem::zeroed();
            bmi.bmiHeader = BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                // Positive height = bottom-up DIB, matching OpenGL glReadPixels Y-origin.
                biHeight: height as i32,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..std::mem::zeroed()
            };
            let mut bits: *mut c_void = std::ptr::null_mut();
            let bitmap = CreateDIBSection(
                self.mem_dc,
                &bmi,
                DIB_RGB_COLORS,
                &mut bits,
                std::ptr::null_mut(),
                0,
            );
            if bitmap.is_null() || bits.is_null() {
                if !bitmap.is_null() {
                    DeleteObject(bitmap as HGDIOBJ);
                }
                return false;
            }
            self.old_bitmap = SelectObject(self.mem_dc, bitmap as HGDIOBJ);
            if self.old_bitmap.is_null() {
                DeleteObject(bitmap as HGDIOBJ);
                return false;
            }
            self.bitmap = bitmap;
            self.bits = bits as *mut u8;
            self.width = width;
            self.height = height;
            true
        }
    }

    /// Fills the cached bottom-up premultiplied BGRA buffer via `fill_bgra` and
    /// commits it to `hwnd_raw` using `UpdateLayeredWindow(ULW_ALPHA)` with
    /// hardware-composited `SourceConstantAlpha = alpha`.
    pub fn present_bgra(
        &mut self,
        hwnd_raw: isize,
        width: u32,
        height: u32,
        alpha: u8,
        fill_bgra: impl FnOnce(&mut [u8]),
    ) -> bool {
        let Some(byte_len) = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
            .filter(|len| *len <= isize::MAX as usize)
        else {
            return false;
        };
        if hwnd_raw == 0 || !self.ensure_surface(width, height) {
            return false;
        }
        // The selected 32-bit DIB has exactly width * 4 bytes per scanline
        // (already DWORD aligned) and stays alive until the next resize.
        let buf = unsafe { std::slice::from_raw_parts_mut(self.bits, byte_len) };
        fill_bgra(buf);

        let hwnd = hwnd_raw as HWND;
        unsafe {
            let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            if ex & WS_EX_LAYERED == 0 {
                SetWindowLongW(hwnd, GWL_EXSTYLE, (ex | WS_EX_LAYERED) as i32);
            }
            let size = SIZE {
                cx: width as i32,
                cy: height as i32,
            };
            let src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: alpha,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            UpdateLayeredWindow(
                hwnd,
                std::ptr::null_mut(),
                std::ptr::null(),
                &size,
                self.mem_dc,
                &src,
                0,
                &blend,
                ULW_ALPHA,
            ) != 0
        }
    }
}

impl Drop for LayeredSurface {
    fn drop(&mut self) {
        self.release_bitmap();
        if !self.mem_dc.is_null() {
            unsafe {
                DeleteDC(self.mem_dc);
            }
            self.mem_dc = std::ptr::null_mut();
        }
    }
}

pub fn hide_native_window(hwnd_raw: isize) {
    if hwnd_raw == 0 {
        return;
    }
    unsafe {
        let hwnd = hwnd_raw as HWND;
        ShowWindow(hwnd, SW_HIDE);
    }
}

#[test]
fn layered_surface_presents_and_resizes_on_native_window() {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, WS_EX_TOPMOST, WS_POPUP,
    };

    unsafe {
        let hwnd = CreateWindowExW(
            0,
            windows_sys::core::w!("STATIC"),
            null(),
            WS_POPUP,
            0,
            0,
            8,
            8,
            null_mut(),
            null_mut(),
            null_mut(),
            null(),
        );
        assert!(!hwnd.is_null());
        let mut surface = LayeredSurface::default();
        configure_layered_window(hwnd as isize);
        assert!(surface.present_bgra(hwnd as isize, 8, 8, 255, |buf| {
            assert_eq!(buf.len(), 8 * 8 * 4);
            buf.fill(0);
        }));
        assert_ne!(GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_LAYERED, 0);
        // Switching topmost and showing/hiding via native helpers must preserve WS_EX_LAYERED.
        set_window_topmost(hwnd as isize, true);
        assert_ne!(GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST, 0);
        assert_ne!(GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_LAYERED, 0);
        show_and_focus_window(hwnd as isize, true);
        assert!(is_window_visible(hwnd as isize));
        assert_ne!(GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST, 0);
        assert_ne!(GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_LAYERED, 0);
        hide_native_window(hwnd as isize);
        assert!(!is_window_visible(hwnd as isize));
        assert_ne!(GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_LAYERED, 0);
        set_window_topmost(hwnd as isize, false);
        assert_eq!(GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST, 0);
        assert_ne!(GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_LAYERED, 0);
        assert!(surface.present_bgra(hwnd as isize, 16, 12, 128, |buf| {
            assert_eq!(buf.len(), 16 * 12 * 4);
            buf.fill(0);
        }));
        assert!(!surface.present_bgra(0, 8, 8, 255, |_| {}));
        assert!(!surface.present_bgra(hwnd as isize, 0, 8, 255, |_| {}));
        assert!(!surface.present_bgra(hwnd as isize, u32::MAX, 8, 255, |_| {}));
        drop(surface);
        DestroyWindow(hwnd);
    }
}
