//! Local API key vault (`~/.sweat/harness/secrets.json`).
//!
//! `sweat.yaml` only ever stores the *name* of a key (`api_key_env`). Values live here, outside the
//! project tree, with the process environment as fallback.
//!
//! Protection is optional and chosen by the user:
//! - no password: the file is plain JSON (version 1), protected only by the user profile's file
//!   permissions;
//! - with a password: the values are sealed with AES-256-GCM under a key derived with
//!   PBKDF2-HMAC-SHA256 (600k iterations, random 16-byte salt). `env` names stay readable so the UI can list
//!   entries while locked; values only decrypt once `unlock` succeeds in this process.
//!
//! The salt and the iteration count are stored in the file, so the format can be upgraded later
//! without losing data. Losing the password means losing the keys: there is no recovery.

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use crate::config::{harness_data_dir, HarnessManifest};
use crate::proc::atomic_write;
use crate::store::now_epoch_ms;

static VAULT_LOCK: Mutex<()> = Mutex::new(());
static UNLOCKED: Mutex<Option<Unlocked>> = Mutex::new(None);

const PLAIN_VERSION: u32 = 1;
const ENCRYPTED_VERSION: u32 = 2;
const KDF: &str = "pbkdf2-hmac-sha256";
const DEFAULT_ITERATIONS: u32 = 600_000;
const MIN_PASSWORD_LEN: usize = 4;
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 12;
/// Bounds a hand-edited file: PBKDF2 cost is linear in the iteration count.
const MIN_ITERATIONS: u32 = 10_000;
const MAX_ITERATIONS: u32 = 10_000_000;

