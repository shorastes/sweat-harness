use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use tokio::process::Command;

use crate::config::{HarnessManifest, ImageWorkerConfig};
use crate::providers::build_http_client;
use crate::store::{new_id, now_epoch_ms, GeneratedImageRecord, HarnessStore};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageGenerateRequest {
    pub prompt: String,
    #[serde(default = "default_aspect")]
    pub aspect_ratio: String,
    #[serde(default)]
    pub output_path: Option<String>,
    #[serde(default)]
    pub worker: Option<String>,
}

fn default_aspect() -> String {
    "1:1".to_string()
}

/// Routes `generate_image(prompt, aspect_ratio, output_path)` to the user's configured
/// `image_workers` provider (Gemini Imagen, OpenAI DALL-E/GPT-Image, fal.ai Flux, or cli-bridge).
pub async fn generate_image_from_manifest(
    store: &HarnessStore,
    manifest: &HarnessManifest,
    workdir: &Path,
    req: &ImageGenerateRequest,
) -> Result<GeneratedImageRecord, String> {
    if req.prompt.trim().is_empty() {
        return Err("image prompt cannot be empty".into());
    }
    let worker_name = req
        .worker
        .clone()
        .or_else(|| manifest.image_workers.default.clone())
        .or_else(|| manifest.image_workers.workers.keys().next().cloned())
        .ok_or_else(|| "no image_workers configured in sweat.yaml".to_string())?;

    let cfg = manifest
        .image_workers
        .workers
        .get(&worker_name)
        .ok_or_else(|| format!("image worker '{}' not found in sweat.yaml", worker_name))?;

    let target_path = resolve_output_path(workdir, cfg, req.output_path.as_deref());
    if let Some(parent) = target_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create image dir {}: {}", parent.display(), e))?;
    }

    let bytes = if cfg.worker_type.eq_ignore_ascii_case("cli-bridge") {
        generate_via_cli_bridge(cfg, req, &target_path).await?
    } else {
        match cfg.provider.to_ascii_lowercase().as_str() {
            "gemini" | "google" => generate_via_gemini(cfg, req).await?,
            "openai" | "dall-e" => generate_via_openai(cfg, req).await?,
            "fal-ai" | "fal" => generate_via_fal(cfg, req).await?,
            other => {
                return Err(format!(
                    "unsupported image provider '{}' (supported: gemini, openai, fal-ai, or cli-bridge)",
                    other
                ))
            }
        }
    };

    if !bytes.is_empty() {
        fs::write(&target_path, &bytes)
            .map_err(|e| format!("failed to save image {}: {}", target_path.display(), e))?;
    }

    let final_size = fs::metadata(&target_path).map(|m| m.len()).unwrap_or(bytes.len() as u64);
    let rec = GeneratedImageRecord {
        id: new_id("img"),
        ts_ms: now_epoch_ms(),
        provider: cfg.provider.clone(),
        model: cfg.model.clone(),
        prompt: req.prompt.clone(),
        aspect_ratio: req.aspect_ratio.clone(),
        output_path: target_path.to_string_lossy().to_string(),
        bytes: final_size,
    };
    store.record_image(rec.clone());
    Ok(rec)
}

fn resolve_output_path(workdir: &Path, cfg: &ImageWorkerConfig, explicit: Option<&str>) -> PathBuf {
    if let Some(raw) = explicit {
        if !raw.trim().is_empty() {
            let p = PathBuf::from(raw);
            return if p.is_absolute() { p } else { workdir.join(p) };
        }
    }
    let dir = PathBuf::from(&cfg.output_dir);
    let base = if dir.is_absolute() {
        dir
    } else {
        workdir.join(dir)
    };
    base.join(format!("{}.png", new_id("sweat_img")))
}

fn require_env_key(env_name: &str) -> Result<String, String> {
    if env_name.trim().is_empty() {
        return Err("api_key_env is not configured for this image worker".into());
    }
    std::env::var(env_name)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| format!("missing environment variable {} for image generation", env_name))
}

