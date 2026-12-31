#![cfg_attr(test, allow(dead_code, unused_imports))]

use std::env;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[cfg(not(test))]
use tauri::menu::{Menu, MenuItem};
#[cfg(not(test))]
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
#[cfg(not(test))]
use tauri::{AppHandle, Manager, RunEvent, Url, WindowEvent};

const DEFAULT_HOST: &str = "127.0.0.1";
const DEFAULT_PORT: u16 = 3444;
const HEALTH_POLL_ATTEMPTS: usize = 100;
const HEALTH_POLL_INTERVAL: Duration = Duration::from_millis(100);
const HEALTH_IO_TIMEOUT: Duration = Duration::from_millis(250);
const WATCHDOG_INTERVAL: Duration = Duration::from_secs(2);
const MAX_RESTARTS_IN_WINDOW: usize = 5;
const RESTART_WINDOW: Duration = Duration::from_secs(120);
const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Default)]
pub struct SidecarState {
    child: Mutex<Option<Child>>,
    shutting_down: AtomicBool,
}

impl SidecarState {
    fn set_child(&self, child: Child) {
        if let Ok(mut guard) = self.child.lock() {
            if let Some(mut prev) = guard.take() {
                terminate_child(&mut prev);
            }
            *guard = Some(child);
        }
    }

    fn begin_shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
    }

    fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }

    fn terminate(&self) {
        self.begin_shutdown();
        if let Ok(mut guard) = self.child.lock() {
            if let Some(mut child) = guard.take() {
                terminate_child(&mut child);
            }
        }
    }

    fn has_exited(&self) -> bool {
        if let Ok(mut guard) = self.child.lock() {
            if let Some(child) = guard.as_mut() {
                return matches!(child.try_wait(), Ok(Some(_)));
            }
        }
        false
    }

    fn take_exit_code(&self) -> Option<Option<i32>> {
        if let Ok(mut guard) = self.child.lock() {
            if let Some(child) = guard.as_mut() {
                if let Ok(Some(status)) = child.try_wait() {
                    let code = status.code();
                    *guard = None;
                    return Some(code);
                }
            }
        }
        None
    }
}

/// Tracks recent unexpected sidecar restarts so a crash loop stops with a clear message instead of
/// burning CPU forever.
struct RestartTracker {
    history: Vec<Instant>,
    max_restarts: usize,
    window: Duration,
}

impl RestartTracker {
    fn new(max_restarts: usize, window: Duration) -> Self {
        Self {
            history: Vec::new(),
            max_restarts,
            window,
        }
    }

    fn record_and_allow(&mut self, now: Instant) -> bool {
        self.history
            .retain(|t| now.saturating_duration_since(*t) <= self.window);
        if self.history.len() >= self.max_restarts {
            return false;
        }
        self.history.push(now);
        true
    }

    fn backoff(&self) -> Duration {
        let count = self.history.len().max(1) as u64;
        Duration::from_millis((400 * count).min(3000))
    }
}

fn sidecar_log_path() -> PathBuf {
    let dir = user_home_dir().join(".sweat").join("harness");
    let _ = fs::create_dir_all(&dir);
    dir.join("sidecar.log")
}

fn open_sidecar_log() -> Option<fs::File> {
    let path = sidecar_log_path();
    if let Ok(meta) = fs::metadata(&path) {
        if meta.len() > MAX_LOG_BYTES {
            let _ = fs::write(&path, b"");
        }
    }
    OpenOptions::new().create(true).append(true).open(path).ok()
}

fn append_sidecar_log(msg: &str) {
    if let Some(mut f) = open_sidecar_log() {
        let _ = writeln!(f, "[desktop] {msg}");
    }
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn error_recovery_data_url(title: &str, detail: &str, log_path: &Path) -> String {
    let html = format!(
        "<!DOCTYPE html><html lang='pt-BR'><head><meta charset='utf-8'/><title>Sweat Harness</title><style>\
        body{{margin:0;min-height:100vh;display:grid;place-items:center;background:#101012;color:#ececee;font-family:Segoe UI,Inter,sans-serif;padding:24px;}}\
        .card{{max-width:540px;background:#18181a;border:1px solid rgba(255,255,255,.12);border-radius:16px;padding:24px;box-shadow:0 20px 60px rgba(0,0,0,.5);}}\
        h1{{margin:0 0 8px;font-size:18px;color:#ff9aa8;}}p{{margin:8px 0;color:#ababb2;font-size:13.5px;line-height:1.55;}}\
        pre{{background:rgba(0,0,0,.3);border:1px solid rgba(255,255,255,.08);border-radius:10px;padding:12px;font-size:12px;white-space:pre-wrap;word-break:break-word;color:#ececee;}}\
        </style></head><body><div class='card'><h1>{}</h1><p>{}</p><p>Suas conversas foram preservadas em disco. Verifique o log abaixo e reabra o aplicativo:</p><pre>{}</pre></div></body></html>",
        html_escape(title),
        html_escape(detail),
        html_escape(&log_path.to_string_lossy())
    );
    let mut encoded = String::with_capacity(html.len() + 32);
    encoded.push_str("data:text/html;charset=utf-8,");
    for b in html.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(*b as char);
            }
            _ => encoded.push_str(&format!("%{:02X}", b)),
        }
    }
    encoded
}

