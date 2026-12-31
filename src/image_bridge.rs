use base64::Engine;
use reqwest::{RequestBuilder, Response};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime};
use tokio::io::AsyncWriteExt;

use crate::cli_bridge::{preset_of, run_cli_worker, Launcher};
use crate::cli_detect::{real_home, resolve_command, resolve_native};
use crate::config::{expand_tilde, HarnessManifest, ImageWorkerConfig};
use crate::permission::{Effect, Policy};
use crate::proc::{atomic_write, tokio_command};
use crate::providers::build_http_client;
use crate::run_ctx::{Approver, Decision, RunCtx};
use crate::secrets;
use crate::store::{new_id, now_epoch_ms, GeneratedImageRecord, HarnessStore, TelemetryEntry};

const API_TIMEOUT: Duration = Duration::from_secs(180);
/// Local diffusion on modest GPUs is slow.
const LOCAL_TIMEOUT: Duration = Duration::from_secs(900);
/// Name under which the image tool is registered in other CLIs.
pub const MCP_NAME: &str = "sweat-image";
/// Set on CLIs that are carrying out a handed-over task: their MCP servers must not hand it on.
pub const DELEGATED_ENV: &str = "SWEAT_DELEGATED";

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

/// Width / height of an `W:H` ratio.
fn parse_ratio(raw: &str) -> Result<f64, String> {
    raw.split_once(':')
        .and_then(|(w, h)| Some((w.trim().parse::<u32>().ok()?, h.trim().parse::<u32>().ok()?)))
        .filter(|(w, h)| *w > 0 && *h > 0)
        .map(|(w, h)| f64::from(w) / f64::from(h))
        .filter(|r| (0.2..=5.0).contains(r))
        .ok_or_else(|| format!("proporção inválida '{}': use 1:1, 16:9, 9:16, 4:3 ou 3:4", raw))
}

/// About one megapixel, in multiples of 64 as diffusion models expect.
fn local_size(ratio: f64) -> (u32, u32) {
    let snap = |v: f64| ((v / 64.0).round() * 64.0) as u32;
    (snap(1024.0 * ratio.sqrt()), snap(1024.0 / ratio.sqrt()))
}

fn openai_size(model: &str, ratio: f64) -> &'static str {
    let (wide, tall) = if model.starts_with("dall-e-3") {
        ("1792x1024", "1024x1792")
    } else if model.starts_with("dall-e-2") {
        ("1024x1024", "1024x1024")
    } else {
        ("1536x1024", "1024x1536")
    };
    if ratio > 1.15 {
        wide
    } else if ratio < 0.87 {
        tall
    } else {
        "1024x1024"
    }
}

/// Real format of the bytes: providers answer with PNG, JPEG or WebP regardless of what was asked.
pub fn sniff_image(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(("png", "image/png"))
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(("jpg", "image/jpeg"))
    } else if bytes.len() > 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        Some(("webp", "image/webp"))
    } else if bytes.starts_with(b"GIF8") {
        Some(("gif", "image/gif"))
    } else {
        None
    }
}

fn pick_worker<'a>(
    manifest: &'a HarnessManifest,
    requested: Option<&str>,
) -> Result<(&'a str, &'a ImageWorkerConfig), String> {
    let section = &manifest.image_workers;
    if let Some(id) = requested.filter(|s| !s.trim().is_empty()) {
        let (id, cfg) = section
            .workers
            .get_key_value(id)
            .ok_or_else(|| format!("provedor de imagem '{}' não existe", id))?;
        if !cfg.enabled {
            return Err(format!("provedor de imagem '{}' está desativado", id));
        }
        return Ok((id, cfg));
    }
    section
        .default
        .as_ref()
        .and_then(|id| section.workers.get_key_value(id))
        .filter(|(_, c)| c.enabled)
        .or_else(|| section.workers.iter().find(|(_, c)| c.enabled))
        .map(|(id, c)| (id.as_str(), c))
        .ok_or_else(|| "nenhum provedor de imagem ativo: configure um em Configurações > Imagens".into())
}

/// The provider that would draw now, if it has what it needs. Used to tell agents what they can ask
/// for, so a provider without its key is not advertised.
pub fn ready_image_worker(manifest: &HarnessManifest) -> Option<(&str, &ImageWorkerConfig)> {
    if !manifest.mcp_gateway.enable_image_tool {
        return None;
    }
    pick_worker(manifest, None).ok().filter(|(_, c)| match c.agent.as_deref().filter(|_| c.provider == "agent") {
        Some(agent) => manifest.workers.contains_key(agent),
        None => c.api_key_env.is_empty() || secrets::resolve(&c.api_key_env).is_some(),
    })
}

/// Id shown on the approval card.
pub fn image_worker_id(manifest: &HarnessManifest, requested: Option<&str>) -> Option<String> {
    pick_worker(manifest, requested).ok().map(|(id, _)| id.to_string())
}

/// What the approval card shows for an image request.
fn image_approval_detail(req: &ImageGenerateRequest, worker_id: &str) -> String {
    let ratio = if req.aspect_ratio.trim().is_empty() { "1:1" } else { req.aspect_ratio.trim() };
    let mut out = format!("Provedor: {} · Proporção: {}\n\n{}", worker_id, ratio, req.prompt.trim());
    if let Some(path) = req.output_path.as_deref().filter(|p| !p.trim().is_empty()) {
        out.push_str(&format!("\n\nArquivo: {}", path.trim()));
    }
    out
}

/// Asks the user before an agent-generated image is produced (policy + allow once / always / deny).
/// Never prompts when the user asked for the image themselves, when the policy already allows the
/// provider, or when no one can answer (detached callers and tests keep the old behaviour).
pub async fn approve_image_generation(
    ctx: &RunCtx,
    manifest: &HarnessManifest,
    worker_id: &str,
    req: &ImageGenerateRequest,
) -> Result<(), String> {
    let policy = Policy::from_config(&manifest.permissions, &ctx.store.load_approvals());
    match policy.evaluate("generate_image", worker_id) {
        Effect::Deny => return Err(format!("a política de permissões bloqueia gerar imagem com '{}'", worker_id)),
        Effect::Allow => return Ok(()),
        Effect::Ask => {}
    }
    if ctx.turbo || ctx.user_asked_image || matches!(ctx.approver, Approver::None) {
        return Ok(());
    }
    let detail = image_approval_detail(req, worker_id);
    match ctx.ask("generate_image", worker_id, &detail).await {
        Decision::Deny if ctx.cancel.is_cancelled() => Err("geração cancelada".into()),
        Decision::Deny => Err(format!("você negou gerar imagem com '{}'", worker_id)),
        _ => Ok(()),
    }
}

/// Routes `generate_image(prompt, aspect_ratio, output_path)` to the configured provider.
pub async fn generate_image_from_manifest(
    ctx: &RunCtx,
    manifest: &HarnessManifest,
    workdir: &Path,
    req: &ImageGenerateRequest,
) -> Result<GeneratedImageRecord, String> {
    let store = &ctx.store;
    if req.prompt.trim().is_empty() {
        return Err("descreva a imagem: o prompt está vazio".into());
    }
    let ratio = parse_ratio(&req.aspect_ratio)?;
    let (worker_id, cfg) = pick_worker(manifest, req.worker.as_deref())?;
    approve_image_generation(ctx, manifest, worker_id, req).await?;
    let explicit = req.output_path.as_deref().filter(|s| !s.trim().is_empty());
    let mut target = output_path(workdir, cfg, explicit)?;
    let started = Instant::now();

    let result = if cfg.provider == "agent" {
        // Handles cancellation itself, because it has to take down a whole process tree.
        via_agent(ctx, manifest, cfg, req).await
    } else {
        tokio::select! {
            r = produce(cfg, req, ratio, workdir, &target) => r,
            _ = ctx.cancel.cancelled() => Err("geração cancelada".into()),
        }
    };
    store.record_telemetry(TelemetryEntry {
        id: new_id("tel"),
        ts_ms: now_epoch_ms(),
        session_id: None,
        category: "image".into(),
        name: worker_id.to_string(),
        status: if result.is_ok() { "ok" } else { "error" }.into(),
        elapsed_ms: started.elapsed().as_millis() as u64,
        tokens: 0,
        detail: result.as_ref().err().cloned().unwrap_or_else(|| cfg.model.clone()),
    });
    let bytes = result?;
    let (ext, _) = sniff_image(&bytes).ok_or("o provedor respondeu com algo que não é uma imagem")?;
    if explicit.is_none() {
        let from_cli = target.clone();
        target.set_extension(ext);
        // A CLI already wrote the file under the provisional name.
        if from_cli != target && from_cli.is_file() {
            fs::rename(&from_cli, &target).map_err(|e| e.to_string())?;
        }
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("não foi possível criar {}: {}", parent.display(), e))?;
    }
    fs::write(&target, &bytes)
        .map_err(|e| format!("não foi possível salvar {}: {}", target.display(), e))?;

    let rec = GeneratedImageRecord {
        id: new_id("img"),
        ts_ms: now_epoch_ms(),
        provider: if cfg.provider.is_empty() { cfg.worker_type.clone() } else { cfg.provider.clone() },
        model: cfg.agent.clone().filter(|_| cfg.provider == "agent").unwrap_or_else(|| cfg.model.clone()),
        prompt: req.prompt.clone(),
        aspect_ratio: req.aspect_ratio.clone(),
        output_path: target.to_string_lossy().to_string(),
        bytes: bytes.len() as u64,
    };
    store.record_image(rec.clone());
    Ok(rec)
}

