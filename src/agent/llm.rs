//! Upstream endpoint resolution, streaming OpenAI completion step, one-shot helper,
//! and in-context bookkeeping completion calls.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{json, Value};

use crate::engine::clean_model_display_name;
use crate::tools::{is_spurious_cancel_chunk, truncate_chars};
use crate::util::lock_unpoison;

use super::live_turn::LiveTurn;
use super::sanitize::{strip_thinking_blocks, StreamMetaParser};
use super::{AgentRuntime, HelperLlmGuard, ResolvedUpstream};

pub fn normalize_url_cmp(url: &str) -> String {
    let mut s = url.trim().trim_end_matches('/').to_lowercase();
    if let Some(stripped) = s.strip_suffix("/v1") {
        s = stripped.to_string();
    }
    s
}

pub(super) struct StepOutcome {
    pub text: String,
    pub thoughts: String,
    pub tool_calls: Vec<Value>,
    pub usage: Option<Value>,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub finish_reason: String,
}

pub(super) struct StreamStepMetaCtx {
    pub enabled: bool,
    pub allow_ai_title: bool,
    pub meta_from_llm: bool,
}

impl AgentRuntime {
    pub async fn resolve_upstream(&self, conv_model: &str) -> ResolvedUpstream {
        let cfg = self.cfg.lock().await.clone();
        let local_base = cfg.llama_base_url();
        if let Some(conn) = self.db.get_setting("llm_connection") {
            let ptype = conn["type"].as_str().unwrap_or("llama_cpp");
            let url = conn["base_url"]
                .as_str()
                .unwrap_or("")
                .trim()
                .trim_end_matches('/')
                .to_string();
            let api_key = conn["api_key"].as_str().unwrap_or("").to_string();
            let conn_model = conn["model"].as_str().unwrap_or("auto");
            let is_custom = !url.is_empty()
                && (ptype != "llama_cpp" || normalize_url_cmp(&url) != normalize_url_cmp(&local_base));
            if is_custom {
                let model = if !conv_model.is_empty() && conv_model != "auto" {
                    conv_model.to_string()
                } else {
                    conn_model.to_string()
                };
                return ResolvedUpstream {
                    base_url: url,
                    api_key,
                    model,
                    is_local_managed: false,
                };
            }
        }
        let fallback_model = if !conv_model.is_empty() && conv_model != "auto" {
            conv_model.to_string()
        } else if !cfg.engine.model_path.is_empty() {
            let clean = clean_model_display_name(&cfg.engine.model_path);
            if clean.is_empty() {
                "auto".to_string()
            } else {
                clean
            }
        } else {
            "auto".to_string()
        };
        ResolvedUpstream {
            base_url: local_base,
            api_key: String::new(),
            model: fallback_model,
            is_local_managed: true,
        }
    }

    async fn push_thought_delta(
        &self,
        cid: &str,
        turn: &Arc<LiveTurn>,
        rc: &str,
        thoughts_out: &mut String,
        reported: &mut bool,
    ) {
        if rc.is_empty() || is_spurious_cancel_chunk(rc) {
            return;
        }
        thoughts_out.push_str(rc);
        turn.emit("thought", json!({"delta": rc})).await;
        let mut det = turn.loop_detector.lock().await;
        det.feed(rc);
        // v5.6.9 (port): gate the (O(window) periodic + O(k^2) fuzzy-sentence)
        // scan on a character budget: rescanning on every tiny SSE delta
        // dominated the hot path on long turns.
        if !*reported && det.scan_due() {
            if let Some(info) = det.scan() {
                *reported = true;
                drop(det);
                self.report_loop_detected(cid, turn, &info).await;
            }
        }
    }