impl Drop for SidecarState {
    fn drop(&mut self) {
        self.terminate();
    }
}

/// Stops the sidecar together with the CLIs it is running; killing only the sidecar would leave
/// an agent editing files after the window is gone.
fn terminate_child(child: &mut Child) {
    if !matches!(child.try_wait(), Ok(None)) {
        return;
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let _ = Command::new("taskkill")
            .args(["/PID", &child.id().to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }
    #[cfg(unix)]
    {
        // The sidecar cancels its runs on SIGINT, which takes down each CLI process group.
        let _ = Command::new("kill").args(["-INT", &child.id().to_string()]).status();
        for _ in 0..30 {
            if !matches!(child.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PortResolution {
    Explicit(u16),
    Ephemeral(u16),
}

impl PortResolution {
    fn port(self) -> u16 {
        match self {
            Self::Explicit(p) | Self::Ephemeral(p) => p,
        }
    }

    fn allow_attach_existing(self) -> bool {
        matches!(self, Self::Explicit(_))
    }
}

fn parse_port(raw: &str) -> Option<u16> {
    let p = raw.trim().parse::<u16>().ok()?;
    if p == 0 { None } else { Some(p) }
}

fn allocate_ephemeral_port() -> Option<u16> {
    let listener = TcpListener::bind((DEFAULT_HOST, 0)).ok()?;
    let port = listener.local_addr().ok()?.port();
    if port == 0 { None } else { Some(port) }
}

fn resolve_port_from_env(raw: Option<&str>) -> PortResolution {
    if let Some(p) = raw.and_then(parse_port) {
        return PortResolution::Explicit(p);
    }
    PortResolution::Ephemeral(allocate_ephemeral_port().unwrap_or(DEFAULT_PORT))
}

fn sidecar_url(port: u16) -> String {
    format!("http://{DEFAULT_HOST}:{port}")
}

fn is_http_200_status(head: &str) -> bool {
    let Some(line) = head.lines().next() else {
        return false;
    };
    let mut parts = line.split_whitespace();
    matches!(
        (parts.next(), parts.next()),
        (Some(ver), Some("200")) if ver.starts_with("HTTP/1.")
    )
}

fn is_sidecar_healthy(port: u16) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, HEALTH_IO_TIMEOUT) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(HEALTH_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HEALTH_IO_TIMEOUT));
    let req = format!(
        "GET /api/status HTTP/1.1\r\nHost: {DEFAULT_HOST}:{port}\r\nConnection: close\r\n\r\n"
    );
    if stream.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut buf = [0u8; 256];
    match stream.read(&mut buf) {
        Ok(n) if n > 0 => is_http_200_status(&String::from_utf8_lossy(&buf[..n])),
        _ => false,
    }
}

fn strip_verbatim_prefix_str(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw.to_string()
    }
}

fn clean_path(path: PathBuf) -> PathBuf {
    let raw = path.to_string_lossy();
    if raw.starts_with(r"\\?\") {
        PathBuf::from(strip_verbatim_prefix_str(&raw))
    } else {
        path
    }
}

fn user_home_dir() -> PathBuf {
    if let Ok(p) = env::var("USERPROFILE") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    if let Ok(p) = env::var("HOME") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    env::temp_dir()
}

fn is_read_only_install_dir(dir: &Path) -> bool {
    let s = dir.to_string_lossy().to_ascii_lowercase();
    s.contains("program files")
        || s.contains("windows\\system32")
        || s.starts_with("/usr/")
        || s.starts_with("/opt/")
        || s.contains(".app/contents")
}

/// Selects a writable workspace directory for the Harness sidecar.
fn resolve_writable_workdir(cwd: Option<PathBuf>) -> PathBuf {
    if let Some(dir) = cwd {
        if !is_read_only_install_dir(&dir) && dir.exists() {
            return clean_path(dir);
        }
    }
    let fallback = user_home_dir().join(".sweat").join("harness").join("workspace");
    let _ = fs::create_dir_all(&fallback);
    fallback
}

fn sidecar_binary_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "sweat-harness.exe"
    } else {
        "sweat-harness"
    }
}

