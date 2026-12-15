pub mod actions;
pub mod apps;
pub mod autostart;
pub mod fonts;
pub mod hotkey;
pub mod icon;
pub mod renderer;
pub mod shell_icon;
pub mod tray;
pub mod window;

use std::ffi::OsStr;
use std::marker::PhantomData;
use std::os::windows::ffi::OsStrExt;
use windows_sys::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};

pub(crate) fn to_wide_null(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
}

/// Thread-affine RAII guard for COM STA initialization (`!Send`).
pub struct ComStaGuard(PhantomData<*const ()>);

impl ComStaGuard {
    pub fn enter() -> Option<Self> {
        let hr = unsafe { CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) };
        (hr >= 0).then_some(Self(PhantomData))
    }
}

impl Drop for ComStaGuard {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}
