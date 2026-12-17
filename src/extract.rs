use flate2::read::ZlibDecoder;
use regex::Regex;
use std::io::Read;
use std::path::Path;
use std::sync::OnceLock;
use zip::ZipArchive;

const MAX_XML_ENTRY_BYTES: u64 = 16 * 1024 * 1024;
const MAX_ZIP_TOTAL_BYTES: u64 = 32 * 1024 * 1024;
const MAX_ZIP_ENTRIES: usize = 4096;
const MAX_PDF_FILE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_PDF_DECOMPRESSED_STREAM_BYTES: u64 = 16 * 1024 * 1024;

/// Extract plain readable text from uploaded documents (PDF, DOCX, XLSX, PPTX, ODT).
pub fn extract_document_text(path: &Path, ext: &str, max_chars: usize) -> String {
    let low = ext.trim().trim_start_matches('.').to_lowercase();
    let out = match low.as_str() {
        "pdf" => extract_pdf_text(path, max_chars),
        "docx" | "odt" => extract_zip_xml_text(
            path,
            &["word/document.xml", "word/header", "word/footer", "content.xml"],
            max_chars,
        ),
        "xlsx" => extract_xlsx_text(path, max_chars),
        "pptx" => extract_zip_xml_text(
            path,
            &["ppt/slides/slide", "ppt/notesSlides/notesSlide"],
            max_chars,
        ),
        _ => String::new(),
    };
    truncate_chars(out.trim(), max_chars)
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut end = 0;
    for (idx, (byte_idx, _)) in s.char_indices().enumerate() {
        if idx >= max_chars {
            end = byte_idx;
            break;
        }
    }
    if end == 0 {
        s.to_string()
    } else {
        format!("{}\n\n... [truncated at {} chars]", &s[..end], max_chars)
    }
}

fn unescape_xml(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#10;", "\n")
        .replace("&#13;", "")
}

fn strip_xml_tags(xml: &str) -> String {
    static RE_PARA: OnceLock<Regex> = OnceLock::new();
    static RE_TAB: OnceLock<Regex> = OnceLock::new();
    static RE_TAG: OnceLock<Regex> = OnceLock::new();

    let re_para = RE_PARA.get_or_init(|| {
        Regex::new(r"(?i)</(?:w:p|w:tr|text:p|a:p|p|row|tr|br|li)>|<w:br[^>]*/?>|<a:br[^>]*/?>")
            .unwrap()
    });
    let re_tab = RE_TAB
        .get_or_init(|| Regex::new(r"(?i)<w:tab[^>]*/?>|</(?:w:tc|c|td|th)>").unwrap());
    let re_tag = RE_TAG.get_or_init(|| Regex::new(r"<[^>]+>").unwrap());

    let step1 = re_para.replace_all(xml, "\n");
    let step2 = re_tab.replace_all(&step1, "\t");
    let step3 = re_tag.replace_all(&step2, "");
    let unescaped = unescape_xml(&step3);

    let mut lines = Vec::new();
    for ln in unescaped.lines() {
        let trimmed = ln.trim();
        if !trimmed.is_empty() {
            lines.push(trimmed.to_string());
        }
    }
    lines.join("\n")
}

