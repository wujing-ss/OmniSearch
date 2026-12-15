use encoding_rs::{GB18030, UTF_16BE, UTF_16LE};
use std::fs::File;
use std::io::Read;
use std::path::Path;

const MAX_TEXT_BYTES: u64 = 2 * 1024 * 1024;

pub fn truncate_chars(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((idx, _)) => text[..idx].to_owned(),
        None => text.to_owned(),
    }
}

pub fn extract_plain_text(path: &Path, max_chars: usize) -> anyhow::Result<String> {
    let meta = std::fs::metadata(path)?;
    if meta.len() > MAX_TEXT_BYTES {
        anyhow::bail!("文本文件超过 2 MB 上限");
    }

    let file = File::open(path)?;
    let mut bytes = Vec::with_capacity(meta.len().min(MAX_TEXT_BYTES) as usize);
    file.take(MAX_TEXT_BYTES + 1).read_to_end(&mut bytes)?;

    decode_text_bytes(&bytes, max_chars)
}

pub fn decode_text_bytes(bytes: &[u8], max_chars: usize) -> anyhow::Result<String> {
    if bytes.is_empty() {
        return Ok(String::new());
    }

    // 1. BOM-first detection (never reject UTF-16 on \0 bytes)
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let (decoded, _, _) = UTF_16LE.decode(rest);
        return Ok(truncate_chars(&decoded, max_chars));
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        let (decoded, _, _) = UTF_16BE.decode(rest);
        return Ok(truncate_chars(&decoded, max_chars));
    }

    let content = match bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        Some(rest) => rest,
        None => {
            // 2. No BOM: inspect first 8 KB for \0 to skip binary files deterministically
            if bytes[..bytes.len().min(8192)].contains(&0) {
                anyhow::bail!("无 BOM 文件包含空字节，判定为二进制文件");
            }
            bytes
        }
    };

    if let Ok(utf8) = std::str::from_utf8(content) {
        return Ok(truncate_chars(utf8, max_chars));
    }

    let (decoded, _, _) = GB18030.decode(content);
    Ok(truncate_chars(&decoded, max_chars))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_decode_utf8_and_bom() {
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice("项目预算2026".as_bytes());
        let res = decode_text_bytes(&bytes, 1000).unwrap();
        assert_eq!(res, "项目预算2026");
    }

    #[test]
    fn test_decode_utf16_le_and_be_mixed() {
        let text = "预算 Budget 123\r\n核心主力 Core";
        // UTF-16 LE with BOM
        let mut le_bytes = vec![0xFF, 0xFE];
        for unit in text.encode_utf16() {
            le_bytes.extend_from_slice(&unit.to_le_bytes());
        }
        assert_eq!(decode_text_bytes(&le_bytes, 1000).unwrap(), text);

        // UTF-16 BE with BOM
        let mut be_bytes = vec![0xFE, 0xFF];
        for unit in text.encode_utf16() {
            be_bytes.extend_from_slice(&unit.to_be_bytes());
        }
        assert_eq!(decode_text_bytes(&be_bytes, 1000).unwrap(), text);
    }

    #[test]
    fn test_decode_gb18030_without_bom() {
        let text = "年度预算汇总表";
        let (encoded, _, _) = GB18030.encode(text);
        let decoded = decode_text_bytes(&encoded, 1000).unwrap();
        assert_eq!(decoded, text);
    }

    #[test]
    fn test_reject_binary_without_bom() {
        let bytes = b"ELF\x00\x01\x02binary";
        assert!(decode_text_bytes(bytes, 1000).is_err());
    }
}
