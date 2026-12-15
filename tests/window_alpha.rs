//! Run with OmniSearch pinned, fully visible, and showing the search bar.
//! cargo test --release --test window_alpha -- --ignored
use std::ptr::{null, null_mut};
use std::time::Duration;
use windows_sys::core::w;
use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    GetDC, GetPixel, GetSysColor, ReleaseDC, UpdateWindow, COLOR_3DDKSHADOW, COLOR_3DHIGHLIGHT,
};
use windows_sys::Win32::System::SystemServices::{SS_BLACKRECT, SS_WHITERECT};
use windows_sys::Win32::UI::HiDpi::{
    GetDpiForWindow, SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

// Sample the composed desktop. Reading the GL framebuffer alone misses a later opaque swap.
unsafe fn sample(hwnd: HWND, style: u32) -> [u32; 5] {
    let mut r: RECT = std::mem::zeroed();
    assert_ne!(GetWindowRect(hwnd, &mut r), 0);
    let bg = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
        w!("STATIC"),
        null(),
        WS_POPUP | style,
        r.left,
        r.top,
        r.right - r.left,
        r.bottom - r.top,
        null_mut(),
        null_mut(),
        null_mut(),
        null(),
    );
    assert!(!bg.is_null());
    assert_ne!(
        SetWindowPos(
            bg,
            hwnd,
            0,
            0,
            0,
            0,
            SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW
        ),
        0
    );
    UpdateWindow(bg);
    std::thread::sleep(Duration::from_millis(200));
    let dc = GetDC(null_mut());
    let bar_y = r.top + (105 * GetDpiForWindow(hwnd) / 96) as i32;
    let pixels = [
        GetPixel(dc, r.left + 8, r.top + 8),
        GetPixel(dc, r.right - 9, r.top + 8),
        GetPixel(dc, r.left + 8, r.bottom - 9),
        GetPixel(dc, r.right - 9, r.bottom - 9),
        GetPixel(dc, (r.left + r.right) / 2, bar_y),
    ];
    ReleaseDC(null_mut(), dc);
    DestroyWindow(bg);
    pixels
}

#[test]
#[ignore = "requires a visible pinned OmniSearch window on an interactive desktop"]
fn transparent_corners_and_opaque_search_bar() {
    unsafe {
        let old = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let hwnd = FindWindowW(null(), w!("OmniSearch"));
        assert_ne!(IsWindowVisible(hwnd), 0, "show and pin OmniSearch first");
        let black = sample(hwnd, SS_BLACKRECT);
        let white = sample(hwnd, SS_WHITERECT);
        SetThreadDpiAwarenessContext(old);
        let colors = (
            GetSysColor(COLOR_3DDKSHADOW),
            GetSysColor(COLOR_3DHIGHLIGHT),
        );
        assert_ne!(colors.0, colors.1);
        for i in 0..4 {
            assert_eq!((black[i], white[i]), colors, "corner {i}");
        }
        assert_eq!(black[4], white[4], "search bar must remain opaque");
    }
}
