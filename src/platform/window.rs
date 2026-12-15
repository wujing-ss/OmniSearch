use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM};
use windows_sys::Win32::System::Threading::{
    AttachThreadInput, GetCurrentProcessId, GetCurrentThread, GetCurrentThreadId,
    SetThreadPriority, INFINITE, THREAD_PRIORITY_BELOW_NORMAL,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, EnumWindows, GetForegroundWindow, GetWindowLongW, GetWindowTextW,
    GetWindowThreadProcessId, IsWindowVisible, KillTimer, MsgWaitForMultipleObjectsEx,
    SetForegroundWindow, SetTimer, SetWindowPos, ShowWindow, GWL_EXSTYLE, HWND_NOTOPMOST,
    HWND_TOPMOST, MWMO_INPUTAVAILABLE, QS_ALLINPUT, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW,
    SW_HIDE, SW_SHOW, USER_TIMER_MINIMUM, WS_EX_TOPMOST,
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

pub(crate) fn wake_app_if_hidden(app_hwnd: &AtomicIsize, is_visible: &AtomicBool) {
    let mut hwnd = app_hwnd.load(Ordering::SeqCst);
    if hwnd == 0 {
        hwnd = find_omnisearch_hwnd();
        if hwnd != 0 {
            app_hwnd.store(hwnd, Ordering::SeqCst);
        }
    }
    if !is_visible.load(Ordering::SeqCst) {
        wake_and_focus_window(hwnd);
    }
}

pub fn wake_and_focus_window(hwnd_raw: isize) {
    if hwnd_raw == 0 {
        return;
    }
    let hwnd = hwnd_raw as HWND;
    unsafe {
        ShowWindow(hwnd, SW_SHOW);
        // Both the tray and hotkey can wake the HWND before egui processes the event.
        // Only undo the temporary raise if the window wasn't already pinned.
        if GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST == 0 {
            for level in [HWND_TOPMOST, HWND_NOTOPMOST] {
                SetWindowPos(
                    hwnd,
                    level,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
                );
            }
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

pub fn set_current_thread_below_normal_priority() {
    unsafe {
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

pub fn hide_native_window(hwnd_raw: isize) {
    if hwnd_raw == 0 {
        return;
    }
    unsafe {
        let hwnd = hwnd_raw as HWND;
        ShowWindow(hwnd, SW_HIDE);
        schedule_hidden_wait(hwnd);
    }
}

// eframe 0.29 enters Poll when it requests a redraw. A hidden HWND receives
// no WM_PAINT to take it back to Wait. Defer the wait until this frame and
// pending window messages have finished, outside egui's context lock.
const HIDDEN_WAIT: usize = 0x4f4d;

unsafe fn schedule_hidden_wait(hwnd: HWND) {
    SetTimer(
        hwnd,
        HIDDEN_WAIT,
        USER_TIMER_MINIMUM,
        Some(wait_while_hidden),
    );
}

unsafe extern "system" fn wait_while_hidden(hwnd: HWND, _: u32, id: usize, _: u32) {
    // Disarm before waiting so the timer itself never wakes an idle window.
    if KillTimer(hwnd, id) != 0 && IsWindowVisible(hwnd) == 0 {
        MsgWaitForMultipleObjectsEx(
            0,
            std::ptr::null(),
            INFINITE,
            QS_ALLINPUT,
            MWMO_INPUTAVAILABLE,
        );
        // Return to winit to dispatch input, including cross-thread ShowWindow.
        // The next idle callback stops once the window has been shown.
        schedule_hidden_wait(hwnd);
    }
}

#[test]
fn hidden_window_waits_for_messages_instead_of_polling() {
    use std::ptr::{null, null_mut};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, PeekMessageW, PM_REMOVE, WM_TIMER,
        WS_POPUP,
    };

    // Model winit's Poll loop on a private, never-visible HWND. A second timer
    // supplies a real wake-up message, so this also checks that dispatch resumes.
    unsafe {
        let hwnd = CreateWindowExW(
            0,
            windows_sys::core::w!("STATIC"),
            null(),
            WS_POPUP,
            0,
            0,
            1,
            1,
            null_mut(),
            null_mut(),
            null_mut(),
            null(),
        );
        assert!(!hwnd.is_null());
        hide_native_window(hwnd as isize);
        const WAKE: usize = 1;
        assert_ne!(SetTimer(hwnd, WAKE, 350, None), 0);
        let start = Instant::now();
        let mut waiting = Duration::ZERO;
        let mut received = false;
        let mut msg = std::mem::zeroed();
        while start.elapsed() < Duration::from_secs(2) {
            if PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) == 0 {
                continue;
            }
            if msg.hwnd == hwnd && msg.message == WM_TIMER && msg.wParam == WAKE {
                received = true;
                break;
            }
            let before = Instant::now();
            DispatchMessageW(&msg);
            waiting += before.elapsed();
        }
        DestroyWindow(hwnd);
        assert!(received, "hidden window missed the wake-up");
        assert!(
            waiting >= Duration::from_millis(150),
            "only blocked for {waiting:?}"
        );
    }
}
