//! Enumerate the current user's launchable Shell items, including packaged
//! apps and shortcuts with arguments. Never reconstruct a command from a name.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use windows::core::{Interface, HSTRING, PWSTR};
use windows::Win32::Storage::EnhancedStorage::PKEY_Link_TargetParsingPath;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{
    BHID_EnumItems, Common::ITEMIDLIST, FOLDERID_AppsFolder, IEnumShellItems, IShellItem,
    IShellItem2, SHGetKnownFolderItem, SHOpenFolderAndSelectItems, SHParseDisplayName,
    ShellExecuteExW, KF_FLAG_DEFAULT, SEE_MASK_INVOKEIDLIST, SHELLEXECUTEINFOW,
    SIGDN_NORMALDISPLAY, SIGDN_PARENTRELATIVEPARSING,
};

pub struct InstalledApp {
    pub name: String,
    pub path: PathBuf,
    pub target: Option<PathBuf>,
}

pub struct DiscoveredTool {
    pub name: String,
    pub path: PathBuf,
    pub primary_cmd: &'static str,
    pub aliases: &'static [&'static str],
    pub terminal: bool,
}

pub struct CommandToolSpec {
    pub name: &'static str,
    pub file: &'static str,
    pub stem: &'static str,
    pub primary_cmd: &'static str,
    pub aliases: &'static [&'static str],
    pub match_names_lower: &'static [&'static str],
    pub terminal: bool,
}

