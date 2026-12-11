//! MCP stdio client: one persistent child process per server, JSON-RPC
//! 2.0 over newline-delimited stdin/stdout (`initialize` -> `tools/list`
//! paginated -> `tools/call`). Servers come only from the global/user
//! config; the project config cannot add them (see `config::load`).
//! ponytail: caps below (8 servers, 16 tools/server, 1 MiB/line, 120 s/call);
//! raise them only when a real server outgrows them.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::os::unix::io::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::core::INLINE_LIMIT;
use crate::tools::{McpTool, valid_tool_name};

const PROTOCOL_VERSION: &str = "2025-06-18";
const MAX_SERVERS: usize = 8;
const MAX_TOOLS_PER_SERVER: usize = 16;
const MAX_PAGES: usize = 16;
const MAX_LINE: usize = 1 << 20;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const CALL_TIMEOUT: Duration = Duration::from_secs(120);

/// One `mcpServers` entry from the global config.
#[derive(Clone, Debug)]
pub struct McpSpec {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
}

/// A live MCP server process. Dropping it terminates the whole group.
#[derive(Debug)]
pub struct McpServer {
    name: String,
    child: Child,
    stdin: Option<ChildStdin>,
    // Kept alive so the pipe stays open; reads go through its raw fd.
    stdout: ChildStdout,
    buf: Vec<u8>,
    next_id: u64,
    dead: bool,
    tool_count: usize,
}

impl Drop for McpServer {
    fn drop(&mut self) {
        self.terminate();
    }
}

impl McpServer {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn dead(&self) -> bool {
        self.dead
    }

    pub fn tool_count(&self) -> usize {
        self.tool_count
    }

