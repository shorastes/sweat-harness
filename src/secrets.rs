//! Local API key vault (`~/.sweat/harness/secrets.json`).
//!
//! `sweat.yaml` only ever stores the *name* of a key (`api_key_env`). Values live here, outside the
//! project tree, with the process environment as fallback. The file is plain JSON protected by the
//! user profile's file permissions (0600 on Unix), not encrypted.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use crate::config::{harness_data_dir, HarnessManifest};
use crate::proc::atomic_write;
use crate::store::now_epoch_ms;

static VAULT_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredSecret {
    value: String,
    #[serde(default)]
    updated_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct VaultFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    secrets: BTreeMap<String, StoredSecret>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SecretInfo {
    pub name: String,
    pub masked: String,
    /// "vault" | "env" | "missing"
    pub source: String,
    pub updated_at_ms: u64,
    pub used_by: Vec<String>,
}

pub fn vault_path() -> PathBuf {
    harness_data_dir().join("secrets.json")
}

fn read_vault() -> Result<VaultFile, String> {
    let path = vault_path();
    match std::fs::read_to_string(&path) {
        Ok(raw) => serde_json::from_str(&raw)
            .map_err(|e| format!("corrupt vault {}: {}", path.display(), e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(VaultFile::default()),
        Err(e) => Err(format!("cannot read vault {}: {}", path.display(), e)),
    }
}

fn write_vault(vault: &VaultFile) -> Result<(), String> {
    let path = vault_path();
    let body = serde_json::to_string_pretty(vault).map_err(|e| e.to_string())?;
    atomic_write(&path, body.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("cannot restrict vault permissions: {}", e))?;
    }
    Ok(())
}

/// Environment-variable style identifier (`OPENAI_API_KEY`).
pub fn is_valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    name.len() <= 64
        && chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Detects a key pasted where a key *name* was expected (`sk-...`, `AIza...`, long tokens).
pub fn looks_like_raw_key(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() {
        return false;
    }
    if !is_valid_name(t) {
        return true;
    }
    t.starts_with("AIza")
        || t.starts_with("gsk_")
        || t.starts_with("sk_")
        || t.starts_with("hf_")
        || (t.len() >= 32 && t.chars().any(|c| c.is_ascii_lowercase()))
}

pub fn mask(value: &str) -> String {
    let chars: Vec<char> = value.trim().chars().collect();
    if chars.len() < 12 {
        return "••••••".into();
    }
    let head: String = chars[..3].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{}...{}", head, tail)
}

pub fn set(name: &str, value: &str) -> Result<(), String> {
    let name = name.trim();
    if !is_valid_name(name) {
        return Err("nome inválido: use letras, números e _ (ex.: OPENAI_API_KEY)".into());
    }
    let value = value.trim();
    if value.is_empty() {
        return Err("a chave não pode ser vazia".into());
    }
    if value.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("a chave contém espaços ou quebras de linha".into());
    }
    let _guard = VAULT_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut vault = read_vault()?;
    vault.version = 1;
    vault.secrets.insert(
        name.to_string(),
        StoredSecret {
            value: value.to_string(),
            updated_at_ms: now_epoch_ms(),
        },
    );
    write_vault(&vault)
}

pub fn remove(name: &str) -> Result<bool, String> {
    let _guard = VAULT_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut vault = read_vault()?;
    let existed = vault.secrets.remove(name.trim()).is_some();
    if existed {
        write_vault(&vault)?;
    }
    Ok(existed)
}

/// Vault first, then the process environment. A raw key left in `api_key_env` by older versions
/// still works so upgrading never breaks a setup; the UI offers to move it into the vault.
pub fn resolve(name: &str) -> Option<String> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    if let Ok(vault) = read_vault() {
        if let Some(s) = vault.secrets.get(name) {
            return Some(s.value.clone());
        }
    }
    if is_valid_name(name) {
        if let Ok(v) = std::env::var(name) {
            if !v.trim().is_empty() {
                return Some(v.trim().to_string());
            }
        }
    }
    looks_like_raw_key(name).then(|| name.to_string())
}

/// Like [`resolve`], but reports *which* key is missing instead of silently going unauthenticated.
pub fn require(name: &str) -> Result<String, String> {
    if name.trim().is_empty() {
        return Err("nenhuma chave vinculada: escolha uma chave do Cofre para este provedor".into());
    }
    resolve(name).ok_or_else(|| {
        format!(
            "chave {} não encontrada: salve-a em Configurações > Chaves",
            name
        )
    })
}

