//! Per-run plumbing: cancellation, interactive approvals and live event emission.

use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::{oneshot, watch};

use crate::store::{new_id, now_epoch_ms, HarnessStore};

/// Partial output kept in memory for clients that reconnect mid-run.
const MAX_LIVE_OUTPUT: usize = 512 * 1024;

#[derive(Clone)]
pub struct CancelToken {
    tx: Arc<watch::Sender<bool>>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self {
            tx: Arc::new(watch::channel(false).0),
        }
    }
    pub fn cancel(&self) {
        self.tx.send_replace(true);
    }
    pub fn is_cancelled(&self) -> bool {
        *self.tx.borrow()
    }
    pub async fn cancelled(&self) {
        let mut rx = self.tx.subscribe();
        // `self` holds the sender, so this can only resolve by the value turning true.
        let _ = rx.wait_for(|v| *v).await;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    AllowOnce,
    AllowAlways,
    Deny,
}

#[derive(Debug, Clone, Serialize)]
pub struct ApprovalRequest {
    pub approval_id: String,
    pub run_id: String,
    pub action: String,
    pub resource: String,
    pub detail: String,
    /// Saved as the permission rule when the user picks "always".
    pub pattern: String,
}

struct PendingApproval {
    request: ApprovalRequest,
    reply: oneshot::Sender<(Decision, Option<String>)>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LiveTool {
    pub id: String,
    pub name: String,
    pub detail: String,
    pub status: String,
    pub output: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct RunLive {
    pub worker: String,
    pub output: String,
    pub tools: Vec<LiveTool>,
}

struct RunEntry {
    kind: String,
    session_id: Option<String>,
    prompt: String,
    started_at_ms: u64,
    cancel: CancelToken,
    live: RunLive,
    approvals: HashMap<String, PendingApproval>,
}

/// Registry of active runs, shared by the HTTP server and every [`RunCtx`].
#[derive(Clone, Default)]
pub struct RunManager {
    runs: Arc<Mutex<HashMap<String, RunEntry>>>,
}

impl RunManager {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, RunEntry>> {
        self.runs.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Registers a run. A session can only have one active run, otherwise two turns would
    /// interleave their writes to the same transcript.
    pub fn start(
        &self,
        kind: &str,
        run_id: Option<String>,
        session_id: Option<String>,
        prompt: &str,
    ) -> Result<(String, CancelToken), String> {
        let mut runs = self.lock();
        if let Some(sid) = &session_id {
            if runs.values().any(|r| r.session_id.as_ref() == Some(sid)) {
                return Err("esta conversa já tem uma execução em andamento".into());
            }
        }
        let run_id = run_id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| new_id("run"));
        if runs.contains_key(&run_id) {
            return Err("run_id já está em uso".into());
        }
        let cancel = CancelToken::new();
        runs.insert(
            run_id.clone(),
            RunEntry {
                kind: kind.into(),
                session_id,
                prompt: prompt.chars().take(400).collect(),
                started_at_ms: now_epoch_ms(),
                cancel: cancel.clone(),
                live: RunLive::default(),
                approvals: HashMap::new(),
            },
        );
        Ok((run_id, cancel))
    }

    pub fn finish(&self, run_id: &str) {
        self.lock().remove(run_id);
    }

    pub fn cancel(&self, run_id: &str) -> bool {
        match self.lock().get(run_id) {
            Some(r) => {
                r.cancel.cancel();
                true
            }
            None => false,
        }
    }

    pub fn cancel_session(&self, session_id: &str) -> bool {
        let id = self
            .lock()
            .iter()
            .find(|(_, r)| r.session_id.as_deref() == Some(session_id))
            .map(|(id, _)| id.clone());
        id.is_some_and(|id| self.cancel(&id))
    }

    pub fn cancel_all(&self) -> usize {
        let runs = self.lock();
        runs.values().for_each(|r| r.cancel.cancel());
        runs.len()
    }

    pub fn list(&self) -> Vec<Value> {
        self.lock()
            .iter()
            .map(|(id, r)| {
                json!({
                    "run_id": id, "kind": r.kind, "session_id": r.session_id, "prompt": r.prompt,
                    "started_at_ms": r.started_at_ms, "live": r.live,
                    "approvals": r.approvals.values().map(|a| &a.request).collect::<Vec<_>>()
                })
            })
            .collect()
    }

    /// Registers a pending approval for an out-of-process caller (the `sweat-image` MCP server
    /// running inside a CLI agent) and returns a channel the caller can await for the decision.
    /// The request is visible in `/api/runs` and announced over SSE like any other approval.
    pub fn ask_external(
        &self,
        store: &HarnessStore,
        action: &str,
        resource: &str,
        detail: &str,
    ) -> (String, String, oneshot::Receiver<(Decision, Option<String>)>) {
        let request = ApprovalRequest {
            approval_id: new_id("apr"),
            run_id: new_id("mcp"),
            action: action.into(),
            resource: resource.into(),
            detail: detail.chars().take(4000).collect(),
            pattern: resource.into(),
        };
        let (tx, rx) = oneshot::channel();
        {
            let mut runs = self.lock();
            runs.insert(
                request.run_id.clone(),
                RunEntry {
                    kind: "mcp".into(),
                    session_id: None,
                    prompt: resource.chars().take(400).collect(),
                    started_at_ms: now_epoch_ms(),
                    cancel: CancelToken::new(),
                    live: RunLive::default(),
                    approvals: HashMap::from([(
                        request.approval_id.clone(),
                        PendingApproval { request: request.clone(), reply: tx },
                    )]),
                },
            );
        }
        store.emit(
            "run.approval_required",
            None,
            serde_json::to_value(&request).unwrap_or_default(),
        );
        (request.approval_id, request.run_id, rx)
    }

    pub fn decide(
        &self,
        approval_id: &str,
        decision: Decision,
        pattern: Option<String>,
    ) -> Result<(), String> {
        let mut runs = self.lock();
        let pending = runs
            .values_mut()
            .find_map(|r| r.approvals.remove(approval_id))
            .ok_or_else(|| "esta aprovação já foi respondida ou expirou".to_string())?;
        pending
            .reply
            .send((decision, pattern))
            .map_err(|_| "a execução já terminou".to_string())
    }
}

#[derive(Clone)]
pub enum Approver {
    /// Nobody can answer: ask-gated tools stay blocked.
    None,
    /// Approval cards in the Studio UI.
    Ui,
    /// Interactive terminal prompt.
    Tty,
}

#[derive(Clone)]
pub struct RunCtx {
    pub run_id: String,
    pub session_id: Option<String>,
    pub store: HarnessStore,
    pub manager: RunManager,
    pub cancel: CancelToken,
    pub approver: Approver,
    /// Turbo: ask-gated actions run without a prompt. Explicit `deny` rules still apply.
    pub turbo: bool,
    /// Forces CLI workers into their read-only mode (planning, reviews, worker tests).
    pub read_only: bool,
    pub proxy_url: Option<String>,
    /// Swarm lane that produced the event, so the UI does not mix lanes into the main answer.
    pub lane: Option<String>,
    /// Active Swarm ID when running inside a Universal Swarm lane.
    pub swarm_id: Option<String>,
    /// Shared Colony Board markdown file (`BOARD.md`) readable/appendable by CLI workers in a Swarm.
    pub swarm_board_path: Option<std::path::PathBuf>,
    /// This run was itself handed over by another agent, so it must not hand work over again.
    pub delegated: bool,
    /// The user asked for this image themselves (gallery or `/image` in chat): no approval card.
    pub user_asked_image: bool,
}

impl RunCtx {
    /// Context for callers without live consumers (proxy, tests, one-off CLI commands).
    pub fn detached(store: &HarnessStore) -> Self {
        Self {
            run_id: new_id("run"),
            session_id: None,
            store: store.clone(),
            manager: RunManager::default(),
            cancel: CancelToken::new(),
            approver: Approver::None,
            turbo: false,
            read_only: false,
            proxy_url: None,
            lane: None,
            swarm_id: None,
            swarm_board_path: None,
            delegated: false,
            user_asked_image: false,
        }
    }

    pub fn emit(&self, kind: &str, mut payload: Value) {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("run_id".into(), json!(self.run_id));
            if let Some(lane) = &self.lane {
                obj.insert("lane".into(), json!(lane));
            }
        }
        self.store.emit(kind, self.session_id.clone(), payload);
    }

    fn with_live(&self, f: impl FnOnce(&mut RunLive)) {
        if self.lane.is_some() {
            return;
        }
        if let Some(r) = self.manager.lock().get_mut(&self.run_id) {
            f(&mut r.live);
        }
    }

    pub fn attempt_started(&self, worker: &str, attempt: usize) {
        self.with_live(|l| l.worker = worker.to_string());
        self.emit(
            "run.attempt.started",
            json!({ "worker": worker, "attempt": attempt }),
        );
    }

    pub fn delta(&self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.with_live(|l| {
            if l.output.len() + text.len() <= MAX_LIVE_OUTPUT {
                l.output.push_str(text);
            }
        });
        self.emit("run.delta", json!({ "text": text }));
    }

    pub fn tool_started(&self, id: &str, name: &str, detail: &str) {
        let detail: String = detail.chars().take(600).collect();
        self.with_live(|l| {
            l.tools.push(LiveTool {
                id: id.into(),
                name: name.into(),
                detail: detail.clone(),
                status: "running".into(),
                output: String::new(),
            })
        });
        self.emit(
            "run.tool.started",
            json!({ "id": id, "name": name, "detail": detail }),
        );
    }

    pub fn tool_finished(&self, id: &str, ok: bool, output: &str) {
        let output: String = output.chars().take(4000).collect();
        self.with_live(|l| {
            if let Some(t) = l.tools.iter_mut().rev().find(|t| t.id == id) {
                t.status = if ok { "ok" } else { "error" }.into();
                t.output = output.clone();
            }
        });
        self.emit(
            "run.tool.finished",
            json!({ "id": id, "ok": ok, "output": output }),
        );
    }

    /// Drops the partial text of a failed attempt; the handoff packet already carries it.
    pub fn failover(&self, from: &str, to: &str, reason: &str) {
        self.with_live(|l| l.output.clear());
        self.emit(
            "run.failover",
            json!({ "from": from, "to": to, "reason": reason.chars().take(400).collect::<String>() }),
        );
    }

    /// Blocks until the user answers. Cancelling the run counts as a denial.
    pub async fn ask(&self, action: &str, resource: &str, detail: &str) -> Decision {
        match self.approver {
            Approver::None => Decision::Deny,
            Approver::Tty => self.ask_tty(action, resource, detail).await,
            Approver::Ui => self.ask_ui(action, resource, detail).await,
        }
    }

    fn remember(&self, action: &str, pattern: &str) {
        if let Err(e) = self.store.add_approval(action, pattern, "allow") {
            eprintln!("could not save approval: {}", e);
        }
    }

    async fn ask_ui(&self, action: &str, resource: &str, detail: &str) -> Decision {
        let request = ApprovalRequest {
            approval_id: new_id("apr"),
            run_id: self.run_id.clone(),
            action: action.into(),
            resource: resource.into(),
            detail: detail.chars().take(4000).collect(),
            pattern: resource.into(),
        };
        let (tx, rx) = oneshot::channel();
        {
            let mut runs = self.manager.lock();
            let Some(run) = runs.get_mut(&self.run_id) else {
                return Decision::Deny;
            };
            run.approvals.insert(
                request.approval_id.clone(),
                PendingApproval {
                    request: request.clone(),
                    reply: tx,
                },
            );
        }
        self.emit(
            "run.approval_required",
            serde_json::to_value(&request).unwrap_or_default(),
        );
        let (decision, pattern) = tokio::select! {
            r = rx => r.unwrap_or((Decision::Deny, None)),
            _ = self.cancel.cancelled() => {
                if let Some(run) = self.manager.lock().get_mut(&self.run_id) {
                    run.approvals.remove(&request.approval_id);
                }
                (Decision::Deny, None)
            }
        };
        if decision == Decision::AllowAlways {
            let pattern = pattern
                .filter(|p| !p.trim().is_empty())
                .unwrap_or_else(|| resource.to_string());
            self.remember(action, &pattern);
        }
        self.emit(
            "run.approval_resolved",
            json!({
                "approval_id": request.approval_id,
                "decision": match decision {
                    Decision::AllowOnce => "once",
                    Decision::AllowAlways => "always",
                    Decision::Deny => "deny",
                }
            }),
        );
        decision
    }

    async fn ask_tty(&self, action: &str, resource: &str, detail: &str) -> Decision {
        eprintln!("\n[permission] {} -> {}\n{}", action, resource, detail);
        eprint!("Allow? [y] once / [a] always / [N] deny: ");
        let answer = tokio::task::spawn_blocking(|| {
            let mut line = String::new();
            let _ = std::io::stdin().read_line(&mut line);
            line.trim().to_ascii_lowercase()
        })
        .await
        .unwrap_or_default();
        match answer.as_str() {
            "y" | "yes" | "s" | "sim" => Decision::AllowOnce,
            "a" | "always" => {
                self.remember(action, resource);
                Decision::AllowAlways
            }
            _ => Decision::Deny,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ui_ctx(dir: &std::path::Path) -> RunCtx {
        let store = HarnessStore::open(dir.to_path_buf()).unwrap();
        let mut ctx = RunCtx::detached(&store);
        let (id, cancel) = ctx
            .manager
            .start("chat", None, Some("s1".into()), "p")
            .unwrap();
        ctx.run_id = id;
        ctx.cancel = cancel;
        ctx.session_id = Some("s1".into());
        ctx.approver = Approver::Ui;
        ctx
    }

    async fn wait_approval(m: &RunManager) -> String {
        loop {
            if let Some(id) = m.list()[0]["approvals"][0]["approval_id"].as_str() {
                return id.to_string();
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn approval_waits_for_decision_and_remembers_always() {
        let dir = std::env::temp_dir().join(new_id("sweat_apr"));
        let ctx = ui_ctx(&dir);
        let mgr = ctx.manager.clone();
        let c2 = ctx.clone();
        let task = tokio::spawn(async move { c2.ask("shell", "git push", "").await });
        let id = wait_approval(&mgr).await;
        mgr.decide(&id, Decision::AllowAlways, Some("git *".into()))
            .unwrap();
        assert_eq!(task.await.unwrap(), Decision::AllowAlways);
        assert_eq!(ctx.store.load_approvals()[0].resource, "git *");
        assert!(mgr.decide(&id, Decision::Deny, None).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn external_approval_is_announced_tracked_and_resolved() {
        let dir = std::env::temp_dir().join(new_id("sweat_apr"));
        let store = HarnessStore::open(dir.clone()).unwrap();
        let mgr = RunManager::default();
        let mut events = store.subscribe();
        let (approval_id, run_id, rx) = mgr.ask_external(&store, "generate_image", "gemini", "um gato");
        let ev = events.recv().await.unwrap();
        assert_eq!(ev.kind, "run.approval_required");
        assert_eq!(ev.payload["action"], "generate_image");
        assert_eq!(ev.payload["run_id"], run_id.as_str());
        let listed = mgr.list();
        assert_eq!(listed[0]["kind"], "mcp");
        assert_eq!(listed[0]["approvals"][0]["approval_id"], approval_id.as_str());
        mgr.decide(&approval_id, Decision::AllowOnce, None).unwrap();
        let (decision, _) = rx.await.unwrap();
        assert_eq!(decision, Decision::AllowOnce);
        mgr.finish(&run_id);
        assert!(mgr.list().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn cancelling_resolves_pending_approval_as_deny() {
        let dir = std::env::temp_dir().join(new_id("sweat_apr"));
        let ctx = ui_ctx(&dir);
        let c2 = ctx.clone();
        let task = tokio::spawn(async move { c2.ask("shell", "x", "").await });
        wait_approval(&ctx.manager).await;
        assert!(ctx.manager.cancel(&ctx.run_id));
        assert_eq!(task.await.unwrap(), Decision::Deny);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn one_active_run_per_session() {
        let m = RunManager::default();
        let (id, _) = m.start("chat", None, Some("s".into()), "a").unwrap();
        assert!(m.start("chat", None, Some("s".into()), "b").is_err());
        m.finish(&id);
        assert!(m.start("chat", None, Some("s".into()), "b").is_ok());
    }
}