pub const COMMAND_TOOL_SPECS: &[CommandToolSpec] = &[
    CommandToolSpec {
        name: "PowerShell 7",
        file: "pwsh.exe",
        stem: "pwsh",
        primary_cmd: "pwsh",
        aliases: &["pwsh", "ps7", "powershell"],
        match_names_lower: &["powershell 7"],
        terminal: true,
    },
    CommandToolSpec {
        name: "Windows PowerShell",
        file: "powershell.exe",
        stem: "powershell",
        primary_cmd: "powershell",
        aliases: &["powershell", "ps"],
        match_names_lower: &["windows powershell"],
        terminal: true,
    },
    CommandToolSpec {
        name: "命令提示符",
        file: "cmd.exe",
        stem: "cmd",
        primary_cmd: "cmd",
        aliases: &["cmd", "Command Prompt"],
        match_names_lower: &["command prompt"],
        terminal: true,
    },
    CommandToolSpec {
        name: "Windows Terminal",
        file: "wt.exe",
        stem: "wt",
        primary_cmd: "wt",
        aliases: &["wt", "terminal", "终端"],
        match_names_lower: &["终端", "windows terminal"],
        terminal: true,
    },
    CommandToolSpec {
        name: "WSL",
        file: "wsl.exe",
        stem: "wsl",
        primary_cmd: "wsl",
        aliases: &["wsl", "linux"],
        match_names_lower: &["wsl"],
        terminal: true,
    },
    CommandToolSpec {
        name: "Git Bash",
        file: "git-bash.exe",
        stem: "git-bash",
        primary_cmd: "git-bash",
        aliases: &["git-bash", "gitbash", "bash"],
        match_names_lower: &["git bash"],
        terminal: true,
    },
    CommandToolSpec {
        name: "任务管理器",
        file: "taskmgr.exe",
        stem: "taskmgr",
        primary_cmd: "taskmgr",
        aliases: &["taskmgr", "Task Manager"],
        match_names_lower: &["task manager"],
        terminal: false,
    },
    CommandToolSpec {
        name: "注册表编辑器",
        file: "regedit.exe",
        stem: "regedit",
        primary_cmd: "regedit",
        aliases: &["regedit", "Registry Editor"],
        match_names_lower: &["registry editor"],
        terminal: false,
    },
    CommandToolSpec {
        name: "远程桌面连接",
        file: "mstsc.exe",
        stem: "mstsc",
        primary_cmd: "mstsc",
        aliases: &["mstsc", "rdp", "Remote Desktop"],
        match_names_lower: &["remote desktop connection", "remote desktop"],
        terminal: false,
    },
    CommandToolSpec {
        name: "控制面板",
        file: "control.exe",
        stem: "control",
        primary_cmd: "control",
        aliases: &["control", "Control Panel"],
        match_names_lower: &["control panel"],
        terminal: false,
    },
    CommandToolSpec {
        name: "文件资源管理器",
        file: "explorer.exe",
        stem: "explorer",
        primary_cmd: "explorer",
        aliases: &["explorer", "File Explorer"],
        match_names_lower: &["file explorer"],
        terminal: false,
    },
    CommandToolSpec {
        name: "画图",
        file: "mspaint.exe",
        stem: "mspaint",
        primary_cmd: "mspaint",
        aliases: &["mspaint", "Paint"],
        match_names_lower: &["paint"],
        terminal: false,
    },
    CommandToolSpec {
        name: "服务",
        file: "services.msc",
        stem: "services",
        primary_cmd: "services.msc",
        aliases: &["services", "services.msc", "Services"],
        match_names_lower: &["services"],
        terminal: false,
    },
    CommandToolSpec {
        name: "设备管理器",
        file: "devmgmt.msc",
        stem: "devmgmt",
        primary_cmd: "devmgmt.msc",
        aliases: &["devmgmt", "devmgmt.msc", "Device Manager"],
        match_names_lower: &["device manager"],
        terminal: false,
    },
    CommandToolSpec {
        name: "事件查看器",
        file: "eventvwr.msc",
        stem: "eventvwr",
        primary_cmd: "eventvwr.msc",
        aliases: &["eventvwr", "eventvwr.msc", "Event Viewer"],
        match_names_lower: &["event viewer"],
        terminal: false,
    },
    CommandToolSpec {
        name: "磁盘管理",
        file: "diskmgmt.msc",
        stem: "diskmgmt",
        primary_cmd: "diskmgmt.msc",
        aliases: &["diskmgmt", "diskmgmt.msc", "Disk Management"],
        match_names_lower: &["disk management"],
        terminal: false,
    },
    CommandToolSpec {
        name: "资源监视器",
        file: "resmon.exe",
        stem: "resmon",
        primary_cmd: "resmon",
        aliases: &["resmon", "Resource Monitor"],
        match_names_lower: &["resource monitor"],
        terminal: false,
    },
    CommandToolSpec {
        name: "性能监视器",
        file: "perfmon.exe",
        stem: "perfmon",
        primary_cmd: "perfmon",
        aliases: &["perfmon", "Performance Monitor"],
        match_names_lower: &["performance monitor"],
        terminal: false,
    },
    CommandToolSpec {
        name: "记事本",
        file: "notepad.exe",
        stem: "notepad",
        primary_cmd: "notepad",
        aliases: &["notepad", "Notepad"],
        match_names_lower: &["notepad"],
        terminal: false,
    },
    CommandToolSpec {
        name: "计算器",
        file: "calc.exe",
        stem: "calc",
        primary_cmd: "calc",
        aliases: &["calc", "calculator", "Calculator"],
        match_names_lower: &["calculator"],
        terminal: false,
    },
    CommandToolSpec {
        name: "系统配置",
        file: "msconfig.exe",
        stem: "msconfig",
        primary_cmd: "msconfig",
        aliases: &["msconfig", "System Configuration"],
        match_names_lower: &["system configuration"],
        terminal: false,
    },
    CommandToolSpec {
        name: "系统信息",
        file: "msinfo32.exe",
        stem: "msinfo32",
        primary_cmd: "msinfo32",
        aliases: &["msinfo32", "System Information"],
        match_names_lower: &["system information"],
        terminal: false,
    },
];

