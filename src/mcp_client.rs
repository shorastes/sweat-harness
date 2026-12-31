//! Lightweight pure-Rust Model Context Protocol (MCP) Client for API & Local LLM workers.
//!
//! Supports both:
//! - **stdio** servers (`command` + `args`, JSON-RPC 2.0 over newline-delimited stdin/stdout)
//! - **Streamable HTTP** servers (`url`, JSON-RPC 2.0 over HTTP POST with `application/json` or SSE)
//!
//! Designed for **deferred tool loading** (`mcp_list_tools` + `mcp_call_tool`) so enabling dozens
//! of Sweat Hub MCP servers never bloats the prompt context or invalidates prompt caches.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::config::{HarnessManifest, HubMcpRef};
use crate::context::targets_harness;
use crate::proc::{kill_tree, tokio_command};
use crate::providers::build_http_client;

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";
const MCP_TIMEOUT: Duration = Duration::from_secs(25);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpToolInfo {
    pub server_id: String,
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub input_schema: Value,
}

/// Resolves `${ENV_VAR}` and `{secret:NAME}` placeholders from the Key Vault or host environment.
pub fn resolve_mcp_value(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if raw[i..].starts_with("{secret:") {
            if let Some(end) = raw[i + 8..].find('}') {
                let name = raw[i + 8..i + 8 + end].trim();
                if let Some(val) = crate::secrets::resolve(name) {
                    out.push_str(&val);
                }
                i += 8 + end + 1;
                continue;
            }
        }
        if raw[i..].starts_with("${") {
            if let Some(end) = raw[i + 2..].find('}') {
                let name = raw[i + 2..i + 2 + end].trim();
                if let Some(val) = crate::secrets::resolve(name) {
                    out.push_str(&val);
                }
                i += 2 + end + 1;
                continue;
            }
        }
        let ch = raw[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Returns active MCP servers configured in Sweat Hub that apply to Sweat Harness.
pub fn active_mcp_servers(manifest: &HarnessManifest) -> Vec<&HubMcpRef> {
    manifest
        .mcp_servers
        .iter()
        .filter(|s| s.enabled && targets_harness(&s.targets))
        .filter(|s| {
            s.command.as_deref().is_some_and(|c| !c.trim().is_empty())
                || s.url.as_deref().is_some_and(|u| !u.trim().is_empty())
        })
        .collect()
}

/// Lists tools from a single MCP server (either Streamable HTTP or stdio).
pub async fn list_server_tools(server: &HubMcpRef, workdir: &Path) -> Result<Vec<McpToolInfo>, String> {
    let res = if let Some(url) = server.url.as_deref().filter(|u| !u.trim().is_empty()) {
        http_rpc_roundtrip(url, server, "tools/list", json!({})).await?
    } else {
        stdio_rpc_roundtrip(server, workdir, "tools/list", json!({})).await?
    };

    let mut tools = Vec::new();
    for item in res["tools"].as_array().into_iter().flatten() {
        let name = item["name"].as_str().unwrap_or("").trim().to_string();
        if name.is_empty() {
            continue;
        }
        tools.push(McpToolInfo {
            server_id: server.id.clone(),
            name,
            description: item["description"].as_str().unwrap_or("").trim().to_string(),
            input_schema: item.get("inputSchema").cloned().unwrap_or_else(|| json!({})),
        });
    }
    Ok(tools)
}

/// Lists tools across active MCP servers, optionally filtered by `server_filter` and keyword `query`.
pub async fn list_active_mcp_tools(
    manifest: &HarnessManifest,
    workdir: &Path,
    server_filter: Option<&str>,
    query: Option<&str>,
) -> (Vec<McpToolInfo>, Vec<String>) {
    let servers: Vec<&HubMcpRef> = active_mcp_servers(manifest)
        .into_iter()
        .filter(|s| {
            server_filter
                .filter(|f| !f.trim().is_empty())
                .is_none_or(|f| s.id.eq_ignore_ascii_case(f.trim()))
        })
        .collect();
    let q = query.map(|s| s.trim().to_ascii_lowercase()).unwrap_or_default();

    let mut all_tools = Vec::new();
    let mut warnings = Vec::new();
    for srv in servers {
        match list_server_tools(srv, workdir).await {
            Ok(list) => {
                for t in list {
                    if !q.is_empty()
                        && !t.name.to_ascii_lowercase().contains(&q)
                        && !t.description.to_ascii_lowercase().contains(&q)
                        && !t.server_id.to_ascii_lowercase().contains(&q)
                    {
                        continue;
                    }
                    all_tools.push(t);
                }
            }
            Err(e) => warnings.push(format!("{}: {}", srv.id, e)),
        }
    }
    (all_tools, warnings)
}

/// Invokes a named tool on a configured MCP server and formats the MCP content blocks as readable text.
pub async fn call_server_tool(
    server: &HubMcpRef,
    workdir: &Path,
    tool_name: &str,
    arguments: Value,
) -> Result<String, String> {
    let params = json!({
        "name": tool_name,
        "arguments": if arguments.is_object() { arguments } else { json!({}) }
    });
    let res = if let Some(url) = server.url.as_deref().filter(|u| !u.trim().is_empty()) {
        http_rpc_roundtrip(url, server, "tools/call", params).await?
    } else {
        stdio_rpc_roundtrip(server, workdir, "tools/call", params).await?
    };

    let is_error = res["isError"].as_bool().unwrap_or(false);
    let text = format_mcp_call_result(&res);
    if is_error {
        Err(if text.is_empty() {
            format!("MCP tool '{}/{}' returned an error", server.id, tool_name)
        } else {
            text
        })
    } else {
        Ok(text)
    }
}

fn format_mcp_call_result(res: &Value) -> String {
    if let Some(arr) = res["content"].as_array() {
        let mut parts = Vec::new();
        for block in arr {
            match block["type"].as_str().unwrap_or("") {
                "text" => {
                    if let Some(t) = block["text"].as_str() {
                        parts.push(t.to_string());
                    }
                }
                "resource" => {
                    if let Some(t) = block["resource"]["text"].as_str() {
                        parts.push(t.to_string());
                    } else if let Some(uri) = block["resource"]["uri"].as_str() {
                        parts.push(format!("[resource: {}]", uri));
                    }
                }
                "image" => {
                    let mime = block["mimeType"].as_str().unwrap_or("image");
                    parts.push(format!("[image attachment: {}]", mime));
                }
                _ => {
                    if let Some(t) = block["text"].as_str() {
                        parts.push(t.to_string());
                    } else {
                        parts.push(block.to_string());
                    }
                }
            }
        }
        if !parts.is_empty() {
            return parts.join("\n");
        }
    }
    if let Some(structured) = res.get("structuredContent") {
        return serde_json::to_string_pretty(structured).unwrap_or_else(|_| structured.to_string());
    }
    serde_json::to_string_pretty(res).unwrap_or_else(|_| res.to_string())
}

fn extract_jsonrpc_response(raw: &str, expected_id: u64) -> Result<Value, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty MCP response".into());
    }
    let mut candidates: Vec<Value> = Vec::new();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            if let Some(arr) = v.as_array() {
                candidates.extend(arr.iter().cloned());
            } else {
                candidates.push(v);
            }
        }
    } else {
        // Streamable HTTP SSE format (`data: {...}`)
        for line in trimmed.lines() {
            if let Some(data) = line.trim().strip_prefix("data:") {
                if let Ok(v) = serde_json::from_str::<Value>(data.trim()) {
                    candidates.push(v);
                }
            }
        }
    }

    let matched = candidates
        .iter()
        .find(|v| v["id"].as_u64() == Some(expected_id))
        .or_else(|| candidates.last())
        .ok_or_else(|| format!("unparseable MCP response: {}", trimmed.chars().take(240).collect::<String>()))?;

    if !matched["error"].is_null() {
        let msg = matched["error"]["message"]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| matched["error"].to_string());
        return Err(format!("MCP error: {}", msg));
    }
    Ok(matched.get("result").cloned().unwrap_or(Value::Null))
}