/// Expands `{secret:NAME}` inside worker `env` values.
pub fn expand_refs(value: &str) -> Result<String, String> {
    let mut out = String::new();
    let mut rest = value;
    while let Some(start) = rest.find("{secret:") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 8..];
        let end = after
            .find('}')
            .ok_or_else(|| "referência {secret:...} sem fechamento".to_string())?;
        out.push_str(&require(&after[..end])?);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

fn references(manifest: &HarnessManifest) -> BTreeMap<String, Vec<String>> {
    let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut add = |name: &str, user: String| {
        if !name.trim().is_empty() {
            map.entry(name.trim().to_string()).or_default().push(user);
        }
    };
    for (id, r) in &manifest.routers {
        add(&r.api_key_env, format!("router:{}", id));
    }
    for (id, w) in &manifest.workers {
        if let Some(k) = &w.api_key_env {
            add(k, format!("worker:{}", id));
        }
        for v in w.env.values() {
            for part in v.split("{secret:").skip(1) {
                if let Some(end) = part.find('}') {
                    add(&part[..end], format!("worker:{}", id));
                }
            }
        }
    }
    for (id, w) in &manifest.image_workers.workers {
        add(&w.api_key_env, format!("image:{}", id));
    }
    map
}

/// Vault entries plus every key name referenced by the manifest, so missing ones are visible.
pub fn list(manifest: &HarnessManifest) -> Result<Vec<SecretInfo>, String> {
    let vault = read_vault()?;
    let refs = references(manifest);
    let mut names: Vec<String> = vault.secrets.keys().cloned().collect();
    names.extend(
        refs.keys()
            .filter(|n| !looks_like_raw_key(n) && !vault.secrets.contains_key(*n))
            .cloned(),
    );
    names.sort();
    Ok(names
        .into_iter()
        .map(|name| {
            let used_by = refs.get(&name).cloned().unwrap_or_default();
            if let Some(s) = vault.secrets.get(&name) {
                SecretInfo {
                    masked: mask(&s.value),
                    source: "vault".into(),
                    updated_at_ms: s.updated_at_ms,
                    used_by,
                    name,
                }
            } else {
                let env = std::env::var(&name).ok().filter(|v| !v.trim().is_empty());
                SecretInfo {
                    masked: env.as_deref().map(mask).unwrap_or_default(),
                    source: if env.is_some() { "env" } else { "missing" }.into(),
                    updated_at_ms: 0,
                    used_by,
                    name,
                }
            }
        })
        .collect())
}

/// Places in the manifest where a raw key was pasted instead of a name.
pub fn raw_key_locations(manifest: &HarnessManifest) -> Vec<String> {
    references(manifest)
        .into_iter()
        .filter(|(n, _)| looks_like_raw_key(n))
        .flat_map(|(_, users)| users)
        .collect()
}

/// Which metadata endpoint can validate a key without spending inference quota.
fn guess_provider(name: &str, value: &str, manifest: &HarnessManifest) -> (String, Option<String>) {
    for r in manifest.routers.values() {
        if r.api_key_env == name {
            return ("router".into(), Some(r.base_url.clone()));
        }
    }
    for w in manifest.image_workers.workers.values() {
        if w.api_key_env == name {
            return (w.provider.to_ascii_lowercase(), w.base_url.clone());
        }
    }
    let upper = name.to_ascii_uppercase();
    let id = if value.starts_with("sk-ant") || upper.contains("ANTHROPIC") {
        "anthropic"
    } else if value.starts_with("sk-or-") || upper.contains("OPENROUTER") {
        "openrouter"
    } else if value.starts_with("AIza") || upper.contains("GEMINI") || upper.contains("GOOGLE") {
        "gemini"
    } else if upper.starts_with("FAL") {
        "fal-ai"
    } else if value.starts_with("gsk_") || upper.contains("GROQ") {
        "groq"
    } else if upper.contains("DEEPSEEK") {
        "deepseek"
    } else if upper.contains("OPENAI") {
        "openai"
    } else {
        "unknown"
    };
    (id.into(), None)
}

