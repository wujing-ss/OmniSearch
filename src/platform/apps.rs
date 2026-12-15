//! Enumerate the current user's launchable Shell items, including packaged
//! apps and shortcuts with arguments. Never reconstruct a command from a name.
use std::path::{Path, PathBuf};
use windows::core::{HSTRING, PWSTR};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{
    BHID_EnumItems, Common::ITEMIDLIST, FOLDERID_AppsFolder, IEnumShellItems, IShellItem,
    SHGetKnownFolderItem, SHOpenFolderAndSelectItems, SHParseDisplayName, ShellExecuteExW,
    KF_FLAG_DEFAULT, SEE_MASK_INVOKEIDLIST, SHELLEXECUTEINFOW, SIGDN_NORMALDISPLAY,
    SIGDN_PARENTRELATIVEPARSING,
};

fn enter_com() -> anyhow::Result<super::ComStaGuard> {
    super::ComStaGuard::enter().ok_or_else(|| anyhow::anyhow!("无法初始化 Windows 应用列表"))
}

fn take_name(ptr: PWSTR) -> Option<String> {
    // GetDisplayName transfers a null-terminated task-allocator string.
    unsafe {
        let name = ptr.to_string().ok();
        CoTaskMemFree(Some(ptr.0.cast()));
        name.filter(|s| !s.trim().is_empty())
    }
}

pub fn installed() -> anyhow::Result<Vec<(String, PathBuf)>> {
    let _com = enter_com()?;
    let mut apps = Vec::new();
    unsafe {
        let folder: IShellItem = SHGetKnownFolderItem(&FOLDERID_AppsFolder, KF_FLAG_DEFAULT, None)?;
        let items: IEnumShellItems = folder.BindToHandler(None, &BHID_EnumItems)?;
        loop {
            let mut slot = [None];
            items.Next(&mut slot, None)?;
            let [Some(item)] = slot else { break };
            let name = item
                .GetDisplayName(SIGDN_NORMALDISPLAY)
                .ok()
                .and_then(take_name);
            let path = item
                .GetDisplayName(SIGDN_PARENTRELATIVEPARSING)
                .ok()
                .and_then(take_name);
            if let (Some(name), Some(path)) = (name, path) {
                apps.push((name, format!(r"shell:AppsFolder\{path}").into()));
            }
        }
    }
    Ok(apps)
}

pub struct ShellId(*mut ITEMIDLIST);

impl ShellId {
    // Call only on a COM-initialized thread, using the Shell's own parsing name.
    pub fn parse(path: &Path) -> windows::core::Result<Self> {
        let mut id = std::ptr::null_mut();
        unsafe { SHParseDisplayName(&HSTRING::from(path.as_os_str()), None, &mut id, 0, None)? };
        Ok(Self(id))
    }

    pub fn as_ptr(&self) -> *const u16 {
        self.0.cast()
    }
}

impl Drop for ShellId {
    fn drop(&mut self) {
        unsafe { CoTaskMemFree(Some(self.0.cast())) };
    }
}

pub fn drag_files(owner: isize, paths: &[PathBuf]) -> anyhow::Result<()> {
    use windows::Win32::{
        Foundation::HWND,
        System::{
            Com::IDataObject,
            Ole::{OleInitialize, OleUninitialize, DROPEFFECT_COPY},
        },
        UI::Shell::{BHID_DataObject, SHCreateShellItemArrayFromIDLists, SHDoDragDrop},
    };
    if paths.is_empty() {
        return Ok(());
    }
    struct Ole;
    impl Drop for Ole {
        fn drop(&mut self) {
            unsafe { OleUninitialize() }
        }
    }
    unsafe {
        OleInitialize(None)?;
        let _ole = Ole;
        let ids = paths
            .iter()
            .map(|p| ShellId::parse(p))
            .collect::<windows::core::Result<Vec<_>>>()?;
        let ptrs = ids.iter().map(|id| id.0.cast_const()).collect::<Vec<_>>();
        let array = SHCreateShellItemArrayFromIDLists(&ptrs)?;
        let data: IDataObject = array.BindToHandler(None, &BHID_DataObject)?;
        SHDoDragDrop(HWND(owner as _), &data, None, DROPEFFECT_COPY)?;
    }
    Ok(())
}

pub fn launch(path: &Path) -> anyhow::Result<()> {
    launch_with(path, false)
}
pub fn launch_with(path: &Path, elevate: bool) -> anyhow::Result<()> {
    let _com = enter_com()?;
    let id = ShellId::parse(path)?;
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_INVOKEIDLIST,
        lpIDList: id.0.cast(),
        lpVerb: if elevate {
            windows::core::w!("runas")
        } else {
            windows::core::PCWSTR::null()
        },
        nShow: windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut info)? };
    Ok(())
}

/// Resolve a desktop shortcut on demand. Packaged apps may only expose a shell ID.
pub fn target_path(path: &Path) -> Option<PathBuf> {
    if path.is_absolute() {
        return Some(path.to_owned());
    }
    use windows::Win32::{
        Storage::EnhancedStorage::PKEY_Link_TargetParsingPath,
        UI::Shell::{IShellItem2, SHCreateItemFromParsingName},
    };
    let _com = enter_com().ok()?;
    let item: IShellItem2 =
        unsafe { SHCreateItemFromParsingName(&HSTRING::from(path), None) }.ok()?;
    let name = take_name(unsafe { item.GetString(&PKEY_Link_TargetParsingPath) }.ok()?)?;
    let target = PathBuf::from(name);
    (target.is_absolute() && target.exists()).then_some(target)
}

pub fn reveal(path: &Path) -> anyhow::Result<()> {
    let resolved = target_path(path);
    let path = resolved.as_deref().unwrap_or(path);
    let _com = enter_com()?;
    let id = ShellId::parse(path)?;
    unsafe { SHOpenFolderAndSelectItems(id.0, None, 0)? };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a Windows desktop with installed apps"]
    fn installed_items_round_trip() {
        let list = installed().unwrap();
        let _com = enter_com().unwrap();
        let valid = list
            .iter()
            .filter(|(_, p)| ShellId::parse(p).is_ok())
            .count();
        println!("{valid}/{} apps can be resolved", list.len());
        for (name, path) in &list {
            if matches!(
                name.as_str(),
                "Armoury Crate" | "Arke" | "微信" | "Google Chrome"
            ) {
                println!("{name} {path:?}");
                ShellId::parse(path).unwrap();
                use crate::platform::shell_icon::{extract_icon_rgba, IconCacheKey};
                let icon = extract_icon_rgba(&IconCacheKey::App(path.clone())).expect("app icon");
                assert!(icon.rgba.as_chunks::<4>().0.iter().any(|p| p[3] > 0));
            }
        }
        assert!(!list.is_empty());
        assert_eq!(list.len(), valid);
    }
}