pub fn match_command_tool_spec(
    name: &str,
    path_lower: &str,
    target_stem: Option<&str>,
) -> Option<&'static CommandToolSpec> {
    let stem = target_stem.unwrap_or("");
    if !stem.is_empty() {
        if let Some(spec) = COMMAND_TOOL_SPECS.iter().find(|s| s.stem == stem) {
            return Some(spec);
        }
    }
    let name_lower = name.to_ascii_lowercase();
    for spec in COMMAND_TOOL_SPECS {
        let matched = name == spec.name
            || spec.match_names_lower.iter().any(|&m| name_lower == m)
            || match spec.stem {
                "pwsh" => {
                    name_lower.starts_with("powershell 7")
                        || (name_lower == "powershell" && path_lower.contains("pwsh"))
                }
                "powershell" => name_lower.contains("windows powershell"),
                "wt" => path_lower.contains("windowsterminal"),
                "wsl" => name_lower.contains("windows subsystem for linux"),
                _ => false,
            };
        if matched {
            return Some(spec);
        }
    }
    None
}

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

pub fn installed_with_targets() -> anyhow::Result<Vec<InstalledApp>> {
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
                let target = item
                    .cast::<IShellItem2>()
                    .ok()
                    .and_then(|item2| item2.GetString(&PKEY_Link_TargetParsingPath).ok())
                    .and_then(take_name)
                    .map(PathBuf::from)
                    .filter(|p| p.is_absolute() && p.exists());
                apps.push(InstalledApp {
                    name,
                    path: format!(r"shell:AppsFolder\{path}").into(),
                    target,
                });
            }
        }
    }
    Ok(apps)
}

#[allow(dead_code)]
pub fn installed() -> anyhow::Result<Vec<(String, PathBuf)>> {
    Ok(installed_with_targets()?
        .into_iter()
        .map(|app| (app.name, app.path))
        .collect())
}

fn expand_env_vars(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        if let Some(end) = after.find('%') {
            let var = &after[..end];
            if !var.is_empty() {
                if let Ok(val) = std::env::var(var) {
                    out.push_str(&val);
                    rest = &after[end + 1..];
                    continue;
                }
            }
            out.push('%');
            out.push_str(var);
            out.push('%');
            rest = &after[end + 1..];
        } else {
            out.push('%');
            out.push_str(after);
            return out;
        }
    }
    out.push_str(rest);
    out
}

fn parse_app_path_value(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim().trim_matches('\0').trim().trim_matches('"');
    if trimmed.is_empty() {
        return None;
    }
    let expanded = expand_env_vars(trimmed);
    let path = PathBuf::from(expanded.trim());
    path.is_file().then_some(path)
}

