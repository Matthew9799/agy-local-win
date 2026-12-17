use anyhow::{Context, Result};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelPreset {
    pub id: String,
    pub name: String,
    pub repo_id: String,
    pub filename: String,
    pub quant: String,
    pub size_gib: f64,
    pub min_vram_gib: f64,
    pub recommended_for: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalModel {
    pub filename: String,
    pub path: String,
    pub size_bytes: u64,
    pub size_gib: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadProgress {
    pub id: String,
    pub filename: String,
    pub repo_id: String,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub percent: f64,
    pub status: String, // "downloading" | "done" | "error"
    pub error: Option<String>,
    pub dest_path: String,
}

/// Curated presets tuned for AMD RDNA 3.5 (32 GB DDR5 UMA) running Qwen 35B-A3B MoE
/// and fast companion models.
pub fn rdna35_presets() -> Vec<ModelPreset> {
    vec![
        ModelPreset {
            id: "qwen3-30b-a3b-iq4xs".to_string(),
            name: "Qwen3-30B-A3B MoE (Unsloth UD-IQ4_XS)".to_string(),
            repo_id: "unsloth/Qwen3-30B-A3B-GGUF".to_string(),
            filename: "Qwen3-30B-A3B-UD-IQ4_XS.gguf".to_string(),
            quant: "UD-IQ4_XS".to_string(),
            size_gib: 16.4,
            min_vram_gib: 24.0,
            recommended_for: "Best speed + 131K context headroom on 32 GB RDNA 3.5".to_string(),
        },
        ModelPreset {
            id: "qwen3-30b-a3b-q4km".to_string(),
            name: "Qwen3-30B-A3B MoE (Q4_K_M)".to_string(),
            repo_id: "unsloth/Qwen3-30B-A3B-GGUF".to_string(),
            filename: "Qwen3-30B-A3B-Q4_K_M.gguf".to_string(),
            quant: "Q4_K_M".to_string(),
            size_gib: 18.6,
            min_vram_gib: 24.0,
            recommended_for: "Balanced quality + 96K–131K context on 32 GB RDNA 3.5".to_string(),
        },
        ModelPreset {
            id: "qwen3-30b-a3b-q5km".to_string(),
            name: "Qwen3-30B-A3B MoE (Q5_K_M)".to_string(),
            repo_id: "unsloth/Qwen3-30B-A3B-GGUF".to_string(),
            filename: "Qwen3-30B-A3B-Q5_K_M.gguf".to_string(),
            quant: "Q5_K_M".to_string(),
            size_gib: 21.7,
            min_vram_gib: 32.0,
            recommended_for: "Higher coding accuracy + 64K context on 32 GB RDNA 3.5".to_string(),
        },
        ModelPreset {
            id: "qwen4-35b-a3b-iq4xs".to_string(),
            name: "Qwen4-35B-A3B MoE (UD-IQ4_XS — Custom / HF Repo)".to_string(),
            repo_id: "unsloth/Qwen4-35B-A3B-GGUF".to_string(),
            filename: "Qwen4-35B-A3B-UD-IQ4_XS.gguf".to_string(),
            quant: "UD-IQ4_XS".to_string(),
            size_gib: 19.2,
            min_vram_gib: 32.0,
            recommended_for: "Flagship Qwen 4 35B-A3B MoE — fits 96K+ context in 32 GB GPU".to_string(),
        },
    ]
}

pub fn list_local_models(models_dir: &Path) -> Vec<LocalModel> {
    let mut out = Vec::new();
    if !models_dir.exists() {
        return out;
    }
    for entry in walkdir::WalkDir::new(models_dir).max_depth(3).into_iter().flatten() {
        if entry.file_type().is_file() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()).map(|s| s.eq_ignore_ascii_case("gguf")).unwrap_or(false) {
                let sz = entry.metadata().map(|m| m.len()).unwrap_or(0);
                out.push(LocalModel {
                    filename: entry.file_name().to_string_lossy().to_string(),
                    path: p.to_string_lossy().to_string(),
                    size_bytes: sz,
                    size_gib: ((sz as f64 / (1024.0 * 1024.0 * 1024.0)) * 100.0).round() / 100.0,
                });
            }
        }
    }
    out.sort_by(|a, b| a.filename.cmp(&b.filename));
    out
}

/// Search Hugging Face Hub for GGUF repositories.
pub async fn search_hf_gguf(query: &str) -> Result<Vec<serde_json::Value>> {
    let client = reqwest::Client::builder()
        .user_agent("agy-local-win/1.0")
        .timeout(Duration::from_secs(20))
        .build()?;
    let url = format!(
        "https://huggingface.co/api/models?search={}&filter=gguf&sort=downloads&direction=-1&limit=15",
        query.replace(' ', "+")
    );
    let list: Vec<serde_json::Value> = client.get(url).send().await?.error_for_status()?.json().await?;
    Ok(list
        .into_iter()
        .map(|m| {
            serde_json::json!({
                "id": m["id"],
                "downloads": m["downloads"],
                "likes": m["likes"],
                "lastModified": m["lastModified"],
            })
        })
        .collect())
}