async fn produce(
    cfg: &ImageWorkerConfig,
    req: &ImageGenerateRequest,
    ratio: f64,
    workdir: &Path,
    target: &Path,
) -> Result<Vec<u8>, String> {
    let provider = cfg.provider.to_ascii_lowercase();
    if cfg.worker_type.eq_ignore_ascii_case("cli-bridge") || provider == "cli-bridge" {
        return via_cli(cfg, req, ratio, workdir, target).await;
    }
    match provider.as_str() {
        "gemini" | "google" => via_gemini(cfg, req).await,
        "openai" | "dall-e" => via_openai(cfg, req, ratio).await,
        "xai" | "grok" => via_xai(cfg, req).await,
        "openrouter" => via_openrouter(cfg, req).await,
        "stability" | "stability-ai" => via_stability(cfg, req).await,
        "fal-ai" | "fal" => via_fal(cfg, req, ratio).await,
        "automatic1111" | "sd-webui" => via_automatic1111(cfg, req, ratio).await,
        "comfyui" => via_comfyui(cfg, req, ratio, workdir).await,
        other => Err(format!(
            "provedor de imagem '{}' não suportado (gemini, openai, xai, openrouter, stability, fal-ai, automatic1111, comfyui, cli-bridge ou agent)",
            other
        )),
    }
}

fn output_path(workdir: &Path, cfg: &ImageWorkerConfig, explicit: Option<&str>) -> Result<PathBuf, String> {
    if let Some(raw) = explicit {
        let p = workdir.join(raw);
        let ext = p.extension().map(|e| e.to_string_lossy().to_ascii_lowercase());
        if !matches!(ext.as_deref(), Some("png" | "jpg" | "jpeg" | "webp" | "gif")) {
            return Err("output_path precisa terminar em .png, .jpg, .webp ou .gif".into());
        }
        return Ok(p);
    }
    Ok(workdir
        .join(expand_tilde(cfg.output_dir.trim_start_matches("./")))
        .join(format!("{}.png", new_id("sweat_img"))))
}

fn base_url(cfg: &ImageWorkerConfig, default: &str) -> String {
    cfg.base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(default)
        .trim_end_matches('/')
        .to_string()
}

fn model_or<'a>(cfg: &'a ImageWorkerConfig, default: &'a str) -> &'a str {
    match cfg.model.trim() {
        "" => default,
        m => m,
    }
}

async fn send(label: &str, req: RequestBuilder, timeout: Duration) -> Result<Response, String> {
    let resp = req
        .timeout(timeout)
        .send()
        .await
        .map_err(|e| format!("{}: falha de conexão ({})", label, e.without_url()))?;
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let body = resp.text().await.unwrap_or_default();
    let detail = serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|v| {
            [&v["error"]["message"], &v["error"], &v["detail"], &v["message"]]
                .iter()
                .find_map(|x| x.as_str().map(str::to_string))
        })
        .unwrap_or(body);
    Err(format!(
        "{} respondeu HTTP {}: {}",
        label,
        status.as_u16(),
        detail.chars().take(500).collect::<String>()
    ))
}

async fn send_json(label: &str, req: RequestBuilder, timeout: Duration) -> Result<Value, String> {
    send(label, req, timeout)
        .await?
        .json()
        .await
        .map_err(|e| format!("{}: resposta inválida ({})", label, e.without_url()))
}

fn decode_b64(label: &str, data: &str) -> Result<Vec<u8>, String> {
    base64::engine::general_purpose::STANDARD
        .decode(data.trim())
        .map_err(|e| format!("{}: base64 inválido ({})", label, e))
}

/// Providers return either a link or a `data:` URI.
async fn fetch_image(label: &str, url: &str) -> Result<Vec<u8>, String> {
    if let Some(data) = url.strip_prefix("data:") {
        let (_, b64) = data.split_once(";base64,").ok_or("data URI sem base64")?;
        return decode_b64(label, b64);
    }
    let resp = send(label, build_http_client()?.get(url), API_TIMEOUT).await?;
    Ok(resp.bytes().await.map_err(|e| e.without_url().to_string())?.to_vec())
}

async fn via_gemini(cfg: &ImageWorkerConfig, req: &ImageGenerateRequest) -> Result<Vec<u8>, String> {
    let key = secrets::require(&cfg.api_key_env)?;
    let model = model_or(cfg, "gemini-2.5-flash-image").trim_start_matches("models/");
    let base = base_url(cfg, "https://generativelanguage.googleapis.com/v1beta");
    let imagen = model.starts_with("imagen");
    let (method, body) = if imagen {
        (
            "predict",
            json!({
                "instances": [{ "prompt": req.prompt }],
                "parameters": { "sampleCount": 1, "aspectRatio": req.aspect_ratio }
            }),
        )
    } else {
        (
            "generateContent",
            json!({
                "contents": [{ "role": "user", "parts": [{ "text": req.prompt }] }],
                "generationConfig": {
                    "responseModalities": ["IMAGE"],
                    "imageConfig": { "aspectRatio": req.aspect_ratio }
                }
            }),
        )
    };
    // The key goes in a header: URLs end up in logs and error messages.
    let http = build_http_client()?
        .post(format!("{}/models/{}:{}", base, model, method))
        .header("x-goog-api-key", key)
        .json(&body);
    let v = send_json("Gemini", http, API_TIMEOUT).await?;
    let data = if imagen {
        v["predictions"][0]["bytesBase64Encoded"].as_str()
    } else {
        v["candidates"][0]["content"]["parts"]
            .as_array()
            .and_then(|parts| parts.iter().find_map(|p| p["inlineData"]["data"].as_str()))
    };
    match data {
        Some(b64) => decode_b64("Gemini", b64),
        None => {
            let why = [
                &v["promptFeedback"]["blockReason"],
                &v["predictions"][0]["raiFilteredReason"],
                &v["candidates"][0]["content"]["parts"][0]["text"],
                &v["candidates"][0]["finishReason"],
            ]
            .iter()
            .find_map(|x| x.as_str())
            .unwrap_or("motivo não informado")
            .to_string();
            Err(format!("o Gemini não devolveu imagem: {}", why))
        }
    }
}

async fn via_openai(cfg: &ImageWorkerConfig, req: &ImageGenerateRequest, ratio: f64) -> Result<Vec<u8>, String> {
    let model = model_or(cfg, "gpt-image-1");
    let mut body = json!({
        "model": model,
        "prompt": req.prompt,
        "n": 1,
        "size": openai_size(model, ratio)
    });
    // gpt-image-* always answers in base64 and rejects this parameter.
    if model.starts_with("dall-e") {
        body["response_format"] = json!("b64_json");
    }
    let mut http = build_http_client()?
        .post(format!("{}/images/generations", base_url(cfg, "https://api.openai.com/v1")))
        .json(&body);
    // Compatible local servers often run without a key.
    if cfg.base_url.is_none() || !cfg.api_key_env.trim().is_empty() {
        http = http.bearer_auth(secrets::require(&cfg.api_key_env)?);
    }
    let v = send_json("OpenAI", http, API_TIMEOUT).await?;
    let item = &v["data"][0];
    if let Some(b64) = item["b64_json"].as_str() {
        return decode_b64("OpenAI", b64);
    }
    match item["url"].as_str() {
        Some(url) => fetch_image("OpenAI", url).await,
        None => Err("a resposta da OpenAI não contém imagem".into()),
    }
}

/// xAI Grok Imagine (`grok-2-image-1212` / `grok-imagine-image`) via OpenAI-compatible endpoint.
async fn via_xai(cfg: &ImageWorkerConfig, req: &ImageGenerateRequest) -> Result<Vec<u8>, String> {
    let key = secrets::require(&cfg.api_key_env)?;
    let model = model_or(cfg, "grok-2-image-1212");
    let body = json!({
        "model": model,
        "prompt": req.prompt,
        "n": 1,
        "response_format": "b64_json"
    });
    let http = build_http_client()?
        .post(format!("{}/images/generations", base_url(cfg, "https://api.x.ai/v1")))
        .bearer_auth(key)
        .json(&body);
    let v = send_json("xAI Grok", http, API_TIMEOUT).await?;
    let item = &v["data"][0];
    if let Some(b64) = item["b64_json"].as_str() {
        return decode_b64("xAI Grok", b64);
    }
    match item["url"].as_str() {
        Some(url) => fetch_image("xAI Grok", url).await,
        None => Err("a resposta do xAI Grok não contém imagem".into()),
    }
}