fn scan_app_paths_root(
    root: windows_sys::Win32::System::Registry::HKEY,
    out: &mut HashMap<String, PathBuf>,
) {
    use windows_sys::Win32::Foundation::ERROR_NO_MORE_ITEMS;
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW, HKEY, KEY_READ, REG_EXPAND_SZ,
        REG_SZ,
    };

    const SUBKEY: *const u16 =
        windows_sys::core::w!("SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\App Paths");

    let mut parent: HKEY = std::ptr::null_mut();
    if unsafe { RegOpenKeyExW(root, SUBKEY, 0, KEY_READ, &mut parent) } != 0 {
        return;
    }
    struct KeyGuard(HKEY);
    impl Drop for KeyGuard {
        fn drop(&mut self) {
            unsafe {
                RegCloseKey(self.0);
            }
        }
    }
    let _parent = KeyGuard(parent);

    let mut index = 0u32;
    let mut name_buf = vec![0u16; 260];
    loop {
        let mut name_len = name_buf.len() as u32;
        let status = unsafe {
            RegEnumKeyExW(
                parent,
                index,
                name_buf.as_mut_ptr(),
                &mut name_len,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        index += 1;
        if status == ERROR_NO_MORE_ITEMS {
            break;
        }
        if status != 0 || name_len == 0 {
            continue;
        }
        let sub_slice = &name_buf[..name_len as usize];
        let sub_name = String::from_utf16_lossy(sub_slice).to_ascii_lowercase();
        let mut sub_wide = Vec::with_capacity(sub_slice.len() + 1);
        sub_wide.extend_from_slice(sub_slice);
        sub_wide.push(0);

        let mut child: HKEY = std::ptr::null_mut();
        if unsafe { RegOpenKeyExW(parent, sub_wide.as_ptr(), 0, KEY_READ, &mut child) } != 0 {
            continue;
        }
        let _child = KeyGuard(child);

        let mut val_type = 0u32;
        let mut byte_len = 0u32;
        let query = unsafe {
            RegQueryValueExW(
                child,
                std::ptr::null(),
                std::ptr::null_mut(),
                &mut val_type,
                std::ptr::null_mut(),
                &mut byte_len,
            )
        };
        if query != 0 || byte_len == 0 || (val_type != REG_SZ && val_type != REG_EXPAND_SZ) {
            continue;
        }
        let mut data = vec![0u16; (byte_len as usize).div_ceil(2)];
        let mut actual_bytes = (data.len() * 2) as u32;
        let query = unsafe {
            RegQueryValueExW(
                child,
                std::ptr::null(),
                std::ptr::null_mut(),
                &mut val_type,
                data.as_mut_ptr().cast(),
                &mut actual_bytes,
            )
        };
        if query != 0 {
            continue;
        }
        let units = (actual_bytes as usize / 2).min(data.len());
        let raw = String::from_utf16_lossy(&data[..units]);
        let Some(target) = parse_app_path_value(&raw) else {
            continue;
        };
        let key = sub_name
            .strip_suffix(".exe")
            .or_else(|| sub_name.strip_suffix(".com"))
            .or_else(|| sub_name.strip_suffix(".cmd"))
            .or_else(|| sub_name.strip_suffix(".bat"))
            .unwrap_or(&sub_name)
            .to_owned();
        out.entry(key).or_insert(target);
    }
}

fn scan_app_paths() -> HashMap<String, PathBuf> {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
    let mut out = HashMap::new();
    scan_app_paths_root(HKEY_CURRENT_USER, &mut out);
    scan_app_paths_root(HKEY_LOCAL_MACHINE, &mut out);
    out
}

fn command_ext_rank(ext: &std::ffi::OsStr) -> Option<(u8, bool)> {
    let s = ext.to_str()?;
    if s.eq_ignore_ascii_case("exe") {
        Some((0, false))
    } else if s.eq_ignore_ascii_case("com") {
        Some((1, false))
    } else if s.eq_ignore_ascii_case("cmd") {
        Some((2, false))
    } else if s.eq_ignore_ascii_case("bat") {
        Some((3, false))
    } else if s.eq_ignore_ascii_case("msc") {
        Some((4, true))
    } else {
        None
    }
}

fn is_unc_path(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    if matches!(
        path.components().next(),
        Some(Component::Prefix(p))
            if matches!(p.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..))
    ) {
        return true;
    }
    let raw = path.as_os_str().to_string_lossy();
    let norm = raw.as_ref();
    (norm.starts_with(r"\\") || norm.starts_with("//"))
        && !norm.starts_with(r"\\?\")
        && !norm.starts_with("//?/")
}

fn normalize_dir_dedup_key(path: &Path) -> Option<String> {
    let raw = path.as_os_str().to_string_lossy();
    let trimmed = raw.trim().trim_end_matches(['\\', '/']);
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.replace('/', "\\").to_lowercase())
}

