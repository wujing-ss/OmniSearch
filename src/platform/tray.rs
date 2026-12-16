use crate::platform::{autostart, icon, window};
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::core::w;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu,
    DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, PostMessageW, PostQuitMessage,
    RegisterClassW, SetForegroundWindow, TrackPopupMenu, TranslateMessage, HICON, MF_CHECKED,
    MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSG, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP,
    WM_USER, WNDCLASSW, WS_OVERLAPPEDWINDOW,
};

const WM_TRAYICON: u32 = WM_USER + 1;
const TRAY_ICON_ID: u32 = 1;

const ID_TOGGLE: usize = 1001;
const ID_SETTINGS: usize = 1002;
const ID_AUTOSTART: usize = 1003;
const ID_QUIT: usize = 1004;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    ToggleWindow,
    OpenSettings,
    ToggleAutostart(bool),
    Quit,
}

#[derive(Default)]
struct TrayHandleInner {
    hwnd: AtomicIsize,
    thread: Mutex<Option<thread::JoinHandle<()>>>,
}

#[derive(Clone, Default)]
pub struct TrayHandle {
    inner: Arc<TrayHandleInner>,
}

impl TrayHandle {
    pub fn shutdown(&self) -> bool {
        let raw = self.inner.hwnd.swap(0, Ordering::SeqCst);
        if raw != 0 {
            unsafe {
                let hwnd = raw as HWND;
                delete_tray_icon(hwnd);
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
            }
        }
        let handle = self.inner.thread.lock().ok().and_then(|mut g| g.take());
        let Some(handle) = handle else {
            return true;
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        while !handle.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        if handle.is_finished() {
            handle.join().is_ok()
        } else {
            false
        }
    }
}

impl Drop for TrayHandleInner {
    fn drop(&mut self) {
        let raw = self.hwnd.swap(0, Ordering::SeqCst);
        if raw != 0 {
            unsafe {
                let hwnd = raw as HWND;
                delete_tray_icon(hwnd);
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
            }
        }
    }
}

struct TrayContext {
    tx: Sender<TrayCommand>,
    egui_ctx: egui::Context,
    app_hwnd: Arc<AtomicIsize>,
    is_visible: Arc<AtomicBool>,
    hicon: AtomicIsize,
}

static TRAY_CTX: OnceLock<TrayContext> = OnceLock::new();

fn fill_tip(buf: &mut [u16; 128], tip: &str) {
    let wide: Vec<u16> = OsStr::new(tip).encode_wide().collect();
    let len = wide.len().min(buf.len() - 1);
    buf[..len].copy_from_slice(&wide[..len]);
    buf[len] = 0;
}

unsafe fn make_nid(hwnd: HWND) -> NOTIFYICONDATAW {
    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_ICON_ID;
    nid
}

unsafe fn delete_tray_icon(hwnd: HWND) {
    let nid = make_nid(hwnd);
    Shell_NotifyIconW(NIM_DELETE, &nid);
}

unsafe fn destroy_hicon(ctx: &TrayContext) {
    let raw_icon = ctx.hicon.swap(0, Ordering::SeqCst);
    if raw_icon != 0 {
        DestroyIcon(raw_icon as HICON);
    }
}

pub fn start_system_tray(
    tx: Sender<TrayCommand>,
    egui_ctx: egui::Context,
    app_hwnd: Arc<AtomicIsize>,
    is_visible: Arc<AtomicBool>,
) -> TrayHandle {
    let hicon_raw = icon::create_tray_hicon() as isize;
    let _ = TRAY_CTX.set(TrayContext {
        tx,
        egui_ctx,
        app_hwnd,
        is_visible,
        hicon: AtomicIsize::new(hicon_raw),
    });
    let (hwnd_tx, hwnd_rx) = mpsc::channel::<isize>();

    let thread = thread::spawn(move || unsafe {
        let hinstance = GetModuleHandleW(std::ptr::null());
        let class_name = w!("OmniSearchTrayClass");

        let wc = WNDCLASSW {
            lpfnWndProc: Some(tray_wnd_proc),
            hInstance: hinstance,
            lpszClassName: class_name,
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            0,
            class_name,
            w!("OmniSearchTray"),
            WS_OVERLAPPEDWINDOW,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        );

        if hwnd.is_null() {
            let _ = hwnd_tx.send(0);
            return;
        }

        let mut nid = make_nid(hwnd);
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = WM_TRAYICON;
        nid.hIcon = hicon_raw as HICON;
        fill_tip(&mut nid.szTip, "OmniSearch (双击 Ctrl 呼出)");
        Shell_NotifyIconW(NIM_ADD, &nid);

        let _ = hwnd_tx.send(hwnd as isize);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    });

    let raw_hwnd = hwnd_rx.recv().unwrap_or(0);
    TrayHandle {
        inner: Arc::new(TrayHandleInner {
            hwnd: AtomicIsize::new(raw_hwnd),
            thread: Mutex::new(Some(thread)),
        }),
    }
}

unsafe fn show_tray_menu(hwnd: HWND) {
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return;
    }