/// OpenRouter image-capable chat models (`google/gemini-2.5-flash-image`, `openai/gpt-5-image`, etc.).
async fn via_openrouter(cfg: &ImageWorkerConfig, req: &ImageGenerateRequest) -> Result<Vec<u8>, String> {
    let key = secrets::require(&cfg.api_key_env)?;
    let model = model_or(cfg, "google/gemini-2.5-flash-image");
    let body = json!({
        "model": model,
        "modalities": ["image", "text"],
        "image_config": { "aspect_ratio": req.aspect_ratio },
        "messages": [{ "role": "user", "content": req.prompt }]
    });
    let http = build_http_client()?
        .post(format!("{}/chat/completions", base_url(cfg, "https://openrouter.ai/api/v1")))
        .bearer_auth(key)
        .json(&body);
    let v = send_json("OpenRouter", http, API_TIMEOUT).await?;
    let msg = &v["choices"][0]["message"];
    if let Some(url) = msg["images"][0]["image_url"]["url"]
        .as_str()
        .or_else(|| msg["images"][0]["url"].as_str())
    {
        return fetch_image("OpenRouter", url).await;
    }
    if let Some(parts) = msg["content"].as_array() {
        for p in parts {
            if let Some(url) = p["image_url"]["url"].as_str().or_else(|| p["url"].as_str()) {
                return fetch_image("OpenRouter", url).await;
            }
        }
    }
    Err("a resposta do OpenRouter não contém imagem".into())
}

/// Stability AI v2beta Stable Image (`core`, `ultra`, `sd3`).
async fn via_stability(cfg: &ImageWorkerConfig, req: &ImageGenerateRequest) -> Result<Vec<u8>, String> {
    let key = secrets::require(&cfg.api_key_env)?;
    let endpoint = match model_or(cfg, "core") {
        m if m.contains("ultra") => "ultra",
        m if m.contains("sd3") => "sd3",
        _ => "core",
    };
    let boundary = format!("----SweatBoundary{}", now_epoch_ms());
    let mut body = Vec::new();
    let mut push_field = |name: &str, value: &str| {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    };
    push_field("prompt", &req.prompt);
    push_field("aspect_ratio", &req.aspect_ratio);
    push_field("output_format", "png");
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    let http = build_http_client()?
        .post(format!(
            "{}/v2beta/stable-image/generate/{}",
            base_url(cfg, "https://api.stability.ai"),
            endpoint
        ))
        .bearer_auth(key)
        .header("Accept", "application/json")
        .header("Content-Type", format!("multipart/form-data; boundary={boundary}"))
        .body(body);
    let v = send_json("Stability AI", http, API_TIMEOUT).await?;
    let b64 = v["image"]
        .as_str()
        .ok_or("a resposta da Stability AI não contém imagem")?;
    decode_b64("Stability AI", b64)
}

async fn via_fal(cfg: &ImageWorkerConfig, req: &ImageGenerateRequest, ratio: f64) -> Result<Vec<u8>, String> {
    let key = secrets::require(&cfg.api_key_env)?;
    let model = model_or(cfg, "fal-ai/flux/schnell").trim_matches('/');
    let mut body = json!({ "prompt": req.prompt, "num_images": 1 });
    if model.contains("ultra") {
        body["aspect_ratio"] = json!(req.aspect_ratio);
    } else {
        body["image_size"] = match req.aspect_ratio.as_str() {
            "1:1" => json!("square_hd"),
            "16:9" => json!("landscape_16_9"),
            "9:16" => json!("portrait_16_9"),
            "4:3" => json!("landscape_4_3"),
            "3:4" => json!("portrait_4_3"),
            _ => {
                let (width, height) = local_size(ratio);
                json!({ "width": width, "height": height })
            }
        };
    }
    let http = build_http_client()?
        .post(format!("{}/{}", base_url(cfg, "https://fal.run"), model))
        .header("Authorization", format!("Key {}", key))
        .json(&body);
    let v = send_json("fal.ai", http, API_TIMEOUT).await?;
    let url = v["images"][0]["url"]
        .as_str()
        .or_else(|| v["image"]["url"].as_str())
        .ok_or("a resposta do fal.ai não contém imagem")?;
    fetch_image("fal.ai", url).await
}

/// Stable Diffusion WebUI (`--api`) and compatible forks.
async fn via_automatic1111(cfg: &ImageWorkerConfig, req: &ImageGenerateRequest, ratio: f64) -> Result<Vec<u8>, String> {
    let (width, height) = local_size(ratio);
    let mut body = json!({ "prompt": req.prompt, "width": width, "height": height, "steps": 25 });
    if !cfg.model.trim().is_empty() {
        body["override_settings"] = json!({ "sd_model_checkpoint": cfg.model.trim() });
    }
    let http = build_http_client()?
        .post(format!("{}/sdapi/v1/txt2img", base_url(cfg, "http://127.0.0.1:7860")))
        .json(&body);
    let v = send_json("Stable Diffusion", http, LOCAL_TIMEOUT).await?;
    let b64 = v["images"][0].as_str().ok_or("o Stable Diffusion não devolveu imagem")?;
    decode_b64("Stable Diffusion", b64.rsplit("base64,").next().unwrap_or(b64))
}

/// Replaces placeholders inside the parsed workflow, so quotes in the prompt cannot break the JSON.
fn fill_workflow(node: &mut Value, prompt: &str, numbers: &[(&str, u64)]) {
    match node {
        Value::String(s) => {
            if let Some((_, n)) = numbers.iter().find(|(k, _)| s == k) {
                *node = json!(n);
            } else if s.contains("{prompt}") {
                *s = s.replace("{prompt}", prompt);
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|v| fill_workflow(v, prompt, numbers)),
        Value::Object(o) => o.values_mut().for_each(|v| fill_workflow(v, prompt, numbers)),
        _ => {}
    }
}

async fn via_comfyui(
    cfg: &ImageWorkerConfig,
    req: &ImageGenerateRequest,
    ratio: f64,
    workdir: &Path,
) -> Result<Vec<u8>, String> {
    let path = cfg
        .workflow_path
        .as_deref()
        .filter(|p| !p.trim().is_empty())
        .ok_or("o ComfyUI precisa de um workflow exportado em \"API Format\"")?;
    let path = workdir.join(expand_tilde(path));
    let raw = fs::read_to_string(&path).map_err(|e| format!("workflow {}: {}", path.display(), e))?;
    if !raw.contains("{prompt}") {
        return Err("o workflow do ComfyUI não contém o marcador {prompt}".into());
    }
    let mut graph: Value = serde_json::from_str(&raw).map_err(|e| format!("workflow inválido: {}", e))?;
    let (w, h) = local_size(ratio);
    let seed = now_epoch_ms();
    fill_workflow(
        &mut graph,
        &req.prompt,
        &[("{width}", w.into()), ("{height}", h.into()), ("{seed}", seed)],
    );

    let base = base_url(cfg, "http://127.0.0.1:8188");
    let client = build_http_client()?;
    let queued = send_json(
        "ComfyUI",
        client.post(format!("{}/prompt", base)).json(&json!({ "prompt": graph })),
        Duration::from_secs(30),
    )
    .await?;
    let id = queued["prompt_id"].as_str().ok_or("o ComfyUI não aceitou o workflow")?.to_string();
    let deadline = Instant::now() + LOCAL_TIMEOUT;
    while Instant::now() < deadline {
        let history = send_json(
            "ComfyUI",
            client.get(format!("{}/history/{}", base, id)),
            Duration::from_secs(30),
        )
        .await?;
        let entry = &history[&id];
        if entry["status"]["status_str"] == "error" {
            return Err("o ComfyUI falhou ao executar o workflow; veja o console dele".into());
        }
        let images: Vec<&Value> = entry["outputs"]
            .as_object()
            .map(|o| o.values().filter_map(|n| n["images"].as_array()).flatten().collect())
            .unwrap_or_default();
        // Previews are listed as "temp"; prefer the saved output.
        if let Some(img) = images.iter().find(|i| i["type"] == "output").or(images.first()) {
            let part = |k: &str| img[k].as_str().unwrap_or("").to_string();
            let view = client.get(format!("{}/view", base)).query(&[
                ("filename", part("filename")),
                ("subfolder", part("subfolder")),
                ("type", part("type")),
            ]);
            let resp = send("ComfyUI", view, Duration::from_secs(60)).await?;
            return Ok(resp.bytes().await.map_err(|e| e.to_string())?.to_vec());
        }
        if entry["status"]["completed"] == true {
            return Err("o workflow terminou sem gerar imagem (falta um nó SaveImage?)".into());
        }
        tokio::time::sleep(Duration::from_millis(750)).await;
    }
    Err("o ComfyUI excedeu o tempo limite".into())
}

async fn via_cli(
    cfg: &ImageWorkerConfig,
    req: &ImageGenerateRequest,
    ratio: f64,
    workdir: &Path,
    target: &Path,
) -> Result<Vec<u8>, String> {
    let command = cfg.command.as_deref().filter(|c| !c.trim().is_empty()).ok_or("informe o comando do gerador")?;
    let program = resolve_command(command).ok_or_else(|| format!("comando '{}' não encontrado", command))?;
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let (w, h) = local_size(ratio);
    let args: Vec<String> = cfg
        .args
        .iter()
        .map(|a| {
            // {prompt} last, so placeholders typed inside the prompt are not expanded.
            a.replace("{aspect_ratio}", &req.aspect_ratio)
                .replace("{output_path}", &target.to_string_lossy())
                .replace("{model}", &cfg.model)
                .replace("{width}", &w.to_string())
                .replace("{height}", &h.to_string())
                .replace("{prompt}", &req.prompt)
        })
        .collect();
    let stamp = |p: &Path| fs::metadata(p).and_then(|m| m.modified()).ok();
    let before = stamp(target);
    let launcher = Launcher::new(&program);
    let mut cmd = tokio_command(&launcher.program);
    cmd.args(&launcher.prefix)
        .args(&args)
        .current_dir(workdir)
        .env("SWEAT_IMAGE_OUTPUT", target)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("'{}' não iniciou: {}", command, e))?;
    if let Some(mut stdin) = child.stdin.take() {
        // Generators that take the prompt as an argument simply ignore stdin.
        let _ = stdin.write_all(req.prompt.as_bytes()).await;
    }
    let out = tokio::time::timeout(LOCAL_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| "o gerador de imagem excedeu o tempo limite".to_string())?
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().chars().take(800).collect::<String>();
        return Err(format!("'{}' terminou com código {}: {}", command, out.status.code().unwrap_or(-1), err));
    }
    if target.is_file() && stamp(target) != before {
        return fs::read(target).map_err(|e| e.to_string());
    }
    if sniff_image(&out.stdout).is_some() {
        return Ok(out.stdout);
    }
    Err(format!("'{}' terminou sem criar {}", command, target.display()))
}

