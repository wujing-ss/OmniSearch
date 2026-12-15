use std::path::Path;
use windows_sys::core::w;
use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_SZ,
};

const RUN_SUBKEY: *const u16 = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const VALUE_NAME: *const u16 = w!("OmniSearch");

struct RegKey(HKEY);

impl RegKey {
    fn open_run(access: u32) -> Result<Self, u32> {
        let mut hkey: HKEY = std::ptr::null_mut();
        let status = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, RUN_SUBKEY, 0, access, &mut hkey) };
        if status == 0 {
            Ok(Self(hkey))
        } else {
            Err(status)
        }
    }
}

impl Drop for RegKey {
    fn drop(&mut self) {
        unsafe {
            RegCloseKey(self.0);
        }
    }
}

fn autostart_command_for_exe(exe_path: &Path) -> String {
    format!("\"{}\" --background", exe_path.display())
}

pub fn is_autostart_enabled() -> bool {
    let Ok(key) = RegKey::open_run(KEY_READ) else {
        return false;
    };
    unsafe {
        RegQueryValueExW(
            key.0,
            VALUE_NAME,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        ) == 0
    }
}

pub fn set_autostart(enabled: bool) -> anyhow::Result<()> {
    let key = RegKey::open_run(KEY_SET_VALUE)
        .map_err(|s| anyhow::anyhow!("打开开机启动注册表项失败 (错误码 {s})"))?;

    if enabled {
        let exe = std::env::current_exe()?;
        let wide_cmd = super::to_wide_null(autostart_command_for_exe(&exe));
        let byte_len = (wide_cmd.len() * std::mem::size_of::<u16>()) as u32;
        let status = unsafe {
            RegSetValueExW(
                key.0,
                VALUE_NAME,
                0,
                REG_SZ,
                wide_cmd.as_ptr() as *const u8,
                byte_len,
            )
        };
        anyhow::ensure!(status == 0, "写入开机启动项失败 (错误码 {status})");
    } else {
        let status = unsafe { RegDeleteValueW(key.0, VALUE_NAME) };
        anyhow::ensure!(
            status == 0 || status == ERROR_FILE_NOT_FOUND,
            "移除开机启动项失败 (错误码 {status})"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn test_autostart_command_for_exe_quotes_and_flag() {
        let p1 = PathBuf::from(r"D:\Projects\OmniSearch\target\release\omnisearch.exe");
        assert_eq!(
            autostart_command_for_exe(&p1),
            r#""D:\Projects\OmniSearch\target\release\omnisearch.exe" --background"#
        );

        let p2 = PathBuf::from(r"C:\Program Files\Omni Search\omnisearch.exe");
        assert_eq!(
            autostart_command_for_exe(&p2),
            r#""C:\Program Files\Omni Search\omnisearch.exe" --background"#
        );
    }
}
