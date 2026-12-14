//! Interactive in-turn user question (`ask_user`) normalization and answer formatting.

use serde_json::{json, Value};

use super::truncate_chars;

fn normalize_option(raw: &Value) -> Option<Value> {
    if let Some(s) = raw.as_str() {
        let label = truncate_chars(s.trim(), 140);
        if label.is_empty() {
            return None;
        }
        return Some(json!({"label": label, "description": ""}));
    }
    let obj = raw.as_object()?;
    let label_raw = obj
        .get("label")
        .or_else(|| obj.get("title"))
        .or_else(|| obj.get("text"))
        .or_else(|| obj.get("value"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let label = truncate_chars(label_raw, 140);
    if label.is_empty() {
        return None;
    }
    let desc = obj
        .get("description")
        .or_else(|| obj.get("desc"))
        .or_else(|| obj.get("hint"))
        .and_then(|v| v.as_str())
        .map(|s| truncate_chars(s.trim(), 200))
        .unwrap_or_default();
    Some(json!({"label": label, "description": desc}))
}

fn normalize_question_obj(obj: &serde_json::Map<String, Value>, idx: usize) -> Option<Value> {
    let q_raw = obj
        .get("question")
        .or_else(|| obj.get("Question"))
        .or_else(|| obj.get("prompt"))
        .or_else(|| obj.get("Prompt"))
        .or_else(|| obj.get("text"))
        .or_else(|| obj.get("message"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let question = truncate_chars(q_raw, 600);
    if question.is_empty() {
        return None;
    }

    let id_raw = obj
        .get("id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_chars(s, 48))
        .unwrap_or_else(|| format!("q{}", idx + 1));

    let opts_val = obj
        .get("options")
        .or_else(|| obj.get("Options"))
        .or_else(|| obj.get("choices"))
        .or_else(|| obj.get("Choices"));
    let options: Vec<Value> = opts_val
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(normalize_option)
                .take(12)
                .collect()
        })
        .unwrap_or_default();

    let multi_select = obj
        .get("multi_select")
        .or_else(|| obj.get("multiSelect"))
        .or_else(|| obj.get("is_multi_select"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let allow_custom = obj
        .get("allow_custom")
        .or_else(|| obj.get("allowCustom"))
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    let placeholder = obj
        .get("placeholder")
        .or_else(|| obj.get("Placeholder"))
        .and_then(|v| v.as_str())
        .map(|s| truncate_chars(s.trim(), 120))
        .unwrap_or_default();

    Some(json!({
        "id": id_raw,
        "question": question,
        "options": options,
        "multi_select": multi_select,
        "allow_custom": allow_custom,
        "placeholder": placeholder,
    }))
}

/// Normalize `ask_user` arguments (supporting both `questions: [...]` and single-question
/// shorthand `{question, options?, multi_select?, placeholder?}`).
pub fn parse_ask_user_args(args: &Value) -> Result<(String, Vec<Value>), String> {
    let title = args
        .get("title")
        .or_else(|| args.get("Title"))
        .or_else(|| args.get("header"))
        .and_then(|v| v.as_str())
        .map(|s| truncate_chars(s.trim(), 120))
        .unwrap_or_default();

    let mut questions = Vec::new();
    let q_arr = args
        .get("questions")
        .or_else(|| args.get("Questions"))
        .and_then(|v| v.as_array());

    if let Some(arr) = q_arr {
        for (idx, item) in arr.iter().take(6).enumerate() {
            if let Some(s) = item.as_str() {
                let q = truncate_chars(s.trim(), 600);
                if !q.is_empty() {
                    questions.push(json!({
                        "id": format!("q{}", questions.len() + 1),
                        "question": q,
                        "options": [],
                        "multi_select": false,
                        "allow_custom": true,
                        "placeholder": "",
                    }));
                }
            } else if let Some(obj) = item.as_object() {
                if let Some(norm) = normalize_question_obj(obj, idx) {
                    questions.push(norm);
                }
            }
        }
    } else if let Some(obj) = args.as_object() {
        if let Some(norm) = normalize_question_obj(obj, 0) {
            questions.push(norm);
        }
    }

    if questions.is_empty() {
        return Err("Error: ask_user requires at least one non-empty question.".to_string());
    }
    let mut seen_ids = std::collections::HashSet::new();
    for (idx, q) in questions.iter_mut().enumerate() {
        let base_id = q["id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("q")
            .to_string();
        let mut unique = base_id.clone();
        if !seen_ids.insert(unique.clone()) {
            let mut n = idx + 1;
            loop {
                unique = format!("{base_id}_{n}");
                if seen_ids.insert(unique.clone()) {
                    break;
                }
                n += 1;
            }
            q["id"] = json!(unique);
        }
    }
    Ok((title, questions))
}

/// Format the user's submitted answers alongside the asked questions as structured JSON
/// for the `ask_user` tool result.
pub fn format_ask_user_answer_result(questions: &[Value], submission: &Value) -> String {
    let raw_answers = submission.get("answers");
    let mut formatted = Vec::with_capacity(questions.len());

    for (idx, q) in questions.iter().enumerate() {
        let qid = q["id"].as_str().unwrap_or("");
        let qtext = q["question"].as_str().unwrap_or("");

        let entry = match raw_answers {
            Some(Value::Array(arr)) => arr
                .iter()
                .find(|a| a["id"].as_str() == Some(qid))
                .or_else(|| {
                    arr.get(idx).filter(|a| {
                        let aid = a["id"].as_str().unwrap_or("");
                        aid.is_empty() || aid == qid
                    })
                }),
            Some(Value::Object(map)) => map.get(qid),
            _ => None,
        };

        let mut selected: Vec<String> = Vec::new();
        let mut custom_text = String::new();

        if let Some(e) = entry {
            if let Some(s) = e.as_str() {
                custom_text = s.trim().to_string();
            } else if let Some(arr) = e.get("selected").and_then(|v| v.as_array()) {
                for item in arr {
                    if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        selected.push(s.to_string());
                    }
                }
                custom_text = e
                    .get("custom_text")
                    .or_else(|| e.get("text"))
                    .or_else(|| e.get("answer"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
            } else if let Some(s) = e
                .get("custom_text")
                .or_else(|| e.get("answer"))
                .or_else(|| e.get("text"))
                .and_then(|v| v.as_str())
            {
                custom_text = s.trim().to_string();
            }
        }

        let mut parts = selected.clone();
        if !custom_text.is_empty() && !parts.iter().any(|p| p == &custom_text) {
            parts.push(custom_text.clone());
        }
        let combined = parts.join(", ");

        formatted.push(json!({
            "id": qid,
            "question": qtext,
            "answer": combined,
            "selected": selected,
            "custom_text": custom_text,
        }));
    }

    serde_json::to_string_pretty(&json!({
        "status": "answered",
        "answers": formatted,
    }))
    .unwrap_or_else(|_| "{\"status\":\"answered\"}".to_string())
}