async fn generate_via_gemini(
    cfg: &ImageWorkerConfig,
    req: &ImageGenerateRequest,
) -> Result<Vec<u8>, String> {
    let key = require_env_key(&cfg.api_key_env)?;
    let model = if cfg.model.is_empty() {
        "imagen-3.0-generate-002"
    } else {
        &cfg.model
    };
    let base = cfg
        .base_url
        .as_deref()
        .unwrap_or("https://generativelanguage.googleapis.com/v1beta");
    let url = format!("{}/models/{}:predict?key={}", base.trim_end_matches('/'), model, key);
    let body = json!({
        "instances": [{ "prompt": req.prompt }],
        "parameters": {
            "sampleCount": 1,
            "aspectRatio": req.aspect_ratio
        }
    });

    let client = build_http_client()?;
    let resp = client
        .post(&url)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("gemini imagen request failed: {}", e))?;
    let status = resp.status();
    let payload: Value = resp
        .json()
        .await
        .map_err(|e| format!("gemini imagen decode failed: {}", e))?;
    if !status.is_success() {
        return Err(format!("gemini imagen HTTP {}: {}", status, payload));
    }

    let b64 = payload["predictions"][0]["bytesBase64Encoded"]
        .as_str()
        .ok_or_else(|| "gemini response missing predictions[0].bytesBase64Encoded".to_string())?;
    base64::engine::general_purpose::STANDARD
        .decode(b64)
        .map_err(|e| format!("invalid base64 from gemini: {}", e))
}

async fn generate_via_openai(
    cfg: &ImageWorkerConfig,
    req: &ImageGenerateRequest,
) -> Result<Vec<u8>, String> {
    let key = require_env_key(&cfg.api_key_env)?;
    let model = if cfg.model.is_empty() {
        "dall-e-3"
    } else {
        &cfg.model
    };
    let base = cfg
        .base_url
        .as_deref()
        .unwrap_or("https://api.openai.com/v1");
    let url = format!("{}/images/generations", base.trim_end_matches('/'));
    let size = match req.aspect_ratio.as_str() {
        "16:9" => "1792x1024",
        "9:16" => "1024x1792",
        _ => "1024x1024",
    };

    let body = json!({
        "model": model,
        "prompt": req.prompt,
        "size": size,
        "response_format": "b64_json"
    });
    let client = build_http_client()?;
    let resp = client
        .post(&url)
        .bearer_auth(&key)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("openai image request failed: {}", e))?;
    let status = resp.status();
    let payload: Value = resp
        .json()
        .await
        .map_err(|e| format!("openai image decode failed: {}", e))?;
    if !status.is_success() {
        return Err(format!("openai image HTTP {}: {}", status, payload));
    }

    if let Some(b64) = payload["data"][0]["b64_json"].as_str() {
        return base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| format!("invalid base64 from openai: {}", e));
    }
    if let Some(img_url) = payload["data"][0]["url"].as_str() {
        let bytes = client
            .get(img_url)
            .send()
            .await
            .map_err(|e| format!("image download failed: {}", e))?
            .bytes()
            .await
            .map_err(|e| format!("image bytes failed: {}", e))?;
        return Ok(bytes.to_vec());
    }
    Err("openai response contained neither b64_json nor url".into())
}

async fn generate_via_fal(
    cfg: &ImageWorkerConfig,
    req: &ImageGenerateRequest,
) -> Result<Vec<u8>, String> {
    let key = require_env_key(&cfg.api_key_env)?;
    let model = if cfg.model.is_empty() {
        "fal-ai/flux/schnell"
    } else {
        &cfg.model
    };
    let base = cfg.base_url.as_deref().unwrap_or("https://fal.run");
    let url = format!("{}/{}", base.trim_end_matches('/'), model.trim_start_matches('/'));
    let body = json!({
        "prompt": req.prompt,
        "image_size": match req.aspect_ratio.as_str() {
            "16:9" => "landscape_16_9",
            "9:16" => "portrait_16_9",
            _ => "square_hd"
        }
    });
    let client = build_http_client()?;
    let resp = client
        .post(&url)
        .header("Authorization", format!("Key {}", key))
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("fal.ai request failed: {}", e))?;
    let status = resp.status();
    let payload: Value = resp
        .json()
        .await
        .map_err(|e| format!("fal.ai decode failed: {}", e))?;
    if !status.is_success() {
        return Err(format!("fal.ai HTTP {}: {}", status, payload));
    }
    let img_url = payload["images"][0]["url"]
        .as_str()
        .ok_or_else(|| "fal.ai response missing images[0].url".to_string())?;
    let bytes = client
        .get(img_url)
        .send()
        .await
        .map_err(|e| format!("fal.ai image download failed: {}", e))?
        .bytes()
        .await
        .map_err(|e| format!("fal.ai image bytes failed: {}", e))?;
    Ok(bytes.to_vec())
}

