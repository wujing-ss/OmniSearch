use crate::extract::text::truncate_chars;
use quick_xml::events::Event;
use quick_xml::Reader;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use zip::ZipArchive;

pub fn extract_office_text(
    path: &Path,
    ext_lower: &str,
    max_chars: usize,
) -> anyhow::Result<String> {
    let file = File::open(path)?;
    let mut archive = ZipArchive::new(file)?;

    match ext_lower {
        "docx" => extract_docx(&mut archive, max_chars),
        "xlsx" | "xlsm" => extract_xlsx(&mut archive, max_chars),
        "pptx" => extract_pptx(&mut archive, max_chars),
        _ => anyhow::bail!("不支持的 Office 格式: {ext_lower}"),
    }
}

fn read_zip_entry_xml(archive: &mut ZipArchive<File>, name: &str) -> anyhow::Result<String> {
    let mut entry = archive.by_name(name)?;
    let mut s = String::new();
    entry.read_to_string(&mut s)?;
    Ok(s)
}

fn matching_entries(archive: &ZipArchive<File>, pred: impl Fn(&str) -> bool) -> Vec<String> {
    archive
        .file_names()
        .filter(|name| pred(name))
        .map(str::to_owned)
        .collect()
}

fn collect_xml_text_tags(
    xml: &str,
    text_tag: &[u8],
    break_tags: &[&[u8]],
    out: &mut String,
    cur_chars: &mut usize,
    max_chars: usize,
) {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut in_target = false;

    loop {
        if *cur_chars >= max_chars {
            break;
        }
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                if e.local_name().as_ref() == text_tag {
                    in_target = true;
                }
            }
            Ok(Event::End(e)) => {
                let local = e.local_name();
                let name = local.as_ref();
                if name == text_tag {
                    in_target = false;
                } else if break_tags.contains(&name) && !out.ends_with('\n') && !out.is_empty() {
                    out.push('\n');
                    *cur_chars += 1;
                }
            }
            Ok(Event::Text(e)) if in_target => {
                if let Ok(txt) = e.unescape() {
                    out.push_str(&txt);
                    *cur_chars += txt.chars().count();
                }
            }
            Ok(Event::CData(e)) if in_target => {
                let txt = String::from_utf8_lossy(&e);
                out.push_str(&txt);
                *cur_chars += txt.chars().count();
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
}

fn extract_xml_entries(
    archive: &mut ZipArchive<File>,
    entries: &[String],
    break_tags: &[&[u8]],
    max_chars: usize,
) -> String {
    let mut out = String::new();
    let mut cur_chars = 0;
    for name in entries {
        if cur_chars >= max_chars {
            break;
        }
        if let Ok(xml) = read_zip_entry_xml(archive, name) {
            collect_xml_text_tags(&xml, b"t", break_tags, &mut out, &mut cur_chars, max_chars);
            if !out.ends_with('\n') && !out.is_empty() {
                out.push('\n');
                cur_chars += 1;
            }
        }
    }
    truncate_chars(&out, max_chars)
}

fn extract_docx(archive: &mut ZipArchive<File>, max_chars: usize) -> anyhow::Result<String> {
    let mut targets = matching_entries(archive, |name| {
        name == "word/document.xml"
            || (name.starts_with("word/header") && name.ends_with(".xml"))
            || (name.starts_with("word/footer") && name.ends_with(".xml"))
    });
    // Ensure document.xml comes first
    targets.sort_by_key(|n| (n != "word/document.xml", n.clone()));
    if targets.is_empty() {
        anyhow::bail!("无效的 docx 结构");
    }
    Ok(extract_xml_entries(
        archive,
        &targets,
        &[b"p", b"tr"],
        max_chars,
    ))
}

fn extract_xlsx(archive: &mut ZipArchive<File>, max_chars: usize) -> anyhow::Result<String> {
    let mut out = String::new();
    let mut cur_chars = 0;

    if let Ok(shared_xml) = read_zip_entry_xml(archive, "xl/sharedStrings.xml") {
        collect_xml_text_tags(
            &shared_xml,
            b"t",
            &[b"si"],
            &mut out,
            &mut cur_chars,
            max_chars,
        );
    }

    // Also inspect worksheets for inlineStr (<t>) or numeric cell values (<v> when not shared string)
    let mut sheet_names = matching_entries(archive, |n| {
        n.starts_with("xl/worksheets/sheet") && n.ends_with(".xml")
    });
    sheet_names.sort();

    for sheet in sheet_names {
        if cur_chars >= max_chars {
            break;
        }
        if let Ok(xml) = read_zip_entry_xml(archive, &sheet) {
            collect_xlsx_sheet_inline_and_values(&xml, &mut out, &mut cur_chars, max_chars);
        }
    }

    Ok(truncate_chars(&out, max_chars))
}

fn collect_xlsx_sheet_inline_and_values(
    xml: &str,
    out: &mut String,
    cur_chars: &mut usize,
    max_chars: usize,
) {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut cell_is_shared = false;
    let mut in_inline_t = false;
    let mut in_val = false;

    loop {
        if *cur_chars >= max_chars {
            break;
        }
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let local = e.local_name();
                match local.as_ref() {
                    b"c" => {
                        cell_is_shared = false;
                        for attr in e.attributes().flatten() {
                            if attr.key.as_ref() == b"t" && attr.value.as_ref() == b"s" {
                                cell_is_shared = true;
                            }
                        }
                    }
                    b"t" => in_inline_t = true,
                    b"v" if !cell_is_shared => in_val = true,
                    _ => {}
                }
            }
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                b"t" => in_inline_t = false,
                b"v" => {
                    if in_val && !out.ends_with('\n') && !out.is_empty() {
                        out.push(' ');
                        *cur_chars += 1;
                    }
                    in_val = false;
                }
                b"row" if !out.ends_with('\n') && !out.is_empty() => {
                    out.push('\n');
                    *cur_chars += 1;
                }
                _ => {}
            },
            Ok(Event::Text(e)) if in_inline_t || in_val => {
                if let Ok(txt) = e.unescape() {
                    out.push_str(&txt);
                    *cur_chars += txt.chars().count();
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
}

fn extract_pptx(archive: &mut ZipArchive<File>, max_chars: usize) -> anyhow::Result<String> {
    let mut slides = matching_entries(archive, |n| {
        n.starts_with("ppt/slides/slide") && n.ends_with(".xml")
    });
    slides.sort();
    if slides.is_empty() {
        anyhow::bail!("无效的 pptx 结构");
    }
    Ok(extract_xml_entries(archive, &slides, &[b"p"], max_chars))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    use zip::ZipWriter;

    pub fn write_test_docx(path: &Path, paragraphs: &[&str]) {
        let file = File::create(path).unwrap();
        let mut zip = ZipWriter::new(file);
        zip.start_file("word/document.xml", SimpleFileOptions::default())
            .unwrap();
        let mut xml = String::from(r#"<?xml version="1.0" encoding="UTF-8"?><w:document><w:body>"#);
        for p in paragraphs {
            xml.push_str("<w:p><w:r><w:t>");
            xml.push_str(p);
            xml.push_str("</w:t></w:r></w:p>");
        }
        xml.push_str("</w:body></w:document>");
        zip.write_all(xml.as_bytes()).unwrap();
        zip.finish().unwrap();
    }

    pub fn write_test_xlsx(path: &Path, shared_strings: &[&str]) {
        let file = File::create(path).unwrap();
        let mut zip = ZipWriter::new(file);
        zip.start_file("xl/sharedStrings.xml", SimpleFileOptions::default())
            .unwrap();
        let mut xml = String::from(r#"<?xml version="1.0" encoding="UTF-8"?><sst>"#);
        for s in shared_strings {
            xml.push_str("<si><t>");
            xml.push_str(s);
            xml.push_str("</t></si>");
        }
        xml.push_str("</sst>");
        zip.write_all(xml.as_bytes()).unwrap();
        zip.finish().unwrap();
    }

    #[test]
    fn test_extract_docx_past_16kb_and_xlsx_budget() {
        let tmp = std::env::temp_dir().join("omnisearch_office_test");
        let _ = std::fs::create_dir_all(&tmp);

        let docx_path = tmp.join("report.docx");
        let padding = "背景说明测试内容".repeat(1200); // > 20 KB UTF-8
        write_test_docx(&docx_path, &[&padding, "本阶段的核心主力团队负责推进"]);

        let extracted = extract_office_text(&docx_path, "docx", 200_000).unwrap();
        assert!(extracted.contains("核心主力"));

        let xlsx_path = tmp.join("table_2026.xlsx");
        write_test_xlsx(&xlsx_path, &["部门名称", "2026年度研发预算", "1200000"]);
        let xlsx_text = extract_office_text(&xlsx_path, "xlsx", 200_000).unwrap();
        assert!(xlsx_text.contains("预算"));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