    /// v5.6.9 (port): mark a detected loop — arm the hidden restart notice for
    /// the next step and emit the `loop_detected` SSE event (shared by the
    /// incremental and stream-end scans).
    async fn report_loop_detected(
        &self,
        cid: &str,
        turn: &Arc<LiveTurn>,
        info: &super::loop_detector::LoopScanInfo,
    ) {
        turn.loop_notice_pending.store(true, Ordering::SeqCst);
        tracing::warn!(
            cid = cid,
            cycle = info.cycle,
            repeats = info.repeats,
            confidence = info.confidence,
            "thinking loop detected — emitting loop_detected + arming restart notice"
        );
        turn.emit(
            "loop_detected",
            json!({
                "active": true,
                "cycle": info.cycle,
                "repeats": info.repeats,
                "confidence": info.confidence,
                "sample": info.sample,
                "detail": "Thinking output is repeating itself — recovery notice queued for the next step.",
            }),
        )
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn apply_stream_text_chunk(
        &self,
        cid: &str,
        turn: &Arc<LiveTurn>,
        meta_ctx: &mut StreamStepMetaCtx,
        meta_parser: &mut StreamMetaParser,
        raw_chunk: &str,
        text: &mut String,
        acc_text: &mut String,
        dropped_cancel_chunk: &mut bool,
    ) {
        if is_spurious_cancel_chunk(raw_chunk) {
            *dropped_cancel_chunk = true;
            return;
        }
        if raw_chunk.is_empty() {
            return;
        }
        let (parsed_meta, visible) = meta_parser.push(raw_chunk);
        if let Some((m_title, _m_summary)) = parsed_meta {
            if !m_title.is_empty() && meta_ctx.allow_ai_title && !meta_ctx.meta_from_llm {
                let _ = self.db.update_conversation(
                    cid,
                    Some(&m_title),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                );
                turn.emit("title", json!({"title": m_title})).await;
                meta_ctx.meta_from_llm = true;
            }
        }
        if !visible.is_empty() {
            if *dropped_cancel_chunk {
                *dropped_cancel_chunk = false;
                if !acc_text.is_empty()
                    && !acc_text.ends_with('\n')
                    && !visible.starts_with('\n')
                {
                    text.push_str("\n\n");
                    acc_text.push_str("\n\n");
                    *lock_unpoison(&turn.content) = acc_text.clone();
                    turn.emit("text", json!({"delta": "\n\n"})).await;
                }
            }
            text.push_str(&visible);
            acc_text.push_str(&visible);
            *lock_unpoison(&turn.content) = acc_text.clone();
            turn.emit("text", json!({"delta": visible})).await;
        }
    }

    async fn flush_meta_tail(
        turn: &Arc<LiveTurn>,
        meta_parser: &mut StreamMetaParser,
        text: &mut String,
        acc_text: &mut String,
    ) {
        let rem = meta_parser.finish();
        if !rem.is_empty() {
            text.push_str(&rem);
            acc_text.push_str(&rem);
            *lock_unpoison(&turn.content) = acc_text.clone();
            turn.emit("text", json!({"delta": rem})).await;
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn stream_openai_step(
        &self,
        cid: &str,
        upstream: &ResolvedUpstream,
        messages: &[Value],
        tools: &[Value],
        reasoning_level: &str,
        turn: &Arc<LiveTurn>,
        acc_text: &mut String,
        meta_ctx: &mut StreamStepMetaCtx,
    ) -> Result<StepOutcome, String> {
        let url = format!("{}/chat/completions", upstream.base_url.trim_end_matches('/'));
        let mut body = json!({
            "model": if upstream.model.is_empty() { "auto" } else { &upstream.model },
            "messages": messages,
            "stream": true,
            "stream_options": {"include_usage": true},
        });
        if !tools.is_empty() {
            body["tools"] = json!(tools);
            body["tool_choice"] = json!("auto");
            body["parallel_tool_calls"] = json!(true);
        }
        let r_lvl = reasoning_level.trim().to_ascii_lowercase();
        if !r_lvl.is_empty() && r_lvl != "default" && r_lvl != "auto" {
            body["reasoning_effort"] = json!(r_lvl);
        }

        let mut req = self.http_client.post(&url).json(&body);
        if !upstream.api_key.is_empty() && upstream.api_key != "none" {
            req = req.bearer_auth(&upstream.api_key);
        }

        let resp = tokio::select! {
            _ = turn.cancel_notify.notified() => {
                return Ok(StepOutcome {
                    text: String::new(),
                    thoughts: String::new(),
                    tool_calls: Vec::new(),
                    usage: None,
                    prompt_tokens: 0,
                    completion_tokens: 0,
                    finish_reason: "cancelled".to_string(),
                });
            }
            res = req.send() => res.map_err(|e| format!("Failed to reach LLM upstream ({url}): {e}"))?,
        };
        if !resp.status().is_success() {
            let status = resp.status();
            let err_txt = resp.text().await.unwrap_or_default();
            return Err(format!("Upstream LLM error ({status}): {}", truncate_chars(&err_txt, 500)));
        }

        let mut stream = resp.bytes_stream();
        let mut raw_buf: Vec<u8> = Vec::new();
        let mut text = String::new();
        let mut thoughts = String::new();
        let mut last_usage: Option<Value> = None;
        let mut prompt_tokens = 0i64;
        let mut completion_tokens = 0i64;
        let mut finish_reason = String::new();
        let mut saw_done = false;
        let mut received_any = false;
        let mut tool_acc: HashMap<usize, (String, String, String)> = HashMap::new();
        let mut meta_parser = StreamMetaParser::new(meta_ctx.enabled);
        let mut loop_reported = false;
        let mut dropped_cancel_chunk = false;
        let mut stream_err: Option<String> = None;

        'stream: loop {
            if turn.cancelled.load(Ordering::SeqCst) {
                finish_reason = "cancelled".to_string();
                break;
            }
            let idle_dur = if received_any {
                Duration::from_secs(180)
            } else {
                Duration::from_secs(600)
            };
            let chunk = tokio::select! {
                _ = turn.cancel_notify.notified() => {
                    finish_reason = "cancelled".to_string();
                    break;
                }
                res = tokio::time::timeout(idle_dur, stream.next()) => match res {
                    Ok(c) => c,
                    Err(_) => {
                        let msg = format!(
                            "Stream idle timeout after {}s — upstream stopped responding mid-response.",
                            idle_dur.as_secs()
                        );
                        stream_err = Some(msg);
                        break;
                    }
                },
            };
            let Some(item) = chunk else {
                if !raw_buf.is_empty() {
                    let line = String::from_utf8_lossy(&raw_buf).trim().to_string();
                    raw_buf.clear();
                    if let Some(payload) = line.strip_prefix("data:").map(str::trim) {
                        if payload == "[DONE]" {
                            saw_done = true;
                        } else if let Ok(v) = serde_json::from_str::<Value>(payload) {
                            if let Some(usage) = v.get("usage").filter(|u| !u.is_null()) {
                                last_usage = Some(usage.clone());
                                prompt_tokens = usage["prompt_tokens"].as_i64().unwrap_or(prompt_tokens);
                                completion_tokens =
                                    usage["completion_tokens"].as_i64().unwrap_or(completion_tokens);
                            }
                            if let Some(fr) = v["choices"][0]["finish_reason"].as_str() {
                                if !fr.is_empty() {
                                    finish_reason = fr.to_string();
                                }
                            }
                        }
                    }
                }
                break;
            };
            received_any = true;
            let bytes = match item {
                Ok(b) => b,
                Err(e) => {
                    stream_err = Some(format!("Stream read error: {e}"));
                    break;
                }
            };
            raw_buf.extend_from_slice(&bytes);

            let mut consumed = 0usize;
            while let Some(rel_nl) = raw_buf[consumed..].iter().position(|&b| b == b'\n') {
                let nl = consumed + rel_nl;
                let line = String::from_utf8_lossy(&raw_buf[consumed..nl]).trim().to_string();
                consumed = nl + 1;
                if !line.starts_with("data:") {
                    continue;
                }
                let payload = line[5..].trim();
                if payload == "[DONE]" {
                    saw_done = true;
                    raw_buf.drain(..consumed);
                    break 'stream;
                }
                let Ok(v) = serde_json::from_str::<Value>(payload) else {
                    continue;
                };
                if let Some(usage) = v.get("usage").filter(|u| !u.is_null()) {
                    last_usage = Some(usage.clone());
                    prompt_tokens = usage["prompt_tokens"].as_i64().unwrap_or(prompt_tokens);
                    completion_tokens = usage["completion_tokens"].as_i64().unwrap_or(completion_tokens);
                    turn.emit("usage", json!({"usage": usage})).await;
                }
                let Some(choice) = v.get("choices").and_then(|c| c.get(0)) else {
                    continue;
                };
                if let Some(fr) = choice.get("finish_reason").and_then(|x| x.as_str()) {
                    if !fr.is_empty() {
                        finish_reason = fr.to_string();
                    }
                }
                let delta = &choice["delta"];
                if let Some(rc) = delta
                    .get("reasoning_content")
                    .or_else(|| delta.get("reasoning"))
                    .and_then(|x| x.as_str())
                {
                    if !rc.is_empty() {
                        self.push_thought_delta(cid, turn, rc, &mut thoughts, &mut loop_reported)
                            .await;
                    }
                }
                if let Some(c) = delta.get("content").and_then(|x| x.as_str()) {
                    if !c.is_empty() {
                        self.apply_stream_text_chunk(
                            cid,
                            turn,
                            meta_ctx,
                            &mut meta_parser,
                            c,
                            &mut text,
                            acc_text,
                            &mut dropped_cancel_chunk,
                        )
                        .await;
                    }
                }
                if let Some(tcs) = delta.get("tool_calls").and_then(|x| x.as_array()) {
                    for tc in tcs {
                        let idx = tc["index"].as_u64().unwrap_or(0) as usize;
                        let entry = tool_acc.entry(idx).or_insert_with(|| {
                            (format!("call_{}", idx + 1), String::new(), String::new())
                        });
                        if let Some(id) = tc.get("id").and_then(|x| x.as_str()) {
                            if !id.is_empty() {
                                entry.0 = id.to_string();
                            }
                        }
                        if let Some(n) = tc["function"]["name"].as_str() {
                            entry.1.push_str(n);
                        }
                        if let Some(a) = tc["function"]["arguments"].as_str() {
                            entry.2.push_str(a);
                        }
                    }
                }
            }
            if consumed > 0 {
                raw_buf.drain(..consumed);
            }
        }

        if let Some(err) = stream_err {
            Self::flush_meta_tail(turn, &mut meta_parser, &mut text, acc_text).await;
            return Err(err);
        }

        if !saw_done && finish_reason.is_empty() && (!text.is_empty() || !tool_acc.is_empty()) {
            finish_reason = "truncated".to_string();
        }

        Self::flush_meta_tail(turn, &mut meta_parser, &mut text, acc_text).await;

        // v5.6.9 (port): stream boundary — one last scan including the final
        // (now-complete) fragment, so a loop that only reaches its repeat count
        // on the last sentence is still caught before the step ends.
        {
            let mut det = turn.loop_detector.lock().await;
            if !loop_reported {
                let info = det.scan_final();
                drop(det);
                if let Some(info) = info {
                    self.report_loop_detected(cid, turn, &info).await;
                }
            }
        }

        let mut indices: Vec<usize> = tool_acc.keys().copied().collect();
        indices.sort_unstable();
        let tool_calls = indices
            .into_iter()
            .map(|idx| {
                let (id, name, args) = tool_acc.remove(&idx).unwrap();
                json!({
                    "id": id,
                    "type": "function",
                    "function": {"name": name, "arguments": if args.is_empty() { "{}".to_string() } else { args }},
                })
            })
            .collect();

        Ok(StepOutcome {
            text,
            thoughts,
            tool_calls,
            usage: last_usage,
            prompt_tokens,
            completion_tokens,
            finish_reason,
        })
    }

    pub async fn one_shot_completion(
        &self,
        upstream: &ResolvedUpstream,
        prompt: &str,
        max_tokens: i64,
    ) -> Option<String> {
        let _guard = HelperLlmGuard::new(&self.helper_llm_inflight);
        let base_url = upstream.base_url.trim_end_matches('/');
        if base_url.is_empty() {
            return None;
        }
        let url = format!("{base_url}/chat/completions");
        let model = if upstream.model.is_empty() {
            "auto"
        } else {
            &upstream.model
        };
        let budget = max_tokens.max(512);
        let messages = json!([{"role": "user", "content": prompt}]);

        let send_chat = |with_no_think: bool| {
            let mut body = json!({
                "model": model,
                "messages": messages,
                "max_tokens": budget,
                "temperature": 0.2,
                "stream": false,
            });
            if with_no_think {
                body["reasoning_effort"] = json!("none");
                body["chat_template_kwargs"] = json!({"enable_thinking": false});
            }
            let mut req = self.http_client.post(&url).json(&body);
            if !upstream.api_key.is_empty() && upstream.api_key != "none" {
                req = req.bearer_auth(&upstream.api_key);
            }
            req.timeout(Duration::from_secs(30)).send()
        };

        let mut resp = send_chat(true).await.ok()?;
        if matches!(resp.status().as_u16(), 400 | 422) {
            resp = send_chat(false).await.ok()?;
        }
        if !resp.status().is_success() {
            return None;
        }
        let v: Value = resp.json().await.ok()?;
        let raw = v["choices"][0]["message"]["content"].as_str().unwrap_or("");
        let cleaned = strip_thinking_blocks(raw);
        if cleaned.is_empty() {
            None
        } else {
            Some(cleaned)
        }
    }

    pub(super) async fn context_bookkeeping_completion(
        &self,
        cid: &str,
        messages: &[Value],
        tools: &[Value],
        reasoning_level: &str,
        upstream: &ResolvedUpstream,
        max_tokens: i64,
    ) -> Option<String> {
        let _guard = HelperLlmGuard::new(&self.helper_llm_inflight);
        let base_url = upstream.base_url.trim_end_matches('/');
        if base_url.is_empty() {
            return None;
        }
        let url = format!("{base_url}/chat/completions");
        let model = if upstream.model.is_empty() {
            "auto"
        } else {
            &upstream.model
        };
        let body = super::transcript::build_bookkeeping_request_body(
            model,
            messages,
            tools,
            reasoning_level,
            max_tokens,
        );
        let mut req = self.http_client.post(&url).json(&body);
        if !upstream.api_key.is_empty() && upstream.api_key != "none" {
            req = req.bearer_auth(&upstream.api_key);
        }
        let resp = match req.timeout(Duration::from_secs(120)).send().await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("context_bookkeeping_completion request failed (cid={cid}): {e}");
                return None;
            }
        };
        if !resp.status().is_success() {
            tracing::warn!(
                "context_bookkeeping_completion HTTP {} from {} (cid={})",
                resp.status(),
                url,
                cid
            );
            return None;
        }
        let v: Value = resp.json().await.ok()?;
        let raw = v["choices"][0]["message"]["content"].as_str().unwrap_or("");
        let cleaned = strip_thinking_blocks(raw);
        if cleaned.is_empty() {
            None
        } else {
            Some(cleaned)
        }
    }
}
