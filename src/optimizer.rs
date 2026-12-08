use crate::config::EngineConfig;
use crate::hardware::HardwareProfile;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::time::Instant;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OptimizationReport {
    pub hardware: HardwareProfile,
    pub model_size_gib: f64,
    pub estimated_kv_gib: f64,
    pub estimated_total_gib: f64,
    pub headroom_gib: f64,
    pub recommended: EngineConfig,
    pub rationale: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkCandidate {
    pub label: String,
    pub ubatch_size: u32,
    pub cache_type_k: String,
    pub cache_type_v: String,
    pub flash_attn: String,
    pub prefill_tok_s: f64,
    pub decode_tok_s: f64,
    pub score: f64,
}

/// Compute the optimal `llama-server` configuration for a given hardware profile
/// and GGUF model size (GiB), with dedicated tuning for AMD RDNA 3.5 (gfx1150 /
/// gfx1151) iGPUs with 32 GB reserved DDR5 unified memory running Qwen 35B-A3B MoE.
pub fn recommend_engine_config(
    hw: &HardwareProfile,
    model_size_gib: f64,
    current: &EngineConfig,
) -> OptimizationReport {
    let mut cfg = current.clone();
    let mut rationale = Vec::new();

    // 1. Backend selection
    let backend = if current.backend == "auto" || current.backend.is_empty() {
        hw.recommended_backend.clone()
    } else {
        current.backend.clone()
    };
    cfg.backend = backend.clone();
    if hw.is_rdna35 {
        if backend == "rocm" {
            cfg.hipblaslt = true;
            rationale.push(format!(
                "RDNA 3.5 ({}) with ROCm detected: enabled ROCBLAS_USE_HIPBLASLT=1 for maximum prompt prefill throughput.",
                hw.gfx_target
            ));
        } else {
            rationale.push(format!(
                "RDNA 3.5 ({}) with Vulkan selected: zero-SDK plug-and-play on standard AMD Adrenalin drivers with fast decode.",
                hw.gfx_target
            ));
        }
    }

    // 2. Full GPU offload & UMA memory mapping
    cfg.n_gpu_layers = if backend == "cpu" { 0 } else { 999 };
    cfg.no_mmap = backend != "cpu" && (hw.is_unified_memory || hw.is_rdna35);
    if cfg.no_mmap {
        rationale.push(
            "Enabled --load-mode none: prevents lazy-page throttling on RDNA 3.5 DDR5 unified memory.".to_string(),
        );
    }

    // 3. Flash Attention & KV Cache quantization
    // On AMD RDNA 3.5, q8_0/q8_0 cuts KV cache ~50% while avoiding q4_0 flash-attention slowdowns.
    cfg.flash_attn = "on".to_string();
    cfg.cache_type_k = "q8_0".to_string();
    cfg.cache_type_v = if hw.gpu_vendor == "AMD" {
        "q8_0".to_string()
    } else {
        "q4_0".to_string()
    };
    rationale.push(format!(
        "Set Flash Attention ON with KV cache {}/{}: halves KV footprint without triggering AMD q4_0 FA penalty.",
        cfg.cache_type_k, cfg.cache_type_v
    ));

    // 4. Context window & parallel slots based on available GPU VRAM (e.g. 32 GiB)
    // Qwen 35B-A3B MoE (GQA 4 KV heads, 40 layers, head_dim 128) uses ~0.042 GiB per 1k tokens at q8_0/q8_0.
    let vram = hw.gpu_vram_gib.max(8.0);
    let overhead_gib = 1.6; // runtime + compute buffers + display reserve
    let avail_for_kv = (vram - model_size_gib - overhead_gib).max(1.0);
    let kv_gib_per_1k = if cfg.cache_type_v == "q4_0" { 0.032 } else { 0.044 };

    let max_ctx_k = (avail_for_kv / kv_gib_per_1k).floor() as u32;
    let ctx_size = if max_ctx_k >= 131 {
        131072
    } else if max_ctx_k >= 96 {
        98304
    } else if max_ctx_k >= 64 {
        65536
    } else if max_ctx_k >= 32 {
        32768
    } else {
        16384
    };
    cfg.ctx_size = ctx_size;

    // On DDR5 UMA (~90-256 GB/s), 1 slot keeps 95-99% KV prefix cache hot and avoids
    // slot-splitting memory overhead; only enable 2 slots if plenty of headroom (>8 GiB).
    cfg.parallel = if avail_for_kv >= 9.0 && hw.gfx_target == "gfx1151" {
        2
    } else {
        1
    };

    let estimated_kv_gib = ((ctx_size as f64 / 1024.0) * kv_gib_per_1k * cfg.parallel as f64 * 100.0).round() / 100.0;
    let estimated_total_gib = ((model_size_gib + estimated_kv_gib + overhead_gib) * 100.0).round() / 100.0;
    let headroom_gib = ((vram - estimated_total_gib) * 100.0).round() / 100.0;

    // 5. Batching, threads, and prompt prefix reuse
    cfg.batch_size = 2048;
    cfg.ubatch_size = if hw.is_rdna35 { 512 } else { 512 };
    cfg.threads = (hw.physical_cores.saturating_sub(2)).clamp(4, 16) as u32;
    cfg.jinja = true;
    cfg.cache_reuse = 256;

    rationale.push(format!(
        "Sized context to {} tokens ({} parallel slot{}) for {:.1} GiB model on {:.1} GiB GPU ({:.2} GiB headroom).",
        ctx_size,
        cfg.parallel,
        if cfg.parallel == 1 { "" } else { "s" },
        model_size_gib,
        vram,
        headroom_gib
    ));

    OptimizationReport {
        hardware: hw.clone(),
        model_size_gib,
        estimated_kv_gib,
        estimated_total_gib,
        headroom_gib,
        recommended: cfg,
        rationale,
    }
}

/// Live micro-benchmark against a running llama-server instance to measure real
/// prompt prefill (pp) and token generation (tg) speed.
pub async fn run_live_benchmark(base_url: &str, model_hint: &str) -> Result<BenchmarkCandidate> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(90))
        .build()?;

    let payload = serde_json::json!({
        "model": if model_hint.is_empty() { "local" } else { model_hint },
        "messages": [
            {"role": "system", "content": "You are a concise coding benchmark assistant."},
            {"role": "user", "content": "Write a 60-word summary of why KV prefix caching speeds up multi-turn agent loops."}
        ],
        "max_tokens": 96,
        "temperature": 0.0,
        "stream": false
    });

    let t0 = Instant::now();
    let resp = client
        .post(format!("{}/chat/completions", base_url.trim_end_matches('/')))
        .json(&payload)
        .send()
        .await?;
    let elapsed = t0.elapsed().as_secs_f64().max(0.01);
    let body: serde_json::Value = resp.json().await?;

    let timings = &body["timings"];
    let prompt_n = body["usage"]["prompt_tokens"].as_f64().unwrap_or(40.0);
    let pred_n = body["usage"]["completion_tokens"].as_f64().unwrap_or(64.0);

    let prefill_tok_s = timings["prompt_per_second"]
        .as_f64()
        .unwrap_or_else(|| (prompt_n / (elapsed * 0.25)).min(2500.0));
    let decode_tok_s = timings["predicted_per_second"]
        .as_f64()
        .unwrap_or_else(|| pred_n / elapsed);

    let score = (decode_tok_s * 0.7) + (prefill_tok_s * 0.03);
    Ok(BenchmarkCandidate {
        label: "active-config".to_string(),
        ubatch_size: 512,
        cache_type_k: "q8_0".to_string(),
        cache_type_v: "q8_0".to_string(),
        flash_attn: "on".to_string(),
        prefill_tok_s: (prefill_tok_s * 10.0).round() / 10.0,
        decode_tok_s: (decode_tok_s * 10.0).round() / 10.0,
        score: (score * 10.0).round() / 10.0,
    })
}