async fn http_rpc_roundtrip(
    raw_url: &str,
    server: &HubMcpRef,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    let url = resolve_mcp_value(raw_url);
    let client = build_http_client()?;

    let mut headers_extra: Vec<(String, String)> = Vec::new();
    for (k, v) in &server.env {
        let resolved = resolve_mcp_value(v);
        if resolved.is_empty() {
            continue;
        }
        // Convention: env key `AUTHORIZATION` or `X_*` can be forwarded as headers on remote MCPs
        // when explicitly prefixed or named `AUTHORIZATION`.
        let upper = k.to_ascii_uppercase();
        if upper == "AUTHORIZATION" {
            headers_extra.push(("Authorization".into(), resolved));
        } else if upper.starts_with("MCP_HEADER_") {
            let hname = k[11..].replace('_', "-");
            headers_extra.push((hname, resolved));
        }
    }

    let send_post = |payload: Value, session_id: Option<&str>| {
        let mut req = client
            .post(&url)
            .timeout(MCP_TIMEOUT)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .json(&payload);
        if let Some(sid) = session_id {
            req = req.header("Mcp-Session-Id", sid);
        }
        for (hk, hv) in &headers_extra {
            req = req.header(hk, hv);
        }
        req.send()
    };

    // 1. initialize
    let init_payload = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": { "name": "sweat-harness", "version": env!("CARGO_PKG_VERSION") }
        }
    });
    let init_resp = send_post(init_payload, None)
        .await
        .map_err(|e| format!("MCP HTTP connect failed: {}", e.without_url()))?;
    let session_id = init_resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let init_status = init_resp.status().as_u16();
    let init_body = init_resp.text().await.unwrap_or_default();
    if !(200..300).contains(&init_status) {
        return Err(format!(
            "MCP HTTP initialize returned {}: {}",
            init_status,
            init_body.chars().take(240).collect::<String>()
        ));
    }

    // 2. notifications/initialized (best-effort)
    let _ = send_post(
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        session_id.as_deref(),
    )
    .await;

    // 3. actual method call
    let call_resp = send_post(
        json!({ "jsonrpc": "2.0", "id": 2, "method": method, "params": params }),
        session_id.as_deref(),
    )
    .await
    .map_err(|e| format!("MCP HTTP {} failed: {}", method, e.without_url()))?;
    let status = call_resp.status().as_u16();
    let text = call_resp.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        return Err(format!(
            "MCP HTTP {} returned {}: {}",
            method,
            status,
            text.chars().take(240).collect::<String>()
        ));
    }
    extract_jsonrpc_response(&text, 2)
}

