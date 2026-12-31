//! Self-update from GitHub Releases (shorastes/sweat-harness).
//!
//! `check` asks the latest release for its tag and the asset that matches this OS/arch.
//! `apply` downloads that asset, verifies its SHA-256 against the release's SHA256SUMS.txt, and
//! replaces the running binary (renamed aside first on Windows, where a running .exe is locked)
//! plus the bundled `ui/` folder. The next start runs the new version.

use std::fs;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::providers::build_http_client;
use crate::store::new_id;

pub const REPO: &str = "shorastes/sweat-harness";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateInfo {
    pub current: String,
    pub latest: String,
    pub available: bool,
    pub url: String,
    pub notes: String,
    pub asset_name: String,
    pub asset_url: String,
    pub size: u64,
    #[serde(default)]
    pub is_desktop: bool,
    #[serde(default)]
    pub mode: String, // "installer" | "inplace"
    #[serde(default)]
    pub installer_name: String,
    #[serde(default)]
    pub installer_url: String,
    #[serde(default)]
    pub installer_size: u64,
    pub error: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApplyOutcome {
    pub version: String,
    pub mode: String, // "installer" | "inplace"
    pub restart_required: bool,
    pub message: String,
}

/// "v0.4.0" / "0.4.0" -> (0, 4, 0). Anything unparsable is older than everything.
pub fn parse_version(v: &str) -> (u64, u64, u64) {
    let clean = v.trim().trim_start_matches('v').split('-').next().unwrap_or("");
    let mut it = clean.split('.').map(|p| p.parse::<u64>().unwrap_or(0));
    (it.next().unwrap_or(0), it.next().unwrap_or(0), it.next().unwrap_or(0))
}

/// True when `latest` is strictly newer than `current`.
pub fn is_newer(latest: &str, current: &str) -> bool {
    parse_version(latest) > parse_version(current)
}

fn platform_asset(tag: &str) -> String {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        format!("sweat-harness-{}-windows-x86_64.zip", tag)
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        format!("sweat-harness-{}-linux-x86_64.tar.gz", tag)
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        format!("sweat-harness-{}-macos-arm64.tar.gz", tag)
    }
    #[cfg(not(any(
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64")
    )))]
    {
        String::new()
    }
}

fn exe_name() -> &'static str {
    if cfg!(windows) { "sweat-harness.exe" } else { "sweat-harness" }
}

/// True when running inside the bundled Tauri Desktop app (where `sweat-harness.exe` sits in
/// `binaries/` or `resources/` next to `Sweat Harness.exe`, often under `Program Files` or
/// `%LOCALAPPDATA%\Sweat Harness`).
pub fn is_desktop_install() -> bool {
    if std::env::var("SWEAT_DESKTOP").ok().is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true")) {
        return true;
    }
    if let Ok(exe) = std::env::current_exe() {
        let lower = exe.to_string_lossy().to_ascii_lowercase();
        if lower.contains("program files")
            || lower.contains("\\binaries\\")
            || lower.contains("/binaries/")
            || lower.contains(".app/contents/")
        {
            return true;
        }
    }
    false
}

fn is_platform_installer_asset(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        low.ends_with("-setup.exe") || low.ends_with("_x64-setup.exe")
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        low.ends_with(".dmg")
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        low.ends_with(".appimage")
    }
    #[cfg(not(any(
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    )))]
    {
        let _ = low;
        false
    }
}

fn is_dir_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".sweat-write-test-{}", new_id("w")));
    if fs::write(&probe, b"1").is_ok() {
        let _ = fs::remove_file(&probe);
        true
    } else {
        false
    }
}