fn read_zip_string(
    archive: &mut ZipArchive<std::fs::File>,
    name: &str,
    remaining_total: &mut u64,
) -> Option<String> {
    if *remaining_total == 0 {
        return None;
    }
    let file = archive.by_name(name).ok()?;
    let cap = (*remaining_total).min(MAX_XML_ENTRY_BYTES);
    let mut buf = Vec::new();
    file.take(cap).read_to_end(&mut buf).ok()?;
    *remaining_total = remaining_total.saturating_sub(buf.len() as u64);
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn extract_zip_xml_text(path: &Path, prefixes: &[&str], max_chars: usize) -> String {
    let Ok(file) = std::fs::File::open(path) else {
        return String::new();
    };
    let Ok(mut archive) = ZipArchive::new(file) else {
        return String::new();
    };
    let limit = archive.len().min(MAX_ZIP_ENTRIES);
    let mut names: Vec<String> = Vec::new();
    for i in 0..limit {
        if let Ok(entry) = archive.by_index(i) {
            // zip 9: name() returns Result<Cow<str>, ZipError>
            if let Ok(n) = entry.name() {
                let n = n.to_string();
                if prefixes.iter().any(|p| n.starts_with(p)) && n.ends_with(".xml") {
                    names.push(n);
                }
            }
        }
    }
    names.sort();

    let mut remaining = MAX_ZIP_TOTAL_BYTES;
    let mut chunks = Vec::new();
    let mut used = 0usize;
    for name in names {
        if used >= max_chars {
            break;
        }
        if let Some(xml) = read_zip_string(&mut archive, &name, &mut remaining) {
            let text = strip_xml_tags(&xml);
            if !text.is_empty() {
                used += text.chars().count();
                chunks.push(text);
            }
        }
    }
    chunks.join("\n\n")
}

fn extract_xlsx_text(path: &Path, max_chars: usize) -> String {
    static RE_RPH: OnceLock<Regex> = OnceLock::new();
    static RE_SI: OnceLock<Regex> = OnceLock::new();
    static RE_ROW: OnceLock<Regex> = OnceLock::new();
    static RE_CELL: OnceLock<Regex> = OnceLock::new();
    static RE_VAL: OnceLock<Regex> = OnceLock::new();

    let Ok(file) = std::fs::File::open(path) else {
        return String::new();
    };
    let Ok(mut archive) = ZipArchive::new(file) else {
        return String::new();
    };
    let mut remaining = MAX_ZIP_TOTAL_BYTES;

    let re_rph = RE_RPH.get_or_init(|| Regex::new(r"(?is)<rPh\b[^>]*>.*?</rPh>").unwrap());
    // Match both `<si>...</si>` and self-closing `<si/>` so shared-string indexes stay aligned.
    let re_si =
        RE_SI.get_or_init(|| Regex::new(r"(?s)<si(?:\s[^>]*)?/>|<si[^>]*>(.*?)</si>").unwrap());

    let mut shared_strings: Vec<String> = Vec::new();
    if let Some(xml) = read_zip_string(&mut archive, "xl/sharedStrings.xml", &mut remaining) {
        let cleaned = re_rph.replace_all(&xml, "");
        for cap in re_si.captures_iter(&cleaned) {
            if let Some(inner) = cap.get(1) {
                shared_strings.push(strip_xml_tags(inner.as_str()));
            } else {
                shared_strings.push(String::new());
            }
        }
    }

    let limit = archive.len().min(MAX_ZIP_ENTRIES);
    let mut sheets = Vec::new();
    for i in 0..limit {
        if let Ok(entry) = archive.by_index(i) {
            // zip 9: name() returns Result<Cow<str>, ZipError>
            if let Ok(n) = entry.name() {
                let n = n.to_string();
                if n.starts_with("xl/worksheets/sheet") && n.ends_with(".xml") {
                    sheets.push(n);
                }
            }
        }
    }
    sheets.sort();

    let re_row = RE_ROW.get_or_init(|| Regex::new(r"(?s)<row[^>]*>(.*?)</row>").unwrap());
    let re_cell = RE_CELL.get_or_init(|| Regex::new(r#"(?s)<c([^>]*)>(.*?)</c>"#).unwrap());
    let re_val = RE_VAL.get_or_init(|| Regex::new(r"(?s)<v[^>]*>(.*?)</v>|<t[^>]*>(.*?)</t>").unwrap());

    let mut output = Vec::new();
    let mut used = 0usize;
    for sname in sheets {
        let Some(xml) = read_zip_string(&mut archive, &sname, &mut remaining) else {
            continue;
        };
        let header = format!("[{}]", sname);
        used += header.chars().count();
        output.push(header);
        for row_cap in re_row.captures_iter(&xml) {
            let mut vals = Vec::new();
            for cell_cap in re_cell.captures_iter(&row_cap[1]) {
                let attrs = &cell_cap[1];
                let inner = re_rph.replace_all(&cell_cap[2], "");
                let raw_v = re_val
                    .captures(&inner)
                    .and_then(|c| c.get(1).or_else(|| c.get(2)).map(|m| m.as_str().trim().to_string()))
                    .unwrap_or_default();
                if attrs.contains(r#"t="s""#) {
                    if let Ok(idx) = raw_v.parse::<usize>() {
                        if let Some(s) = shared_strings.get(idx) {
                            vals.push(s.clone());
                            continue;
                        }
                    }
                }
                if !raw_v.is_empty() {
                    vals.push(unescape_xml(&raw_v));
                }
            }
            if !vals.is_empty() {
                let line = vals.join("\t");
                used += line.chars().count() + 1;
                output.push(line);
                if used >= max_chars {
                    break;
                }
            }
        }
        if used >= max_chars {
            break;
        }
    }
    output.join("\n")
}

/// Pure-Rust PDF text extractor supporting uncompressed and FlateDecode text streams.
pub fn extract_pdf_text(path: &Path, max_chars: usize) -> String {
    let Ok(f) = std::fs::File::open(path) else {
        return String::new();
    };
    let Ok(md) = f.metadata() else {
        return String::new();
    };
    if !md.is_file() || md.len() > MAX_PDF_FILE_BYTES {
        return String::new();
    }
    let mut bytes = Vec::new();
    if f.take(MAX_PDF_FILE_BYTES + 1).read_to_end(&mut bytes).is_err() {
        return String::new();
    }
    if bytes.len() as u64 > MAX_PDF_FILE_BYTES {
        return String::new();
    }

    let mut extracted = Vec::new();
    let mut used = 0usize;
    let mut pos = 0usize;

    while let Some(rel_start) = find_subslice(&bytes[pos..], b"stream") {
        let s_idx = pos + rel_start + 6;
        let stream_start = if bytes.get(s_idx..s_idx + 2) == Some(b"\r\n") {
            s_idx + 2
        } else if bytes.get(s_idx..s_idx + 1) == Some(b"\n")
            || bytes.get(s_idx..s_idx + 1) == Some(b"\r")
        {
            s_idx + 1
        } else {
            pos = s_idx;
            continue;
        };
        let Some(rel_end) = find_subslice(&bytes[stream_start..], b"endstream") else {
            break;
        };
        let stream_end = stream_start + rel_end;
        let raw_stream = &bytes[stream_start..stream_end];

        // Try bounded FlateDecode first; fall back to raw stream if not compressed.
        let mut decoded = Vec::new();
        let decoder = ZlibDecoder::new(raw_stream);
        let content_bytes = if decoder
            .take(MAX_PDF_DECOMPRESSED_STREAM_BYTES)
            .read_to_end(&mut decoded)
            .is_ok()
            && !decoded.is_empty()
        {
            &decoded
        } else {
            raw_stream
        };

        let text_chunk = extract_pdf_operators(&String::from_utf8_lossy(content_bytes));
        if !text_chunk.trim().is_empty() {
            used += text_chunk.chars().count() + 1;
            extracted.push(text_chunk);
        }
        if used >= max_chars {
            break;
        }
        pos = stream_end + 9;
    }

    if extracted.is_empty() {
        let lossy = String::from_utf8_lossy(&bytes);
        let fallback = extract_pdf_operators(&lossy);
        if !fallback.trim().is_empty() {
            return fallback;
        }
    }
    extracted.join("\n")
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn extract_pdf_operators(content: &str) -> String {
    static RE_BT: OnceLock<Regex> = OnceLock::new();
    static RE_STR: OnceLock<Regex> = OnceLock::new();
    let re_bt = RE_BT.get_or_init(|| Regex::new(r"(?s)BT(.*?)ET").unwrap());
    let re_str = RE_STR.get_or_init(|| Regex::new(r"\(((?:\\.|[^\\)])*)\)").unwrap());
    let mut lines = Vec::new();

    for cap in re_bt.captures_iter(content) {
        let block = &cap[1];
        let mut parts = Vec::new();
        for s_cap in re_str.captures_iter(block) {
            let unescaped = unescape_pdf_literal(&s_cap[1]);
            if !unescaped.trim().is_empty() {
                parts.push(unescaped);
            }
        }
        if !parts.is_empty() {
            lines.push(parts.join(" "));
        }
    }
    lines.join("\n")
}

fn unescape_pdf_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('(') => out.push('('),
                Some(')') => out.push(')'),
                Some('\\') => out.push('\\'),
                Some(other) => out.push(other),
                None => break,
            }
        } else if c.is_control() && c != '\n' && c != '\t' {
            continue;
        } else {
            out.push(c);
        }
    }
    out
}