// ---- Installed agents that can draw ----

const IMAGE_EXT: &[&str] = &["png", "jpg", "jpeg", "webp"];

/// Where a CLI keeps the pictures its own tool creates.
fn agent_image_dirs(preset: &str) -> Vec<PathBuf> {
    match preset {
        "agy" => real_home()
            .map(|h| vec![h.join(".gemini/antigravity-cli/brain"), h.join(".gemini/antigravity/brain")])
            .unwrap_or_default(),
        "codex" => config_home("CODEX_HOME", ".codex")
            .map(|d| vec![d.join("generated_images"), d.join("images")])
            .unwrap_or_default(),
        "hermes" => [
            std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("hermes")),
            real_home().map(|h| h.join(".hermes")),
        ]
        .into_iter()
        .flatten()
        .map(|d| d.join("image_cache"))
        .collect(),
        "gemini" => real_home()
            .map(|h| vec![h.join(".gemini/nanobanana-output"), h.join(".gemini/images")])
            .unwrap_or_default(),
        "grok" => real_home()
            .map(|h| vec![h.join(".grok/images"), h.join(".grok/generated_images")])
            .unwrap_or_default(),
        "cursor" => real_home()
            .map(|h| vec![h.join(".cursor/images"), h.join(".cursor/generated_images")])
            .unwrap_or_default(),
        "opencode" => real_home()
            .map(|h| vec![h.join(".local/share/opencode/images"), h.join(".opencode/images")])
            .unwrap_or_default(),
        "qwen" => real_home()
            .map(|h| vec![h.join(".qwen/images"), h.join(".qwen/output")])
            .unwrap_or_default(),
        _ => vec![],
    }
}

fn is_new_image(path: &Path, since: SystemTime) -> bool {
    let known = path.extension().is_some_and(|e| IMAGE_EXT.contains(&e.to_string_lossy().to_ascii_lowercase().as_str()));
    known && fs::metadata(path).is_ok_and(|m| m.is_file() && m.modified().is_ok_and(|t| t >= since))
}

/// Newest picture created since `since`, a few folders deep.
fn newest_image(dir: &Path, since: SystemTime, depth: usize) -> Option<PathBuf> {
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for entry in fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        let found = if path.is_dir() {
            if depth == 0 { None } else { newest_image(&path, since, depth - 1) }
        } else {
            is_new_image(&path, since).then_some(path)
        };
        let Some(found) = found else { continue };
        let Ok(at) = fs::metadata(&found).and_then(|m| m.modified()) else { continue };
        if best.as_ref().is_none_or(|(t, _)| at > *t) {
            best = Some((at, found));
        }
    }
    best.map(|(_, p)| p)
}

/// Absolute image paths named in an answer, whatever surrounds them (quotes, Markdown, file://).
fn mentioned_image(text: &str, since: SystemTime) -> Option<PathBuf> {
    for line in text.lines() {
        // ASCII-only lowering keeps byte offsets aligned with the original line.
        let lower = line.to_ascii_lowercase();
        for ext in IMAGE_EXT {
            for (at, dot) in lower.match_indices(&format!(".{}", ext)) {
                let head = &line[..at + dot.len()];
                let starts = head.char_indices().filter(|(i, c)| {
                    let rest = &head.as_bytes()[*i..];
                    *c == '/' || (c.is_ascii_alphabetic() && rest.len() > 2 && rest[1] == b':' && matches!(rest[2], b'/' | b'\\'))
                });
                for (i, _) in starts {
                    let p = PathBuf::from(&head[i..]);
                    if p.is_absolute() && is_new_image(&p, since) {
                        return Some(p);
                    }
                }
            }
        }
    }
    None
}

/// Relative image paths mentioned in a CLI answer (e.g. `./nanobanana-output/img.png` or `out.png`).
fn mentioned_relative_image(text: &str, workdir: &Path, since: SystemTime) -> Option<PathBuf> {
    for tok in text.split(|c: char| c.is_whitespace() || matches!(c, '`' | '"' | '\'' | '(' | ')' | '[' | ']' | '<' | '>')) {
        let cleaned = tok.trim_end_matches(['.', ',', ';', ':']);
        if cleaned.is_empty() || cleaned.contains("://") {
            continue;
        }
        let low = cleaned.to_ascii_lowercase();
        if IMAGE_EXT.iter().any(|ext| low.ends_with(&format!(".{ext}"))) {
            let candidate = workdir.join(cleaned.trim_start_matches("./").trim_start_matches(".\\"));
            if is_new_image(&candidate, since) {
                return Some(candidate);
            }
        }
    }
    None
}

/// Asks an installed CLI to draw with its own image tool and collects the file it produced. The CLI
/// runs in an empty folder: drawing needs nothing from the project.
async fn via_agent(
    ctx: &RunCtx,
    manifest: &HarnessManifest,
    cfg: &ImageWorkerConfig,
    req: &ImageGenerateRequest,
) -> Result<Vec<u8>, String> {
    if ctx.delegated && std::env::var_os(DELEGATED_ENV).is_some() {
        return Err("este agente já está gerando a imagem; use a sua própria ferramenta de imagem".into());
    }
    let agent = cfg.agent.as_deref().unwrap_or("");
    let worker = manifest
        .workers
        .get(agent)
        .ok_or_else(|| format!("o agente de imagem '{}' não existe em Configurações > Workers", agent))?;
    if !worker.is_cli() {
        return Err(format!("'{}' não é um CLI instalado; para APIs, use um provedor de imagem", agent));
    }
    let policy = Policy::from_config(&manifest.permissions, &ctx.store.load_approvals());
    if policy.evaluate("cli_worker", agent) == Effect::Deny {
        return Err(format!("a política de permissões bloqueia '{}'", agent));
    }
    let mut ctx = ctx.clone();
    ctx.lane.get_or_insert_with(|| "image".into());
    ctx.delegated = true;
    ctx.read_only = false;
    ctx.approver = Approver::None;
    let mut worker = worker.clone();
    if let Some(native) = worker.command.as_deref().and_then(resolve_native) {
        // The preset is inferred from the command, so pin it before writing the full path.
        worker.preset = worker.preset.take().or_else(|| preset_of(&worker).map(|p| p.id.to_string()));
        worker.command = Some(native.to_string_lossy().into());
    }
    if !cfg.model.trim().is_empty() {
        worker.model = Some(cfg.model.clone());
    }
    let prompt = format!(
        "Create exactly one image with your built-in image generation tool.\nAspect ratio: {}\nDo not draw it with code, SVG or HTML and do not look for an existing picture. Do not copy, move or convert the file. When the tool finishes, reply only with the absolute path of the file it created. If you have no image generation tool, reply only IMAGE_UNAVAILABLE.\n\nImage description:\n{}",
        req.aspect_ratio, req.prompt
    );
    let dir = crate::config::harness_data_dir().join("image-agents").join(new_id("draw"));
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    // File systems round timestamps, so allow for a little less than "now".
    let since = SystemTime::now() - Duration::from_secs(2);
    ctx.attempt_started(agent, 1);
    let res = run_cli_worker(&ctx, agent, &worker, &dir, &prompt).await;
    let found = mentioned_image(&res.output, since)
        .or_else(|| mentioned_relative_image(&res.output, &dir, since))
        .or_else(|| newest_image(&dir, since, 4))
        .or_else(|| {
            let preset = preset_of(&worker).map(|p| p.id).unwrap_or("");
            agent_image_dirs(preset).iter().find_map(|d| newest_image(d, since, 3))
        });
    let bytes = match found {
        _ if res.cancelled => Err("geração cancelada".to_string()),
        Some(p) => fs::read(&p).map_err(|e| format!("não foi possível ler {}: {}", p.display(), e)),
        None if !res.succeeded => Err(format!("{}: {}", agent, res.error_message)),
        None if res.output.contains("IMAGE_UNAVAILABLE") => {
            Err(format!("{} não tem gerador de imagens; escolha outro agente em Configurações > Imagens", agent))
        }
        None => Err(format!("{} terminou sem entregar uma imagem: {}", agent, res.output.trim().chars().take(400).collect::<String>())),
    };
    let _ = fs::remove_dir_all(&dir);
    bytes
}