/// Asks GitHub for the latest release and picks this platform's asset (plus desktop installer).
pub async fn check() -> UpdateInfo {
    let current = env!("CARGO_PKG_VERSION").to_string();
    let is_desktop = is_desktop_install();
    let mut info = UpdateInfo {
        current: current.clone(),
        latest: current.clone(),
        available: false,
        url: String::new(),
        notes: String::new(),
        asset_name: String::new(),
        asset_url: String::new(),
        size: 0,
        is_desktop,
        mode: "inplace".into(),
        installer_name: String::new(),
        installer_url: String::new(),
        installer_size: 0,
        error: String::new(),
    };
    let client = match build_http_client() {
        Ok(c) => c,
        Err(e) => {
            info.error = e;
            return info;
        }
    };
    let resp = client
        .get(format!("https://api.github.com/repos/{}/releases/latest", REPO))
        .header("accept", "application/vnd.github+json")
        .header("user-agent", format!("sweat-harness/{}", current))
        .timeout(std::time::Duration::from_secs(15))
        .send()
        .await;
    let json: Value = match resp {
        Ok(r) if r.status().is_success() => match r.json().await {
            Ok(v) => v,
            Err(e) => {
                info.error = format!("resposta inválida do GitHub: {}", e);
                return info;
            }
        },
        Ok(r) => {
            info.error = format!("GitHub respondeu HTTP {}", r.status().as_u16());
            return info;
        }
        Err(e) => {
            info.error = format!("sem conexão com o GitHub: {}", e);
            return info;
        }
    };
    let tag = json["tag_name"].as_str().unwrap_or("").to_string();
    if tag.is_empty() {
        info.error = "a última release não tem tag".into();
        return info;
    }
    info.latest = tag.clone();
    info.available = is_newer(&tag, &current);
    info.url = json["html_url"].as_str().unwrap_or("").to_string();
    info.notes = json["body"].as_str().unwrap_or("").chars().take(2000).collect();
    let wanted = platform_asset(&tag);
    info.asset_name = wanted.clone();
    if let Some(arr) = json["assets"].as_array() {
        for a in arr {
            let name = a["name"].as_str().unwrap_or("");
            let dl = a["browser_download_url"].as_str().unwrap_or("");
            let sz = a["size"].as_u64().unwrap_or(0);
            if name == wanted {
                info.asset_url = dl.to_string();
                info.size = sz;
            } else if info.installer_url.is_empty() && is_platform_installer_asset(name) {
                info.installer_name = name.to_string();
                info.installer_url = dl.to_string();
                info.installer_size = sz;
            }
        }
    }
    let writable = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(is_dir_writable))
        .unwrap_or(false);
    // On Windows Desktop (or read-only install dirs like Program Files), run the verified NSIS installer
    // so the Tauri shell, sidecar, and bundled UI all upgrade together with proper UAC if needed.
    if cfg!(windows) && !info.installer_url.is_empty() && (is_desktop || !writable || info.asset_url.is_empty()) {
        info.mode = "installer".into();
        info.asset_name = info.installer_name.clone();
        info.asset_url = info.installer_url.clone();
        info.size = info.installer_size;
    } else {
        info.mode = "inplace".into();
    }
    if info.available && info.asset_url.is_empty() {
        info.error = format!("a release {} não tem binário para esta plataforma ({})", tag, wanted);
        info.available = false;
    }
    info
}

/// Downloads the asset, checks its SHA-256 against SHA256SUMS.txt and either launches the native
/// desktop installer (Windows Desktop / read-only Program Files) or swaps portable files in place.
pub async fn apply(info: &UpdateInfo) -> Result<ApplyOutcome, String> {
    if !info.available || info.asset_url.is_empty() {
        return Err("não há atualização disponível para esta plataforma".into());
    }
    let client = build_http_client()?;
    let ua = format!("sweat-harness/{}", info.current);
    let bytes = fetch_bytes(&client, &info.asset_url, &ua).await?;
    let sums_url = info
        .asset_url
        .rsplit_once('/')
        .map(|(base, _)| format!("{}/SHA256SUMS.txt", base))
        .unwrap_or_default();
    let sums = fetch_bytes(&client, &sums_url, &ua).await?;
    let sums_text = String::from_utf8_lossy(&sums);
    verify_sha256(&bytes, &info.asset_name, &sums_text)?;

    if info.mode == "installer" && cfg!(windows) {
        let safe_name: String = info
            .asset_name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' })
            .collect();
        let installer_path = std::env::temp_dir().join(format!("sweat-update-{}", safe_name));
        fs::write(&installer_path, &bytes)
            .map_err(|e| format!("não consegui salvar o instalador: {}", e))?;
        launch_windows_installer(&installer_path)?;
        return Ok(ApplyOutcome {
            version: info.latest.clone(),
            mode: "installer".into(),
            restart_required: false,
            message: format!(
                "Instalador {} verificado (SHA-256 OK) e iniciado. Feche o Sweat Harness se solicitado para concluir a atualização.",
                info.latest
            ),
        });
    }

    let exe = std::env::current_exe().map_err(|e| format!("não sei onde estou rodando: {}", e))?;
    let dir = exe.parent().map(Path::to_path_buf).ok_or("o executável não tem pasta")?;
    let tmp = dir.join(format!(".update-{}", new_id("up")));
    fs::create_dir_all(&tmp).map_err(|e| format!("pasta temporária: {}", e))?;
    let result = install(&bytes, &info.asset_name, &tmp, &dir, &exe);
    let _ = fs::remove_dir_all(&tmp);
    result?;
    Ok(ApplyOutcome {
        version: info.latest.clone(),
        mode: "inplace".into(),
        restart_required: true,
        message: format!(
            "Atualizado para {}. Feche e abra o Sweat Harness novamente para usar a nova versão.",
            info.latest
        ),
    })
}