fn scan_path_dirs_into(
    dirs: impl IntoIterator<Item = PathBuf>,
    out: &mut HashMap<String, PathBuf>,
) {
    let mut seen_dirs = std::collections::HashSet::new();
    for dir in dirs {
        if is_unc_path(&dir) {
            continue;
        }
        let Some(dir_key) = normalize_dir_dedup_key(&dir) else {
            continue;
        };
        if !seen_dirs.insert(dir_key) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut dir_best: HashMap<String, (u8, PathBuf)> = HashMap::new();
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let name_path = Path::new(&file_name);
            let Some((rank, is_msc)) = name_path.extension().and_then(command_ext_rank) else {
                continue;
            };
            if !entry
                .file_type()
                .is_ok_and(|ft| ft.is_file() || (ft.is_symlink() && entry.path().is_file()))
            {
                continue;
            }
            let Some(stem) = name_path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(str::to_ascii_lowercase)
            else {
                continue;
            };
            if stem.is_empty() {
                continue;
            }
            let path = entry.path();
            match dir_best.get(&stem) {
                Some((prev_rank, _)) if *prev_rank <= rank => {}
                _ => {
                    dir_best.insert(stem.clone(), (rank, path.clone()));
                }
            }
            if is_msc {
                let full = format!("{stem}.msc");
                dir_best.entry(full).or_insert((rank, path));
            }
        }
        for (key, (_, path)) in dir_best {
            out.entry(key).or_insert(path);
        }
    }
}

#[cfg(test)]
pub(crate) fn scan_path_dirs(dirs: impl IntoIterator<Item = PathBuf>) -> HashMap<String, PathBuf> {
    let mut out = HashMap::new();
    scan_path_dirs_into(dirs, &mut out);
    out
}

pub fn scan_path_commands() -> HashMap<String, PathBuf> {
    let mut out = scan_app_paths();
    if let Some(path_var) = std::env::var_os("PATH") {
        scan_path_dirs_into(std::env::split_paths(&path_var), &mut out);
    }
    out
}