// ---- MCP stdio server ----

/// MCP callers are other agents: they may only write images inside the project.
fn inside_workspace(raw: &str, workdir: &Path) -> bool {
    let p = Path::new(raw);
    !p.components().any(|c| c == Component::ParentDir) && (p.is_relative() && !p.has_root() || p.starts_with(workdir))
}

fn image_tool(manifest: Option<&HarnessManifest>) -> Value {
    let ids: Vec<&String> = manifest
        .map(|m| m.image_workers.workers.iter().filter(|(_, c)| c.enabled).map(|(id, _)| id).collect())
        .unwrap_or_default();
    json!({
        "name": "generate_image",
        "description": "Generate an image with the provider configured in Sweat Harness (another agent such as agy, Gemini, OpenAI, fal.ai Flux or a local generator) and save it inside the workspace. Returns the file path.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "prompt": { "type": "string", "description": "What the image should show" },
                "aspect_ratio": { "type": "string", "enum": ["1:1", "16:9", "9:16", "4:3", "3:4"], "default": "1:1" },
                "output_path": { "type": "string", "description": "Optional path relative to the workspace, ending in .png, .jpg or .webp" },
                "worker": { "type": "string", "description": format!("Optional provider id. Available: {:?}", ids) }
            },
            "required": ["prompt"]
        }
    })
}

/// The same specialists the Studio uses, for agents opened outside of it.
fn delegate_tool(ctx: &RunCtx, manifest: &HarnessManifest) -> Option<Value> {
    if ctx.delegated {
        return None;
    }
    let schema = crate::handoff::delegate_schema(manifest, crate::handoff::lead(manifest)?)?;
    let f = &schema["function"];
    Some(json!({ "name": f["name"], "description": f["description"], "inputSchema": f["parameters"] }))
}

/// Approval gate for `generate_image` when another agent (not the user) asks for the picture.
///
/// Policy says deny/allow first; otherwise the Studio is asked through its HTTP API (the CLI that
/// spawned this MCP server passes `SWEAT_HARNESS_URL`) so the user can pick allow once, always or
/// deny. Without a reachable Studio, "ask" falls back to denying and explaining how to allow it.
async fn approve_mcp_image(
    ctx: &RunCtx,
    manifest: &HarnessManifest,
    req: &ImageGenerateRequest,
) -> Result<(), String> {
    let Ok((worker_id, _)) = pick_worker(manifest, req.worker.as_deref()) else {
        return Ok(());
    };
    let policy = Policy::from_config(&manifest.permissions, &ctx.store.load_approvals());
    match policy.evaluate("generate_image", worker_id) {
        Effect::Deny => return Err(format!("a política de permissões bloqueia gerar imagem com '{}'", worker_id)),
        Effect::Allow => return Ok(()),
        Effect::Ask => {}
    }
    let detail = image_approval_detail(req, worker_id);
    let Some(base) = std::env::var("SWEAT_HARNESS_URL").ok().map(|v| v.trim().trim_end_matches('/').to_string()).filter(|v| !v.is_empty()) else {
        return Err(format!(
            "gerar imagem com '{}' precisa da sua permissão. Abra o Sweat Harness e permita (ou use Permitir sempre em Permissões), ou reexecute com o Studio ligado para responder ao pedido.",
            worker_id
        ));
    };
    let client = build_http_client()?;
    let body = json!({ "action": "generate_image", "resource": worker_id, "detail": detail, "pattern": worker_id });
    let resp = client
        .post(format!("{base}/api/approval/request"))
        .json(&body)
        .timeout(Duration::from_secs(660))
        .send()
        .await
        .map_err(|e| format!("não foi possível pedir permissão ao Sweat Harness em {base}: {e}"))?;
    let value: Value = resp.json().await.unwrap_or_default();
    match value["decision"].as_str().unwrap_or("deny") {
        "once" | "always" => Ok(()),
        _ => Err(format!("você negou gerar imagem com '{}'", worker_id)),
    }
}

