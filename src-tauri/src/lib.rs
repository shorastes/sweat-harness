#![cfg_attr(test, allow(dead_code, unused_imports))]

use std::env;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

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

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Default)]
pub struct SidecarState {
    child: Mutex<Option<Child>>,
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

    fn terminate(&self) {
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

    let mut cmd = Command::new(&binary);
    cmd.arg("ui")
        .arg("--host")
        .arg(DEFAULT_HOST)
        .arg("--port")
        .arg(port.to_string())
        .arg("--workdir")
        .arg(&workdir)
        .arg("--restore-workdir")
        .current_dir(&workdir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    if let Some(ui) = ui_dir {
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
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let app = tauri::Builder::default()
        .manage(SidecarState::default())
        .setup(|app| {
            let handle = app.handle().clone();
            let _ = setup_tray(&handle);

            let resolution = resolve_port_from_env(env::var("SWEAT_HARNESS_PORT").ok().as_deref());
            let port = resolution.port();
            let already_up = resolution.allow_attach_existing() && is_sidecar_healthy(port);

            if !already_up {
                match spawn_sidecar(&handle, port) {
                    Ok(child) => {
                        handle.state::<SidecarState>().set_child(child);
                    }
                    Err(err) => {
                        eprintln!("Sweat Harness sidecar launch error: {err}");
                    }
                }
            }

            let target_url = sidecar_url(port);
            let handle_bg = handle.clone();
            std::thread::spawn(move || {
                for _ in 0..HEALTH_POLL_ATTEMPTS {
                    if is_sidecar_healthy(port) {
                        if let Some(win) = handle_bg.get_webview_window("main") {
                            if let Ok(url) = Url::parse(&target_url) {
                                let _ = win.navigate(url);
                            }
                        }
                        return;
                    }
                    if handle_bg.state::<SidecarState>().has_exited() {
                        break;
                    }
                    std::thread::sleep(HEALTH_POLL_INTERVAL);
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
}
