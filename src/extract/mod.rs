pub(crate) mod office;
pub mod text;

use crate::config::ContentFileTypes;
use std::path::Path;

const MAX_DOC_BYTES: u64 = 30 * 1024 * 1024;
const MAX_NOISY_TEXT_BYTES: u64 = 512 * 1024;
const MAX_EXTRACT_CHARS: usize = 200_000;

pub fn is_supported_content_ext(ext_lower: &str) -> bool {
    ContentFileTypes::ALL.allows_ext(ext_lower)
}

fn extract_pdf_text(path: &Path, max_chars: usize) -> anyhow::Result<String> {
    let path_owned = path.to_path_buf();
    let res = std::panic::catch_unwind(move || pdf_extract::extract_text(&path_owned));
    match res {
        Ok(Ok(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                anyhow::bail!("PDF 不含可提取文本层（可能为纯扫描图片）");
            }
            Ok(text::truncate_chars(trimmed, max_chars))
        }
        Ok(Err(e)) => anyhow::bail!("PDF 文本提取失败: {e}"),
        Err(_) => anyhow::bail!("PDF 解析发生内部异常（可能已加密或损坏）"),
    }
}

pub fn extract_document_text(path: &Path, ext_lower: &str) -> anyhow::Result<String> {
    let meta = std::fs::metadata(path)?;
    if !meta.is_file() {
        anyhow::bail!("非普通文件");
    }
    if meta.len() > MAX_DOC_BYTES {
        anyhow::bail!("文档体积超过 30 MB 上限");
    }

    match ext_lower {
        "docx" | "xlsx" | "xlsm" | "pptx" => {
            office::extract_office_text(path, ext_lower, MAX_EXTRACT_CHARS)
        }
        "pdf" => extract_pdf_text(path, MAX_EXTRACT_CHARS),
        _ if is_supported_content_ext(ext_lower) => {
            if matches!(ext_lower, "json" | "log" | "xml" | "html" | "css" | "js")
                && meta.len() > MAX_NOISY_TEXT_BYTES
            {
                anyhow::bail!("数据/日志文本超过 512 KB 上限");
            }
            text::extract_plain_text(path, MAX_EXTRACT_CHARS)
        }
        _ => anyhow::bail!("不支持的正文格式: {ext_lower}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_legacy_binary_office_excluded() {
        assert!(!is_supported_content_ext("doc"));
        assert!(!is_supported_content_ext("xls"));
        assert!(!is_supported_content_ext("ppt"));
        assert!(is_supported_content_ext("docx"));
        assert!(is_supported_content_ext("xlsx"));
        assert!(is_supported_content_ext("pptx"));
        assert!(is_supported_content_ext("pdf"));
    }

    #[test]
    fn corrupted_pdf_and_panic_unwind_are_isolated() {
        let caught = std::panic::catch_unwind(|| panic!("simulated pdf parser panic"));
        assert!(caught.is_err(), "release profile must preserve unwind");

        let dir = tempfile::tempdir().unwrap();
        let bad_pdf = dir.path().join("corrupted.pdf");
        std::fs::write(&bad_pdf, b"%PDF-1.7\n1 0 obj\n<< /Type /Catalog /Pages 99 0 R >>\ntrailer\n<< /Root 1 0 R >>\n%%EOF").unwrap();
        assert!(extract_pdf_text(&bad_pdf, MAX_EXTRACT_CHARS).is_err());
    }
}