/// Answers one JSON-RPC 2.0 message; notifications produce no reply.
async fn handle_rpc(
    ctx: &RunCtx,
    load: &impl Fn() -> Result<HarnessManifest, String>,
    workdir: &Path,
    msg: &Value,
) -> Option<Value> {
    let error = |id: Value, code: i32, text: String| {
        Some(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": text } }))
    };
    let Some(method) = msg["method"].as_str() else {
        // Replies to server requests carry no method; we never send requests, so ignore them.
        if msg.get("result").is_some() || msg.get("error").is_some() {
            return None;
        }
        return error(msg["id"].clone(), -32600, "invalid request".into());
    };
    let id = msg.get("id")?.clone();
    let params = &msg["params"];
    let result = match method {
        "initialize" => {
            let known = ["2024-11-05", "2025-03-26", "2025-06-18"];
            let asked = params["protocolVersion"].as_str().unwrap_or(known[0]);
            json!({
                "protocolVersion": if known.contains(&asked) { asked } else { known[2] },
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "sweat-mcp-image", "version": env!("CARGO_PKG_VERSION") }
            })
        }
        "ping" => json!({}),
        "tools/list" => {
            let manifest = load().ok();
            let mut tools = vec![image_tool(manifest.as_ref())];
            tools.extend(manifest.as_ref().and_then(|m| delegate_tool(ctx, m)));
            json!({ "tools": tools })
        }
        "tools/call" if params["name"] == "delegate" => {
            let arg = |k: &str| params["arguments"][k].as_str().unwrap_or("");
            let outcome = match load() {
                Ok(m) => crate::handoff::run_delegate(ctx, &m, workdir, "mcp", arg("to"), arg("task")).await,
                Err(e) => Err(e),
            };
            json!({ "isError": outcome.is_err(), "content": [{ "type": "text", "text": outcome.unwrap_or_else(|e| e) }] })
        }
        "tools/call" => {
            if params["name"] != "generate_image" {
                return error(id, -32602, format!("unknown tool: {}", params["name"]));
            }
            let req: ImageGenerateRequest = match serde_json::from_value(params["arguments"].clone()) {
                Ok(r) => r,
                Err(e) => return error(id, -32602, format!("invalid arguments: {}", e)),
            };
            let outcome = if req.output_path.as_deref().is_some_and(|p| !inside_workspace(p, workdir)) {
                Err("output_path must stay inside the workspace".to_string())
            } else {
                match load() {
                    Ok(m) => match approve_mcp_image(ctx, &m, &req).await {
                        Ok(()) => generate_image_from_manifest(ctx, &m, workdir, &req).await,
                        Err(e) => Err(e),
                    },
                    Err(e) => Err(e),
                }
            };
            match outcome {
                Ok(rec) => json!({
                    "content": [{ "type": "text", "text": format!(
                        "Image generated via {} {} and saved to {} ({} bytes).",
                        rec.provider, rec.model, rec.output_path, rec.bytes
                    ) }]
                }),
                Err(e) => json!({ "isError": true, "content": [{ "type": "text", "text": e }] }),
            }
        }
        other => return error(id, -32601, format!("method not found: {}", other)),
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

/// Native MCP stdio server (`sweat-harness mcp-image`) exposing `generate_image` to text-only CLI
/// agents. The manifest is reloaded per call, so changes made in the Studio apply immediately.
pub async fn run_mcp_image_stdio(
    store: &HarnessStore,
    load: impl Fn() -> Result<HarnessManifest, String>,
    workdir: &Path,
) -> Result<(), String> {
    let mut ctx = RunCtx::detached(store);
    ctx.delegated = std::env::var_os(DELEGATED_ENV).is_some();
    let ctx = &ctx;
    for line in io::stdin().lock().lines() {
        let Ok(raw) = line else { break };
        if raw.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&raw) {
            Err(e) => Some(json!({
                "jsonrpc": "2.0", "id": null,
                "error": { "code": -32700, "message": format!("parse error: {}", e) }
            })),
            Ok(Value::Array(batch)) if !batch.is_empty() => {
                let mut out = Vec::new();
                for msg in &batch {
                    out.extend(handle_rpc(ctx, &load, workdir, msg).await);
                }
                (!out.is_empty()).then_some(Value::Array(out))
            }
            Ok(msg) => handle_rpc(ctx, &load, workdir, &msg).await,
        };
        if let Some(reply) = reply {
            let mut stdout = io::stdout().lock();
            writeln!(stdout, "{}", reply).and_then(|_| stdout.flush()).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

// ---- One-click install into other CLIs ----

fn config_home(var: &str, default: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| Some(real_home()?.join(default)))
}

fn opencode_config() -> Option<PathBuf> {
    let dir = std::env::var_os("OPENCODE_CONFIG_DIR").map(PathBuf::from).or_else(|| {
        config_home("XDG_CONFIG_HOME", ".config").map(|d| d.join("opencode"))
    })?;
    let jsonc = dir.join("opencode.jsonc");
    Some(if jsonc.is_file() { jsonc } else { dir.join("opencode.json") })
}

fn mcp_command() -> Result<Vec<String>, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    Ok(vec![exe.to_string_lossy().into(), "mcp-image".into()])
}

fn json_mcp_config_path(target: &str) -> Option<PathBuf> {
    let home = real_home()?;
    match target {
        "gemini" => Some(home.join(".gemini").join("settings.json")),
        "cursor" => Some(home.join(".cursor").join("mcp.json")),
        "qwen" => Some(home.join(".qwen").join("settings.json")),
        _ => None,
    }
}

pub fn is_installed(target: &str) -> bool {
    let read = |p: Option<PathBuf>| p.and_then(|p| fs::read_to_string(p).ok()).unwrap_or_default();
    match target {
        "codex" => {
            let raw = read(config_home("CODEX_HOME", ".codex").map(|d| d.join("config.toml")));
            raw.lines().any(|l| {
                let l = l.trim();
                l == format!("[mcp_servers.{}]", MCP_NAME) || l == format!("[mcp_servers.\"{}\"]", MCP_NAME)
            })
        }
        "claude" => {
            let file = match std::env::var_os("CLAUDE_CONFIG_DIR").filter(|v| !v.is_empty()) {
                Some(d) => Some(PathBuf::from(d).join(".claude.json")),
                None => real_home().map(|h| h.join(".claude.json")),
            };
            serde_json::from_str::<Value>(&read(file)).is_ok_and(|v| v["mcpServers"][MCP_NAME].is_object())
        }
        "gemini" | "cursor" | "qwen" => {
            serde_json::from_str::<Value>(&read(json_mcp_config_path(target)))
                .is_ok_and(|v| v["mcpServers"][MCP_NAME].is_object())
        }
        _ => serde_json::from_str::<Value>(&read(opencode_config())).is_ok_and(|v| v["mcp"][MCP_NAME].is_object()),
    }
}

/// Where the image tool can be installed, whether it already is, and the manual equivalent.
pub fn mcp_targets() -> Result<Value, String> {
    let cmd = mcp_command()?;
    let quoted = format!("\"{}\" mcp-image", cmd[0]);
    let entry_opencode = json!({ "mcp": { MCP_NAME: { "type": "local", "command": cmd, "enabled": true } } });
    let entry_standard = json!({ "mcpServers": { MCP_NAME: { "command": cmd[0], "args": [&cmd[1]] } } });
    let snippet = |id: &str| match id {
        "codex" => format!("codex mcp add {} -- {}", MCP_NAME, quoted),
        "claude" => format!("claude mcp add --scope user {} -- {}", MCP_NAME, quoted),
        "gemini" | "cursor" | "qwen" => serde_json::to_string_pretty(&entry_standard).unwrap_or_default(),
        _ => serde_json::to_string_pretty(&entry_opencode).unwrap_or_default(),
    };
    let targets = [
        ("codex", "Codex", "codex"),
        ("claude", "Claude Code", "claude"),
        ("opencode", "OpenCode", "opencode"),
        ("gemini", "Gemini CLI", "gemini"),
        ("cursor", "Cursor Agent", "cursor-agent"),
        ("qwen", "Qwen Code", "qwen"),
    ];
    Ok(json!(targets
        .iter()
        .map(|(id, label, bin)| json!({
            "id": id, "label": label, "available": resolve_command(bin).is_some(),
            "installed": is_installed(id), "snippet": snippet(id)
        }))
        .collect::<Vec<_>>()))
}

async fn run_cli(program: &Path, args: &[&str]) -> Result<String, String> {
    let launcher = Launcher::new(program);
    let mut cmd = tokio_command(&launcher.program);
    cmd.args(&launcher.prefix).args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let out = tokio::time::timeout(Duration::from_secs(60), cmd.output())
        .await
        .map_err(|_| "o CLI não respondeu em 60 s".to_string())?
        .map_err(|e| e.to_string())?;
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    if out.status.success() {
        Ok(text.trim().to_string())
    } else {
        Err(text.trim().chars().take(600).collect())
    }
}

/// Registers (or removes) `sweat-mcp-image` using each CLI's own `mcp` command where it has one.
pub async fn mcp_configure(target: &str, install: bool) -> Result<String, String> {
    let cmd = mcp_command()?;
    if target == "opencode" {
        return configure_opencode(&opencode_config().ok_or("pasta do OpenCode não encontrada")?, &cmd, install);
    }
    if matches!(target, "gemini" | "cursor" | "qwen") {
        let path = json_mcp_config_path(target).ok_or_else(|| format!("pasta de configuração de '{}' não encontrada", target))?;
        return configure_json_mcp_servers(&path, &cmd, install);
    }
    if !matches!(target, "codex" | "claude") {
        return Err(format!("destino '{}' desconhecido", target));
    }
    let program = resolve_command(target).ok_or_else(|| format!("{} não está instalado", target))?;
    let scope: &[&str] = if target == "claude" { &["--scope", "user"] } else { &[] };
    let removal = [&["mcp", "remove"], scope, &[MCP_NAME]].concat();
    if !install {
        return run_cli(&program, &removal).await;
    }
    if is_installed(target) {
        // `claude mcp add` refuses to replace an entry, e.g. one pointing at an older install path.
        run_cli(&program, &removal).await?;
    }
    let add = [&["mcp", "add"], scope, &[MCP_NAME, "--", &cmd[0], &cmd[1]]].concat();
    let out = run_cli(&program, &add).await?;
    if target == "codex" {
        raise_codex_timeout()?;
    }
    if !is_installed(target) {
        return Err(format!("o CLI respondeu mas a entrada não apareceu na configuração: {}", out));
    }
    Ok(out)
}

/// Codex gives up on an MCP tool after 60 s, which is less than an agent needs to draw or to code.
fn raise_codex_timeout() -> Result<(), String> {
    let path = config_home("CODEX_HOME", ".codex").ok_or("pasta do Codex não encontrada")?.join("config.toml");
    let raw = fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let header = format!("[mcp_servers.{}]", MCP_NAME);
    if !raw.contains(&header) {
        return Ok(());
    }
    atomic_write(&path, raw.replacen(&header, &format!("{}\ntool_timeout_sec = 1800", header), 1).as_bytes())
}

fn configure_opencode(path: &Path, cmd: &[String], install: bool) -> Result<String, String> {
    let raw = fs::read_to_string(path).unwrap_or_default();
    let mut cfg: Value = if raw.trim().is_empty() {
        json!({ "$schema": "https://opencode.ai/config.json" })
    } else {
        serde_json::from_str(&raw).map_err(|_| {
            format!("{} tem comentários ou erros; adicione o trecho manualmente para não perder nada", path.display())
        })?
    };
    let root = cfg.as_object_mut().ok_or("configuração do OpenCode inválida")?;
    let mcp = root.entry("mcp").or_insert_with(|| json!({}));
    let mcp = mcp.as_object_mut().ok_or("campo mcp do OpenCode inválido")?;
    if install {
        mcp.insert(MCP_NAME.into(), json!({ "type": "local", "command": cmd, "enabled": true }));
    } else {
        mcp.remove(MCP_NAME);
    }
    if !raw.is_empty() {
        fs::copy(path, path.with_extension("json.sweat-bak")).map_err(|e| e.to_string())?;
    }
    atomic_write(path, serde_json::to_string_pretty(&cfg).map_err(|e| e.to_string())?.as_bytes())?;
    Ok(format!("{} atualizado", path.display()))
}

/// Merges `mcpServers.sweat-image` into standard JSON MCP configs (Gemini CLI, Cursor, Qwen Code).
fn configure_json_mcp_servers(path: &Path, cmd: &[String], install: bool) -> Result<String, String> {
    let raw = fs::read_to_string(path).unwrap_or_default();
    let mut cfg: Value = if raw.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(&raw).map_err(|_| {
            format!("{} tem comentários ou JSON inválido; adicione o trecho manualmente para não perder nada", path.display())
        })?
    };
    let root = cfg.as_object_mut().ok_or("arquivo de configuração inválido")?;
    let servers = root.entry("mcpServers").or_insert_with(|| json!({}));
    let servers = servers.as_object_mut().ok_or("campo mcpServers inválido")?;
    if install {
        let exe = cmd.first().cloned().unwrap_or_default();
        let args: Vec<String> = cmd.iter().skip(1).cloned().collect();
        servers.insert(MCP_NAME.into(), json!({ "command": exe, "args": args }));
    } else {
        servers.remove(MCP_NAME);
    }
    if !raw.is_empty() {
        let _ = fs::copy(path, path.with_extension("json.sweat-bak"));
    }
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    atomic_write(path, serde_json::to_string_pretty(&cfg).map_err(|e| e.to_string())?.as_bytes())?;
    Ok(format!("{} atualizado", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nfake";

    fn b64(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    type Log = Arc<Mutex<Vec<(String, String)>>>;

    /// Answers each request with the first route whose key is contained in the request line.
    async fn mock(routes: Vec<(&'static str, Vec<u8>)>) -> (String, Log) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let log: Log = Default::default();
        let (l, b) = (log.clone(), base.clone());
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = s.read(&mut chunk).await.unwrap_or(0);
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).to_string();
                    let Some(end) = text.find("\r\n\r\n") else {
                        if n == 0 { break } else { continue }
                    };
                    let len = text
                        .lines()
                        .find_map(|x| x.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap()))
                        .unwrap_or(0);
                    if n == 0 || buf.len() >= end + 4 + len {
                        break;
                    }
                }
                let text = String::from_utf8_lossy(&buf).to_string();
                let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
                l.lock().unwrap().push((head.to_string(), body.to_string()));
                let first = head.lines().next().unwrap_or("");
                let (status, out) = match routes.iter().find(|(k, _)| first.contains(k)) {
                    Some((_, out)) => (200, String::from_utf8(out.clone()).map(|t| t.replace("BASE", &b).into_bytes()).unwrap_or(out.clone())),
                    None => (400, br#"{"error":{"message":"API key not valid"}}"#.to_vec()),
                };
                let head = format!("HTTP/1.1 {} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", status, out.len());
                let _ = s.write_all(head.as_bytes()).await;
                let _ = s.write_all(&out).await;
            }
        });
        (base, log)
    }

    struct Case {
        dir: PathBuf,
        store: HarnessStore,
        manifest: HarnessManifest,
    }

    fn case(cfg: ImageWorkerConfig) -> Case {
        let dir = std::env::temp_dir().join(new_id("sweat_img_test"));
        let store = HarnessStore::open(dir.join("store")).unwrap();
        let mut manifest = HarnessManifest::default();
        manifest.image_workers.workers.insert("w".into(), cfg);
        Case { dir, store, manifest }
    }

    impl Case {
        async fn run(&self, aspect: &str) -> Result<GeneratedImageRecord, String> {
            let req = ImageGenerateRequest {
                prompt: "um \"gato\"".into(),
                aspect_ratio: aspect.into(),
                output_path: None,
                worker: None,
            };
            generate_image_from_manifest(&RunCtx::detached(&self.store), &self.manifest, &self.dir, &req).await
        }
    }

    fn api(provider: &str, model: &str, base: &str) -> ImageWorkerConfig {
        ImageWorkerConfig {
            provider: provider.into(),
            model: model.into(),
            // Raw-looking keys resolve to themselves, which keeps the vault out of these tests.
            api_key_env: "sk-test-123".into(),
            base_url: Some(base.into()),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn gemini_uses_generate_content_and_predict() {
        let content = json!({"candidates":[{"content":{"parts":[{"text":"ok"},{"inlineData":{"data": b64(PNG)}}]}}]});
        let predict = json!({"predictions":[{"bytesBase64Encoded": b64(PNG)}]});
        let (base, log) = mock(vec![
            (":generateContent", content.to_string().into_bytes()),
            (":predict", predict.to_string().into_bytes()),
        ])
        .await;
        for model in ["gemini-2.5-flash-image", "imagen-4.0-generate-001"] {
            let rec = case(api("gemini", model, &base)).run("16:9").await.unwrap();
            assert_eq!(fs::read(&rec.output_path).unwrap(), PNG);
        }
        let log = log.lock().unwrap();
        assert!(log[0].0.contains("/models/gemini-2.5-flash-image:generateContent"));
        assert!(log[0].0.to_lowercase().contains("x-goog-api-key: sk-test-123"));
        assert!(!log[0].0.lines().next().unwrap().contains("sk-test"));
        assert!(log[0].1.contains("\"aspectRatio\":\"16:9\""));
        assert!(log[1].0.contains("/models/imagen-4.0-generate-001:predict"));
    }

    #[tokio::test]
    async fn openai_parameters_follow_the_model() {
        let (base, log) = mock(vec![(
            "/images/generations",
            json!({"data":[{"b64_json": b64(PNG)}]}).to_string().into_bytes(),
        )])
        .await;
        case(api("openai", "gpt-image-1", &base)).run("16:9").await.unwrap();
        case(api("openai", "dall-e-3", &base)).run("9:16").await.unwrap();
        let log = log.lock().unwrap();
        assert!(log[0].1.contains("1536x1024") && !log[0].1.contains("response_format"));
        assert!(log[1].1.contains("1024x1792") && log[1].1.contains("b64_json"));
    }

    #[tokio::test]
    async fn fal_downloads_and_keeps_the_real_extension() {
        let jpg = vec![0xFF, 0xD8, 0xFF, 0xE0, 1, 2];
        let (base, log) = mock(vec![
            ("/fal-ai/flux/dev", br#"{"images":[{"url":"BASE/file"}]}"#.to_vec()),
            ("/file", jpg.clone()),
        ])
        .await;
        let rec = case(api("fal-ai", "fal-ai/flux/dev", &base)).run("4:3").await.unwrap();
        assert!(rec.output_path.ends_with(".jpg"));
        assert_eq!(fs::read(&rec.output_path).unwrap(), jpg);
        let log = log.lock().unwrap();
        assert!(log[0].0.contains("Key sk-test-123") && log[0].1.contains("landscape_4_3"));
    }

    #[tokio::test]
    async fn local_generators() {
        let (base, log) = mock(vec![
            ("/sdapi/v1/txt2img", json!({"images":[b64(PNG)]}).to_string().into_bytes()),
            ("POST /prompt", br#"{"prompt_id":"p1"}"#.to_vec()),
            ("/history/p1", br#"{"p1":{"outputs":{"9":{"images":[{"filename":"a b.png","subfolder":"","type":"output"}]}}}}"#.to_vec()),
            ("/view?filename=a+b.png", PNG.to_vec()),
        ])
        .await;
        case(api("automatic1111", "", &base)).run("1:1").await.unwrap();
        let c = case(ImageWorkerConfig { workflow_path: Some("wf.json".into()), ..api("comfyui", "", &base) });
        fs::write(c.dir.join("wf.json"), r#"{"1":{"text":"x {prompt}","w":"{width}"}}"#).unwrap();
        c.run("16:9").await.unwrap();
        let log = log.lock().unwrap();
        let sent: Value = serde_json::from_str(&log[1].1).unwrap();
        assert_eq!(sent["prompt"]["1"], json!({ "text": "x um \"gato\"", "w": 1344 }));
    }

    #[tokio::test]
    async fn provider_errors_are_readable_and_keyless() {
        let (base, _) = mock(vec![]).await;
        let err = case(api("gemini", "", &base)).run("1:1").await.unwrap_err();
        assert!(err.contains("HTTP 400") && err.contains("API key not valid"), "{}", err);
        assert!(!err.contains("sk-test"));
        assert!(case(api("gemini", "", &base)).run("0:1").await.is_err());
    }

    #[test]
    fn finds_the_picture_an_agent_created() {
        let dir = std::env::temp_dir().join(new_id("sweat agent"));
        fs::create_dir_all(dir.join("a/b")).unwrap();
        let since = SystemTime::now() - Duration::from_secs(2);
        let pic = dir.join("a/b/Gato 1.JPG");
        fs::write(&pic, PNG).unwrap();
        fs::write(dir.join("notas.txt"), "x").unwrap();
        assert_eq!(newest_image(&dir, since, 3).as_deref(), Some(pic.as_path()));
        assert_eq!(newest_image(&dir, since, 1), None);
        for text in [format!("Pronto: `{}`.", pic.display()), format!("ação ![x](file:///{})", pic.display().to_string().trim_start_matches('/'))] {
            assert_eq!(mentioned_image(&text, since).map(|p| fs::read(p).unwrap()).as_deref(), Some(PNG), "{text}");
        }
        // A picture that already existed is not the answer.
        assert_eq!(mentioned_image(&pic.display().to_string(), SystemTime::now() + Duration::from_secs(60)), None);
        let _ = fs::remove_dir_all(dir);
    }

    fn approving_ctx(store: &HarnessStore) -> RunCtx {
        let mut ctx = RunCtx::detached(store);
        let (id, cancel) = ctx.manager.start("chat", None, Some("s1".into()), "p").unwrap();
        ctx.run_id = id;
        ctx.cancel = cancel;
        ctx.session_id = Some("s1".into());
        ctx.approver = Approver::Ui;
        ctx
    }

    async fn next_image_approval(ctx: &RunCtx) -> (String, Value) {
        loop {
            for run in ctx.manager.list() {
                if let Some(a) = run["approvals"].as_array().and_then(|v| v.first()) {
                    return (a["approval_id"].as_str().unwrap().to_string(), a.clone());
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn image_generation_asks_permission_and_honours_once_always_and_deny() {
        let c = case(api("gemini", "", "http://127.0.0.1:1"));
        let req = ImageGenerateRequest { prompt: "um gato".into(), aspect_ratio: "16:9".into(), output_path: None, worker: None };
        let ctx = approving_ctx(&c.store);

        // 1. Ask policy: the card shows provider, ratio and prompt and waits for a decision.
        let ask = {
            let (ctx, manifest, req) = (ctx.clone(), c.manifest.clone(), req.clone());
            tokio::spawn(async move { approve_image_generation(&ctx, &manifest, "w", &req).await })
        };
        let (id, card) = next_image_approval(&ctx).await;
        assert_eq!(card["action"], "generate_image");
        assert_eq!(card["resource"], "w");
        assert!(card["detail"].as_str().unwrap().contains("Proporção: 16:9"));
        assert!(card["detail"].as_str().unwrap().contains("um gato"));
        ctx.manager.decide(&id, Decision::AllowOnce, None).unwrap();
        assert!(ask.await.unwrap().is_ok());

        // 2. Deny blocks the generation.
        let deny = {
            let (ctx, manifest, req) = (ctx.clone(), c.manifest.clone(), req.clone());
            tokio::spawn(async move { approve_image_generation(&ctx, &manifest, "w", &req).await })
        };
        let (id, _) = next_image_approval(&ctx).await;
        ctx.manager.decide(&id, Decision::Deny, None).unwrap();
        let err = deny.await.unwrap().unwrap_err();
        assert!(err.contains("negou"), "{err}");

        // 3. Allow always saves the rule, so the next call does not ask again.
        let always = {
            let (ctx, manifest, req) = (ctx.clone(), c.manifest.clone(), req.clone());
            tokio::spawn(async move { approve_image_generation(&ctx, &manifest, "w", &req).await })
        };
        let (id, _) = next_image_approval(&ctx).await;
        ctx.manager.decide(&id, Decision::AllowAlways, Some("w".into())).unwrap();
        assert!(always.await.unwrap().is_ok());
        let saved = c.store.load_approvals();
        assert_eq!((saved[0].action.as_str(), saved[0].resource.as_str(), saved[0].effect.as_str()), ("generate_image", "w", "allow"));
        approve_image_generation(&ctx, &c.manifest, "w", &req).await.unwrap();
        assert!(ctx.manager.list()[0]["approvals"].as_array().unwrap().is_empty());

        // 4. The user asking directly (gallery, /image) and Turbo never prompt.
        let mut direct = ctx.clone();
        direct.user_asked_image = true;
        approve_image_generation(&direct, &c.manifest, "w", &req).await.unwrap();
        let mut turbo = ctx.clone();
        turbo.turbo = true;
        approve_image_generation(&turbo, &c.manifest, "w", &req).await.unwrap();

        // 5. An explicit deny rule still wins.
        let mut blocked = c.manifest.clone();
        blocked.permissions.rules.push(crate::config::PermissionRuleConfig { action: "generate_image".into(), resource: "*".into(), effect: "deny".into() });
        let err = approve_image_generation(&direct, &blocked, "w", &req).await.unwrap_err();
        assert!(err.contains("bloqueia"), "{err}");
        let _ = fs::remove_dir_all(&c.dir);
    }

    #[tokio::test]
    async fn mcp_image_asks_the_studio_through_http_when_available() {
        let c = case(api("gemini", "", "http://127.0.0.1:1"));
        let req = ImageGenerateRequest { prompt: "um gato".into(), aspect_ratio: "1:1".into(), output_path: None, worker: None };
        let ctx = RunCtx::detached(&c.store);

        // Without a reachable Studio, an "ask" policy refuses with a helpful message instead of generating.
        std::env::remove_var("SWEAT_HARNESS_URL");
        let err = approve_mcp_image(&ctx, &c.manifest, &req).await.unwrap_err();
        assert!(err.contains("precisa da sua permissão"), "{err}");

        // With the Studio URL, the decision comes from POST /api/approval/request.
        for (decision, expected) in [("once", true), ("deny", false)] {
            let (base, log) = mock(vec![("/api/approval/request", format!("{{\"ok\":true,\"decision\":\"{decision}\"}}").into_bytes())]).await;
            std::env::set_var("SWEAT_HARNESS_URL", &base);
            let res = approve_mcp_image(&ctx, &c.manifest, &req).await;
            assert_eq!(res.is_ok(), expected, "{decision}: {:?}", res);
            let sent: Value = serde_json::from_str(&log.lock().unwrap()[0].1).unwrap();
            assert_eq!(sent["action"], "generate_image");
            assert_eq!(sent["resource"], "w");
            assert!(sent["detail"].as_str().unwrap().contains("um gato"));
        }
        std::env::remove_var("SWEAT_HARNESS_URL");

        // An "allow" rule saved by a previous "Permitir sempre" skips the Studio entirely.
        c.store.add_approval("generate_image", "w", "allow").unwrap();
        assert!(approve_mcp_image(&ctx, &c.manifest, &req).await.is_ok());
        let _ = fs::remove_dir_all(&c.dir);
    }

    #[tokio::test]
    async fn json_rpc_contract() {
        let c = case(api("openai", "gpt-image-1", "http://127.0.0.1:1"));
        let load = || Ok(c.manifest.clone());
        let call = |v: Value| {
            let (ctx, dir, load) = (RunCtx::detached(&c.store), &c.dir, &load);
            async move { handle_rpc(&ctx, load, dir, &v).await }
        };
        let init = call(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}})).await.unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
        assert!(call(json!({"jsonrpc":"2.0","method":"notifications/initialized"})).await.is_none());
        assert_eq!(call(json!({"id":"a","method":"ping"})).await.unwrap()["id"], "a");
        assert_eq!(call(json!({"id":2,"method":"nope"})).await.unwrap()["error"]["code"], -32601);
        let bad = json!({"id":3,"method":"tools/call","params":{"name":"generate_image","arguments":{}}});
        assert_eq!(call(bad).await.unwrap()["error"]["code"], -32602);
        let escape = json!({"id":4,"method":"tools/call","params":{"name":"generate_image","arguments":{"prompt":"x","output_path":"../a.png"}}});
        assert_eq!(call(escape).await.unwrap()["result"]["isError"], true);
    }

    #[test]
    fn opencode_config_is_merged_not_replaced() {
        let dir = std::env::temp_dir().join(new_id("sweat_oc"));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("opencode.json");
        fs::write(&path, r#"{"model":"x","mcp":{"other":{"type":"local"}}}"#).unwrap();
        let read = || serde_json::from_str::<Value>(&fs::read_to_string(&path).unwrap()).unwrap();
        configure_opencode(&path, &["exe".into(), "mcp-image".into()], true).unwrap();
        assert_eq!(read()["model"], "x");
        assert!(read()["mcp"]["other"].is_object());
        assert_eq!(read()["mcp"][MCP_NAME]["command"][1], "mcp-image");
        configure_opencode(&path, &[], false).unwrap();
        assert!(read()["mcp"][MCP_NAME].is_null() && read()["mcp"]["other"].is_object());
        fs::write(&path, "{ // nota\n}").unwrap();
        assert!(configure_opencode(&path, &[], true).is_err());
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn xai_openrouter_and_stability_image_providers_work() {
        let data_uri = format!("data:image/png;base64,{}", b64(PNG));
        let (base, log) = mock(vec![
            ("/images/generations", json!({"data":[{"b64_json": b64(PNG)}]}).to_string().into_bytes()),
            ("/chat/completions", json!({"choices":[{"message":{"images":[{"image_url":{"url": data_uri}}]}}]}).to_string().into_bytes()),
            ("/v2beta/stable-image/generate/core", json!({"image": b64(PNG)}).to_string().into_bytes()),
        ])
        .await;
        for (prov, model) in [("xai", "grok-2-image-1212"), ("openrouter", "google/gemini-2.5-flash-image"), ("stability", "core")] {
            let rec = case(api(prov, model, &base)).run("16:9").await.unwrap();
            assert_eq!(fs::read(&rec.output_path).unwrap(), PNG, "provider {prov}");
        }
        let log = log.lock().unwrap();
        assert_eq!(log.len(), 3);
        assert!(log[1].1.contains("\"modalities\":[\"image\",\"text\"]"));
        assert!(log[2].0.contains("/v2beta/stable-image/generate/core"));
    }

    #[test]
    fn json_mcp_servers_config_and_relative_agent_image_paths_work() {
        let dir = std::env::temp_dir().join(new_id("sweat_mcp_std"));
        fs::create_dir_all(dir.join("nanobanana-output")).unwrap();
        let cfg_path = dir.join("settings.json");
        fs::write(&cfg_path, r#"{"theme":"dark","mcpServers":{"existing":{"command":"x"}}}"#).unwrap();
        configure_json_mcp_servers(&cfg_path, &["sweat-harness".into(), "mcp-image".into()], true).unwrap();
        let v: Value = serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
        assert_eq!(v["theme"], "dark");
        assert!(v["mcpServers"]["existing"].is_object());
        assert_eq!(v["mcpServers"][MCP_NAME]["command"], "sweat-harness");
        configure_json_mcp_servers(&cfg_path, &[], false).unwrap();
        let v2: Value = serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
        assert!(v2["mcpServers"][MCP_NAME].is_null() && v2["mcpServers"]["existing"].is_object());

        let since = SystemTime::now() - Duration::from_secs(2);
        let rel_pic = dir.join("nanobanana-output/hero.png");
        fs::write(&rel_pic, PNG).unwrap();
        assert_eq!(
            mentioned_relative_image("Generated `./nanobanana-output/hero.png` successfully.", &dir, since).as_deref(),
            Some(rel_pic.as_path())
        );
        for cli in ["agy", "codex", "hermes", "gemini", "grok", "cursor", "opencode", "qwen"] {
            assert!(!agent_image_dirs(cli).is_empty(), "missing image dir for {cli}");
        }
        let _ = fs::remove_dir_all(dir);
    }
}
