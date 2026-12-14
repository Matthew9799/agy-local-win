//! Recovery and detection of leaked XML `<tool_call>` / `<function=...>` blocks in assistant text.

use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};

fn fn_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?is)^<function=([^>\s]+)>").unwrap())
}

fn param_open_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?is)^\s*<parameter=([^>\s]+)>").unwrap())
}

fn param_close_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?is)^\s*</parameter>").unwrap())
}

fn fn_close_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?is)^\s*</function>").unwrap())
}

fn tc_close_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?is)^\s*</tool_call>").unwrap())
}

fn boundary_close_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?is)(</parameter>)\s*(?:<parameter=|</function>|</tool_call>|$)").unwrap()
    })
}

fn detect_fn_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?is)<function=([^>\s]+)>").unwrap())
}

fn detect_json_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?is)<tool_call>\s*\{[^}]*"name"\s*:\s*"([^"]+)""#).unwrap())
}

fn fenced_code_ranges(text: &str) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut open: Option<(usize, char, usize)> = None;
    let mut pos = 0usize;
    for chunk in text.split_inclusive('\n') {
        let trimmed = chunk.trim_start();
        let lead = trimmed.chars().next();
        if matches!(lead, Some('`') | Some('~')) {
            let fc = lead.unwrap();
            let count = trimmed.chars().take_while(|&c| c == fc).count();
            if count >= 3 {
                if let Some((start, open_ch, open_len)) = open {
                    if fc == open_ch && count >= open_len && trimmed[count..].trim().is_empty() {
                        ranges.push((start, pos + chunk.len()));
                        open = None;
                    }
                } else {
                    open = Some((pos, fc, count));
                }
            }
        }
        pos += chunk.len();
    }
    if let Some((start, _, _)) = open {
        ranges.push((start, text.len()));
    }
    ranges
}

fn find_fence_end(ranges: &[(usize, usize)], pos: usize) -> Option<usize> {
    ranges
        .iter()
        .find(|&&(s, e)| pos >= s && pos < e)
        .map(|&(_, e)| e)
}