#[cfg(windows)]
fn launch_windows_installer(path: &Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let escaped = path.to_string_lossy().replace('\'', "''");
    // Start-Process uses ShellExecute so UAC elevation works seamlessly if installed in Program Files.
    std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-WindowStyle",
            "Hidden",
            "-Command",
            &format!("Start-Process -FilePath '{}'", escaped),
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("não consegui abrir o instalador {}: {}", path.display(), e))?;
    Ok(())
}

#[cfg(not(windows))]
fn launch_windows_installer(_path: &Path) -> Result<(), String> {
    Err("instalador Windows só pode ser executado no Windows".into())
}

async fn fetch_bytes(client: &reqwest::Client, url: &str, ua: &str) -> Result<Vec<u8>, String> {
    let r = client
        .get(url)
        .header("user-agent", ua)
        .timeout(std::time::Duration::from_secs(120))
        .send()
        .await
        .map_err(|e| format!("download falhou: {}", e))?;
    if !r.status().is_success() {
        return Err(format!("download falhou: HTTP {}", r.status().as_u16()));
    }
    Ok(r.bytes().await.map_err(|e| format!("download falhou: {}", e))?.to_vec())
}

fn normalize_asset_name(name: &str) -> String {
    name.trim().trim_start_matches('*').replace(' ', ".").to_ascii_lowercase()
}

/// Looks the file name up in the `<sha256>  <name>` lines of SHA256SUMS.txt.
/// Handles spaces in filenames (e.g. `Sweat Harness_0.6.5_x64-setup.exe`) and GitHub Releases'
/// automatic space-to-dot renaming (`Sweat.Harness_0.6.5_x64-setup.exe`).
pub fn verify_sha256(bytes: &[u8], name: &str, sums_text: &str) -> Result<(), String> {
    use sha2::{Digest, Sha256};
    let target_norm = normalize_asset_name(name);
    let want = sums_text
        .lines()
        .filter_map(|l| {
            let trimmed = l.trim();
            let (hash, rest) = trimmed.split_once(char::is_whitespace)?;
            let file = rest.trim().trim_start_matches('*');
            (normalize_asset_name(file) == target_norm).then(|| hash.to_ascii_lowercase())
        })
        .next()
        .ok_or_else(|| format!("SHA256SUMS.txt não tem uma linha para {}", name))?;
    let got = hex::encode(Sha256::digest(bytes));
    if got != want {
        return Err(format!("checksum não confere para {} (esperado {}, baixado {})", name, want, got));
    }
    Ok(())
}