pub fn discover_command_tools(path_commands: &HashMap<String, PathBuf>) -> Vec<DiscoveredTool> {
    let sys_root = std::env::var_os("SystemRoot")
        .or_else(|| std::env::var_os("WINDIR"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let local_app_data = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    let program_files = std::env::var_os("ProgramFiles").map(PathBuf::from);
    let program_files_x86 = std::env::var_os("ProgramFiles(x86)").map(PathBuf::from);

    let find_tool = |spec: &CommandToolSpec| -> Option<PathBuf> {
        let lower_file = spec.file.to_ascii_lowercase();
        if let Some(p) = path_commands
            .get(&lower_file)
            .or_else(|| path_commands.get(spec.stem))
            .filter(|p| p.is_file())
        {
            return Some(p.clone());
        }
        let mut candidates = vec![
            sys_root.join("System32").join(spec.file),
            sys_root.join(spec.file),
        ];
        match spec.primary_cmd {
            "pwsh" => {
                if let Some(pf) = &program_files {
                    candidates.push(pf.join(r"PowerShell\7\pwsh.exe"));
                }
            }
            "powershell" => {
                candidates.push(sys_root.join(r"System32\WindowsPowerShell\v1.0\powershell.exe"));
            }
            "wt" => {
                if let Some(lad) = &local_app_data {
                    candidates.push(lad.join(r"Microsoft\WindowsApps\wt.exe"));
                }
            }
            "git-bash" => {
                if let Some(pf) = &program_files {
                    candidates.push(pf.join(r"Git\git-bash.exe"));
                }
                if let Some(pf86) = &program_files_x86 {
                    candidates.push(pf86.join(r"Git\git-bash.exe"));
                }
                if let Some(git_exe) = path_commands.get("git") {
                    if let Some(root) = git_exe.parent().and_then(Path::parent) {
                        candidates.push(root.join("git-bash.exe"));
                    }
                }
            }
            _ => {}
        }
        candidates.into_iter().find(|p| p.is_file())
    };

    COMMAND_TOOL_SPECS
        .iter()
        .filter_map(|spec| {
            find_tool(spec).map(|path| DiscoveredTool {
                name: spec.name.to_owned(),
                path,
                primary_cmd: spec.primary_cmd,
                aliases: spec.aliases,
                terminal: spec.terminal,
            })
        })
        .collect()
}

pub fn quote_win_arg(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in raw.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..backslashes * 2 + 1 {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    for _ in 0..backslashes * 2 {
        out.push('\\');
    }
    out.push('"');
    out
}

pub fn launch_args_for_work_dir(exe_path: &Path, work_dir: &Path) -> Option<String> {
    let stem = exe_path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)?;
    match stem.as_str() {
        "wt" => Some(format!("-d {}", quote_win_arg(work_dir))),
        "wsl" => Some(format!("--cd {}", quote_win_arg(work_dir))),
        _ => None,
    }
}

fn find_wt_exe() -> Option<PathBuf> {
    if let Some(lad) = std::env::var_os("LOCALAPPDATA") {
        let candidate = PathBuf::from(lad).join(r"Microsoft\WindowsApps\wt.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if is_unc_path(&dir) {
                continue;
            }
            let candidate = dir.join("wt.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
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

#[allow(dead_code)]
pub fn launch(path: &Path) -> anyhow::Result<()> {
    launch_in(path, None, false)
}

#[allow(dead_code)]
pub fn launch_with(path: &Path, elevate: bool) -> anyhow::Result<()> {
    launch_in(path, None, elevate)
}

pub fn launch_in(path: &Path, work_dir: Option<&Path>, elevate: bool) -> anyhow::Result<()> {
    let _com = enter_com()?;
    let valid_dir = work_dir.filter(|d| d.is_dir());
    let resolved_target = if valid_dir.is_some() && !path.is_absolute() {
        target_path(path).or_else(|| {
            path.to_string_lossy()
                .to_ascii_lowercase()
                .contains("windowsterminal")
                .then(find_wt_exe)
                .flatten()
        })
    } else if path.is_absolute() {
        Some(path.to_owned())
    } else {
        None
    };

    let verb = if elevate {
        windows::core::w!("runas")
    } else {
        windows::core::PCWSTR::null()
    };
    let dir_h = valid_dir.map(|d| HSTRING::from(d.as_os_str()));
    let lp_directory = dir_h.as_ref().map_or(windows::core::PCWSTR::null(), |s| {
        windows::core::PCWSTR(s.as_ptr())
    });

    if let Some(target) = resolved_target {
        let file_h = HSTRING::from(target.as_os_str());
        let params_h = valid_dir
            .and_then(|d| launch_args_for_work_dir(&target, d))
            .map(|p| HSTRING::from(p.as_str()));
        let lp_parameters = params_h
            .as_ref()
            .map_or(windows::core::PCWSTR::null(), |s| {
                windows::core::PCWSTR(s.as_ptr())
            });
        let mut info = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: 0,
            lpVerb: verb,
            lpFile: windows::core::PCWSTR(file_h.as_ptr()),
            lpParameters: lp_parameters,
            lpDirectory: lp_directory,
            nShow: windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
            ..Default::default()
        };
        unsafe { ShellExecuteExW(&mut info)? };
        return Ok(());
    }

    let id = ShellId::parse(path)?;
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_INVOKEIDLIST,
        lpIDList: id.0.cast(),
        lpVerb: verb,
        lpDirectory: lp_directory,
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
    let _com = enter_com().ok()?;
    let item: IShellItem2 = unsafe {
        windows::Win32::UI::Shell::SHCreateItemFromParsingName(&HSTRING::from(path), None)
    }
    .ok()?;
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
    fn expand_env_vars_handles_existing_missing_and_unclosed() {
        let key = "OMNISEARCH_TEST_EXPAND_DIR";
        std::env::set_var(key, r"C:\TestDir");
        assert_eq!(
            expand_env_vars(r"%OMNISEARCH_TEST_EXPAND_DIR%\pwsh.exe"),
            r"C:\TestDir\pwsh.exe"
        );
        std::env::remove_var(key);
        assert_eq!(
            expand_env_vars(r"%OMNISEARCH_MISSING_VAR_12345%\a.exe"),
            r"%OMNISEARCH_MISSING_VAR_12345%\a.exe"
        );
        assert_eq!(expand_env_vars(r"C:\no\close%VAR"), r"C:\no\close%VAR");
    }

    #[test]
    fn quote_win_arg_and_launch_args_handle_spaces_and_trailing_backslash() {
        assert_eq!(quote_win_arg(Path::new(r"D:\")), r#""D:\\""#);
        assert_eq!(
            quote_win_arg(Path::new(r"D:\My Projects\Omni Search")),
            r#""D:\My Projects\Omni Search""#
        );
        assert_eq!(
            launch_args_for_work_dir(Path::new(r"C:\Tools\wt.exe"), Path::new(r"D:\")),
            Some(r#"-d "D:\\""#.to_owned())
        );
        assert_eq!(
            launch_args_for_work_dir(
                Path::new(r"C:\Windows\System32\wsl.exe"),
                Path::new(r"D:\a b")
            ),
            Some(r#"--cd "D:\a b""#.to_owned())
        );
        assert_eq!(
            launch_args_for_work_dir(
                Path::new(r"C:\Program Files\PowerShell\7\pwsh.exe"),
                Path::new(r"D:\")
            ),
            None
        );
    }

    #[test]
    fn scan_path_dirs_prefers_earlier_dir_and_exe_over_cmd() {
        let dir1 = tempfile::tempdir().unwrap();
        let dir2 = tempfile::tempdir().unwrap();
        let first_cmd = dir1.path().join("mytool.cmd");
        let first_exe = dir1.path().join("mytool.exe");
        let second_exe = dir2.path().join("mytool.exe");
        let only_second = dir2.path().join("services.msc");
        let ignored = dir2.path().join("readme.txt");
        for p in [&first_cmd, &first_exe, &second_exe, &only_second, &ignored] {
            std::fs::write(p, b"").unwrap();
        }
        let map = scan_path_dirs([dir1.path().to_path_buf(), dir2.path().to_path_buf()]);
        assert_eq!(map.get("mytool"), Some(&first_exe));
        assert_eq!(map.get("services"), Some(&only_second));
        assert_eq!(map.get("services.msc"), Some(&only_second));
        assert!(!map.contains_key("readme"));
    }

    #[test]
    fn scan_path_dirs_dedups_case_insensitively_skips_unc_and_non_files() {
        assert_eq!(COMMAND_TOOL_SPECS.len(), 22);
        assert!(is_unc_path(Path::new(r"\\fileserver\share\bin")));
        assert!(is_unc_path(Path::new(r"\\?\UNC\fileserver\share\bin")));
        assert!(!is_unc_path(Path::new(r"C:\Windows\System32")));

        let dir1 = tempfile::tempdir().unwrap();
        let dir2 = tempfile::tempdir().unwrap();
        let tool1 = dir1.path().join("alpha.cmd");
        let fake_dir = dir1.path().join("folder.exe");
        std::fs::write(&tool1, b"").unwrap();
        std::fs::create_dir(&fake_dir).unwrap();

        // Uppercase + trailing backslash duplicate of dir1 must be skipped, while dir2 still scans.
        let dup_dir1 = PathBuf::from(format!(
            "{}\\",
            dir1.path().to_string_lossy().to_uppercase()
        ));
        let tool2 = dir2.path().join("beta.exe");
        std::fs::write(&tool2, b"").unwrap();

        let map = scan_path_dirs([
            PathBuf::from(r"\\unreachable-unc-host\tools\bin"),
            dir1.path().to_path_buf(),
            dup_dir1,
            dir2.path().to_path_buf(),
        ]);
        assert_eq!(map.get("alpha"), Some(&tool1));
        assert_eq!(map.get("beta"), Some(&tool2));
        assert!(!map.contains_key("folder"));
    }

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
