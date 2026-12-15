use std::fs::{File, OpenOptions};
use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
use std::sync::OnceLock;
use windows_sys::Win32::{
    Foundation::CloseHandle,
    Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ},
    System::Memory::{CreateFileMappingW, MapViewOfFile, FILE_MAP_READ, PAGE_READONLY},
};

// egui clones owned font buffers for its definitions and glyph renderer.
// Give those consumers one immutable, process-lifetime view per typeface.
enum FontSource {
    Mapped { _file: File, bytes: &'static [u8] },
    Owned(Vec<u8>),
}

impl FontSource {
    fn open(path: &str) -> Option<Self> {
        Self::map(path).or_else(|| std::fs::read(path).ok().map(Self::Owned))
    }

    fn map(path: &str) -> Option<Self> {
        let file = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
            .open(path)
            .ok()?;
        let len = usize::try_from(file.metadata().ok()?.len()).ok()?;
        if len == 0 || len > isize::MAX as usize {
            return None;
        }
        // SAFETY: only map the installed system fonts below. The static cache
        // retains the file handle (no write sharing) and the read-only view
        // for the process lifetime. Closing the mapping handle keeps the view valid.
        unsafe {
            let mapping = CreateFileMappingW(
                file.as_raw_handle(),
                std::ptr::null(),
                PAGE_READONLY,
                0,
                0,
                std::ptr::null(),
            );
            if mapping.is_null() {
                return None;
            }
            let view = MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, len);
            CloseHandle(mapping);
            if view.Value.is_null() {
                return None;
            }
            let bytes = std::slice::from_raw_parts(view.Value.cast::<u8>(), len);
            Some(Self::Mapped { _file: file, bytes })
        }
    }

    fn bytes(&'static self) -> &'static [u8] {
        match self {
            Self::Mapped { bytes, .. } => bytes,
            Self::Owned(bytes) => bytes,
        }
    }
}

pub fn chinese(bold: bool) -> Option<egui::FontData> {
    static REGULAR: OnceLock<Option<FontSource>> = OnceLock::new();
    static BOLD: OnceLock<Option<FontSource>> = OnceLock::new();
    let (cache, candidates): (_, &[&str]) = if bold {
        (
            &BOLD,
            &[
                r"C:\Windows\Fonts\msyhbd.ttc",
                r"C:\Windows\Fonts\msyhbd.ttf",
            ],
        )
    } else {
        (
            &REGULAR,
            &[
                r"C:\Windows\Fonts\msyh.ttc",
                r"C:\Windows\Fonts\msyh.ttf",
                r"C:\Windows\Fonts\simhei.ttf",
            ],
        )
    };
    let source = cache
        .get_or_init(|| candidates.iter().find_map(|p| FontSource::open(p)))
        .as_ref()?;
    Some(egui::FontData::from_static(source.bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn egui_borrows_the_same_font_bytes_across_reloads() {
        for bold in [false, true] {
            if let Some(first) = chinese(bold) {
                let second = chinese(bold).unwrap();
                assert!(matches!(first.font, std::borrow::Cow::Borrowed(_)));
                assert_eq!(first.font.as_ptr(), second.font.as_ptr());
            }
        }
    }
}