fn install(bytes: &[u8], asset_name: &str, tmp: &Path, dir: &Path, exe: &Path) -> Result<(), String> {
    extract(bytes, asset_name, tmp)?;
    // Archives hold a top-level folder `<name>-<tag>-<os>` (CLI) with the exe and `ui/`, or the
    // desktop install (binaries/ + ui/). Find the binary wherever it was unpacked.
    let mut staged_exe: Option<PathBuf> = None;
    walk(tmp, &mut |p| {
        if staged_exe.is_none() && p.file_name().map(|n| n == exe_name()).unwrap_or(false) && !p.starts_with(dir.join("ui")) {
            staged_exe = Some(p.to_path_buf());
        }
    });
    let new_exe = staged_exe.ok_or_else(|| format!("o arquivo {} não veio no pacote {}", exe_name(), asset_name))?;
    // The binary next to the UI is what runs: replace that one, not a copy inside `ui/`.
    let target = exe.to_path_buf();
    let old = dir.join(format!("{}.old", exe_name()));
    let _ = fs::remove_file(&old);
    // A running .exe cannot be overwritten (Windows locks it), so the current one moves aside
    // first and the new one takes its place. The .old file is removed on the next start.
    fs::rename(&target, &old).map_err(|e| format!("não consegui mover o executável atual: {}", e))?;
    if let Err(e) = fs::copy(&new_exe, &target) {
        let _ = fs::rename(&old, &target);
        return Err(format!("não consegui gravar o novo executável: {}", e));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&target, fs::Permissions::from_mode(0o755));
    }
    // Update the bundled UI when the package carries one (both next to the exe AND active SWEAT_UI_DIR).
    let ui_src = new_exe.parent().map(|p| p.join("ui")).filter(|p| p.is_dir()).or_else(|| find_dir(tmp, "ui"));
    if let Some(ui_src) = ui_src {
        let mut ui_targets = vec![dir.join("ui")];
        if let Some(active_ui) = std::env::var_os("SWEAT_UI_DIR").filter(|v| !v.is_empty()).map(PathBuf::from) {
            if active_ui != ui_targets[0] && active_ui.parent().is_some_and(is_dir_writable) {
                ui_targets.push(active_ui);
            }
        }
        for ui_dst in ui_targets {
            let Some(parent) = ui_dst.parent() else { continue };
            let staged = parent.join(".ui-new");
            let _ = fs::remove_dir_all(&staged);
            if copy_dir(&ui_src, &staged).is_ok() {
                let backup = parent.join(".ui-old");
                let _ = fs::remove_dir_all(&backup);
                let had = ui_dst.exists();
                if had {
                    let _ = fs::rename(&ui_dst, &backup);
                }
                if fs::rename(&staged, &ui_dst).is_ok() {
                    let _ = fs::remove_dir_all(&backup);
                } else if had {
                    let _ = fs::rename(&backup, &ui_dst);
                }
            }
        }
    }
    Ok(())
}

fn extract(bytes: &[u8], asset_name: &str, out: &Path) -> Result<(), String> {
    if asset_name.ends_with(".zip") {
        let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| format!("zip inválido: {}", e))?;
        for i in 0..zip.len() {
            let mut f = zip.by_index(i).map_err(|e| e.to_string())?;
            let Some(rel) = f.enclosed_name() else { continue };
            let dest = out.join(&rel);
            if f.is_dir() {
                let _ = fs::create_dir_all(&dest);
                continue;
            }
            if let Some(parent) = dest.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let mut data = Vec::new();
            f.read_to_end(&mut data).map_err(|e| e.to_string())?;
            fs::write(&dest, &data).map_err(|e| format!("{}: {}", rel.display(), e))?;
        }
        return Ok(());
    }
    if asset_name.ends_with(".tar.gz") || asset_name.ends_with(".tgz") {
        let gz = flate2::read::GzDecoder::new(Cursor::new(bytes));
        let mut tar = tar::Archive::new(gz);
        tar.unpack(out).map_err(|e| format!("tar.gz inválido: {}", e))?;
        return Ok(());
    }
    Err(format!("formato de pacote desconhecido: {}", asset_name))
}

fn walk(dir: &Path, f: &mut impl FnMut(&Path)) {
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, f);
            } else {
                f(&p);
            }
        }
    }
}

fn find_dir(root: &Path, name: &str) -> Option<PathBuf> {
    let mut found = None;
    if root.join(name).is_dir() {
        return Some(root.join(name));
    }
    walk(root, &mut |p| {
        if found.is_none() && p.file_name().map(|n| n == name).unwrap_or(false) {
            found = p.parent().map(|_| p.to_path_buf());
        }
    });
    found.filter(|p| p.is_dir())
}

