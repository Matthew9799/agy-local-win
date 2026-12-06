use crate::config::AppConfig;
use crate::db::Database;
use crate::tools::{
    detect_leaked_tool_call, execute_tool, finalize_steps, leaked_tool_regex, normalize_steps,
    openai_tool_definitions, PlanStep,
};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::{broadcast, Mutex};

#[derive(Debug, Clone)]
pub struct SseEvent {
    pub event: String,
    pub data: Value,
}

pub struct AgentRuntime {
    pub db: Arc<Database>,
    pub cfg: Arc<Mutex<AppConfig>>,
    pub active_turns: Arc<Mutex<HashMap<String, broadcast::Sender<SseEvent>>>>,
}

impl AgentRuntime {
    pub fn new(db: Arc<Database>, cfg: Arc<Mutex<AppConfig>>) -> Self {
        Self {
            db,
            cfg,
            active_turns: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub async fn start_turn(
        self: &Arc<Self>,
        cid: String,
        prompt: String,
    ) -> anyhow::Result<broadcast::Receiver<SseEvent>> {
        let conv = self
            .db
            .get_conversation(&cid)
            .ok_or_else(|| anyhow::anyhow!("Conversation not found"))?;
        let user_msg = self.db.add_message(&cid, "user", &prompt, "done")?;
        let asst_msg = self.db.add_message(&cid, "assistant", "", "streaming")?;

        // Auto-title new conversations from the first prompt
        if conv.title == "New conversation" {
            let short: String = prompt.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(54).collect();
            if !short.is_empty() {
                let _ = self.db.update_conversation_title(&cid, &short);
            }
        }

        let (tx, rx) = broadcast::channel::<SseEvent>(256);
        self.active_turns.lock().await.insert(cid.clone(), tx.clone());

        let rt = self.clone();
        let ws = PathBuf::from(&conv.workspace);
        let allow_outside = conv.allow_outside_reads;
        let base_url = self.cfg.lock().await.llama_base_url();

        tokio::spawn(async move {
            let _ = tx.send(SseEvent {
                event: "start".to_string(),
                data: json!({
                    "user_message_id": user_msg.id,
                    "assistant_message_id": asst_msg.id,
                }),
            });

            let res = rt
                .run_agent_loop(&cid, &asst_msg.id, &ws, allow_outside, &base_url, &tx)
                .await;

            if let Err(e) = res {
                let err_s = e.to_string();
                let _ = rt.db.update_message(
                    &asst_msg.id,
                    &format!("**Error:** {}", err_s),
                    "",
                    &json!([]),
                    &json!([]),
                    &json!({}),
                    "error",
                );
                let _ = tx.send(SseEvent {
                    event: "error".to_string(),
                    data: json!({ "message": err_s }),
                });
            }
            rt.active_turns.lock().await.remove(&cid);
        });

        Ok(rx)
    }

    async fn run_agent_loop(
        &self,
        cid: &str,
        asst_msg_id: &str,
        workspace: &PathBuf,
        allow_outside: bool,
        base_url: &str,
        tx: &broadcast::Sender<SseEvent>,
    ) -> anyhow::Result<()> {
        let history = self.db.list_messages(cid, 40)?;
        let sys_prompt = format!(
            "You are Antigravity Local, a fast, precise engineering agent (active workspace: {}).\n\
            MULTI-STEP PLAN CHECKLIST: For any multi-step task (2+ stages: exploring, editing, reviewing, testing, etc.), \
            call `update_steps` FIRST with 3-8 concise imperative steps (mark ONLY ONE step `in_progress` at a time, rest `pending`). \
            Update `update_steps` as each stage finishes (`done` -> next `in_progress`), and mark all steps `done` before your final reply.\n\
            Always call native tools directly (`view_file`, `read_file`, `list_directory`, `search_directory`, `edit_file`, `create_file`, `run_command`) — \
            never write raw `<tool_call>` XML in text.",
            workspace.display()
        );

        let mut messages: Vec<Value> = vec![json!({ "role": "system", "content": sys_prompt })];
        for m in history {
            if m.id == asst_msg_id {
                continue;
            }
            if m.role == "user" || m.role == "assistant" {
                messages.push(json!({ "role": m.role, "content": m.content }));
            }
        }

        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(300))
            .build()?;

        let mut all_text = String::new();
        let mut all_thoughts = String::new();
        let mut all_tools: Vec<Value> = Vec::new();
        let mut segments: Vec<Value> = Vec::new();
        let mut latest_steps: Vec<PlanStep> = Vec::new();
        let mut usage = json!({});
        let mut leaked_retries = 0u8;

        for _step_round in 0..16 {
            let body = json!({
                "model": "local",
                "messages": messages,
                "tools": openai_tool_definitions(),
                "tool_choice": "auto",
                "stream": true,
                "stream_options": { "include_usage": true }
            });

            let resp = client
                .post(format!("{}/chat/completions", base_url.trim_end_matches('/')))
                .json(&body)
                .send()
                .await?
                .error_for_status()?;

            let mut stream = resp.bytes_stream();
            let mut buf = String::new();
            let mut round_text = String::new();
            let mut tool_calls_map: HashMap<usize, (String, String, String)> = HashMap::new();

            while let Some(chunk) = stream.next().await {
                let bytes = chunk?;
                buf.push_str(&String::from_utf8_lossy(&bytes));
                while let Some(pos) = buf.find('\n') {
                    let line = buf[..pos].trim().to_string();
                    buf.drain(..=pos);
                    if !line.starts_with("data:") {
                        continue;
                    }
                    let data_str = line[5..].trim();
                    if data_str == "[DONE]" || data_str.is_empty() {
                        continue;
                    }
                    let Ok(ev) = serde_json::from_str::<Value>(data_str) else {
                        continue;
                    };
                    if let Some(u) = ev.get("usage").filter(|v| !v.is_null()) {
                        usage = u.clone();
                        let _ = tx.send(SseEvent { event: "usage".to_string(), data: usage.clone() });
                    }
                    let delta = &ev["choices"][0]["delta"];
                    if let Some(th) = delta["reasoning_content"].as_str().filter(|s| !s.is_empty()) {
                        all_thoughts.push_str(th);
                        let _ = tx.send(SseEvent { event: "thought".to_string(), data: json!({ "delta": th }) });
                    }
                    if let Some(txt) = delta["content"].as_str().filter(|s| !s.is_empty()) {
                        round_text.push_str(txt);
                        all_text.push_str(txt);
                        if let Some(last) = segments.last_mut().filter(|s| s["type"] == "text") {
                            let cur = last["text"].as_str().unwrap_or("").to_string();
                            last["text"] = json!(format!("{}{}", cur, txt));
                        } else {
                            segments.push(json!({ "type": "text", "text": txt }));
                        }
                        let _ = tx.send(SseEvent { event: "text".to_string(), data: json!({ "delta": txt }) });
                    }
                    if let Some(tcs) = delta["tool_calls"].as_array() {
                        for tc in tcs {
                            let idx = tc["index"].as_u64().unwrap_or(0) as usize;
                            let entry = tool_calls_map
                                .entry(idx)
                                .or_insert_with(|| (String::new(), String::new(), String::new()));
                            if let Some(id) = tc["id"].as_str() {
                                entry.0 = id.to_string();
                            }
                            if let Some(nm) = tc["function"]["name"].as_str() {
                                entry.1.push_str(nm);
                            }
                            if let Some(ag) = tc["function"]["arguments"].as_str() {
                                entry.2.push_str(ag);
                            }
                        }
                    }
                }
            }

            if tool_calls_map.is_empty() {
                if let Some(leaked_fn) = detect_leaked_tool_call(&round_text) {
                    if leaked_retries < 2 {
                        leaked_retries += 1;
                        all_text = leaked_tool_regex().replace_all(&all_text, "").trim_end().to_string();
                        messages.push(json!({ "role": "assistant", "content": round_text }));
                        messages.push(json!({
                            "role": "user",
                            "content": format!("Your tool call `{}` was emitted as raw XML text and was not executed. Call the native function tool directly instead and continue.", leaked_fn)
                        }));
                        continue;
                    }
                }
                break;
            }

            // Execute native tool calls
            let mut ordered: Vec<(usize, (String, String, String))> = tool_calls_map.into_iter().collect();
            ordered.sort_by_key(|(idx, _)| *idx);

            let mut asst_tc_json = Vec::new();
            let mut tool_results_msgs = Vec::new();

            for (_, (raw_id, name, raw_args)) in ordered {
                let tid = if raw_id.is_empty() {
                    format!("call_{}", &uuid::Uuid::new_v4().simple().to_string()[..8])
                } else {
                    raw_id
                };
                let parsed_args: Value = serde_json::from_str(&raw_args).unwrap_or_else(|_| json!({}));
                asst_tc_json.push(json!({
                    "id": tid,
                    "type": "function",
                    "function": { "name": name, "arguments": raw_args }
                }));

                if name.eq_ignore_ascii_case("update_steps") {
                    let norm = normalize_steps(&parsed_args["steps"], 1);
                    if !norm.is_empty() {
                        latest_steps = norm.clone();
                        let steps_val = serde_json::to_value(&norm)?;
                        if let Some(seg) = segments.iter_mut().find(|s| s["type"] == "steps") {
                            seg["steps"] = steps_val.clone();
                        } else {
                            segments.insert(0, json!({ "type": "steps", "steps": steps_val }));
                        }
                        let _ = tx.send(SseEvent {
                            event: "steps".to_string(),
                            data: json!({ "steps": norm }),
                        });
                    }
                    tool_results_msgs.push(json!({
                        "role": "tool",
                        "tool_call_id": tid,
                        "content": "Steps updated."
                    }));
                    continue;
                }

                let mut tool_entry = json!({
                    "id": tid,
                    "name": name,
                    "args": parsed_args,
                    "status": "running",
                    "result": null,
                    "error": null
                });
                let _ = tx.send(SseEvent { event: "tool_call".to_string(), data: tool_entry.clone() });

                let exec_res = execute_tool(&name, &parsed_args, workspace, allow_outside).await;
                let (status_s, res_val, err_val, content_for_model) = match exec_res {
                    Ok(out) => ("done", json!(out), Value::Null, out),
                    Err(e) => {
                        let es = e.to_string();
                        ("error", Value::Null, json!(es), format!("Error: {}", es))
                    }
                };
                tool_entry["status"] = json!(status_s);
                tool_entry["result"] = res_val.clone();
                tool_entry["error"] = err_val.clone();
                all_tools.push(tool_entry);
                segments.push(json!({ "type": "tool", "tool_id": tid }));

                let _ = tx.send(SseEvent {
                    event: "tool_result".to_string(),
                    data: json!({
                        "id": tid,
                        "name": name,
                        "status": status_s,
                        "result": res_val,
                        "error": err_val
                    }),
                });
                tool_results_msgs.push(json!({
                    "role": "tool",
                    "tool_call_id": tid,
                    "content": content_for_model
                }));
            }

            messages.push(json!({
                "role": "assistant",
                "content": if round_text.is_empty() { Value::Null } else { json!(round_text) },
                "tool_calls": asst_tc_json
            }));
            messages.extend(tool_results_msgs);
        }

        if !latest_steps.is_empty() {
            let settled = finalize_steps(&latest_steps, "done");
            let steps_val = serde_json::to_value(&settled)?;
            if let Some(seg) = segments.iter_mut().find(|s| s["type"] == "steps") {
                seg["steps"] = steps_val;
            }
            let _ = tx.send(SseEvent {
                event: "steps".to_string(),
                data: json!({ "steps": settled }),
            });
        }

        self.db.update_message(
            asst_msg_id,
            &all_text,
            &all_thoughts,
            &json!(all_tools),
            &json!(segments),
            &usage,
            "done",
        )?;
        let _ = tx.send(SseEvent {
            event: "done".to_string(),
            data: json!({ "message_id": asst_msg_id }),
        });
        Ok(())
    }
}