/// Parse complete leaked `<tool_call>...</tool_call>` blocks (both Qwen/Hermes XML
/// `<function=name><parameter=k>v</parameter>...</function>` and JSON `{"name": ..., "arguments": ...}`)
/// when an upstream server's XML parser choked on large/nested arguments and leaked them into `text`.
/// Returns `(cleaned_text, recovered_openai_tool_calls)`.
pub fn extract_leaked_tool_calls(text: &str) -> (String, Vec<Value>) {
    let low_all = text.to_ascii_lowercase();
    let has_tc = low_all.contains("<tool_call>");
    let has_bare_fn = low_all.contains("<function=") && low_all.contains("<parameter=");
    if !has_tc && !has_bare_fn {
        return (text.to_string(), Vec::new());
    }

    let fences = fenced_code_ranges(text);
    let mut recovered: Vec<Value> = Vec::new();
    let mut remove_ranges: Vec<(usize, usize)> = Vec::new();
    let mut cursor = 0usize;

    let fn_rx = fn_re();
    let param_open_rx = param_open_re();
    let param_close_rx = param_close_re();
    let fn_close_rx = fn_close_re();
    let tc_close_rx = tc_close_re();
    let boundary_close_rx = boundary_close_re();

    loop {
        if cursor >= text.len() {
            break;
        }
        let rem_low = &low_all[cursor..];
        let next_match = match (rem_low.find("<tool_call>"), rem_low.find("<function=")) {
            (Some(tc), Some(f)) => {
                if tc <= f {
                    Some((cursor + tc, true))
                } else {
                    Some((cursor + f, false))
                }
            }
            (Some(tc), None) => Some((cursor + tc, true)),
            (None, Some(f)) => Some((cursor + f, false)),
            (None, None) => None,
        };
        let Some((blk_start, is_tc_wrapped)) = next_match else {
            break;
        };
        if let Some(fence_end) = find_fence_end(&fences, blk_start) {
            cursor = fence_end;
            continue;
        }
        let after_open = blk_start + if is_tc_wrapped { "<tool_call>".len() } else { 0 };
        let fallback_advance =
            blk_start + if is_tc_wrapped { "<tool_call>".len() } else { "<function=".len() };
        let tail = &text[after_open..];
        let tail_trim = tail.trim_start();
        let trim_offset = tail.len() - tail_trim.len();

        // Format B: JSON object <tool_call>{...}</tool_call>
        if is_tc_wrapped && tail_trim.starts_with('{') {
            let mut de = serde_json::Deserializer::from_str(tail_trim).into_iter::<Value>();
            if let Some(Ok(val)) = de.next() {
                let after_json = after_open + trim_offset + de.byte_offset();
                if let Some(tc_m) = tc_close_rx.find(&text[after_json..]) {
                    let blk_end = after_json + tc_m.end();
                    if let Some(name) =
                        val.get("name").and_then(|v| v.as_str()).filter(|s| !s.is_empty())
                    {
                        let args_val = val.get("arguments").cloned().unwrap_or_else(|| json!({}));
                        let args_str = match args_val {
                            Value::String(s) => s,
                            other => other.to_string(),
                        };
                        let id = format!("call_rec_{}", recovered.len() + 1);
                        recovered.push(json!({
                            "id": id,
                            "type": "function",
                            "function": {"name": name, "arguments": args_str},
                        }));
                        remove_ranges.push((blk_start, blk_end));
                        cursor = blk_end;
                        continue;
                    }
                }
            }
            cursor = fallback_advance;
            continue;
        }

        // Format A: XML <function=NAME> ... <parameter=KEY>VAL</parameter> ... </function> [</tool_call>]
        let Some(fn_cap) = fn_rx.captures(tail_trim) else {
            cursor = fallback_advance;
            continue;
        };
        let fn_name = fn_cap.get(1).map(|m| m.as_str().trim()).unwrap_or("").to_string();
        if fn_name.is_empty() {
            cursor = fallback_advance;
            continue;
        }

        let mut p_cursor = after_open + trim_offset + fn_cap.get(0).unwrap().end();
        let mut args_map = serde_json::Map::new();
        let mut parsed_fn_end: Option<usize> = None;

        loop {
            let rem = &text[p_cursor..];
            if let Some(fc) = fn_close_rx.captures(rem) {
                parsed_fn_end = Some(p_cursor + fc.get(0).unwrap().end());
                break;
            }
            let Some(po) = param_open_rx.captures(rem) else {
                break;
            };
            let key = po.get(1).unwrap().as_str().trim().to_string();
            let val_start = p_cursor + po.get(0).unwrap().end();
            let after_key = &text[val_start..];
            let after_trim = after_key.trim_start();
            let ws_before = after_key.len() - after_trim.len();

            let is_structured_key = matches!(
                key.as_str(),
                "Edits"
                    | "ReplacementChunks"
                    | "steps"
                    | "operations"
                    | "ops"
                    | "questions"
                    | "Questions"
                    | "arguments"
                    | "tasks"
                    | "Overwrite"
                    | "Append"
                    | "StartLine"
                    | "EndLine"
                    | "RunPersistent"
                    | "WaitMsBeforeAsync"
                    | "ReadOnly"
                    | "Terminate"
                    | "WaitDurationSeconds"
                    | "MatchPerLine"
                    | "mcp_servers"
            );

            let mut val_parsed_opt: Option<(Value, usize)> = None;
            if is_structured_key && (after_trim.starts_with('[') || after_trim.starts_with('{')) {
                let mut de = serde_json::Deserializer::from_str(after_trim).into_iter::<Value>();
                if let Some(Ok(v)) = de.next() {
                    let json_end_rel = val_start + ws_before + de.byte_offset();
                    if let Some(close_m) = param_close_rx.find(&text[json_end_rel..]) {
                        val_parsed_opt = Some((v, json_end_rel + close_m.end()));
                    }
                }
            }
            if let Some((v, next_pos)) = val_parsed_opt {
                args_map.insert(key, v);
                p_cursor = next_pos;
                continue;
            }

            let Some(cm_cap) = boundary_close_rx.captures(after_key) else {
                break;
            };
            let close_tag = cm_cap.get(1).unwrap();
            let raw_slice = &after_key[..close_tag.start()];
            let clean_str = raw_slice
                .strip_prefix("\r\n")
                .or_else(|| raw_slice.strip_prefix('\n'))
                .unwrap_or(raw_slice);
            let clean_str = clean_str
                .strip_suffix("\r\n")
                .or_else(|| clean_str.strip_suffix('\n'))
                .unwrap_or(clean_str);
            let final_val = if is_structured_key {
                serde_json::from_str::<Value>(clean_str.trim())
                    .unwrap_or_else(|_| Value::String(clean_str.to_string()))
            } else {
                Value::String(clean_str.to_string())
            };
            args_map.insert(key, final_val);
            p_cursor = val_start + close_tag.end();
        }

        if let Some(mut blk_end) = parsed_fn_end {
            if is_tc_wrapped {
                if let Some(tc_m) = tc_close_rx.find(&text[blk_end..]) {
                    blk_end += tc_m.end();
                }
            }
            let id = format!("call_rec_{}", recovered.len() + 1);
            recovered.push(json!({
                "id": id,
                "type": "function",
                "function": {
                    "name": fn_name,
                    "arguments": Value::Object(args_map).to_string(),
                }
            }));
            remove_ranges.push((blk_start, blk_end));
            cursor = blk_end;
        } else {
            cursor = fallback_advance;
        }
    }

    if recovered.is_empty() {
        return (text.to_string(), Vec::new());
    }

    let mut cleaned = String::with_capacity(text.len());
    let mut prev = 0usize;
    for (s, e) in remove_ranges {
        if s > prev {
            cleaned.push_str(&text[prev..s]);
        }
        prev = e;
    }
    if prev < text.len() {
        cleaned.push_str(&text[prev..]);
    }
    (cleaned.trim().to_string(), recovered)
}

