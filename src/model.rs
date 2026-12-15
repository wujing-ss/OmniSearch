use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i64)]
pub enum FileCategory {
    Folder = 0,
    Document = 1,
    Code = 2,
    Picture = 3,
    Video = 4,
    Audio = 5,
    Other = 6,
}

impl FileCategory {
    pub fn from_ext(ext_lower: &str, is_dir: bool) -> Self {
        if is_dir {
            return Self::Folder;
        }
        match ext_lower {
            "pdf" | "doc" | "docx" | "xls" | "xlsx" | "xlsm" | "ppt" | "pptx" | "txt" | "md"
            | "rtf" | "csv" | "log" | "epub" => Self::Document,
            "rs" | "py" | "js" | "ts" | "tsx" | "jsx" | "json" | "toml" | "yaml" | "yml"
            | "xml" | "html" | "css" | "sql" | "c" | "cpp" | "h" | "hpp" | "go" | "java" | "cs"
            | "sh" | "ps1" | "ini" | "conf" => Self::Code,
            "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "svg" | "ico" => Self::Picture,
            "mp4" | "mkv" | "avi" | "mov" | "wmv" | "flv" | "webm" => Self::Video,
            "mp3" | "wav" | "flac" | "aac" | "ogg" | "m4a" => Self::Audio,
            _ => Self::Other,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryIntent {
    Blended,
    AppsOnly,
    Images,
    FilenameOnly,
    ContentOnly,
}

impl QueryIntent {
    pub fn searches_apps(self) -> bool {
        matches!(self, Self::Blended | Self::AppsOnly)
    }

    pub fn searches_filenames(self) -> bool {
        matches!(self, Self::Blended | Self::FilenameOnly | Self::Images)
    }

    pub fn searches_content(self) -> bool {
        matches!(self, Self::Blended | Self::ContentOnly | Self::Images)
    }
}

#[derive(Debug, Clone)]
pub struct UnifiedQuery {
    pub intent: QueryIntent,
    pub keyword: String,
    pub extensions: Vec<String>,
    pub scope: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub enum UnifiedHit {
    App {
        name: String,
        // A stable Shell parsing name, never a filesystem path or command line.
        path: PathBuf,
        alias: Option<String>,
    },
    Filename {
        name: String,
        path: PathBuf,
        is_dir: bool,
        ext: String,
        #[allow(dead_code)]
        score: u32,
        content_snippet: Option<String>,
    },
    Content {
        name: String,
        path: PathBuf,
        ext: String,
        snippet: String,
    },
}

impl UnifiedHit {
    pub fn path(&self) -> &PathBuf {
        match self {
            Self::App { path, .. } | Self::Filename { path, .. } | Self::Content { path, .. } => {
                path
            }
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Self::App { name, .. } | Self::Filename { name, .. } | Self::Content { name, .. } => {
                name
            }
        }
    }

    pub fn is_dir(&self) -> bool {
        matches!(self, Self::Filename { is_dir: true, .. })
    }

    pub fn snippet(&self) -> Option<&str> {
        match self {
            UnifiedHit::Filename {
                content_snippet, ..
            } => content_snippet.as_deref(),
            UnifiedHit::Content { snippet, .. } => Some(snippet.as_str()),
            Self::App { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct IndexStatus {
    pub indexed_files: usize,
    pub is_scanning_files: bool,
    pub content_indexed: usize,
    pub content_pending: usize,
    pub is_extracting_content: bool,
}

#[derive(Debug, Clone)]
pub enum SearchEvent {
    FilenameResults {
        notice: Option<String>,
        request_id: u64,
        hits: Vec<UnifiedHit>,
    },
    ContentResults {
        request_id: u64,
        hits: Vec<UnifiedHit>,
        notice: Option<String>,
    },
}