/// Validates a key against a metadata endpoint. Never consumes inference tokens.
pub async fn test(name: &str, manifest: &HarnessManifest) -> Value {
    let value = match require(name) {
        Ok(v) => v,
        Err(e) => return json!({ "valid": false, "conclusive": true, "message": e }),
    };
    let (provider, base) = guess_provider(name, &value, manifest);
    let client = match crate::providers::build_http_client() {
        Ok(c) => c,
        Err(e) => return json!({ "valid": false, "conclusive": false, "message": e }),
    };
    let base_or = |default: &str| {
        base.clone()
            .unwrap_or_else(|| default.to_string())
            .trim_end_matches('/')
            .to_string()
    };
    let bearer = |url: String| client.get(url).bearer_auth(&value);
    let req = match provider.as_str() {
        "gemini" | "google" => client
            .get(format!(
                "{}/models?pageSize=1",
                base_or("https://generativelanguage.googleapis.com/v1beta")
            ))
            .header("x-goog-api-key", &value),
        "anthropic" => client
            .get("https://api.anthropic.com/v1/models?limit=1")
            .header("x-api-key", &value)
            .header("anthropic-version", "2023-06-01"),
        "openrouter" => bearer("https://openrouter.ai/api/v1/key".into()),
        "groq" => bearer("https://api.groq.com/openai/v1/models".into()),
        "deepseek" => bearer("https://api.deepseek.com/models".into()),
        "openai" => bearer(format!("{}/models", base_or("https://api.openai.com/v1"))),
        // A status lookup for a request that does not exist: 401 means a bad key, 404/422 a good one.
        "fal-ai" | "fal" => client
            .get("https://queue.fal.run/fal-ai/flux/requests/00000000-0000-0000-0000-000000000000/status")
            .header("Authorization", format!("Key {}", value)),
        "router" => {
            let b = base.clone().unwrap_or_default();
            if b.contains("openrouter.ai") {
                bearer("https://openrouter.ai/api/v1/key".into())
            } else if b.contains("anthropic.com") {
                client
                    .get("https://api.anthropic.com/v1/models?limit=1")
                    .header("x-api-key", &value)
                    .header("anthropic-version", "2023-06-01")
            } else {
                bearer(crate::providers::models_url(&b))
            }
        }
        _ => {
            return json!({
                "valid": true, "conclusive": false, "provider": provider,
                "message": "Chave salva, mas não sei a qual provedor ela pertence. Vincule-a a um router para testar."
            })
        }
    };
    let host = |p: &str| if p == "router" { base.clone().unwrap_or_default() } else { p.to_string() };
    match req.timeout(Duration::from_secs(12)).send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            let is_fal = provider.starts_with("fal");
            let rejected = matches!(status, 401 | 403) || body.contains("API_KEY_INVALID");
            let valid = (200..300).contains(&status) || (is_fal && matches!(status, 404 | 422));
            let message = if valid {
                format!("Chave aceita por {}", host(&provider))
            } else if rejected {
                format!("Chave recusada por {} (HTTP {})", host(&provider), status)
            } else {
                format!("Teste inconclusivo: {} respondeu HTTP {}", host(&provider), status)
            };
            json!({ "valid": valid, "conclusive": valid || rejected, "provider": provider,
                    "http_status": status, "message": message })
        }
        Err(e) => json!({
            "valid": false, "conclusive": false, "provider": provider,
            "message": format!("Sem conexão com {}: {}", host(&provider), e.without_url())
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_without_leaking_short_values() {
        assert_eq!(mask("sk-abcdefghijkl9a2f"), "sk-...9a2f");
        assert_eq!(mask("short"), "••••••");
    }

    #[test]
    fn tells_key_names_from_raw_keys() {
        assert!(!looks_like_raw_key("OPENAI_API_KEY"));
        assert!(!looks_like_raw_key(""));
        assert!(looks_like_raw_key("sk-proj-abc"));
        assert!(looks_like_raw_key("AIzaSyA1234567890"));
        assert!(looks_like_raw_key("arena_live_abcdefghijklmnopqrstuvwxyz0123456789"));
    }

    #[test]
    fn vault_round_trip_and_env_refs() {
        let _home = crate::config::test_home();
        set("SWEAT_TEST_KEY", "sk-test-1234567890").unwrap();
        assert_eq!(resolve("SWEAT_TEST_KEY").as_deref(), Some("sk-test-1234567890"));
        assert_eq!(
            expand_refs("Bearer {secret:SWEAT_TEST_KEY}!").unwrap(),
            "Bearer sk-test-1234567890!"
        );
        let listed = list(&HarnessManifest::default()).unwrap();
        assert_eq!(listed[0].masked, "sk-...7890");
        assert!(set("bad name", "x").is_err());
        assert!(set("OK_NAME", "a b").is_err());
        assert!(remove("SWEAT_TEST_KEY").unwrap());
        assert!(resolve("SWEAT_TEST_KEY").is_none());
        assert!(expand_refs("{secret:SWEAT_TEST_KEY}").is_err());
    }
}
