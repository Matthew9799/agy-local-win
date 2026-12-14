//! Stream prefix filtering and defense-in-depth scrubbing for leaked tool calls, thinking tags, and chat/plan metadata.

use crate::tools::truncate_chars;

/// Return the largest prefix of `s` that ends on a UTF-8 char boundary at or before `pos`.
pub fn floor_char_boundary(s: &str, pos: usize) -> usize {
    let mut p = pos.min(s.len());
    while p > 0 && !s.is_char_boundary(p) {
        p -= 1;
    }
    p
}

/// True when `text` contains a (possibly partial) leaked tool-call XML fragment.
pub fn contains_leaked_tool_markup(text: &str) -> bool {
    let low = text.to_ascii_lowercase();
    low.contains("tool_call") || low.contains("<function=") || low.contains("<parameter=")
}

/// Strip a trailing leaked tool-call fragment (`<tool_call>` / `<function=`) from accumulated text.
pub fn strip_leaked_tool_call_text(content: &mut String) {
    let low = content.to_ascii_lowercase();
    let pos = low.rfind("<tool_call>").or_else(|| low.rfind("<function="));
    if let Some(pos) = pos {
        let pos = floor_char_boundary(content, pos);
        content.truncate(pos);
        let trimmed_end = content.trim_end();
        let trimmed_len = floor_char_boundary(trimmed_end, trimmed_end.len());
        content.truncate(trimmed_len);
    }
}

/// Remove COMPLETE leaked `<tool_call>...</tool_call>` blocks from accumulated content.
pub fn strip_complete_leaked_calls_text(content: &mut String) {
    loop {
        let low = content.to_ascii_lowercase();
        let Some(open_rel) = low.find("<tool_call>") else {
            break;
        };
        let search_from = open_rel + "<tool_call>".len();
        let Some(close_after) = low[search_from..].find("</tool_call>") else {
            break;
        };
        let close_rel = search_from + close_after;
        let open = floor_char_boundary(content, open_rel);
        let close = floor_char_boundary(content, close_rel);
        let end = floor_char_boundary(content, (close + "</tool_call>".len()).min(content.len()));
        if open >= end {
            break;
        }
        content.drain(open..end);
    }
    let trimmed_end = content.trim_end();
    let trimmed_len = floor_char_boundary(trimmed_end, trimmed_end.len());
    content.truncate(trimmed_len);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MetaTagKind {
    Title,
    Meta,
    Strip,
}

const STREAM_META_PREFIXES: &[(&str, MetaTagKind, usize)] = &[
    ("[[chat_title:", MetaTagKind::Title, 320),
    ("[[chat_title]]", MetaTagKind::Strip, 64),
    ("[[chat_meta:", MetaTagKind::Meta, 320),
    ("[[chat_meta]]", MetaTagKind::Strip, 64),
    ("[[plan_steps:", MetaTagKind::Strip, 1536),
    ("[[plan_steps ", MetaTagKind::Strip, 1536),
    ("[[plan:", MetaTagKind::Strip, 1536),
    ("[[plan ", MetaTagKind::Strip, 1536),
    ("[[plan=", MetaTagKind::Strip, 1536),
    ("[[plan]]", MetaTagKind::Strip, 64),
    ("[[steps:", MetaTagKind::Strip, 1536),
    ("[[steps ", MetaTagKind::Strip, 1536),
    ("[[steps]]", MetaTagKind::Strip, 64),
];

const SCRUB_META_PREFIXES: &[&str] = &[
    "[[chat_title",
    "[[chat_meta",
    "[[plan_steps:",
    "[[plan_steps ",
    "[[plan:",
    "[[plan ",
    "[[plan=",
    "[[plan]]",
    "[[steps:",
    "[[steps ",
    "[[steps]]",
];

fn find_next_meta_tag(low: &str) -> Option<(usize, usize)> {
    let mut best: Option<(usize, usize)> = None;
    for prefix in SCRUB_META_PREFIXES {
        if let Some(pos) = low.find(prefix) {
            match best {
                Some((best_pos, _)) if pos >= best_pos => {}
                _ => best = Some((pos, prefix.len())),
            }
        }
    }
    best
}

/// Fast check for leaked `[[CHAT_TITLE:...]]`, `[[CHAT_META:...]]`, or `[[PLAN:...]]` tags.
pub fn contains_leaked_meta_tag(raw: &str) -> bool {
    raw.contains("[[") && find_next_meta_tag(&raw.to_ascii_lowercase()).is_some()
}

/// Stateful zero-latency stream prefix filter for `[[CHAT_TITLE: ...]]`,
/// `[[CHAT_META: title="..." ...]]`, and leaked `[[PLAN: ...]]` / `[[STEPS: ...]]` tags.
pub struct StreamMetaParser {
    enabled: bool,
    decided: bool,
    stripped_any: bool,
    buf: String,
}

impl StreamMetaParser {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            decided: !enabled,
            stripped_any: false,
            buf: String::new(),
        }
    }

    pub fn push(&mut self, delta: &str) -> (Option<(String, String)>, String) {
        if !self.enabled || self.decided {
            return (None, delta.to_string());
        }
        self.buf.push_str(delta);
        let mut parsed_meta: Option<(String, String)> = None;

        loop {
            if self.stripped_any {
                let nl_trimmed = self.buf.trim_start_matches(['\r', '\n']);
                if nl_trimmed.len() != self.buf.len() {
                    self.buf = nl_trimmed.to_string();
                }
            }
            let trimmed = self.buf.trim_start();
            if trimmed.is_empty() {
                if self.buf.len() >= 24 {
                    self.decided = true;
                    return (parsed_meta, std::mem::take(&mut self.buf));
                }
                return (parsed_meta, String::new());
            }

            let max_prefix_chars = STREAM_META_PREFIXES
                .iter()
                .map(|(p, _, _)| p.len())
                .max()
                .unwrap_or(13);
            let low_head: String = trimmed
                .chars()
                .take(max_prefix_chars)
                .map(|c| c.to_ascii_lowercase())
                .collect();

            let matched = STREAM_META_PREFIXES
                .iter()
                .find(|(p, _, _)| low_head.starts_with(p));
            let Some((prefix, kind, max_len)) = matched else {
                let could_match = STREAM_META_PREFIXES
                    .iter()
                    .any(|(p, _, _)| p.starts_with(&low_head));
                if could_match && self.buf.len() < 48 {
                    return (parsed_meta, String::new());
                }
                self.decided = true;
                return (parsed_meta, std::mem::take(&mut self.buf));
            };

            let prefix_byte_len: usize =
                trimmed.chars().take(prefix.len()).map(|c| c.len_utf8()).sum();
            if prefix.ends_with("]]") {
                let after = &trimmed[prefix_byte_len..];
                self.buf = after.trim_start_matches(['\r', '\n']).to_string();
                self.stripped_any = true;
                continue;
            }
            if let Some(rel_end) = trimmed[prefix_byte_len..].find("]]") {
                let inner = &trimmed[prefix_byte_len..prefix_byte_len + rel_end];
                match kind {
                    MetaTagKind::Title if parsed_meta.is_none() => {
                        parsed_meta = Some((format_clean_chat_title(inner), String::new()));
                    }
                    MetaTagKind::Meta if parsed_meta.is_none() => {
                        let (t, s) = parse_chat_meta_tag(inner);
                        parsed_meta = Some((format_clean_chat_title(&t), s));
                    }
                    MetaTagKind::Title | MetaTagKind::Meta | MetaTagKind::Strip => {}
                }
                let after = &trimmed[prefix_byte_len + rel_end + 2..];
                self.buf = after.trim_start_matches(['\r', '\n']).to_string();
                self.stripped_any = true;
                continue;
            }
            if self.buf.len() > *max_len {
                self.decided = true;
                return (parsed_meta, std::mem::take(&mut self.buf));
            }
            return (parsed_meta, String::new());
        }
    }

    pub fn finish(&mut self) -> String {
        if self.buf.is_empty() {
            String::new()
        } else {
            self.decided = true;
            std::mem::take(&mut self.buf)
        }
    }
}