pub fn detect_leaked_tool_call(text: &str) -> Option<String> {
    let fences = fenced_code_ranges(text);
    let outside = if fences.is_empty() {
        text.to_string()
    } else {
        let mut s = String::with_capacity(text.len());
        let mut prev = 0usize;
        for (start, end) in fences {
            if start > prev {
                s.push_str(&text[prev..start]);
            }
            prev = end;
        }
        if prev < text.len() {
            s.push_str(&text[prev..]);
        }
        s
    };
    let low = outside.to_ascii_lowercase();
    let has_tc = low.contains("<tool_call>");
    let has_fn_param = low.contains("<function=") && low.contains("<parameter=");
    if !has_tc && !has_fn_param {
        return None;
    }
    if let Some(m) = detect_fn_re().captures_iter(&outside).last() {
        return Some(m.get(1).map(|g| g.as_str().trim()).unwrap_or("tool").to_string());
    }
    if let Some(m) = detect_json_re().captures_iter(&outside).last() {
        return Some(m.get(1).map(|g| g.as_str().trim()).unwrap_or("tool").to_string());
    }
    Some("tool".to_string())
}

#[cfg(test)]
mod tests {
    use super::extract_leaked_tool_calls;

    #[test]
    fn json_leaked_call_ignores_closing_tag_inside_arguments_string() {
        let input = r#"Before <tool_call>{"name": "edit_file", "arguments": {"Replacement": "</tool_call> literal"}}</tool_call> After"#;
        let (cleaned, calls) = extract_leaked_tool_calls(input);
        assert_eq!(cleaned, "Before  After");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["function"]["name"], "edit_file");
    }
}