fn copy_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for e in fs::read_dir(src)?.flatten() {
        let p = e.path();
        let target = dst.join(e.file_name());
        if p.is_dir() {
            copy_dir(&p, &target)?;
        } else {
            fs::copy(&p, &target)?;
        }
    }
    Ok(())
}

/// Called at startup: removes the `.old` files left by the previous update (best effort).
pub fn cleanup_old() {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let _ = fs::remove_file(dir.join(format!("{}.old", exe_name())));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn version_comparison_handles_prefix_and_prerelease_suffix() {
        assert!(is_newer("v0.4.0", "0.3.0"));
        assert!(is_newer("0.10.0", "0.9.9"));
        assert!(is_newer("v1.0.0-rc1", "0.9.0"));
        assert!(!is_newer("v0.3.0", "0.3.0"));
        assert!(!is_newer("v0.2.9", "0.3.0"));
        assert_eq!(parse_version("v0.3.1"), (0, 3, 1));
    }

    #[test]
    fn sha256_line_is_matched_by_file_name() {
        use sha2::{Digest, Sha256};
        let data = b"sweat";
        let hash = hex::encode(Sha256::digest(data));
        let sums = format!(
            "{}  other.zip\n{}  pkg.zip\n{}  Sweat Harness_0.6.5_x64-setup.exe\n",
            "0".repeat(64),
            hash,
            hash
        );
        assert!(verify_sha256(data, "pkg.zip", &sums).is_ok());
        // GitHub Releases turns spaces in installer filenames into dots.
        assert!(verify_sha256(data, "Sweat.Harness_0.6.5_x64-setup.exe", &sums).is_ok());
        assert!(verify_sha256(data, "Sweat Harness_0.6.5_x64-setup.exe", &sums).is_ok());
        assert!(verify_sha256(b"tampered", "pkg.zip", &sums).is_err());
        assert!(verify_sha256(data, "missing.zip", &sums).is_err());
    }

    #[test]
    fn tar_gz_is_extracted_with_its_ui_folder() {
        // Build a tiny tar.gz: pkg/sweat-harness + pkg/ui/index.html.
        let mut tar_bytes = Vec::new();
        {
            let mut b = tar::Builder::new(&mut tar_bytes);
            let mut h = tar::Header::new_gnu();
            let body = b"#!/bin/sh\n";
            h.set_size(body.len() as u64);
            h.set_mode(0o755);
            h.set_cksum();
            b.append_data(&mut h, "pkg/sweat-harness", &body[..]).unwrap();
            let mut h2 = tar::Header::new_gnu();
            let html = b"<html></html>";
            h2.set_size(html.len() as u64);
            h2.set_mode(0o644);
            h2.set_cksum();
            b.append_data(&mut h2, "pkg/ui/index.html", &html[..]).unwrap();
            b.finish().unwrap();
        }
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&tar_bytes).unwrap();
        let gz = encoder.finish().unwrap();
        let out = std::env::temp_dir().join(new_id("upd-extract"));
        extract(&gz, "pkg.tar.gz", &out).unwrap();
        assert!(out.join("pkg/sweat-harness").is_file());
        assert_eq!(fs::read_to_string(out.join("pkg/ui/index.html")).unwrap(), "<html></html>");
        let _ = fs::remove_dir_all(&out);
    }

    #[test]
    fn zip_is_extracted_when_built_with_zip_support() {
        let mut buf = Cursor::new(Vec::new());
        {
            let mut w = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default();
            w.start_file("pkg/sweat-harness.exe", opts).unwrap();
            w.write_all(b"MZfake").unwrap();
            w.start_file("pkg/ui/app.js", opts).unwrap();
            w.write_all(b"console.log(1)").unwrap();
            w.finish().unwrap();
        }
        let out = std::env::temp_dir().join(new_id("upd-zip"));
        extract(buf.get_ref(), "pkg.zip", &out).unwrap();
        assert!(out.join("pkg/sweat-harness.exe").is_file());
        assert!(out.join("pkg/ui/app.js").is_file());
        let _ = fs::remove_dir_all(&out);
    }
}