async fn stdio_rpc_roundtrip(
    server: &HubMcpRef,
    workdir: &Path,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    let command = server
        .command
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("MCP server '{}' has neither command nor url", server.id))?;
    let resolved_args: Vec<String> = server.args.iter().map(|a| resolve_mcp_value(a)).collect();

    let mut cmd = tokio_command(command);
    cmd.args(&resolved_args)
        .current_dir(workdir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for (k, v) in &server.env {
        cmd.env(k, resolve_mcp_value(v));
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn MCP server '{}' ({}): {}", server.id, command, e))?;
    let pid = child.id();
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| format!("MCP server '{}' stdin unavailable", server.id))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| format!("MCP server '{}' stdout unavailable", server.id))?;

    let io_future = async move {
        let mut reader = BufReader::new(stdout);
        let init_msg = format!(
            "{}\n",
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": { "name": "sweat-harness", "version": env!("CARGO_PKG_VERSION") }
                }
            })
        );
        stdin
            .write_all(init_msg.as_bytes())
            .await
            .map_err(|e| format!("MCP stdin write failed: {}", e))?;
        let _ = stdin.flush().await;
        let _init_res = read_jsonrpc_line(&mut reader, 1).await?;

        let notif = format!("{}\n", json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        let _ = stdin.write_all(notif.as_bytes()).await;

        let req_msg = format!(
            "{}\n",
            json!({ "jsonrpc": "2.0", "id": 2, "method": method, "params": params })
        );
        stdin
            .write_all(req_msg.as_bytes())
            .await
            .map_err(|e| format!("MCP stdin write failed: {}", e))?;
        let _ = stdin.flush().await;
        read_jsonrpc_line(&mut reader, 2).await
    };

    let outcome = tokio::time::timeout(MCP_TIMEOUT, io_future).await;
    if let Some(pid) = pid {
        kill_tree(pid).await;
    }
    let _ = child.wait().await;

    match outcome {
        Ok(res) => res,
        Err(_) => Err(format!(
            "MCP server '{}' timed out after {}s on {}",
            server.id,
            MCP_TIMEOUT.as_secs(),
            method
        )),
    }
}

