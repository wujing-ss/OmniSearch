use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_CONTROL, VK_LCONTROL, VK_RCONTROL};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, PostThreadMessageW, SetWindowsHookExW,
    TranslateMessage, UnhookWindowsHookEx, KBDLLHOOKSTRUCT, MSG, WH_KEYBOARD_LL, WM_KEYDOWN,
    WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

const DOUBLE_TAP_WINDOW_MS: u64 = 450;

#[derive(Debug, Default)]
pub struct DoubleCtrlDetector {
    ctrl_is_down: bool,
    interrupted: bool,
    tap_count: u8,
    last_clean_up: Option<Instant>,
}

impl DoubleCtrlDetector {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` when a clean double-tap of Ctrl within 450ms is detected.
    pub fn on_key_event(&mut self, is_ctrl: bool, is_down: bool, now: Instant) -> bool {
        if is_ctrl {
            if is_down {
                // Ignore auto-repeat WM_KEYDOWN while Ctrl is held
                if self.ctrl_is_down {
                    return false;
                }
                self.ctrl_is_down = true;
                self.interrupted = false;

                if let Some(prev) = self.last_clean_up {
                    if now.duration_since(prev) > Duration::from_millis(DOUBLE_TAP_WINDOW_MS) {
                        self.tap_count = 0;
                        self.last_clean_up = None;
                    }
                }
                false
            } else {
                if !self.ctrl_is_down {
                    return false;
                }
                self.ctrl_is_down = false;

                if self.interrupted {
                    self.interrupted = false;
                    self.tap_count = 0;
                    self.last_clean_up = None;
                    return false;
                }

                if self.tap_count == 1 {
                    if let Some(prev) = self.last_clean_up {
                        if now.duration_since(prev) <= Duration::from_millis(DOUBLE_TAP_WINDOW_MS) {
                            self.tap_count = 0;
                            self.last_clean_up = None;
                            return true;
                        }
                    }
                }

                self.tap_count = 1;
                self.last_clean_up = Some(now);
                false
            }
        } else {
            // Any non-Ctrl key press interrupts Ctrl combos (e.g., Ctrl+C, Ctrl+V) or gaps
            if is_down {
                self.interrupted = true;
                self.tap_count = 0;
                self.last_clean_up = None;
            }
            false
        }
    }
}

struct HookContext {
    detector: Mutex<DoubleCtrlDetector>,
    raw_tx: Mutex<Option<Sender<()>>>,
}

static HOOK_CTX: OnceLock<HookContext> = OnceLock::new();

#[derive(Default)]
struct HotkeyHandleInner {
    hook_tid: AtomicU32,
    hook_thread: Mutex<Option<thread::JoinHandle<()>>>,
    dispatch_thread: Mutex<Option<thread::JoinHandle<()>>>,
}

#[derive(Clone, Default)]
pub struct HotkeyHandle {
    inner: Arc<HotkeyHandleInner>,
}

impl HotkeyHandle {
    pub fn shutdown(&self) -> bool {
        if let Some(ctx) = HOOK_CTX.get() {
            if let Ok(mut tx) = ctx.raw_tx.lock() {
                tx.take();
            }
        }
        let tid = self.inner.hook_tid.swap(0, Ordering::SeqCst);
        if tid != 0 {
            unsafe {
                PostThreadMessageW(tid, WM_QUIT, 0, 0);
            }
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        let join = |slot: &Mutex<Option<thread::JoinHandle<()>>>| -> bool {
            let handle = slot.lock().ok().and_then(|mut g| g.take());
            let Some(handle) = handle else {
                return true;
            };
            while !handle.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            if handle.is_finished() {
                handle.join().is_ok()
            } else {
                false
            }
        };
        let hook_ok = join(&self.inner.hook_thread);
        let dispatch_ok = join(&self.inner.dispatch_thread);
        hook_ok && dispatch_ok
    }
}

pub fn start_double_ctrl_hook(
    tx: Sender<()>,
    egui_ctx: egui::Context,
    app_hwnd: Arc<AtomicIsize>,
    is_visible: Arc<AtomicBool>,
) -> HotkeyHandle {
    let (raw_tx, raw_rx) = mpsc::channel::<()>();
    if let Some(existing) = HOOK_CTX.get() {
        if let Ok(mut slot) = existing.raw_tx.lock() {
            *slot = Some(raw_tx);
        }
    } else {
        let _ = HOOK_CTX.set(HookContext {
            detector: Mutex::new(DoubleCtrlDetector::new()),
            raw_tx: Mutex::new(Some(raw_tx)),
        });
    }

    // Dedicated non-hook thread wakes the main event loop via egui repaint;
    // the renderer presents the freshly sized layered frame before showing the HWND.
    let _ = (&app_hwnd, &is_visible);
    let dispatch_thread = thread::spawn(move || {
        while raw_rx.recv().is_ok() {
            let _ = tx.send(());
            egui_ctx.request_repaint();
        }
    });

    let (tid_tx, tid_rx) = mpsc::channel::<u32>();
    let hook_thread = thread::spawn(move || unsafe {
        let tid = GetCurrentThreadId();
        let hmod = GetModuleHandleW(std::ptr::null());
        let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(low_level_keyboard_proc), hmod, 0);
        if hook.is_null() {
            let _ = tid_tx.send(0);
            return;
        }
        let _ = tid_tx.send(tid);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        UnhookWindowsHookEx(hook);
    });

    let hook_tid = tid_rx.recv().unwrap_or(0);
    HotkeyHandle {
        inner: Arc::new(HotkeyHandleInner {
            hook_tid: AtomicU32::new(hook_tid),
            hook_thread: Mutex::new(Some(hook_thread)),
            dispatch_thread: Mutex::new(Some(dispatch_thread)),
        }),
    }
}

unsafe extern "system" fn low_level_keyboard_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code >= 0 && lparam != 0 {
        let kb = &*(lparam as *const KBDLLHOOKSTRUCT);
        let msg = wparam as u32;
        let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
        let is_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;

        if is_down || is_up {
            let vk = kb.vkCode as u16;
            let is_ctrl = vk == VK_LCONTROL || vk == VK_RCONTROL || vk == VK_CONTROL;

            if let Some(ctx) = HOOK_CTX.get() {
                let triggered = if let Ok(mut det) = ctx.detector.try_lock() {
                    det.on_key_event(is_ctrl, is_down, Instant::now())
                } else {
                    false
                };

                if triggered {
                    if let Ok(guard) = ctx.raw_tx.try_lock() {
                        if let Some(tx) = guard.as_ref() {
                            let _ = tx.send(());
                        }
                    }
                }
            }
        }
    }

    CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_clean_double_ctrl_triggers() {
        let mut det = DoubleCtrlDetector::new();
        let t0 = Instant::now();

        assert!(!det.on_key_event(true, true, t0));
        assert!(!det.on_key_event(true, false, t0 + Duration::from_millis(40)));
        assert!(!det.on_key_event(true, true, t0 + Duration::from_millis(140)));
        assert!(det.on_key_event(true, false, t0 + Duration::from_millis(180)));
    }

    #[test]
    fn test_slow_double_ctrl_does_not_trigger() {
        let mut det = DoubleCtrlDetector::new();
        let t0 = Instant::now();

        assert!(!det.on_key_event(true, true, t0));
        assert!(!det.on_key_event(true, false, t0 + Duration::from_millis(40)));
        assert!(!det.on_key_event(true, true, t0 + Duration::from_millis(550)));
        assert!(!det.on_key_event(true, false, t0 + Duration::from_millis(590)));
    }

    #[test]
    fn test_ctrl_c_ctrl_v_never_triggers() {
        let mut det = DoubleCtrlDetector::new();
        let t0 = Instant::now();

        // Ctrl+C
        assert!(!det.on_key_event(true, true, t0));
        assert!(!det.on_key_event(false, true, t0 + Duration::from_millis(20)));
        assert!(!det.on_key_event(false, false, t0 + Duration::from_millis(40)));
        assert!(!det.on_key_event(true, false, t0 + Duration::from_millis(60)));

        // Ctrl+V immediately after
        assert!(!det.on_key_event(true, true, t0 + Duration::from_millis(100)));
        assert!(!det.on_key_event(false, true, t0 + Duration::from_millis(120)));
        assert!(!det.on_key_event(false, false, t0 + Duration::from_millis(140)));
        assert!(!det.on_key_event(true, false, t0 + Duration::from_millis(160)));

        // Single clean Ctrl tap right after Ctrl+C should NOT trigger
        assert!(!det.on_key_event(true, true, t0 + Duration::from_millis(200)));
        assert!(!det.on_key_event(true, false, t0 + Duration::from_millis(230)));
    }

    #[test]
    fn test_auto_repeat_keydown_ignored() {
        let mut det = DoubleCtrlDetector::new();
        let t0 = Instant::now();

        assert!(!det.on_key_event(true, true, t0));
        // OS repeats WM_KEYDOWN while holding Ctrl
        assert!(!det.on_key_event(true, true, t0 + Duration::from_millis(50)));
        assert!(!det.on_key_event(true, true, t0 + Duration::from_millis(80)));
        assert!(!det.on_key_event(true, false, t0 + Duration::from_millis(100)));

        assert!(!det.on_key_event(true, true, t0 + Duration::from_millis(160)));
        assert!(det.on_key_event(true, false, t0 + Duration::from_millis(190)));
    }

    #[test]
    fn test_non_ctrl_key_between_taps_resets() {
        let mut det = DoubleCtrlDetector::new();
        let t0 = Instant::now();

        assert!(!det.on_key_event(true, true, t0));
        assert!(!det.on_key_event(true, false, t0 + Duration::from_millis(30)));
        assert!(!det.on_key_event(false, true, t0 + Duration::from_millis(80)));
        assert!(!det.on_key_event(false, false, t0 + Duration::from_millis(100)));
        assert!(!det.on_key_event(true, true, t0 + Duration::from_millis(150)));
        assert!(!det.on_key_event(true, false, t0 + Duration::from_millis(180)));
    }
}