    let autostart_flag = if autostart::is_autostart_enabled() {
        MF_STRING | MF_CHECKED
    } else {
        MF_STRING | MF_UNCHECKED
    };

    AppendMenuW(
        menu,
        MF_STRING,
        ID_TOGGLE,
        w!("显示 / 隐藏搜索框 (双击 Ctrl)"),
    );
    AppendMenuW(menu, MF_STRING, ID_SETTINGS, w!("索引与启动设置"));
    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    AppendMenuW(menu, autostart_flag, ID_AUTOSTART, w!("开机自动启动"));
    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    AppendMenuW(menu, MF_STRING, ID_QUIT, w!("退出 OmniSearch"));

    let mut pt: POINT = std::mem::zeroed();
    GetCursorPos(&mut pt);
    SetForegroundWindow(hwnd);

    let cmd = TrackPopupMenu(
        menu,
        TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
        pt.x,
        pt.y,
        0,
        hwnd,
        std::ptr::null(),
    ) as usize;

    DestroyMenu(menu);
    PostMessageW(hwnd, WM_NULL, 0, 0);

    if let Some(ctx) = TRAY_CTX.get() {
        let sent = match cmd {
            ID_TOGGLE => {
                let _ = ctx.tx.send(TrayCommand::ToggleWindow);
                window::wake_app_if_hidden(&ctx.app_hwnd, &ctx.is_visible);
                true
            }
            ID_SETTINGS => {
                let _ = ctx.tx.send(TrayCommand::OpenSettings);
                window::wake_app_if_hidden(&ctx.app_hwnd, &ctx.is_visible);
                true
            }
            ID_AUTOSTART => {
                let next = !autostart::is_autostart_enabled();
                if autostart::set_autostart(next).is_ok() {
                    let _ = ctx.tx.send(TrayCommand::ToggleAutostart(next));
                }
                true
            }
            ID_QUIT => {
                // Delegate exit to the unified application lifecycle so background
                // indexing, subprocesses, and databases shut down cleanly before exit.
                let _ = ctx.tx.send(TrayCommand::Quit);
                true
            }
            _ => false,
        };
        if sent {
            ctx.egui_ctx.request_repaint();
        }
    }
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_TRAYICON => {
            let event = (lparam as u32) & 0xFFFF;
            match event {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
                    if let Some(ctx) = TRAY_CTX.get() {
                        let _ = ctx.tx.send(TrayCommand::ToggleWindow);
                        window::wake_app_if_hidden(&ctx.app_hwnd, &ctx.is_visible);
                        ctx.egui_ctx.request_repaint();
                    }
                }
                WM_RBUTTONUP | WM_CONTEXTMENU => {
                    show_tray_menu(hwnd);
                }
                _ => {}
            }
            0
        }
        WM_CLOSE => {
            delete_tray_icon(hwnd);
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            delete_tray_icon(hwnd);
            if let Some(ctx) = TRAY_CTX.get() {
                destroy_hicon(ctx);
            }
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
