use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;

use crate::config::harness_data_dir;
use crate::proc::atomic_write;

pub fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn new_id(prefix: &str) -> String {
    let ts = now_epoch_ms();
    let pid = std::process::id();
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{}_{:x}_{:x}_{}", prefix, ts, pid, seq)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarnessEvent {
    pub id: String,
    pub ts_ms: u64,
    pub kind: String,
    pub session_id: Option<String>,
    pub payload: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InboxDelivery {
    Input,
    Steer,
    Control,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InboxItem {
    pub id: String,
    pub session_id: String,
    pub delivery: InboxDelivery,
    pub text: String,
    pub created_at_ms: u64,
    pub delivered: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionMessage {
    pub id: String,
    pub role: String, // "system" | "user" | "assistant" | "tool"
    pub content: String,
    #[serde(default)]
    pub tool_name: Option<String>,
    #[serde(default)]
    pub tool_call_id: Option<String>,
    /// Tool calls requested by an assistant message; APIs reject tool results without them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<crate::providers::ParsedToolCall>,
    /// Worker that produced an assistant message, and the failover path taken to reach it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<String>,
    /// Workspace snapshot taken before a user message was processed; "undo" goes back to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<String>,
    /// Optional message mode tag (e.g. "plan" for read-only architectural plans).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default)]
    pub tokens_est: u64,
    #[serde(default)]
    pub cost_usd: f64,
    pub created_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerAttempt {
    pub attempt_index: u32,
    pub worker_id: String,
    pub worker_type: String,
    pub model: String,
    pub status: String, // "completed" | "rate_limited" | "failed" | "skipped"
    pub http_status: u16,
    pub exit_code: i32,
    pub failover_triggered: bool,
    pub error_message: String,
    pub partial_output: String,
    pub elapsed_ms: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    #[serde(default)]
    pub cost_usd: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRecord {
    pub id: String,
    pub title: String,
    pub workdir: String,
    pub profile: String,
    pub status: String, // "idle" | "running" | "completed" | "failed" | "rate_limited"
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    #[serde(default)]
    pub messages: Vec<SessionMessage>,
    #[serde(default)]
    pub inbox: Vec<InboxItem>,
    #[serde(default)]
    pub attempts: Vec<WorkerAttempt>,
    #[serde(default)]
    pub failover_timeline: String,
    #[serde(default)]
    pub snapshots: Vec<String>,
    #[serde(default)]
    pub total_prompt_tokens: u64,
    #[serde(default)]
    pub total_completion_tokens: u64,
    #[serde(default)]
    pub total_cache_read_tokens: u64,
    #[serde(default)]
    pub total_cache_saved_usd: f64,
    #[serde(default)]
    pub total_cost_usd: f64,
    #[serde(default)]
    pub pinned: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProbedRouterRecord {
    pub router_id: String,
    pub base_url: String,
    pub endpoint_used: String,
    pub provider_format: String,
    pub models: Vec<String>,
    pub probed_at_ms: u64,
    pub elapsed_ms: u64,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryEntry {
    pub id: String,
    pub ts_ms: u64,
    pub session_id: Option<String>,
    pub category: String, // "tool" | "mcp" | "proxy" | "failover" | "swarm" | "image" | "snapshot"
    pub name: String,
    pub status: String,
    pub elapsed_ms: u64,
    pub tokens: u64,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedApproval {
    pub action: String,
    pub resource: String,
    pub effect: String, // "allow" | "deny"
    pub created_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeneratedImageRecord {
    pub id: String,
    pub ts_ms: u64,
    pub provider: String,
    pub model: String,
    pub prompt: String,
    pub aspect_ratio: String,
    pub output_path: String,
    pub bytes: u64,
}

/// Pure-Rust durable file/JSONL store rooted at `~/.sweat/harness/`.
#[derive(Clone)]
pub struct HarnessStore {
    root: PathBuf,
    events_tx: broadcast::Sender<HarnessEvent>,
    io_lock: Arc<Mutex<()>>,
}

impl HarnessStore {
    pub fn open_default() -> Result<Self, String> {
        Self::open(harness_data_dir())
    }

    pub fn open(root: PathBuf) -> Result<Self, String> {
        fs::create_dir_all(root.join("sessions"))
            .map_err(|e| format!("failed to create sessions dir: {}", e))?;
        fs::create_dir_all(root.join("snapshots"))
            .map_err(|e| format!("failed to create snapshots dir: {}", e))?;
        fs::create_dir_all(root.join("tool-outputs"))
            .map_err(|e| format!("failed to create tool-outputs dir: {}", e))?;
        fs::create_dir_all(root.join("attachments"))
            .map_err(|e| format!("failed to create attachments dir: {}", e))?;
        let (events_tx, _) = broadcast::channel(8192);
        Ok(Self {
            root,
            events_tx,
            io_lock: Arc::new(Mutex::new(())),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn subscribe(&self) -> broadcast::Receiver<HarnessEvent> {
        self.events_tx.subscribe()
    }

    pub fn emit(&self, kind: &str, session_id: Option<String>, payload: serde_json::Value) {
        let ev = HarnessEvent {
            id: new_id("evt"),
            ts_ms: now_epoch_ms(),
            kind: kind.to_string(),
            session_id,
            payload,
        };
        let _ = self.events_tx.send(ev);
    }

    // ---- Sessions & Durable Inbox ----

    fn session_path(&self, id: &str) -> PathBuf {
        // Ids arrive from HTTP clients; anything but a plain file name must not reach the disk.
        let id: String = id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
            .collect();
        self.root.join("sessions").join(format!("{}.json", id))
    }

    pub fn save_session(&self, session: &SessionRecord) -> Result<(), String> {
        let _guard = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        let path = self.session_path(&session.id);
        let body = serde_json::to_string_pretty(session)
            .map_err(|e| format!("serialize session error: {}", e))?;
        atomic_write(&path, body.as_bytes())
    }

    pub fn load_session(&self, id: &str) -> Result<SessionRecord, String> {
        let _guard = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        let path = self.session_path(id);
        Self::read_session_file(&path, id)
    }

    fn read_session_file(path: &Path, label: &str) -> Result<SessionRecord, String> {
        let mut last_err = None;
        for attempt in 0..6u64 {
            match fs::read_to_string(path) {
                Ok(raw) => {
                    return serde_json::from_str(&raw)
                        .map_err(|e| format!("corrupt session {}: {}", label, e));
                }
                Err(e) => {
                    let transient = e.kind() == std::io::ErrorKind::PermissionDenied
                        || matches!(e.raw_os_error(), Some(5 | 32 | 33));
                    last_err = Some(e);
                    if !transient || attempt == 5 {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(15 * (attempt + 1)));
                }
            }
        }
        Err(format!(
            "session {} not found: {}",
            label,
            last_err.map(|e| e.to_string()).unwrap_or_default()
        ))
    }

    pub fn delete_session(&self, id: &str) -> Result<(), String> {
        let _guard = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        let path = self.session_path(id);
        if path.exists() {
            fs::remove_file(&path).map_err(|e| format!("failed to delete session {}: {}", id, e))?;
        }
        Ok(())
    }

    pub fn list_sessions(&self, limit: usize) -> Vec<SessionRecord> {
        // Hold io_lock so concurrent save_session atomic renames on Windows never cause
        // transient PermissionDenied/sharing-violation drops in the sidebar list.
        let _guard = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        let dir = self.root.join("sessions");
        let mut out = Vec::new();
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.extension().and_then(|s| s.to_str()) == Some("json") {
                    let label = p
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("session");
                    if let Ok(rec) = Self::read_session_file(&p, label) {
                        out.push(rec);
                    }
                }
            }
        }
        out.sort_by(|a, b| b.updated_at_ms.cmp(&a.updated_at_ms));
        out.truncate(limit);
        out
    }

    /// A crash or forced quit leaves sessions marked as running; nothing can be running at startup.
    pub fn recover_interrupted(&self) {
        for mut s in self.list_sessions(usize::MAX) {
            if s.status == "running" {
                s.status = "interrupted".into();
                let _ = self.save_session(&s);
            }
        }
    }

    /// Idempotent durable prompt admission (OpenCode SessionInbox semantics):
    /// reusing an item ID in the same session with the same delivery mode returns the original item.
    pub fn enqueue_inbox(
        &self,
        session_id: &str,
        item_id: Option<String>,
        delivery: InboxDelivery,
        text: String,
    ) -> Result<InboxItem, String> {
        let mut session = self.load_session(session_id)?;
        let id = item_id.unwrap_or_else(|| new_id("inb"));
        if let Some(existing) = session.inbox.iter().find(|i| i.id == id) {
            if existing.delivery != delivery {
                return Err(format!("inbox id {} lifecycle conflict", id));
            }
            return Ok(existing.clone());
        }
        let item = InboxItem {
            id,
            session_id: session_id.to_string(),
            delivery,
            text,
            created_at_ms: now_epoch_ms(),
            delivered: false,
        };
        session.inbox.push(item.clone());
        session.updated_at_ms = now_epoch_ms();
        self.save_session(&session)?;
        self.emit(
            "session.inbox.enqueued",
            Some(session_id.to_string()),
            serde_json::to_value(&item).unwrap_or_default(),
        );
        Ok(item)
    }

    // ---- Probed Router Models Cache ----

    fn router_cache_path(&self) -> PathBuf {
        self.root.join("router_models.json")
    }

    pub fn load_probed_routers(&self) -> BTreeMap<String, ProbedRouterRecord> {
        let p = self.router_cache_path();
        fs::read_to_string(p)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save_probed_router(&self, rec: ProbedRouterRecord) -> Result<(), String> {
        {
            let _guard = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
            let mut map = self.load_probed_routers();
            map.insert(rec.router_id.clone(), rec.clone());
            let body = serde_json::to_string_pretty(&map)
                .map_err(|e| format!("serialize router cache error: {}", e))?;
            atomic_write(&self.router_cache_path(), body.as_bytes())?;
        }
        self.emit(
            "router.probed",
            None,
            serde_json::to_value(&rec).unwrap_or_default(),
        );
        Ok(())
    }

    // ---- Saved Approvals (Fallback permission layer) ----

    fn approvals_path(&self) -> PathBuf {
        self.root.join("approvals.json")
    }

    pub fn load_approvals(&self) -> Vec<SavedApproval> {
        fs::read_to_string(self.approvals_path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn add_approval(&self, action: &str, resource: &str, effect: &str) -> Result<(), String> {
        let _guard = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut all = self.load_approvals();
        all.retain(|a| !(a.action == action && a.resource == resource));
        all.push(SavedApproval {
            action: action.to_string(),
            resource: resource.to_string(),
            effect: effect.to_string(),
            created_at_ms: now_epoch_ms(),
        });
        let body = serde_json::to_string_pretty(&all)
            .map_err(|e| format!("serialize approvals error: {}", e))?;
        atomic_write(&self.approvals_path(), body.as_bytes())
    }

    pub fn remove_approval(&self, action: &str, resource: &str) -> Result<(), String> {
        let _guard = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut all = self.load_approvals();
        all.retain(|a| !(a.action == action && a.resource == resource));
        let body = serde_json::to_string_pretty(&all).map_err(|e| e.to_string())?;
        atomic_write(&self.approvals_path(), body.as_bytes())
    }

    // ---- Telemetry Log (JSONL) ----

    fn telemetry_path(&self) -> PathBuf {
        self.root.join("telemetry.jsonl")
    }

    pub fn record_telemetry(&self, entry: TelemetryEntry) {
        if let Ok(line) = serde_json::to_string(&entry) {
            if let Ok(mut f) = OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.telemetry_path())
            {
                let _ = writeln!(f, "{}", line);
            }
        }
        self.emit(
            "telemetry.recorded",
            entry.session_id.clone(),
            serde_json::to_value(&entry).unwrap_or_default(),
        );
    }

    pub fn list_telemetry(&self, limit: usize) -> Vec<TelemetryEntry> {
        let raw = fs::read_to_string(self.telemetry_path()).unwrap_or_default();
        let mut items: Vec<TelemetryEntry> = raw
            .lines()
            .filter_map(|l| serde_json::from_str::<TelemetryEntry>(l).ok())
            .collect();
        items.reverse();
        items.truncate(limit);
        items
    }

    // ---- Generated Images Log ----

    fn images_path(&self) -> PathBuf {
        self.root.join("images.jsonl")
    }

    pub fn record_image(&self, rec: GeneratedImageRecord) {
        if let Ok(line) = serde_json::to_string(&rec) {
            if let Ok(mut f) = OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.images_path())
            {
                let _ = writeln!(f, "{}", line);
            }
        }
        self.emit(
            "image.generated",
            None,
            serde_json::to_value(&rec).unwrap_or_default(),
        );
    }

    pub fn list_images(&self, limit: usize) -> Vec<GeneratedImageRecord> {
        let raw = fs::read_to_string(self.images_path()).unwrap_or_default();
        let mut items: Vec<GeneratedImageRecord> = raw
            .lines()
            .filter_map(|l| serde_json::from_str::<GeneratedImageRecord>(l).ok())
            // A deleted project takes its pictures with it; a record without a file would only
            // render as a broken image and a 404 in the gallery.
            .filter(|i| Path::new(&i.output_path).is_file())
            .collect();
        items.reverse();
        items.truncate(limit);
        items
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inbox_idempotency_and_conflict() {
        let tmp = std::env::temp_dir().join(new_id("sweat_store_test"));
        let store = HarnessStore::open(tmp.clone()).unwrap();
        let sess = SessionRecord {
            id: "sess_1".into(),
            title: "Test".into(),
            workdir: ".".into(),
            profile: "default-coder".into(),
            status: "idle".into(),
            created_at_ms: now_epoch_ms(),
            updated_at_ms: now_epoch_ms(),
            messages: vec![],
            inbox: vec![],
            attempts: vec![],
            failover_timeline: String::new(),
            snapshots: vec![],
            total_prompt_tokens: 0,
            total_completion_tokens: 0,
            total_cache_read_tokens: 0,
            total_cache_saved_usd: 0.0,
            total_cost_usd: 0.0,
            pinned: false,
        };
        store.save_session(&sess).unwrap();

        let first = store
            .enqueue_inbox("sess_1", Some("msg_a".into()), InboxDelivery::Input, "hello".into())
            .unwrap();
        let retry = store
            .enqueue_inbox("sess_1", Some("msg_a".into()), InboxDelivery::Input, "different".into())
            .unwrap();
        assert_eq!(first.text, retry.text);

        let conflict = store.enqueue_inbox(
            "sess_1",
            Some("msg_a".into()),
            InboxDelivery::Steer,
            "steer".into(),
        );
        assert!(conflict.is_err());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn list_images_hides_records_whose_file_is_gone() {
        let tmp = std::env::temp_dir().join(new_id("sweat_store_images_test"));
        let store = HarnessStore::open(tmp.clone()).unwrap();
        let keep = tmp.join("keep.png");
        fs::write(&keep, b"png").unwrap();
        let record = |id: &str, path: &Path| GeneratedImageRecord {
            id: id.into(),
            ts_ms: 0,
            provider: "test".into(),
            model: "test".into(),
            prompt: "p".into(),
            aspect_ratio: "1:1".into(),
            output_path: path.to_string_lossy().into(),
            bytes: 3,
        };
        store.record_image(record("img_keep", &keep));
        store.record_image(record("img_gone", &tmp.join("deleted.png")));
        let listed: Vec<String> = store.list_images(10).into_iter().map(|r| r.id).collect();
        assert_eq!(listed, vec!["img_keep".to_string()]);
        let _ = fs::remove_dir_all(&tmp);
    }
}