fn find_sidecar_binary(base_dirs: &[PathBuf]) -> Option<PathBuf> {
    let bin = sidecar_binary_name();
    for base in base_dirs {
        let candidates = [
            base.join("binaries").join(bin),
            base.join("resources").join("binaries").join(bin),
            base.join(bin),
            base.join("target").join("release").join(bin),
            base.join("target").join("debug").join(bin),
        ];
        for c in candidates {
            if c.is_file() {
                return Some(clean_path(c));
            }
        }
    }
    None
}

fn find_ui_dir(base_dirs: &[PathBuf]) -> Option<PathBuf> {
    for base in base_dirs {
        let candidates = [
            base.join("ui"),
            base.join("resources").join("ui"),
            base.join("..").join("ui"),
        ];
        for c in candidates {
            if c.join("index.html").is_file() {
                return Some(clean_path(c));
            }
        }
    }
    None
}

#[cfg(not(test))]
fn collect_base_dirs(app: &AppHandle) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(res) = app.path().resource_dir() {
        dirs.push(clean_path(res));
    }
    if let Ok(exe) = env::current_exe() {
        if let Some(parent) = exe.parent() {
            dirs.push(clean_path(parent.to_path_buf()));
            if let Some(gp) = parent.parent() {
                dirs.push(clean_path(gp.to_path_buf()));
                if let Some(ggp) = gp.parent() {
                    dirs.push(clean_path(ggp.to_path_buf()));
                }
            }
        }
    }
    if let Ok(cwd) = env::current_dir() {
        dirs.push(clean_path(cwd));
    }
    dirs
}

#[cfg(not(test))]
fn spawn_sidecar(app: &AppHandle, port: u16) -> Result<Child, String> {
    let dirs = collect_base_dirs(app);
    let binary = find_sidecar_binary(&dirs)
        .ok_or_else(|| format!("could not locate bundled {}", sidecar_binary_name()))?;
    let ui_dir = find_ui_dir(&dirs);
    let workdir = resolve_writable_workdir(env::current_dir().ok());

    let stderr_stdio = open_sidecar_log()
        .map(Stdio::from)
        .unwrap_or_else(Stdio::null);

    let mut cmd = Command::new(&binary);
    cmd.arg("ui")
        .arg("--host")
        .arg(DEFAULT_HOST)
        .arg("--port")
        .arg(port.to_string())
        .arg("--workdir")
        .arg(&workdir)
        .arg("--restore-workdir")
        .env("SWEAT_DESKTOP", "1")
        .current_dir(&workdir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr_stdio);

    if let Some(ui) = ui_dir {
        cmd.env("SWEAT_UI_DIR", &ui);
        cmd.arg("--ui-dir").arg(ui);
    }

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    cmd.spawn()
        .map_err(|e| format!("failed to launch {}: {}", binary.display(), e))
}