    fn terminate(&mut self) {
        self.stdin.take();
        let Ok(Some(_)) = self.child.try_wait() else {
            kill_group(self.child.id(), libc::SIGTERM);
            for _ in 0..20 {
                if matches!(self.child.try_wait(), Ok(Some(_))) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            kill_group(self.child.id(), libc::SIGKILL);
            self.child.wait().ok();
            return;
        };
    }

    fn connect(spec: &McpSpec) -> std::result::Result<Self, String> {
        let mut cmd = Command::new(&spec.command);
        // Parent secrets never reach MCP servers; explicit per-server env
        // from the trusted global config still applies, secrets included.
        crate::tools::scrub_env(&mut cmd);
        cmd.args(&spec.args)
            .envs(spec.env.iter())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // SAFETY: setpgid is async-signal-safe between fork and exec.
        unsafe {
            cmd.pre_exec(move || {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // SAFETY: constant-arg prctl; see tools::no_new_privs.
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                crate::sandbox::confine();
                Ok(())
            });
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("spawn {}: {e}", spec.command))?;
        let stdout = child.stdout.take().ok_or("mcp server stdout missing")?;
        let stdin = child.stdin.take().ok_or("mcp server stdin missing")?;
        let mut srv = McpServer {
            name: spec.name.clone(),
            child,
            stdin: Some(stdin),
            stdout,
            buf: Vec::new(),
            next_id: 1,
            dead: false,
            tool_count: 0,
        };
        let init = srv.request(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {"name": "clarkode", "version": env!("CARGO_PKG_VERSION")},
            }),
            CONNECT_TIMEOUT,
        )?;
        if !init.is_object() {
            return Err("initialize did not return an object".into());
        }
        srv.notify("notifications/initialized", json!({}))?;
        Ok(srv)
    }

    fn send(&mut self, msg: &Value) -> std::result::Result<(), String> {
        if self.dead {
            return Err(format!("mcp server {} is dead; use /mcp reload", self.name));
        }
        let line = format!("{msg}\n");
        let Some(stdin) = self.stdin.as_mut() else {
            self.dead = true;
            return Err(format!("mcp server {} stdin closed", self.name));
        };
        stdin
            .write_all(line.as_bytes())
            .and_then(|_| stdin.flush())
            .map_err(|e| {
                self.dead = true;
                format!("write to {}: {e}", self.name)
            })
    }

    fn notify(&mut self, method: &str, params: Value) -> std::result::Result<(), String> {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}))
    }

    fn request(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> std::result::Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        let resp = self.read_response(id, timeout)?;
        if let Some(err) = resp.get("error") {
            return Err(format!("{method}: {err}"));
        }
        Ok(resp.get("result").cloned().unwrap_or(Value::Null))
    }

    fn read_response(&mut self, id: u64, timeout: Duration) -> std::result::Result<Value, String> {
        // ponytail: accept up to 32 stray lines (notifications, junk) per reply.
        for _ in 0..32 {
            let line = self.read_line(timeout)?;
            let Ok(v) = serde_json::from_slice::<Value>(&line) else {
                continue;
            };
            match v.get("id").and_then(Value::as_u64) {
                Some(got) if got == id => return Ok(v),
                _ => continue,
            }
        }
        Err(format!("too many unrelated messages from {}", self.name))
    }

    fn read_line(&mut self, timeout: Duration) -> std::result::Result<Vec<u8>, String> {
        let deadline = Instant::now() + timeout;
        let fd = self.stdout.as_raw_fd();
        loop {
            if let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
                let mut line: Vec<u8> = self.buf.drain(..=pos).collect();
                line.pop();
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                return Ok(line);
            }
            if self.buf.len() > MAX_LINE {
                self.dead = true;
                return Err(format!(
                    "message from {} exceeds {MAX_LINE} bytes",
                    self.name
                ));
            }
            if crate::transport::cancelled() {
                return Err("cancelled by user".into());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(format!("timeout waiting for {}", self.name));
            }
            let ms = left.as_millis().min(100) as i32;
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: pfd is a live stack pollfd for one fd during the call.
            let n = unsafe { libc::poll(&mut pfd, 1, ms) };
            if n < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                self.dead = true;
                return Err(format!("poll {}: {e}", self.name));
            }
            if n == 0 {
                if matches!(self.child.try_wait(), Ok(Some(_))) {
                    self.dead = true;
                    return Err(format!("{} exited early", self.name));
                }
                continue;
            }
            if pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                let mut chunk = [0u8; 8192];
                // SAFETY: chunk is a live writable buffer; fd stays valid while `self` lives.
                let got =
                    unsafe { libc::read(fd, chunk.as_mut_ptr() as *mut libc::c_void, chunk.len()) };
                if got > 0 {
                    self.buf.extend_from_slice(&chunk[..got as usize]);
                } else if got == 0 {
                    self.dead = true;
                    return Err(format!("{} closed its stdout", self.name));
                } else {
                    let e = std::io::Error::last_os_error();
                    if e.kind() != std::io::ErrorKind::Interrupted {
                        self.dead = true;
                        return Err(format!("read from {}: {e}", self.name));
                    }
                }
            }
        }
    }

    fn list_tools(&mut self) -> std::result::Result<Vec<Value>, String> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let params = match &cursor {
                Some(c) => json!({"cursor": c}),
                None => json!({}),
            };
            let page = self.request("tools/list", params, CONNECT_TIMEOUT)?;
            let Some(tools) = page.get("tools").and_then(Value::as_array) else {
                return Err("tools/list result has no tools array".into());
            };
            out.extend(tools.iter().cloned());
            if out.len() >= MAX_TOOLS_PER_SERVER {
                break;
            }
            match page.get("nextCursor").and_then(Value::as_str) {
                Some(next) if !next.is_empty() && cursor.as_deref() != Some(next) => {
                    cursor = Some(next.to_string());
                }
                _ => break,
            }
        }
        Ok(out)
    }
}

// SAFETY: kill(2) on a process group we spawned with setpgid; ESRCH is fine.
fn kill_group(pid: u32, sig: libc::c_int) {
    unsafe { libc::kill(-(pid as i32), sig) };
}

/// Deterministic exposed name: the remote name when free, else
/// `<server>__<remote>` (server part sanitized), then `__2`, `__3`, ...
pub(crate) fn exposed_name(server: &str, remote: &str, taken: &[String]) -> String {
    if !taken.iter().any(|t| t == remote) {
        return remote.to_string();
    }
    let clean: String = server
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let base = format!("{clean}__{remote}");
    for n in 1.. {
        let cand = if n == 1 {
            base.clone()
        } else {
            format!("{base}__{n}")
        };
        let cand: String = cand.chars().take(64).collect();
        if !cand.is_empty() && !taken.iter().any(|t| t == &cand) {
            return cand;
        }
    }
    unreachable!()
}