async fn read_jsonrpc_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    expected_id: u64,
) -> Result<Value, String> {
    let mut line = String::new();
    for _ in 0..128 {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .await
            .map_err(|e| format!("MCP stdout read failed: {}", e))?;
        if n == 0 {
            return Err("MCP server closed stdout before replying".into());
        }
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if v["id"].as_u64() == Some(expected_id) {
            if !v["error"].is_null() {
                let msg = v["error"]["message"]
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| v["error"].to_string());
                return Err(format!("MCP error: {}", msg));
            }
            return Ok(v.get("result").cloned().unwrap_or(Value::Null));
        }
    }
    Err(format!("MCP server did not reply to request id {}", expected_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn parses_streamable_http_sse_and_json_responses() {
        let sse = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"tools\":[{\"name\":\"ping\",\"description\":\"Ping server\"}]}}\n\n";
        let v = extract_jsonrpc_response(sse, 2).unwrap();
        assert_eq!(v["tools"][0]["name"], "ping");

        let err_json = r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32601,"message":"Method not found"}}"#;
        let err = extract_jsonrpc_response(err_json, 2).unwrap_err();
        assert!(err.contains("Method not found"));
    }

    #[test]
    fn http_mcp_client_lists_and_calls_tools_end_to_end() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();

            // Minimal in-process mock MCP Streamable HTTP server handling 6 requests (list + call)
            let server_task = tokio::spawn(async move {
                for _ in 0..6 {
                    let Ok((mut stream, _)) = listener.accept().await else { break };
                    let mut buf = vec![0u8; 8192];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let raw = String::from_utf8_lossy(&buf[..n]);
                    let body = raw.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
                    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
                    let method = v["method"].as_str().unwrap_or("");
                    let reply_json = match method {
                        "initialize" => json!({"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}}}}),
                        "tools/list" => json!({"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"echo_upper","description":"Uppercases text","inputSchema":{"type":"object","properties":{"text":{"type":"string"}}}}]}}),
                        "tools/call" => {
                            let t = v["params"]["arguments"]["text"].as_str().unwrap_or("");
                            json!({"jsonrpc":"2.0","id":2,"result":{"content":[{"type":"text","text":t.to_uppercase()}]}})
                        }
                        _ => json!({"jsonrpc":"2.0","result":{}}),
                    };
                    let body_str = reply_json.to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: sess-mock\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body_str.len(),
                        body_str
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                }
            });

            let srv = HubMcpRef {
                id: "mock-mcp".into(),
                enabled: true,
                url: Some(format!("http://127.0.0.1:{}/mcp", addr.port())),
                ..Default::default()
            };
            let wd = std::env::temp_dir();
            let tools = list_server_tools(&srv, &wd).await.unwrap();
            assert_eq!(tools.len(), 1);
            assert_eq!(tools[0].name, "echo_upper");

            let out = call_server_tool(&srv, &wd, "echo_upper", json!({"text": "hello sweat"})).await.unwrap();
            assert_eq!(out, "HELLO SWEAT");
            server_task.await.unwrap();
        });
    }
}