/// List `.gguf` files inside a Hugging Face repository.
pub async fn list_hf_repo_files(repo_id: &str) -> Result<Vec<serde_json::Value>> {
    let client = reqwest::Client::builder()
        .user_agent("agy-local-win/1.0")
        .timeout(Duration::from_secs(20))
        .build()?;
    let url = format!("https://huggingface.co/api/models/{}/tree/main", repo_id);
    let list: Vec<serde_json::Value> = client.get(url).send().await?.error_for_status()?.json().await?;
    Ok(list
        .into_iter()
        .filter(|f| {
            f["path"]
                .as_str()
                .map(|p| p.to_lowercase().ends_with(".gguf"))
                .unwrap_or(false)
        })
        .map(|f| {
            let sz = f["size"].as_u64().unwrap_or(0);
            serde_json::json!({
                "filename": f["path"],
                "size_bytes": sz,
                "size_gib": ((sz as f64 / (1024.0 * 1024.0 * 1024.0)) * 100.0).round() / 100.0,
            })
        })
        .collect())
}

pub struct ModelDownloader {
    pub active: Arc<Mutex<HashMap<String, DownloadProgress>>>,
}

impl Default for ModelDownloader {
    fn default() -> Self {
        Self::new()
    }
}

impl ModelDownloader {
    pub fn new() -> Self {
        Self {
            active: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Start a resumable background download from Hugging Face Hub (`HTTP Range` resume).
    pub async fn start_download(
        &self,
        models_dir: PathBuf,
        repo_id: String,
        filename: String,
        hf_token: Option<String>,
    ) -> Result<DownloadProgress> {
        let safe_name = Path::new(&filename)
            .file_name()
            .context("invalid filename")?
            .to_string_lossy()
            .to_string();
        std::fs::create_dir_all(&models_dir)?;
        let downloads_dir = models_dir
            .parent()
            .map(|p| p.join("downloads"))
            .unwrap_or_else(|| models_dir.clone());
        std::fs::create_dir_all(&downloads_dir)?;
        let dest_path = models_dir.join(&safe_name);
        let part_path = downloads_dir.join(format!("{}.part", safe_name));
        let id = uuid::Uuid::new_v4().to_string()[..10].to_string();

        let initial = DownloadProgress {
            id: id.clone(),
            filename: safe_name.clone(),
            repo_id: repo_id.clone(),
            downloaded_bytes: 0,
            total_bytes: 0,
            percent: 0.0,
            status: "downloading".to_string(),
            error: None,
            dest_path: dest_path.to_string_lossy().to_string(),
        };
        self.active.lock().await.insert(id.clone(), initial.clone());

        let active_map = self.active.clone();
        let id_bg = id.clone();
        tokio::spawn(async move {
            let url = format!("https://huggingface.co/{}/resolve/main/{}", repo_id, filename);
            let res: Result<()> = async {
                let existing_len = tokio::fs::metadata(&part_path).await.map(|m| m.len()).unwrap_or(0);
                // Connect timeout bounds TCP/TLS setup; the multi-GB body must NOT use
                // reqwest's whole-request timeout, so the stall guard below bounds
                // no-progress gaps instead. The .part file supports Range resume, so a
                // failed download can be retried without restarting from zero.
                let client = reqwest::Client::builder()
                    .user_agent("agy-local-win/1.0")
                    .connect_timeout(Duration::from_secs(30))
                    .build()?;
                let mut req = client.get(&url);
                if let Some(tok) = hf_token.filter(|t| !t.trim().is_empty()) {
                    req = req.bearer_auth(tok);
                }
                if existing_len > 0 {
                    req = req.header("Range", format!("bytes={}-", existing_len));
                }
                let resp = req.send().await?.error_for_status()?;
                let resumed = resp.status() == reqwest::StatusCode::PARTIAL_CONTENT;
                let content_len = resp.content_length().unwrap_or(0);
                let total = if resumed { existing_len + content_len } else { content_len };

                let mut file = if resumed {
                    tokio::fs::OpenOptions::new().append(true).open(&part_path).await?
                } else {
                    tokio::fs::File::create(&part_path).await?
                };
                let mut downloaded = if resumed { existing_len } else { 0 };
                let mut stream = resp.bytes_stream();
                // Stall guard: fail a wedged connection after 5 minutes without a
                // single chunk instead of hanging the background task forever.
                const DL_STALL_TIMEOUT: Duration = Duration::from_secs(300);
                while let Some(chunk) = tokio::time::timeout(DL_STALL_TIMEOUT, stream.next()).await.ok().flatten() {
                    let bytes = chunk?;
                    file.write_all(&bytes).await?;
                    downloaded += bytes.len() as u64;
                    let pct = if total > 0 {
                        ((downloaded as f64 / total as f64) * 1000.0).round() / 10.0
                    } else {
                        0.0
                    };
                    if let Some(entry) = active_map.lock().await.get_mut(&id_bg) {
                        entry.downloaded_bytes = downloaded;
                        entry.total_bytes = total;
                        entry.percent = pct;
                    }
                }
                file.flush().await?;
                drop(file);
                tokio::fs::rename(&part_path, &dest_path).await?;
                if let Some(entry) = active_map.lock().await.get_mut(&id_bg) {
                    entry.status = "done".to_string();
                    entry.percent = 100.0;
                }
                Ok(())
            }
            .await;

            if let Err(e) = res {
                tracing::warn!("model download {id_bg} ({repo_id}/{filename}) failed: {e}");
                if let Some(entry) = active_map.lock().await.get_mut(&id_bg) {
                    entry.status = "error".to_string();
                    entry.error = Some(e.to_string());
                }
            }
        });

        Ok(initial)
    }

    pub async fn list(&self) -> Vec<DownloadProgress> {
        self.active.lock().await.values().cloned().collect()
    }
}