#[cfg(not(test))]
fn setup_tray(app: &AppHandle) -> tauri::Result<()> {
    let show = MenuItem::with_id(app, "show", "Open Sweat Harness", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit Sweat Harness", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &quit])?;

    let mut builder = TrayIconBuilder::new()
        .menu(&menu)
        .tooltip("Sweat Harness — Written in Blood and Sweat")
        .on_menu_event(|app, event| match event.id().as_ref() {
            "show" => {
                if let Some(win) = app.get_webview_window("main") {
                    let _ = win.show();
                    let _ = win.unminimize();
                    let _ = win.set_focus();
                }
            }
            "quit" => {
                if let Some(state) = app.try_state::<SidecarState>() {
                    state.terminate();
                }
                app.exit(0);
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let app = tray.app_handle();
                if let Some(win) = app.get_webview_window("main") {
                    let _ = win.show();
                    let _ = win.unminimize();
                    let _ = win.set_focus();
                }
            }
        });

    if let Some(icon) = app.default_window_icon().cloned() {
        builder = builder.icon(icon);
    }
    let _ = builder.build(app)?;
    Ok(())
}

#[cfg(not(test))]
fn wait_for_health(app: &AppHandle, port: u16) -> bool {
    for _ in 0..HEALTH_POLL_ATTEMPTS {
        if is_sidecar_healthy(port) {
            return true;
        }
        if app.state::<SidecarState>().is_shutting_down()
            || app.state::<SidecarState>().has_exited()
        {
            return false;
        }
        std::thread::sleep(HEALTH_POLL_INTERVAL);
    }
    false
}

#[cfg(not(test))]
fn navigate_main(app: &AppHandle, raw_url: &str) {
    if let Some(win) = app.get_webview_window("main") {
        if let Ok(url) = Url::parse(raw_url) {
            let _ = win.navigate(url);
        }
    }
}

#[cfg(not(test))]
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let app = tauri::Builder::default()
        .manage(SidecarState::default())
        .setup(|app| {
            let handle = app.handle().clone();
            let _ = setup_tray(&handle);

            let resolution = resolve_port_from_env(env::var("SWEAT_HARNESS_PORT").ok().as_deref());
            let initial_port = resolution.port();
            let already_up = resolution.allow_attach_existing() && is_sidecar_healthy(initial_port);

            let mut launch_err: Option<String> = None;
            if !already_up {
                match spawn_sidecar(&handle, initial_port) {
                    Ok(child) => {
                        handle.state::<SidecarState>().set_child(child);
                    }
                    Err(err) => {
                        append_sidecar_log(&format!("initial launch failed: {err}"));
                        launch_err = Some(err);
                    }
                }
            }

            let handle_bg = handle.clone();
            std::thread::spawn(move || {
                let mut current_port = initial_port;
                let mut tracker = RestartTracker::new(MAX_RESTARTS_IN_WINDOW, RESTART_WINDOW);

                if let Some(err) = launch_err {
                    let fallback = error_recovery_data_url(
                        "Não foi possível iniciar o motor do Sweat Harness",
                        &err,
                        &sidecar_log_path(),
                    );
                    navigate_main(&handle_bg, &fallback);
                    return;
                }

                if wait_for_health(&handle_bg, current_port) {
                    navigate_main(&handle_bg, &sidecar_url(current_port));
                } else if !handle_bg.state::<SidecarState>().is_shutting_down() {
                    append_sidecar_log(&format!(
                        "sidecar failed initial health check on port {current_port}"
                    ));
                    let fallback = error_recovery_data_url(
                        "O Sweat Harness demorou para responder",
                        "O processo local encerrou ou não abriu a porta HTTP esperada.",
                        &sidecar_log_path(),
                    );
                    navigate_main(&handle_bg, &fallback);
                }

                if already_up {
                    return;
                }

                // Watchdog: if the sidecar exits unexpectedly while the window is still open,
                // restart it automatically instead of leaving a dead/blank window.
                loop {
                    std::thread::sleep(WATCHDOG_INTERVAL);
                    let st = handle_bg.state::<SidecarState>();
                    if st.is_shutting_down() {
                        return;
                    }
                    let Some(code) = st.take_exit_code() else {
                        continue;
                    };
                    if st.is_shutting_down() {
                        return;
                    }
                    append_sidecar_log(&format!(
                        "sidecar exited unexpectedly (code={code:?}); attempting recovery"
                    ));
                    if !tracker.record_and_allow(Instant::now()) {
                        append_sidecar_log("restart budget exhausted; showing recovery notice");
                        let fallback = error_recovery_data_url(
                            "O motor do Sweat Harness foi encerrado inesperadamente",
                            "Várias tentativas de reinício automático falharam. O app permaneceu aberto para você inspecionar o log.",
                            &sidecar_log_path(),
                        );
                        navigate_main(&handle_bg, &fallback);
                        return;
                    }
                    std::thread::sleep(tracker.backoff());
                    if st.is_shutting_down() {
                        return;
                    }
                    // Prefer the same port so bookmarks/proxy URL stay stable; fall back to a fresh port if busy.
                    let next_port = if TcpListener::bind((DEFAULT_HOST, current_port)).is_ok() {
                        current_port
                    } else {
                        allocate_ephemeral_port().unwrap_or(current_port)
                    };
                    match spawn_sidecar(&handle_bg, next_port) {
                        Ok(child) => {
                            st.set_child(child);
                            current_port = next_port;
                            if wait_for_health(&handle_bg, current_port) {
                                append_sidecar_log(&format!(
                                    "sidecar recovered on port {current_port}"
                                ));
                                navigate_main(&handle_bg, &sidecar_url(current_port));
                            }
                        }
                        Err(err) => {
                            append_sidecar_log(&format!("respawn failed: {err}"));
                        }
                    }
                }
            });

            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { .. } = event {
                if let Some(state) = window.app_handle().try_state::<SidecarState>() {
                    state.terminate();
                }
            }
        })
        .build(tauri::generate_context!())
        .expect("failed to build Sweat Harness desktop app");

    app.run(|app_handle, event| {
        if let RunEvent::ExitRequested { .. } | RunEvent::Exit = event {
            if let Some(state) = app_handle.try_state::<SidecarState>() {
                state.terminate();
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_and_invalid_ports() {
        assert_eq!(parse_port("3444"), Some(3444));
        assert_eq!(parse_port("0"), None);
        assert_eq!(parse_port("abc"), None);
    }

    #[test]
    fn resolves_ephemeral_port_by_default() {
        let res = resolve_port_from_env(None);
        assert!(matches!(res, PortResolution::Ephemeral(p) if p > 0));
        assert!(!res.allow_attach_existing());
    }

    #[test]
    fn resolves_explicit_port_when_env_set() {
        let res = resolve_port_from_env(Some("3999"));
        assert_eq!(res, PortResolution::Explicit(3999));
        assert!(res.allow_attach_existing());
    }

    #[test]
    fn validates_http_200_health_response() {
        assert!(is_http_200_status("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n"));
        assert!(!is_http_200_status("HTTP/1.1 500 Internal Server Error\r\n"));
        assert!(!is_http_200_status(""));
    }

    #[test]
    fn strips_windows_verbatim_prefix() {
        assert_eq!(strip_verbatim_prefix_str(r"\\?\C:\Sweat\bin"), r"C:\Sweat\bin");
        assert_eq!(strip_verbatim_prefix_str(r"\\?\UNC\srv\share"), r"\\srv\share");
    }

    #[test]
    fn terminate_takes_down_the_whole_process_tree() {
        // The launcher starts a grandchild that would write the marker a moment later.
        let marker = env::temp_dir().join(format!("sweat-tree-{}.txt", std::process::id()));
        let _ = fs::remove_file(&marker);
        #[cfg(windows)]
        let mut child = {
            use std::os::windows::process::CommandExt;
            Command::new("cmd")
                .raw_arg(format!("/C cmd /C \"ping -n 3 127.0.0.1 >nul & echo x > {}\"", marker.display()))
                .stdout(Stdio::null())
                .spawn()
                .unwrap()
        };
        #[cfg(unix)]
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        std::thread::sleep(Duration::from_millis(500));
        terminate_child(&mut child);
        assert!(matches!(child.try_wait(), Ok(Some(_))));
        std::thread::sleep(Duration::from_millis(3000));
        assert!(!marker.exists());
    }

    #[test]
    fn detects_readonly_install_dirs() {
        assert!(is_read_only_install_dir(Path::new(r"C:\Program Files\Sweat Harness")));
        assert!(!is_read_only_install_dir(Path::new(r"C:\Users\dev\Projects\app")));
    }

    #[test]
    fn restart_tracker_caps_crash_loops_within_window() {
        let mut tracker = RestartTracker::new(2, Duration::from_secs(60));
        let t0 = Instant::now();
        assert!(tracker.record_and_allow(t0));
        assert!(tracker.record_and_allow(t0 + Duration::from_secs(5)));
        assert!(!tracker.record_and_allow(t0 + Duration::from_secs(10)));
        assert!(tracker.record_and_allow(t0 + Duration::from_secs(66)));
    }

    #[test]
    fn recovery_page_escapes_html_and_builds_data_url() {
        let url = error_recovery_data_url("Falha <teste>", "a & b", Path::new(r"C:\tmp\sidecar.log"));
        assert!(url.starts_with("data:text/html;charset=utf-8,"));
        assert!(!url.contains("<teste>"));
    }

    #[test]
    fn sidecar_state_marks_shutting_down_on_terminate() {
        let st = SidecarState::default();
        assert!(!st.is_shutting_down());
        st.terminate();
        assert!(st.is_shutting_down());
    }
}