/// Defense-in-depth removal of leaked `[[CHAT_TITLE: ...]]`, `[[CHAT_META: ...]]`,
/// and `[[PLAN: ...]]` / `[[STEPS: ...]]` tags from complete assistant text.
pub fn strip_chat_meta_tags(raw: &str) -> String {
    if !raw.contains("[[") {
        return raw.to_string();
    }
    let low_all = raw.to_ascii_lowercase();
    if find_next_meta_tag(&low_all).is_none() {
        return raw.to_string();
    }
    let b = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    while i < b.len() {
        let low = &low_all[i..];
        let Some((tag_end_rel, plen)) = find_next_meta_tag(low) else {
            out.push_str(&raw[i..]);
            return out;
        };
        let tag_start = i + tag_end_rel;
        let tag_close_end = if low[tag_end_rel..tag_end_rel + plen].ends_with("]]") {
            tag_start + plen
        } else {
            let Some(rel_close) = low[tag_end_rel + plen..].find("]]") else {
                out.push_str(&raw[i..]);
                return out;
            };
            tag_start + plen + rel_close + 2
        };
        let only_ws_before = raw[i..tag_start]
            .bytes()
            .all(|c| matches!(c, b'\r' | b'\n' | b' ' | b'\t'));
        if only_ws_before {
            let mut k = tag_close_end;
            while k < b.len() && matches!(b[k], b'\r' | b'\n' | b' ' | b'\t') {
                k += 1;
            }
            i = k;
        } else {
            out.push_str(&raw[i..tag_start]);
            if raw[tag_close_end..].trim().is_empty() {
                let trimmed_len = out.trim_end().len();
                out.truncate(trimmed_len);
                return out;
            }
            i = tag_close_end;
        }
    }
    out
}