/// The key material of an unlocked vault, kept only in memory for this process.
struct Unlocked {
    path: PathBuf,
    key: [u8; 32],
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

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OuterSecret {
    /// Vault name, readable without the password so the list still works when locked.
    #[serde(default)]
    env: String,
    /// Sealed value ("nonce.value", base64url) when the vault has a password, else the key itself.
    #[serde(default, alias = "value")]
    value: String,
    #[serde(default)]
    updated_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct KdfParams {
    #[serde(default = "default_kdf")]
    algorithm: String,
    #[serde(default = "default_iterations")]
    iterations: u32,
    #[serde(default)]
    salt: String,
}

fn default_kdf() -> String { KDF.into() }
fn default_iterations() -> u32 { DEFAULT_ITERATIONS }

/// On-disk shape. `secrets` is plain values for version 1 and sealed values for version 2.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct VaultFile {
    #[serde(default)]
    version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    encrypted: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kdf: Option<KdfParams>,
    #[serde(default)]
    secrets: BTreeMap<String, OuterSecret>,
}

pub fn vault_path() -> PathBuf {
    harness_data_dir().join("secrets.json")
}

fn same_file(a: &std::path::Path, b: &std::path::Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

fn forget_if_elsewhere(path: &std::path::Path) {
    let mut unlocked = UNLOCKED.lock().unwrap_or_else(|p| p.into_inner());
    if unlocked.as_ref().is_some_and(|u| !same_file(&u.path, path)) {
        *unlocked = None;
    }
}

fn read_vault_from(path: &std::path::Path) -> Result<VaultFile, String> {
    forget_if_elsewhere(path);
    match std::fs::read_to_string(path) {
        Ok(raw) => {
            let mut vault: VaultFile = serde_json::from_str(&raw)
                .map_err(|e| format!("corrupt vault {}: {}", path.display(), e))?;
            for (name, entry) in vault.secrets.iter_mut() {
                if entry.env.is_empty() {
                    entry.env = name.clone();
                }
            }
            Ok(vault)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(VaultFile::default()),
        Err(e) => Err(format!("cannot read vault {}: {}", path.display(), e)),
    }
}

fn read_vault() -> Result<VaultFile, String> {
    read_vault_from(&vault_path())
}

fn write_vault_to(path: &std::path::Path, vault: &VaultFile) -> Result<(), String> {
    let body = serde_json::to_string_pretty(vault).map_err(|e| e.to_string())?;
    atomic_write(path, body.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("cannot restrict vault permissions: {}", e))?;
    }
    Ok(())
}

fn write_vault(vault: &VaultFile) -> Result<(), String> {
    write_vault_to(&vault_path(), vault)
}

/// Iteration count used when sealing a vault (lowered in tests, always the default otherwise).
fn test_iterations() -> u32 {
    #[cfg(test)]
    {
        match TEST_ITERATIONS.load(std::sync::atomic::Ordering::Relaxed) {
            0 => DEFAULT_ITERATIONS,
            n => n,
        }
    }
    #[cfg(not(test))]
    {
        DEFAULT_ITERATIONS
    }
}

fn seal_enabled(vault: &VaultFile) -> bool {
    vault.encrypted == Some(true) || vault.kdf.is_some()
}

fn b64() -> base64::engine::GeneralPurpose {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
}

fn random_bytes<const N: usize>() -> Result<[u8; N], String> {
    let mut out = [0u8; N];
    getrandom::fill(&mut out).map_err(|e| format!("no secure randomness available: {}", e))?;
    Ok(out)
}

/// SHA-256 (FIPS 180-4), backed by the same rustcrypto stack as TLS.
fn sha256(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize().into()
}

/// HMAC-SHA256 precomputed with one password, so PBKDF2's inner loop does not hash the key again.
struct HmacKey {
    inner: [u8; 64],
    outer: [u8; 64],
}

impl HmacKey {
    fn new(password: &[u8]) -> Self {
        let mut block = [0u8; 64];
        if password.len() > 64 {
            block[..32].copy_from_slice(&sha256(password));
        } else {
            block[..password.len()].copy_from_slice(password);
        }
        let mut inner = [0u8; 64];
        let mut outer = [0u8; 64];
        for i in 0..64 {
            inner[i] = block[i] ^ 0x36;
            outer[i] = block[i] ^ 0x5c;
        }
        Self { inner, outer }
    }

    fn mac(&self, data: &[u8]) -> [u8; 32] {
        let mut first = Sha256::new();
        first.update(self.inner);
        first.update(data);
        let inner_hash = first.finalize();
        let mut second = Sha256::new();
        second.update(self.outer);
        second.update(inner_hash);
        second.finalize().into()
    }
}

/// PBKDF2-HMAC-SHA256 (RFC 8018), single block (dkLen = 32).
fn pbkdf2_sha256(password: &[u8], salt: &[u8], iterations: u32) -> Result<[u8; 32], String> {
    if iterations == 0 {
        return Err("invalid KDF cost".into());
    }
    let key = HmacKey::new(password);
    let mut first = Vec::with_capacity(salt.len() + 4);
    first.extend_from_slice(salt);
    first.extend_from_slice(&1u32.to_be_bytes());
    let mut u = key.mac(&first);
    let mut out = u;
    for _ in 1..iterations {
        u = key.mac(&u);
        for (byte, add) in out.iter_mut().zip(u.iter()) {
            *byte ^= *add;
        }
    }
    Ok(out)
}

/// Test hook: lets the suite run the KDF at the cheapest allowed cost so the tests stay fast.
#[cfg(test)]
static TEST_ITERATIONS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn derive_key(password: &str, kdf: &KdfParams) -> Result<[u8; 32], String> {
    if kdf.algorithm != KDF {
        return Err(format!("vault uses an unknown key derivation: {}", kdf.algorithm));
    }
    if kdf.iterations < MIN_ITERATIONS || kdf.iterations > MAX_ITERATIONS {
        return Err(format!("vault has an invalid KDF cost: {}", kdf.iterations));
    }
    #[cfg(test)]
    let iterations = match TEST_ITERATIONS.load(std::sync::atomic::Ordering::Relaxed) {
        0 => kdf.iterations,
        n => n,
    };
    #[cfg(not(test))]
    let iterations = kdf.iterations;
    let salt = b64().decode(kdf.salt.as_bytes()).map_err(|_| "vault salt is corrupted".to_string())?;
    if salt.len() != SALT_LEN {
        return Err("vault salt is corrupted".into());
    }
    pbkdf2_sha256(password.as_bytes(), &salt, iterations)
}

fn aad(name: &str, kdf: &KdfParams) -> Vec<u8> {
    let mut out = b"SWEAT_VAULT\0".to_vec();
    out.extend_from_slice(name.as_bytes());
    out.push(0);
    out.extend_from_slice(kdf.algorithm.as_bytes());
    out.push(0);
    out.extend_from_slice(&kdf.iterations.to_be_bytes());
    out.extend_from_slice(&kdf.salt.as_bytes());
    out
}

fn seal_value(key: &[u8; 32], kdf: &KdfParams, name: &str, plain: &str) -> Result<String, String> {
    let cipher = Aes256Gcm::new(key.into());
    let nonce = random_bytes::<NONCE_LEN>()?;
    let ciphertext = cipher
        .encrypt(&Nonce::from(nonce), Payload { msg: plain.as_bytes(), aad: &aad(name, kdf) })
        .map_err(|_| "failed to encrypt vault entry".to_string())?;
    let mut raw = nonce.to_vec();
    raw.extend_from_slice(&ciphertext);
    Ok(b64().encode(raw))
}

fn open_value(key: &[u8; 32], kdf: &KdfParams, name: &str, sealed: &str) -> Result<String, String> {
    let raw = b64().decode(sealed.as_bytes()).map_err(|_| "sealed value is corrupted".to_string())?;
    if raw.len() <= NONCE_LEN {
        return Err("sealed value is corrupted".into());
    }
    let (nonce, ciphertext) = raw.split_at(NONCE_LEN);
    let cipher = Aes256Gcm::new(key.into());
    let nonce: [u8; NONCE_LEN] = nonce.try_into().map_err(|_| "sealed value is corrupted".to_string())?;
    let plain = cipher
        .decrypt(&Nonce::from(nonce), Payload { msg: ciphertext, aad: &aad(name, kdf) })
        .map_err(|_| "the password is wrong or the vault was modified".to_string())?;
    String::from_utf8(plain).map_err(|_| "the password is wrong or the vault was modified".to_string())
}

/// Checks the password against the stored verifier (or, for files without one, against every
/// entry) and keeps the derived key in memory until the vault is locked or replaced. A tampered
/// value fails the AEAD check here, so an unlocked vault is known to be intact.
fn try_unlock(path: &std::path::Path, vault: &VaultFile, password: &str) -> Result<(), String> {
    let kdf = vault.kdf.as_ref().ok_or("this vault is not encrypted")?;
    let key = derive_key(password, kdf)?;
    let wrong = || "wrong password".to_string();
    let entries: Vec<&OuterSecret> = vault
        .secrets
        .iter()
        .filter(|(name, entry)| name.as_str() != "__verify__" && entry.env != "__verify__")
        .map(|(_, entry)| entry)
        .collect();
    let verifier = vault.secrets.values().find(|entry| entry.env == "__verify__");
    if let Some(v) = verifier {
        open_value(&key, kdf, &v.env, &v.value).map_err(|_| wrong())?;
    } else if entries.is_empty() {
        return Err("wrong password".into());
    }
    for entry in &entries {
        open_value(&key, kdf, &entry.env, &entry.value)
            .map_err(|_| "wrong password, or the vault was modified".to_string())?;
    }
    let mut unlocked = UNLOCKED.lock().unwrap_or_else(|p| p.into_inner());
    *unlocked = Some(Unlocked { path: path.to_path_buf(), key });
    Ok(())
}

/// True when the vault file has a password and it has not been entered in this process.
pub fn is_locked() -> bool {
    let Ok(vault) = read_vault() else { return false };
    if !seal_enabled(&vault) {
        return false;
    }
    let unlocked = UNLOCKED.lock().unwrap_or_else(|p| p.into_inner());
    !unlocked.as_ref().is_some_and(|u| same_file(&u.path, &vault_path()))
}

pub fn unlock(password: &str) -> Result<(), String> {
    let path = vault_path();
    let vault = read_vault_from(&path)?;
    if vault.secrets.is_empty() && !seal_enabled(&vault) {
        return Err("the vault has no password yet: set one first".into());
    }
    try_unlock(&path, &vault, password)
}

pub fn lock() {
    // Best effort: overwrite the key material before dropping it.
    let mut unlocked = UNLOCKED.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(mut u) = unlocked.take() {
        for b in u.key.iter_mut() {
            unsafe { std::ptr::write_volatile(b, 0) };
        }
    }
}

/// Decrypts every stored value, or `None` when the vault is encrypted but not unlocked.
fn open_plain(vault: &VaultFile) -> Result<Option<BTreeMap<String, String>>, String> {
    if !seal_enabled(vault) {
        return Ok(Some(
            vault.secrets.iter().map(|(name, s)| (name.clone(), s.value.clone())).collect(),
        ));
    }
    let kdf = vault.kdf.as_ref().ok_or("the vault has no key derivation parameters")?;
    let unlocked = UNLOCKED.lock().unwrap_or_else(|p| p.into_inner());
    let Some(u) = unlocked.as_ref().filter(|u| same_file(&u.path, &vault_path())) else {
        return Ok(None);
    };
    let mut out = BTreeMap::new();
    for (name, entry) in &vault.secrets {
        if entry.env == "__verify__" {
            continue;
        }
        out.insert(name.clone(), open_value(&u.key, kdf, &entry.env, &entry.value)?);
    }
    Ok(Some(out))
}

/// Validation for a new vault password. Returns an error message for the UI, or nothing.
pub fn check_password(password: &str) -> Result<(), String> {
    if password.chars().count() < MIN_PASSWORD_LEN {
        return Err(format!("a senha precisa ter pelo menos {} caracteres", MIN_PASSWORD_LEN));
    }
    if password.chars().any(char::is_control) {
        return Err("a senha não pode ter caracteres de controle".into());
    }
    Ok(())
}

/// Turns on (or changes) the vault password, re-encrypting every entry. With a vault already
/// protected, `current` must be the password in use. The file is replaced atomically only after
/// the new ciphertext has been built and verified.
pub fn protect(current: Option<&str>, new_password: &str) -> Result<(), String> {
    check_password(new_password)?;
    let _guard = VAULT_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let path = vault_path();
    let vault = read_vault_from(&path)?;
    if seal_enabled(&vault) {
        let current = current.filter(|c| !c.is_empty()).ok_or("informe a senha atual do cofre")?;
        try_unlock(&path, &vault, current)?;
    }
    let plain = open_plain(&vault)?.ok_or("unlock the vault first")?;
    let _ = &plain;
    let salt = random_bytes::<SALT_LEN>()?;
    let kdf = KdfParams {
        algorithm: KDF.into(),
        iterations: test_iterations(),
        salt: b64().encode(salt),
    };
    let key = derive_key(new_password, &kdf)?;
    let mut secrets = BTreeMap::new();
    for (name, value) in &plain {
        secrets.insert(
            name.clone(),
            OuterSecret {
                env: name.clone(),
                value: seal_value(&key, &kdf, name, value)?,
                updated_at_ms: vault.secrets.get(name).map(|s| s.updated_at_ms).unwrap_or(0),
            },
        );
    }
    // A known non-secret value: lets unlock tell a wrong password apart from a vault with no entries.
    secrets.insert(
        "__verify__".into(),
        OuterSecret {
            env: "__verify__".into(),
            value: seal_value(&key, &kdf, "__verify__", "sweat-vault")?,
            updated_at_ms: now_epoch_ms(),
        },
    );
    let sealed = VaultFile {
        version: ENCRYPTED_VERSION,
        encrypted: Some(true),
        kdf: Some(kdf),
        secrets,
    };
    // Decrypt once more before touching the file, so a bug here cannot seal keys unrecoverably.
    {
        let check = sealed
            .kdf
            .as_ref()
            .and_then(|k| open_value(&key, k, "__verify__", &sealed.secrets["__verify__"].value).ok());
        if check.as_deref() != Some("sweat-vault") {
            return Err("failed to verify the encrypted vault; the file was not changed".into());
        }
    }
    write_vault_to(&path, &sealed)?;
    let mut unlocked = UNLOCKED.lock().unwrap_or_else(|p| p.into_inner());
    *unlocked = Some(Unlocked { path, key });
    Ok(())
}

/// Removes the password and writes the values back as plain JSON (version 1).
pub fn unprotect(password: &str) -> Result<(), String> {
    let _guard = VAULT_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let path = vault_path();
    let vault = read_vault_from(&path)?;
    if !seal_enabled(&vault) {
        lock();
        return Ok(());
    }
    try_unlock(&path, &vault, password)?;
    let plain = open_plain(&vault)?.ok_or("unlock the vault first")?;
    let plain_vault = VaultFile {
        version: PLAIN_VERSION,
        encrypted: None,
        kdf: None,
        secrets: plain
            .into_iter()
            .map(|(name, value)| {
                let updated_at_ms = vault.secrets.get(&name).map(|s| s.updated_at_ms).unwrap_or(0);
                (name.clone(), OuterSecret { env: name, value, updated_at_ms })
            })
            .collect(),
    };
    write_vault_to(&path, &plain_vault)?;
    lock();
    Ok(())
}

/// Encrypted? `false` for a missing vault, a plain one, or a file that cannot be read.
pub fn is_protected() -> bool {
    read_vault().map(|v| seal_enabled(&v)).unwrap_or(false)
}

/// One-line description of the vault's protection for the UI and the CLI.
pub fn state_summary() -> Value {
    let protected = is_protected();
    let locked = protected && is_locked();
    json!({
        "protected": protected,
        "locked": locked,
        "unlocked": protected && !locked,
        "path": vault_path().to_string_lossy(),
    })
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
    if !is_valid_name(name) || name == "__verify__" {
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
    let updated_at_ms = now_epoch_ms();
    if seal_enabled(&vault) {
        let kdf = vault.kdf.as_ref().ok_or("the vault has no key derivation parameters")?;
        let unlocked = UNLOCKED.lock().unwrap_or_else(|p| p.into_inner());
        let Some(u) = unlocked.as_ref().filter(|u| same_file(&u.path, &vault_path())) else {
            return Err("o cofre está bloqueado: desbloqueie com a senha para adicionar chaves".into());
        };
        let value = seal_value(&u.key, kdf, name, value)?;
        vault.secrets.insert(name.to_string(), OuterSecret { env: name.to_string(), value, updated_at_ms });
        drop(unlocked);
    } else {
        vault.version = PLAIN_VERSION;
        vault
            .secrets
            .insert(name.to_string(), OuterSecret { env: name.to_string(), value: value.to_string(), updated_at_ms });
    }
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
        if let Ok(Some(plain)) = open_plain(&vault) {
            if let Some(value) = plain.get(name) {
                return Some(value.clone());
            }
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
    if let Some(v) = resolve(name) {
        return Ok(v);
    }
    if is_locked() {
        return Err(format!(
            "o Cofre está bloqueado: desbloqueie com a senha para usar a chave {}",
            name
        ));
    }
    Err(format!(
        "chave {} não encontrada: salve-a em Configurações > Chaves",
        name
    ))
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

fn listing_entry(
    name: String,
    plain_value: Option<String>,
    env_value: Option<String>,
    updated_at_ms: u64,
    used_by: Vec<String>,
) -> SecretInfo {
    match (plain_value, env_value) {
        (Some(v), _) => SecretInfo {
            masked: mask(&v),
            source: "vault".into(),
            updated_at_ms,
            used_by,
            name,
        },
        (None, Some(v)) => SecretInfo {
            masked: mask(&v),
            source: "env".into(),
            updated_at_ms: 0,
            used_by,
            name,
        },
        (None, None) => SecretInfo {
            masked: String::new(),
            source: "missing".into(),
            updated_at_ms: 0,
            used_by,
            name,
        },
    }
}

/// Vault entries plus every key name referenced by the manifest, so missing ones are visible.
/// When the vault is encrypted and locked, entries of `source = "vault"` have an empty `masked`.
pub fn list(manifest: &HarnessManifest) -> Result<Vec<SecretInfo>, String> {
    let vault = read_vault()?;
    let refs = references(manifest);
    let opened = open_plain(&vault)?;
    let mut names: Vec<String> = vault.secrets.keys().filter(|n| *n != "__verify__").cloned().collect();
    for (name, entry) in &vault.secrets {
        if name != "__verify__" && entry.env != *name && !entry.env.is_empty() {
            names.push(entry.env.clone());
        }
    }
    names.extend(
        refs.keys()
            .filter(|n| !looks_like_raw_key(n) && !vault.secrets.contains_key(*n))
            .cloned(),
    );
    names.sort();
    names.dedup();
    Ok(names
        .into_iter()
        .map(|name| {
            let used_by = refs.get(&name).cloned().unwrap_or_default();
            if let Some(s) = vault.secrets.get(&name) {
                let plain = opened.as_ref().and_then(|p| p.get(&name).cloned());
                listing_entry(name, plain, None, s.updated_at_ms, used_by)
            } else {
                let env = std::env::var(&name).ok().filter(|v| !v.trim().is_empty());
                listing_entry(name, None, env, 0, used_by)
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

    fn vault_with_password() -> std::sync::MutexGuard<'static, ()> {
        let guard = crate::config::test_home();
        lock();
        TEST_ITERATIONS.store(MIN_ITERATIONS, std::sync::atomic::Ordering::Relaxed);
        let _ = std::fs::remove_file(vault_path());
        guard
    }

    #[test]
    fn pbkdf2_hmac_sha256_matches_reference_vectors() {
        let hex_of = |pw: &[u8], salt: &[u8], rounds: u32| hex::encode(pbkdf2_sha256(pw, salt, rounds).unwrap());
        assert!(hex_of(b"password", b"salt", 1).starts_with("120fb6cffcf8b32c43e7225256c4f837a86548c9"));
        assert!(hex_of(b"password", b"salt", 2).starts_with("ae4d0c95af6b46d32d0adff928f06dd02a303f8e"));
        assert!(hex_of(b"password", b"salt", 4096).starts_with("c5e478d59288c841aa530db6845c4c8d962893a0"));
    }

    #[test]
    #[ignore = "informational benchmark"]
    fn pbkdf2_bench_for_ci() {
        // Informational: prints how long one real derivation takes here.
        let start = std::time::Instant::now();
        let _ = pbkdf2_sha256(b"password", b"salt", DEFAULT_ITERATIONS).unwrap();
        eprintln!("PBKDF2 {} iterations took {:?}", DEFAULT_ITERATIONS, start.elapsed());
    }

    #[test]
    fn vault_encryption_tests() {
        let _home = vault_with_password();
        set("OPENAI_API_KEY", "sk-plain-1234567890").unwrap();
        set("ANTHROPIC_API_KEY", "sk-ant-0987654321").unwrap();
        let path = vault_path();
        let plain_before = std::fs::read_to_string(&path).unwrap();
        assert!(plain_before.contains("sk-plain-1234567890"));
        assert!(!is_protected());

        protect(None, "correct horse battery").unwrap();
        assert!(is_protected());
        let sealed = std::fs::read_to_string(&path).unwrap();
        assert!(!sealed.contains("sk-plain-1234567890"), "key leaked into sealed vault");
        assert!(!sealed.contains("sk-ant-0987654321"), "key leaked into sealed vault");
        // The name is still readable while locked, the value is not.
        assert!(sealed.contains("OPENAI_API_KEY"));
        assert!(sealed.contains("\"version\": 2"));
        assert!(!is_locked(), "the vault stays unlocked in the process that set the password");

        // A fresh process cannot read values until it unlocks.
        lock();
        assert!(is_locked());
        assert_eq!(resolve("OPENAI_API_KEY"), None);
        assert!(require("OPENAI_API_KEY").unwrap_err().contains("bloqueado"));
        let listed = list(&HarnessManifest::default()).unwrap();
        assert_eq!(listed.len(), 2, "both vault entries stay listed while locked");
        for name in ["OPENAI_API_KEY", "ANTHROPIC_API_KEY"] {
            let entry = listed.iter().find(|s| s.name == name).unwrap();
            assert!(entry.masked.is_empty(), "masked value must not leak while locked");
        }

        // Wrong password fails; the original file is untouched.
        assert!(unlock("wrong password").unwrap_err().contains("wrong password"));
        assert!(is_locked());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), sealed);
        unlock("correct horse battery").unwrap();
        assert!(!is_locked());
        assert_eq!(resolve("OPENAI_API_KEY").as_deref(), Some("sk-plain-1234567890"));
        assert_eq!(resolve("ANTHROPIC_API_KEY").as_deref(), Some("sk-ant-0987654321"));

        // Setting a new key while unlocked re-seals it.
        set("THIRD_KEY", "sk-third-abcdefghij").unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(!after.contains("sk-third-abcdefghij"));

        // Changing the password needs the current one.
        lock();
        assert!(protect(None, "another password").is_err());
        assert!(protect(Some("nope"), "another password").is_err());
        protect(Some("correct horse battery"), "another password").unwrap();
        lock();
        assert!(unlock("correct horse battery").is_err());
        unlock("another password").unwrap();
        assert_eq!(resolve("THIRD_KEY").as_deref(), Some("sk-third-abcdefghij"));

        // Removing the password goes back to plain JSON.
        unprotect("another password").unwrap();
        assert!(!is_protected());
        assert!(std::fs::read_to_string(&path).unwrap().contains("sk-plain-1234567890"));
        assert_eq!(resolve("ANTHROPIC_API_KEY").as_deref(), Some("sk-ant-0987654321"));
    }

    #[test]
    fn short_and_locked_writes_are_refused() {
        let _home = vault_with_password();
        set("T1", "sk-first-1234567890").unwrap();
        assert!(protect(None, "abc").is_err());
        assert!(!is_protected());
        protect(None, "long enough password").unwrap();
        lock();
        assert!(set("T2", "sk-second-1234567890").unwrap_err().contains("bloqueado"));
        assert!(resolve("T2").is_none());
    }

    /// End-to-end behaviour at a REAL cost: written by hand with the default iteration count.
    #[test]
    fn real_cost_vault_round_trip_and_tamper_detection() {
        let _home = crate::config::test_home();
        lock();
        TEST_ITERATIONS.store(0, std::sync::atomic::Ordering::Relaxed);
        let _ = std::fs::remove_file(vault_path());
        set("REAL_KEY", "sk-real-1234567890").unwrap();
        let started = std::time::Instant::now();
        protect(None, "a real password").unwrap();
        let took = started.elapsed();
        let raw = std::fs::read_to_string(vault_path()).unwrap();
        assert!(raw.contains("600000"), "default cost must be in the file");
        assert!(!raw.contains("sk-real-1234567890"));
        assert!(took.as_secs() < 60, "sealing took {:?}", took);
        lock();
        assert!(unlock("a real password").is_ok());
        assert_eq!(resolve("REAL_KEY").as_deref(), Some("sk-real-1234567890"));

        // Touch the ciphertext of a real entry: the AEAD tag must reject it.
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let name = parsed["secrets"]
            .as_object()
            .unwrap()
            .iter()
            .find(|(k, _)| k.as_str() != "__verify__")
            .map(|(k, _)| k.clone())
            .unwrap();
        let sealed_value = parsed["secrets"][&name]["value"].as_str().unwrap().to_string();
        let mut chars: Vec<char> = sealed_value.chars().collect();
        let mid = chars.len() / 2;
        chars[mid] = if chars[mid] == 'A' { 'B' } else { 'A' };
        let tampered = raw.replacen(&sealed_value, &chars.into_iter().collect::<String>(), 1);
        assert_ne!(tampered, raw);
        std::fs::write(vault_path(), tampered).unwrap();
        lock();
        assert!(unlock("a real password").is_err(), "tampered entry must not unlock");
        // The untouched verifier still accepts the password, proving the tamper check was the failure.
        let mut parsed: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(vault_path()).unwrap()).unwrap();
        parsed["secrets"].as_object_mut().unwrap().remove(&name);
        std::fs::write(vault_path(), parsed.to_string()).unwrap();
        assert!(unlock("a real password").is_ok());
    }
}