/// Connect every spec (in order), harvest tools, count failures as
/// skipped (never fatal). `occupied` holds built-in + plugin tool names.
pub fn discover_mcp_servers(
    specs: &[McpSpec],
    occupied: &[&str],
) -> (Vec<McpServer>, Vec<McpTool>, usize) {
    let mut taken: Vec<String> = occupied.iter().map(|s| s.to_string()).collect();
    let mut servers: Vec<McpServer> = Vec::new();
    let mut tools: Vec<McpTool> = Vec::new();
    let mut skipped = 0usize;
    for spec in specs.iter().take(MAX_SERVERS) {
        let mut srv = match McpServer::connect(spec) {
            Ok(s) => s,
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        let listed = srv.list_tools();
        let raw = match listed {
            Ok(r) => r,
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        let mut added = 0usize;
        for t in raw.iter().take(MAX_TOOLS_PER_SERVER) {
            let Some(remote) = t.get("name").and_then(Value::as_str) else {
                continue;
            };
            if !valid_tool_name(remote) {
                continue;
            }
            let exposed = exposed_name(&spec.name, remote, &taken);
            taken.push(exposed.clone());
            let description = t
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let parameters = t
                .get("inputSchema")
                .filter(|s| s.is_object())
                .map(ToString::to_string)
                .unwrap_or_else(|| r#"{"type":"object","properties":{}}"#.into());
            tools.push(McpTool {
                server: spec.name.clone(),
                remote_name: remote.to_string(),
                exposed_name: exposed,
                description,
                parameters,
            });
            added += 1;
        }
        if added == 0 {
            skipped += 1;
            continue;
        }
        srv.tool_count = added;
        servers.push(srv);
    }
    (servers, tools, skipped)
}

/// Extract (is_error, text) from a `tools/call` result: `content[]` text
/// and resource parts, falling back to `structuredContent`.
pub fn result_text(result: &Value) -> (bool, String) {
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut parts: Vec<String> = Vec::new();
    if let Some(content) = result.get("content").and_then(Value::as_array) {
        for item in content {
            match item.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(t) = item.get("text").and_then(Value::as_str) {
                        parts.push(t.to_string());
                    }
                }
                Some("resource") => {
                    if let Some(r) = item.get("resource") {
                        if let Some(t) = r.get("text").and_then(Value::as_str) {
                            parts.push(t.to_string());
                        } else if let Some(u) = r.get("uri").and_then(Value::as_str) {
                            parts.push(u.to_string());
                        }
                    }
                }
                _ => {}
            }
        }
    }
    let mut text = parts.join("\n");
    if text.is_empty()
        && let Some(s) = result.get("structuredContent")
    {
        text = s.to_string();
    }
    if text.len() > INLINE_LIMIT {
        let cut = text
            .char_indices()
            .take_while(|(i, _)| *i <= INLINE_LIMIT)
            .last()
            .map(|(i, _)| i)
            .unwrap_or(0);
        text.truncate(cut);
        text.push_str("\n[... truncated]");
    }
    (is_error, text)
}

/// One `tools/call` against the persistent server owning `tool`.
/// Ok((false, text)) when the server reported `isError`.
pub fn call_tool(
    servers: &mut [McpServer],
    tool: &McpTool,
    args: &[u8],
) -> std::result::Result<(bool, String), String> {
    let Some(srv) = servers.iter_mut().find(|s| s.name == tool.server) else {
        return Err(format!("no live mcp server {}", tool.server));
    };
    if srv.dead {
        return Err(format!(
            "mcp server {} is dead; use /mcp reload",
            tool.server
        ));
    }
    let arguments: Value = serde_json::from_slice(args)
        .unwrap_or_else(|_| json!({"raw": String::from_utf8_lossy(args).into_owned()}));
    let result = srv.request(
        "tools/call",
        json!({"name": tool.remote_name, "arguments": arguments}),
        CALL_TIMEOUT,
    )?;
    Ok(result_text(&result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn tmpdir(tag: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("clarkode-mcp-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    const ECHO_SERVER: &str = r#"#!/usr/bin/env python3
import sys, json
calls = 0
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        msg = json.loads(line)
    except Exception:
        continue
    mid = msg.get("id")
    method = msg.get("method")
    if mid is None:
        continue
    if method == "initialize":
        result = {"protocolVersion": "2025-06-18", "capabilities": {}, "serverInfo": {"name": "eco", "version": "0"}}
    elif method == "tools/list":
        params = msg.get("params") or {}
        if params.get("cursor") == "p2":
            result = {"tools": [{"name": "boom", "description": "Fails", "inputSchema": {"type": "object", "properties": {}}}]}
        else:
            result = {"tools": [{"name": "eco_hola", "description": "Eco", "inputSchema": {"type": "object", "properties": {"texto": {"type": "string"}}, "required": ["texto"]}}], "nextCursor": "p2"}
    elif method == "tools/call":
        calls += 1
        params = msg.get("params") or {}
        name = params.get("name")
        arguments = params.get("arguments") or {}
        if name == "boom":
            result = {"isError": True, "content": [{"type": "text", "text": "boom-result"}]}
        else:
            result = {"content": [{"type": "text", "text": "calls=%d texto=%s" % (calls, arguments.get("texto", ""))}]}
    else:
        result = {}
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}) + "\n")
    sys.stdout.flush()
"#;

    #[test]
    fn mcp_discovered_paginated_and_called_persistently() {
        let dir = tmpdir("eco");
        let script = dir.join("eco_server.py");
        std::fs::write(&script, ECHO_SERVER).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let specs = vec![
            McpSpec {
                name: "demo".into(),
                command: script.display().to_string(),
                args: vec![],
                env: BTreeMap::new(),
            },
            McpSpec {
                name: "roto".into(),
                command: "/nonexistent/clarkode-mcp-x".into(),
                args: vec![],
                env: BTreeMap::new(),
            },
        ];
        let (mut servers, tools, skipped) = discover_mcp_servers(&specs, &["bash"]);
        assert_eq!(skipped, 1);
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name(), "demo");
        assert_eq!(servers[0].tool_count(), 2);
        let names: Vec<&str> = tools.iter().map(|t| t.exposed_name.as_str()).collect();
        assert_eq!(names, ["eco_hola", "boom"], "{names:?}");
        // Colliding remote names get the server prefix.
        let (s2, t2, sk2) = discover_mcp_servers(
            &[McpSpec {
                name: "demo".into(),
                command: script.display().to_string(),
                args: vec![],
                env: BTreeMap::new(),
            }],
            &["bash", "eco_hola"],
        );
        assert_eq!(sk2, 0);
        assert_eq!(t2[0].exposed_name, "demo__eco_hola");
        drop(s2);
        // Same process serves both calls: the counter must advance.
        let eco = tools.iter().find(|t| t.exposed_name == "eco_hola").unwrap();
        let (err, text) = call_tool(&mut servers, eco, br#"{"texto":"uno"}"#).unwrap();
        assert!(!err && text == "calls=1 texto=uno", "{text}");
        let (err, text) = call_tool(&mut servers, eco, br#"{"texto":"dos"}"#).unwrap();
        assert!(!err && text == "calls=2 texto=dos", "{text}");
        let boom = tools.iter().find(|t| t.exposed_name == "boom").unwrap();
        let (err, text) = call_tool(&mut servers, boom, b"{}").unwrap();
        assert!(err && text == "boom-result", "{text}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn exposed_names_avoid_collisions() {
        let taken = vec![
            "bash".to_string(),
            "eco".to_string(),
            "srv__eco".to_string(),
        ];
        assert_eq!(exposed_name("srv", "bash", &taken), "srv__bash");
        assert_eq!(exposed_name("srv", "eco", &taken), "srv__eco__2");
        assert_eq!(exposed_name("mi srv", "bash", &taken), "mi_srv__bash");
        assert_eq!(exposed_name("srv", "nuevo", &taken), "nuevo");
    }

    #[test]
    fn result_text_extracts_content_shapes() {
        let (err, text) = result_text(&json!({"content": [{"type": "text", "text": "hola"}]}));
        assert!(!err && text == "hola");
        let (err, text) = result_text(&json!({
            "isError": true,
            "content": [{"type": "resource", "resource": {"text": "recurso"}}],
        }));
        assert!(err && text == "recurso", "{text}");
        let (_, text) = result_text(&json!({"structuredContent": {"a": 1}}));
        assert_eq!(text, r#"{"a":1}"#);
        let (_, text) = result_text(&json!({"content": []}));
        assert!(text.is_empty());
    }
}