async fn generate_via_cli_bridge(
    cfg: &ImageWorkerConfig,
    req: &ImageGenerateRequest,
    target_path: &Path,
) -> Result<Vec<u8>, String> {
    let cmd_bin = cfg
        .command
        .as_deref()
        .ok_or_else(|| "cli-bridge image worker requires 'command'".to_string())?;
    let args: Vec<String> = cfg
        .args
        .iter()
        .map(|a| {
            a.replace("{prompt}", &req.prompt)
                .replace("{aspect_ratio}", &req.aspect_ratio)
                .replace("{output_path}", &target_path.to_string_lossy())
        })
        .collect();
    let out = Command::new(cmd_bin)
        .args(&args)
        .output()
        .await
        .map_err(|e| format!("cli-bridge image command '{}' failed: {}", cmd_bin, e))?;
    if !out.status.success() {
        return Err(format!(
            "cli-bridge image command exited {}: {}",
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(Vec::new())
}

/// Native MCP stdio server (`sweat-harness mcp-image`) exposing `generate_image`
/// to text-only CLI agents (Claude Code, Codex, OpenCode, etc.).
pub async fn run_mcp_image_stdio(
    store: &HarnessStore,
    manifest: &HarnessManifest,
    workdir: &Path,
) -> Result<(), String> {
    let stdin = io::stdin();
    let mut stdout = io::stdout();

    for line in stdin.lock().lines() {
        let raw = match line {
            Ok(l) if !l.trim().is_empty() => l,
            Ok(_) => continue,
            Err(_) => break,
        };
        let req: Value = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");

        let response = match method {
            "initialize" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "sweat-mcp-image", "version": "0.1.0" }
                }
            }),
            "notifications/initialized" => continue,
            "tools/list" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "tools": [{
                        "name": "generate_image",
                        "description": "Generate an image using Sweat Harness image_workers (Gemini Imagen, OpenAI DALL-E, fal.ai Flux) and save it directly into the workspace.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "prompt": { "type": "string" },
                                "aspect_ratio": { "type": "string", "default": "1:1" },
                                "output_path": { "type": "string" },
                                "worker": { "type": "string" }
                            },
                            "required": ["prompt"]
                        }
                    }]
                }
            }),
            "tools/call" => {
                let params = req.get("params").cloned().unwrap_or(json!({}));
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                let img_req: ImageGenerateRequest = serde_json::from_value(args).unwrap_or(
                    ImageGenerateRequest {
                        prompt: String::new(),
                        aspect_ratio: "1:1".into(),
                        output_path: None,
                        worker: None,
                    },
                );
                match generate_image_from_manifest(store, manifest, workdir, &img_req).await {
                    Ok(rec) => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{
                                "type": "text",
                                "text": format!(
                                    "Image generated via {}/{} and saved to {} ({} bytes).",
                                    rec.provider, rec.model, rec.output_path, rec.bytes
                                )
                            }]
                        }
                    }),
                    Err(e) => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "isError": true,
                            "content": [{ "type": "text", "text": e }]
                        }
                    }),
                }
            }
            _ => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("method not found: {}", method) }
            }),
        };

        let _ = writeln!(stdout, "{}", response);
        let _ = stdout.flush();
    }
    Ok(())
}