pub fn format_clean_chat_title(raw: &str) -> String {
    let mut s = clean_push_text(raw, 80);
    let low = s.to_ascii_lowercase();
    if let Some(rest) = low
        .strip_prefix("title:")
        .or_else(|| low.strip_prefix("chat title:"))
    {
        let off = s.len() - rest.len();
        s = s[off..].trim().to_string();
    }
    s = s
        .trim_matches(['"', '\'', '`', '*', '_', '-', ' '])
        .trim_end_matches(['.', ':', ';', '!', '?'])
        .trim()
        .to_string();
    if s.is_empty() {
        return String::new();
    }

    let formatted: Vec<String> = s
        .split_whitespace()
        .map(|w| {
            let lower = w.to_ascii_lowercase();
            match lower.as_str() {
                "ffmpeg" => return "FFmpeg".to_string(),
                "docker" => return "Docker".to_string(),
                "sqlite" => return "SQLite".to_string(),
                "github" => return "GitHub".to_string(),
                "openai" => return "OpenAI".to_string(),
                "rocm" => return "ROCm".to_string(),
                "gpu" | "cpu" | "ram" | "vram" | "api" | "ssh" | "cli" | "ui" | "ux" | "sse"
                | "mcp" | "llm" | "ai" | "sql" | "json" | "yaml" | "toml" | "html" | "css"
                | "js" | "ts" | "http" | "https" | "dns" | "tls" | "ssl" | "os" | "cuda"
                | "gguf" => return lower.to_ascii_uppercase(),
                _ => {}
            }
            let has_inner_upper = w.chars().skip(1).any(|c| c.is_ascii_uppercase());
            if has_inner_upper {
                return w.to_string();
            }
            let mut chars = w.chars();
            match chars.next() {
                Some(first) if first.is_ascii_lowercase() => {
                    format!("{}{}", first.to_ascii_uppercase(), chars.as_str())
                }
                _ => w.to_string(),
            }
        })
        .collect();

    let joined = formatted.join(" ");
    if joined.chars().count() <= 56 {
        return joined;
    }
    let mut out = String::new();
    for word in formatted {
        let next_len = if out.is_empty() {
            word.chars().count()
        } else {
            out.chars().count() + 1 + word.chars().count()
        };
        if next_len > 56 {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&word);
    }
    if out.is_empty() {
        truncate_chars(&joined, 56)
    } else {
        out
    }
}

pub fn parse_chat_meta_tag(raw: &str) -> (String, String) {
    let mut title = String::new();
    let mut summary = String::new();
    let extract_val = |s: &str| -> String {
        let t = s.trim();
        let unq = if ((t.starts_with('"') && t.ends_with('"'))
            || (t.starts_with('\'') && t.ends_with('\'')))
            && t.len() >= 2
        {
            &t[1..t.len() - 1]
        } else {
            t
        };
        clean_push_text(unq, 140)
    };
    for part in raw.split('|') {
        let p = part.trim();
        let low = p.to_ascii_lowercase();
        if let Some(rest) = low.strip_prefix("title=").or_else(|| low.strip_prefix("title:")) {
            let offset = p.len() - rest.len();
            title = format_clean_chat_title(&extract_val(&p[offset..]));
        } else if let Some(rest) = low
            .strip_prefix("summary=")
            .or_else(|| low.strip_prefix("summary:"))
        {
            let offset = p.len() - rest.len();
            summary = extract_val(&p[offset..]);
        }
    }
    (title, summary)
}

pub fn strip_thinking_blocks(raw: &str) -> String {
    let low = raw.to_ascii_lowercase();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    while i < low.len() {
        if low[i..].starts_with("<think>") {
            match low[i + 7..].find("</think>") {
                Some(rel) => i = i + 7 + rel + 8,
                None => break,
            }
            continue;
        }
        if low[i..].starts_with("</think>") {
            i += 8;
            continue;
        }
        let next_open = low[i..].find("<think>");
        let next_close = low[i..].find("</think>");
        let next = match (next_open, next_close) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        match next {
            Some(rel) => {
                out.push_str(&raw[i..i + rel]);
                i += rel;
            }
            None => {
                out.push_str(&raw[i..]);
                break;
            }
        }
    }
    out.trim().to_string()
}

pub fn clean_push_text(raw: &str, max_len: usize) -> String {
    let stripped = strip_thinking_blocks(&strip_chat_meta_tags(raw));
    let joined = stripped.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = joined.trim_matches(|c| c == '"' || c == '\'' || c == '`');
    if trimmed.chars().count() <= max_len {
        return trimmed.to_string();
    }
    let mut s = truncate_chars(trimmed, max_len.saturating_sub(1));
    s.push('…');
    s
}

pub fn clean_sidebar_text(raw: &str, max_chars: usize) -> String {
    let cleaned = clean_push_text(raw, max_chars);
    cleaned
        .trim_start_matches("Summary:")
        .trim_start_matches("summary:")
        .trim()
        .to_string()
}
