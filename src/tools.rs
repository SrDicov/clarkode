//! Static tool dispatch: bash, read_file, list_dir, grep, write_file, edit_file, skill, subagent, plus plugin tools.

use std::io::{Read, Write as _};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::core::{Error, INLINE_LIMIT, Result, ToolOutput};
use crate::session::Session;

/// Context the network agent hands to tools that spawn other processes.
/// `depth` is 0 at the top level; a subagent runs at depth 1 and cannot
/// spawn another (no recursion, no process bombs).
pub struct ToolCtx<'a> {
    pub model: &'a str,
    pub effort: &'a str,
    pub base_url: &'a str,
    pub depth: u32,
    pub yolo: bool,
    pub ext: &'a Ext,
    /// Name/value of the active profile's API key: the only secret a
    /// subagent child (same binary) may inherit; scrubbed from all others.
    pub api_key_env: &'a str,
    pub api_key: &'a str,
}

/// True for env names that must never reach a child process (ironfd §5):
/// provider keys, bot tokens and passwords ride the parent environment.
pub(crate) fn is_secret_env(k: &std::ffi::OsStr) -> bool {
    let s = k.to_string_lossy().to_ascii_uppercase();
    s.contains("KEY") || s.contains("SECRET") || s.contains("TOKEN") || s.contains("PASSWORD")
}

/// Rebuild the child's environment without secrets. Callers re-add exactly
/// what that specific child is trusted with (subagent key, explicit MCP env).
pub(crate) fn scrub_env(cmd: &mut Command) {
    cmd.env_clear();
    for (k, v) in std::env::vars_os() {
        if !is_secret_env(&k) {
            cmd.env(&k, &v);
        }
    }
}

/// `PR_SET_NO_NEW_PRIVS` for `pre_exec`: a confined child must not gain
/// privileges via setuid binaries. Failure aborts the spawn (fail-closed).
fn no_new_privs() -> std::io::Result<()> {
    // SAFETY: prctl with a constant flag; no pointers are dereferenced.
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// One skill found on disk: directory name, one-line description from the
/// `SKILL.md` frontmatter, and the file to load on demand.
#[derive(Clone, Debug)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub path: std::path::PathBuf,
}

/// A tool advertised by an executable plugin (`--describe` output).
#[derive(Clone, Debug)]
pub struct PluginTool {
    pub name: String,
    pub description: String,
    pub parameters: String,
    pub command: String,
    pub args: Vec<String>,
}

/// Plugin binaries from config, before discovery.
#[derive(Clone, Debug)]
pub struct PluginSpec {
    pub command: String,
    pub args: Vec<String>,
}

/// One tool from an MCP server, exposed under `exposed_name`.
#[derive(Clone, Debug)]
pub struct McpTool {
    pub server: String,
    pub remote_name: String,
    pub exposed_name: String,
    pub description: String,
    pub parameters: String,
}

/// Extensions fixed at session open: skills index + plugin tools + MCP
/// tools (metadata only; the live processes live in `Agent::mcp_servers`).
/// Frozen so the canonical request prefix never mutates mid-session.
#[derive(Debug, Default)]
pub struct Ext {
    pub skills: Vec<Skill>,
    pub plugin_tools: Vec<PluginTool>,
    pub skipped_plugins: usize,
    pub mcp_tools: Vec<McpTool>,
    pub mcp_skipped: usize,
}

pub const BUILTIN_TOOL_NAMES: &[&str] = BUILTIN_TOOLS;

const BUILTIN_TOOLS: &[&str] = &[
    "bash",
    "read_file",
    "list_dir",
    "grep",
    "write_file",
    "edit_file",
    "subagent",
    "skill",
];

pub fn valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Skill roots in priority order: project dirs first, then the user-global
/// one. First definition of a name wins.
pub fn skill_roots() -> Vec<std::path::PathBuf> {
    let mut roots = vec![
        std::path::PathBuf::from(".clarkode/skills"),
        std::path::PathBuf::from(".agents/skills"),
        std::path::PathBuf::from(".claude/skills"),
    ];
    if let Some(x) = std::env::var_os("XDG_CONFIG_HOME")
        && !x.is_empty()
    {
        roots.push(std::path::PathBuf::from(x).join("clarkode/skills"));
    } else if let Some(h) = std::env::var_os("HOME") {
        roots.push(std::path::PathBuf::from(h).join(".config/clarkode/skills"));
    }
    roots
}

/// Minimal frontmatter scan: `name:`/`description:` lines inside a leading
/// `---` block (quoted values unwrapped). Body is never parsed here.
fn parse_skill_head(text: &str, fallback: &str) -> (String, String) {
    let mut name = fallback.to_string();
    let mut desc = String::new();
    let mut in_head = text.starts_with("---");
    let mut opened = !in_head;
    for line in text.lines() {
        if in_head {
            if !opened {
                opened = true;
                continue;
            }
            if line.trim() == "---" {
                in_head = false;
                continue;
            }
            let Some((k, v)) = line.split_once(':') else {
                continue;
            };
            let v = v.trim().trim_matches('"').trim_matches('\'');
            match k.trim() {
                "name" if !v.is_empty() => name = v.to_string(),
                "description" if desc.is_empty() => desc = v.to_string(),
                _ => {}
            }
        } else if desc.is_empty() && !line.trim().is_empty() && !line.starts_with('#') {
            desc = line.trim().to_string();
        }
    }
    (name, desc)
}

pub fn discover_skills_in(roots: &[std::path::PathBuf]) -> Vec<Skill> {
    let mut out: Vec<Skill> = Vec::new();
    for root in roots {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        let mut dirs: Vec<std::path::PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        dirs.sort();
        for dir in dirs {
            if out.len() >= 32 {
                return out; // ponytail: 32 skills max in the index; raise if catalogues grow.
            }
            let file = dir.join("SKILL.md");
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue;
            };
            let fallback = dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let (name, description) = parse_skill_head(&text, &fallback);
            if name.is_empty() || out.iter().any(|s| s.name == name) {
                continue;
            }
            out.push(Skill {
                name,
                description,
                path: file,
            });
        }
    }
    out
}

/// Subject line used for permission rules: the command, path or task a call
/// acts on. Empty when the tool names nothing concrete.
pub fn subject(tool: &str, args: &[u8]) -> String {
    #[derive(Deserialize)]
    struct A {
        #[serde(default)]
        command: Option<String>,
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        task: Option<String>,
        #[serde(default)]
        pattern: Option<String>,
        name: Option<String>,
    }
    let Ok(a) = serde_json::from_slice::<A>(args) else {
        return String::new();
    };
    match tool {
        "bash" => a.command.unwrap_or_default(),
        "read_file" | "list_dir" | "write_file" | "edit_file" => a.path.unwrap_or_default(),
        "subagent" => a.task.unwrap_or_default(),
        "grep" => a.pattern.unwrap_or_default(),
        "skill" => a.name.unwrap_or_default(),
        _ => String::new(),
    }
}

/// Subagent defaults: a child turn gets at most this long unless asked.
const DEFAULT_SUBAGENT_TIMEOUT_S: u64 = 300;

pub const TOOLS_JSON: &[u8] = br#"[
{"type":"function","function":{"name":"bash","description":"Run a shell command.","parameters":{"type":"object","properties":{"command":{"type":"string"},"timeout_s":{"type":"integer"}},"required":["command"]}}},
{"type":"function","function":{"name":"read_file","description":"Read a text file.","parameters":{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}}},
{"type":"function","function":{"name":"list_dir","description":"List a directory, names only. Optional max_depth recurses (default 1, cap 4).","parameters":{"type":"object","properties":{"path":{"type":"string"},"max_depth":{"type":"integer"}},"required":[]}}},
{"type":"function","function":{"name":"grep","description":"Literal substring search (no regex): print path:line:text for every line containing the pattern.","parameters":{"type":"object","properties":{"pattern":{"type":"string"},"path":{"type":"string"}},"required":["pattern"]}}},
{"type":"function","function":{"name":"write_file","description":"Write a text file, replacing it.","parameters":{"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"}},"required":["path","content"]}}},
{"type":"function","function":{"name":"edit_file","description":"Replace exactly one occurrence of old with new.","parameters":{"type":"object","properties":{"path":{"type":"string"},"old":{"type":"string"},"new":{"type":"string"}},"required":["path","old","new"]}}},
{"type":"function","function":{"name":"skill","description":"Load the full instructions of a named skill (see the skills list in the system prompt). Returns the SKILL.md body.","parameters":{"type":"object","properties":{"name":{"type":"string"}},"required":["name"]}}},
{"type":"function","function":{"name":"subagent","description":"Delegate one self-contained task to an isolated child clarkode (fresh session, same endpoint). Reply is the child's final answer. No nesting.","parameters":{"type":"object","properties":{"task":{"type":"string"},"model":{"type":"string"},"effort":{"type":"string","enum":["none","low","high","max"]},"timeout_s":{"type":"integer"}},"required":["task"]}}}
]"#;

pub struct ToolRun {
    pub ok: bool,
    pub text: String,
}

impl ToolRun {
    fn ok(text: impl Into<String>) -> Self {
        ToolRun {
            ok: true,
            text: text.into(),
        }
    }

    fn err(text: impl Into<String>) -> Self {
        ToolRun {
            ok: false,
            text: text.into(),
        }
    }
}

fn render_stored(session: &Session, id: u64, size: u64) -> Result<String> {
    let preview = session.preview(id, PREVIEW_BYTES, PREVIEW_BYTES)?;
    let out = ToolOutput::Stored {
        preview: preview.into_boxed_str(),
    };
    Ok(format!(
        "[stored results/{id}.txt, {size} bytes]\n{}",
        out.text()
    ))
}

const MAX_FSIZE: u64 = 64 << 20;
/// Head and tail kept inline for a stored result.
const PREVIEW_BYTES: usize = 2 * 1024;
/// bash timeout when the call does not say otherwise, and its ceiling.
const DEFAULT_TIMEOUT_S: u64 = 120;
const MAX_TIMEOUT_S: u64 = 600;
/// Grace between SIGTERM and SIGKILL, and the poll interval while waiting.
const KILL_GRACE: Duration = Duration::from_millis(200);
const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Run `cmd` (already built) with bounded output: stdin is `input` (or null),
/// stdout+stderr go to a temp log in `session_dir/tmp`, the whole group is
/// killed on timeout/cancel like bash. Returns (exit code, killed, output
/// capped at INLINE_LIMIT; ponytail: no result store for plugin output).
fn run_bounded(
    session_dir: &std::path::Path,
    tag: &str,
    mut cmd: Command,
    input: Option<&[u8]>,
    timeout: Duration,
) -> Result<(Option<i32>, bool, String)> {
    scrub_env(&mut cmd);
    let tmp = session_dir.join("tmp");
    std::fs::create_dir_all(&tmp)?;
    let log_path = tmp.join(format!("{tag}-{}.log", std::process::id()));
    let file = std::fs::File::create(&log_path)?;
    if input.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    cmd.stdout(Stdio::from(file.try_clone()?))
        .stderr(Stdio::from(file));
    unsafe {
        cmd.pre_exec(move || {
            if libc::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            no_new_privs()?;
            crate::sandbox::confine();
            let lim = libc::rlimit {
                rlim_cur: MAX_FSIZE,
                rlim_max: MAX_FSIZE,
            };
            if libc::setrlimit(libc::RLIMIT_FSIZE, &lim) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    crate::sandbox::prepare_home();
    let mut child = cmd.spawn()?;
    if let Some(stdin) = child.stdin.take()
        && let Some(bytes) = input
    {
        let mut stdin = stdin;
        stdin.write_all(bytes).ok();
    }
    let (status, killed) = wait_with_timeout(&mut child, timeout)?;
    let size = std::fs::metadata(&log_path).map(|m| m.len()).unwrap_or(0);
    let mut out = String::new();
    if size > 0 {
        let mut bytes = Vec::new();
        std::fs::File::open(&log_path)?
            .take((INLINE_LIMIT + 1) as u64)
            .read_to_end(&mut bytes)?;
        out = String::from_utf8_lossy(&bytes).into_owned();
        if size > INLINE_LIMIT as u64 {
            out.push_str("\n[... truncated]");
        }
    }
    std::fs::remove_file(&log_path).ok();
    Ok((status.and_then(|s| s.code()), killed, out))
}

/// Discover plugin tools: each spec runs once with `--describe` and must
/// print `{"tools":[{"name","description","parameters"}]}`. Bad plugins are
/// counted in `skipped`, never fatal. First definition of a name wins;
/// names colliding with built-ins are dropped.
/// ponytail: 5 s describe timeout, 16 tools per plugin, 120 s per call.
pub fn discover_plugins(
    session_dir: &std::path::Path,
    specs: &[PluginSpec],
) -> (Vec<PluginTool>, usize) {
    let mut out: Vec<PluginTool> = Vec::new();
    let mut skipped = 0usize;
    for spec in specs {
        let mut cmd = Command::new(&spec.command);
        cmd.args(&spec.args).arg("--describe");
        let described = run_bounded(session_dir, "describe", cmd, None, Duration::from_secs(5));
        let Ok((Some(0), false, text)) = described else {
            skipped += 1;
            continue;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
            skipped += 1;
            continue;
        };
        let Some(tools) = v.get("tools").and_then(|t| t.as_array()) else {
            skipped += 1;
            continue;
        };
        let before = out.len();
        for t in tools.iter().take(16) {
            let Some(name) = t.get("name").and_then(|n| n.as_str()) else {
                continue;
            };
            if !valid_tool_name(name)
                || BUILTIN_TOOLS.contains(&name)
                || out.iter().any(|p| p.name == name)
            {
                continue;
            }
            let description = t
                .get("description")
                .and_then(|d| d.as_str())
                .unwrap_or("")
                .to_string();
            let parameters = t
                .get("parameters")
                .map(|p| p.to_string())
                .unwrap_or_else(|| r#"{"type":"object","properties":{}}"#.into());
            out.push(PluginTool {
                name: name.to_string(),
                description,
                parameters,
                command: spec.command.clone(),
                args: spec.args.clone(),
            });
        }
        if out.len() == before {
            skipped += 1;
        }
    }
    (out, skipped)
}

/// Canonical tools array for one session: the built-in bytes verbatim when
/// no plugin contributed (cache prefix unchanged), otherwise built-ins plus
/// plugin tools in discovery order.
pub fn tools_json_for(ext: &Ext) -> Vec<u8> {
    if ext.plugin_tools.is_empty() && ext.mcp_tools.is_empty() {
        return TOOLS_JSON.to_vec();
    }
    let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(TOOLS_JSON) else {
        return TOOLS_JSON.to_vec();
    };
    let Some(arr) = v.as_array_mut() else {
        return TOOLS_JSON.to_vec();
    };
    for (name, description, parameters) in ext
        .mcp_tools
        .iter()
        .map(|t| (&t.exposed_name, &t.description, &t.parameters))
        .chain(
            ext.plugin_tools
                .iter()
                .map(|t| (&t.name, &t.description, &t.parameters)),
        )
    {
        let parameters: serde_json::Value = serde_json::from_str(parameters)
            .unwrap_or_else(|_| serde_json::json!({"type": "object", "properties": {}}));
        arr.push(serde_json::json!({
            "type": "function",
            "function": {
                "name": name,
                "description": description,
                "parameters": parameters,
            },
        }));
    }
    serde_json::to_vec(&v).unwrap_or_else(|_| TOOLS_JSON.to_vec())
}

fn run_skill(_session: &mut Session, args: &[u8], ctx: Option<&ToolCtx>) -> Result<ToolRun> {
    #[derive(Deserialize)]
    struct Args {
        name: String,
    }
    let a: Args = match serde_json::from_slice(args) {
        Ok(a) => a,
        Err(e) => return Ok(ToolRun::err(format!("error: invalid skill arguments: {e}"))),
    };
    let Some(ctx) = ctx else {
        return Ok(ToolRun::err(
            "error: skill unavailable here (no session context)",
        ));
    };
    let Some(skill) = ctx.ext.skills.iter().find(|s| s.name == a.name) else {
        let names: Vec<&str> = ctx.ext.skills.iter().map(|s| s.name.as_str()).collect();
        return Ok(ToolRun::err(format!(
            "error: unknown skill {}; available: {}",
            a.name,
            names.join(", ")
        )));
    };
    // ponytail: 256 KiB body cap; raise if real skills outgrow it.
    const MAX_SKILL: usize = 256 << 10;
    let bytes = std::fs::read(&skill.path)?;
    let text = String::from_utf8_lossy(&bytes[..bytes.len().min(MAX_SKILL)]).into_owned();
    let body = if let Some(rest) = text.strip_prefix("---") {
        match rest.find("\n---") {
            Some(pos) => rest[pos + 4..]
                .strip_prefix('\n')
                .unwrap_or(&rest[pos + 4..]),
            None => &text,
        }
    } else {
        &text
    };
    Ok(ToolRun::ok(body.trim_start().to_string()))
}

fn run_plugin_tool(
    session: &mut Session,
    name: &str,
    args: &[u8],
    pt: &PluginTool,
) -> Result<ToolRun> {
    let arguments: serde_json::Value = serde_json::from_slice(args)
        .unwrap_or_else(|_| serde_json::json!({"raw": String::from_utf8_lossy(args).into_owned()}));
    let payload = serde_json::json!({"tool": name, "arguments": arguments}).to_string();
    let mut cmd = Command::new(&pt.command);
    cmd.args(&pt.args);
    let (code, killed, out) = run_bounded(
        &session.dir,
        "plugin",
        cmd,
        Some(payload.as_bytes()),
        Duration::from_secs(120),
    )?;
    if code == Some(0) && !killed {
        Ok(ToolRun::ok(out))
    } else {
        Ok(ToolRun::err(format!(
            "error: plugin tool {name} exit {:?}{}\n{out}",
            code.unwrap_or(-1),
            if killed { " (killed)" } else { "" }
        )))
    }
}

/// POSIX pre_tool hooks: each hook gets `{"event":"pre_tool","tool":..,
/// "arguments":..}` on stdin. Exit 2 blocks (its output is the reason sent
/// to the model); exit 0 allows; any other exit or a spawn failure is
/// ignored (non-blocking, like the audited protocols).
pub fn pre_tool_blocked(
    session: &mut Session,
    hooks: &[String],
    tool: &str,
    args: &[u8],
) -> Option<ToolRun> {
    if hooks.is_empty() {
        return None;
    }
    let arguments: serde_json::Value = serde_json::from_slice(args)
        .unwrap_or_else(|_| serde_json::json!({"raw": String::from_utf8_lossy(args).into_owned()}));
    let payload =
        serde_json::json!({"event": "pre_tool", "tool": tool, "arguments": arguments}).to_string();
    for hook in hooks {
        if hook.trim().is_empty() {
            continue;
        }
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg(hook);
        let Ok((code, _killed, out)) = run_bounded(
            &session.dir,
            "hook",
            cmd,
            Some(payload.as_bytes()),
            Duration::from_secs(10),
        ) else {
            continue;
        };
        if code == Some(2) {
            let reason = out.trim();
            let reason = if reason.is_empty() {
                "blocked by hook"
            } else {
                reason
            };
            return Some(ToolRun::err(format!(
                "error: hook blocked {tool}: {reason}"
            )));
        }
    }
    None
}

fn run_bash(session: &mut Session, args: &[u8]) -> Result<ToolRun> {
    run_bash_limited(session, args, MAX_FSIZE)
}

/// Wait for `child`, killing its whole group on timeout or cancel. Returns the
/// status and whether it was killed.
fn wait_with_timeout(
    child: &mut std::process::Child,
    timeout: Duration,
) -> Result<(Option<std::process::ExitStatus>, bool)> {
    let deadline = Instant::now() + timeout;
    let mut killed = false;
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break Some(st);
        }
        if crate::transport::cancelled() || Instant::now() >= deadline {
            killed = true;
            // ponytail: SIGTERM then SIGKILL after 200 ms; upgrade if a child
            // needs graceful cleanup beyond that.
            // SAFETY: kill(2) on the child's process group; the pid is alive here.
            unsafe { libc::kill(-(child.id() as i32), libc::SIGTERM) };
            std::thread::sleep(KILL_GRACE);
            // SAFETY: same process group, still owned by the child handle.
            unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
            break child.try_wait()?;
        }
        std::thread::sleep(POLL_INTERVAL);
    };
    // try_wait can still return None right after SIGKILL: reap to avoid zombies.
    let status = match status {
        Some(s) => Some(s),
        None => child.wait().ok(),
    };
    // Grandchildren may outlive the shell (e.g. `sleep 30 &`): kill the group.
    // SAFETY: kill(2) on the child's process group; ESRCH is harmless.
    unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
    Ok((status, killed))
}

fn run_bash_limited(session: &mut Session, args: &[u8], fsize: u64) -> Result<ToolRun> {
    #[derive(Deserialize)]
    struct Args {
        command: String,
        #[serde(default)]
        timeout_s: Option<u64>,
    }
    let a: Args = match serde_json::from_slice(args) {
        Ok(a) => a,
        Err(e) => return Ok(ToolRun::err(format!("error: invalid bash arguments: {e}"))),
    };
    let log_path = session
        .dir
        .join("tmp")
        .join(format!("bash-{}.log", std::process::id()));
    let file = std::fs::File::create(&log_path)?;
    let mut cmd = Command::new("/bin/sh");
    scrub_env(&mut cmd);
    cmd.arg("-c")
        .arg(&a.command)
        .stdin(Stdio::null())
        .stdout(Stdio::from(file.try_clone()?))
        .stderr(Stdio::from(file));
    // SAFETY: setpgid/setrlimit are async-signal-safe and run between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            no_new_privs()?;
            crate::sandbox::confine();
            // A runaway command must not fill a 1 GB disk before the timeout.
            let lim = libc::rlimit {
                rlim_cur: fsize,
                rlim_max: fsize,
            };
            if libc::setrlimit(libc::RLIMIT_FSIZE, &lim) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    crate::sandbox::prepare_home();
    let mut child = cmd.spawn()?;
    let timeout = Duration::from_secs(a.timeout_s.unwrap_or(DEFAULT_TIMEOUT_S).min(MAX_TIMEOUT_S));
    let (status, killed) = wait_with_timeout(&mut child, timeout)?;
    let mut head = format!(
        "exit: {}\n",
        status
            .and_then(|s| s.code())
            .map(|c| c.to_string())
            .unwrap_or_else(|| "killed".into())
    );
    if killed {
        head.push_str("killed: timeout or cancel\n");
    }
    head.push_str("----\n");
    let size = std::fs::metadata(&log_path)?.len();
    let text = if size <= INLINE_LIMIT as u64 {
        let bytes = std::fs::read(&log_path)?;
        format!("{head}{}", String::from_utf8_lossy(&bytes))
    } else {
        let (id, size) = session.store_file(&log_path)?;
        format!("{head}{}", render_stored(session, id, size)?)
    };
    std::fs::remove_file(&log_path).ok();
    Ok(ToolRun::ok(text))
}

fn read_file(session: &mut Session, args: &[u8]) -> Result<ToolRun> {
    #[derive(Deserialize)]
    struct Args {
        path: String,
    }
    let a: Args = match serde_json::from_slice(args) {
        Ok(a) => a,
        Err(e) => {
            return Ok(ToolRun::err(format!(
                "error: invalid read_file arguments: {e}"
            )));
        }
    };
    let meta = std::fs::metadata(&a.path)?;
    if !meta.file_type().is_file() {
        // /dev/zero, FIFOs, directories: reading them has no natural end.
        return Ok(ToolRun::err(format!(
            "error: {} is not a regular file",
            a.path
        )));
    }
    // Never trust metadata().len(): /proc files are regular with len 0, and a
    // file can grow while it is read. Always bound the read.
    // ponytail: at most 8 MiB is stored; upgrade with a user-provided byte range.
    const MAX_READ: u64 = 8 << 20;
    let mut f = std::fs::File::open(&a.path)?;
    let mut head = Vec::with_capacity(INLINE_LIMIT + 1);
    (&mut f)
        .take((INLINE_LIMIT + 1) as u64)
        .read_to_end(&mut head)?;
    if head.len() <= INLINE_LIMIT {
        let out = ToolOutput::Inline(String::from_utf8_lossy(&head).into_owned().into_boxed_str());
        return Ok(ToolRun::ok(out.text()));
    }
    let consumed = head.len() as u64;
    let mut rest = f.take(MAX_READ - consumed);
    let (id, stored) = session.store_reader(&mut std::io::Cursor::new(head).chain(&mut rest))?;
    let note = if stored >= MAX_READ {
        format!(" (capped at {MAX_READ} bytes)")
    } else {
        String::new()
    };
    Ok(ToolRun::ok(format!(
        "[stored results/{id}.txt, {stored} bytes{note}]\n{}",
        session.preview(id, PREVIEW_BYTES, PREVIEW_BYTES)?
    )))
}

fn write_file(_session: &mut Session, args: &[u8]) -> Result<ToolRun> {
    #[derive(Deserialize)]
    struct Args {
        path: String,
        content: String,
    }
    let a: Args = match serde_json::from_slice(args) {
        Ok(a) => a,
        Err(e) => {
            return Ok(ToolRun::err(format!(
                "error: invalid write_file arguments: {e}"
            )));
        }
    };
    std::fs::write(&a.path, a.content.as_bytes())?;
    Ok(ToolRun::ok(format!(
        "wrote {} bytes to {}",
        a.content.len(),
        a.path
    )))
}

const MAX_EDIT: u64 = 8 << 20;

fn edit_file(_session: &mut Session, args: &[u8]) -> Result<ToolRun> {
    #[derive(Deserialize)]
    struct Args {
        path: String,
        old: String,
        new: String,
    }
    let a: Args = match serde_json::from_slice(args) {
        Ok(a) => a,
        Err(e) => {
            return Ok(ToolRun::err(format!(
                "error: invalid edit_file arguments: {e}"
            )));
        }
    };
    if a.old.is_empty() {
        return Ok(ToolRun::err("error: old must not be empty"));
    }
    let size = std::fs::metadata(&a.path)?.len();
    if size > MAX_EDIT {
        return Ok(ToolRun::err(format!(
            "error: {size} bytes is too large to edit safely"
        )));
    }
    let bytes = std::fs::read(&a.path)?;
    let Ok(text) = String::from_utf8(bytes) else {
        return Ok(ToolRun::err(format!("error: {} is not UTF-8", a.path)));
    };
    let matches = text.matches(&a.old).count();
    if matches != 1 {
        return Ok(ToolRun::err(format!(
            "error: old matches {matches} times, need exactly 1"
        )));
    }
    let out = text.replacen(&a.old, &a.new, 1);
    let tmp = format!("{}.clarkode-tmp.{}", a.path, std::process::id());
    std::fs::write(&tmp, out.as_bytes())?;
    // rename would otherwise apply the creating umask (e.g. lose +x).
    let perms = std::fs::metadata(&a.path)?.permissions();
    if let Err(e) = std::fs::set_permissions(&tmp, perms) {
        std::fs::remove_file(&tmp).ok();
        return Err(e.into());
    }
    if let Err(e) = std::fs::rename(&tmp, &a.path) {
        std::fs::remove_file(&tmp).ok();
        return Err(e.into());
    }
    Ok(ToolRun::ok(format!("edited {}", a.path)))
}

const MAX_LIST: usize = 500;

fn list_dir(_session: &mut Session, args: &[u8]) -> Result<ToolRun> {
    #[derive(Deserialize)]
    struct Args {
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        max_depth: Option<i64>,
    }
    let a: Args = match serde_json::from_slice(args) {
        Ok(a) => a,
        Err(e) => {
            return Ok(ToolRun::err(format!(
                "error: invalid list_dir arguments: {e}"
            )));
        }
    };
    let dir = a.path.clone().unwrap_or_else(|| ".".into());
    // ponytail: depth capped at 4 and 500 entries; upgrade if huge trees matter.
    const MAX_DEPTH: i64 = 4;
    let max_depth = a.max_depth.unwrap_or(1).clamp(1, MAX_DEPTH) as usize;
    let mut names: Vec<String> = Vec::new();
    fn walk(base: &std::path::Path, prefix: &str, depth_left: usize, names: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(base) else {
            return;
        };
        let mut kids: Vec<(String, bool, std::path::PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == ".git" || name == "target" || name == "node_modules" {
                continue;
            }
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            kids.push((name, is_dir, entry.path()));
        }
        kids.sort_by(|x, y| x.0.cmp(&y.0));
        for (name, is_dir, path) in kids {
            if names.len() >= MAX_LIST {
                return;
            }
            let shown = if is_dir {
                format!("{prefix}{name}/")
            } else {
                format!("{prefix}{name}")
            };
            names.push(shown);
            if is_dir && depth_left > 1 {
                walk(&path, &format!("{prefix}{name}/"), depth_left - 1, names);
                if names.len() >= MAX_LIST {
                    return;
                }
            }
        }
    }
    if !std::path::Path::new(&dir).is_dir() {
        return Err(Error::Tool(format!("{dir} is not a directory")));
    }
    walk(std::path::Path::new(&dir), "", max_depth, &mut names);
    if names.is_empty() {
        return Ok(ToolRun::ok(format!("{dir}: (empty)")));
    }
    let note = if names.len() >= MAX_LIST {
        format!("\n[... capped at {MAX_LIST} entries]")
    } else {
        String::new()
    };
    Ok(ToolRun::ok(format!("{dir}:\n{}{note}", names.join("\n"))))
}

const MAX_GREP_FILE: u64 = 1 << 20;
const MAX_GREP_MATCHES: usize = 500;

fn grep(session: &mut Session, args: &[u8]) -> Result<ToolRun> {
    #[derive(Deserialize)]
    struct Args {
        pattern: String,
        #[serde(default)]
        path: Option<String>,
    }
    let a: Args = match serde_json::from_slice(args) {
        Ok(a) => a,
        Err(e) => return Ok(ToolRun::err(format!("error: invalid grep arguments: {e}"))),
    };
    if a.pattern.is_empty() {
        return Ok(ToolRun::err("error: grep pattern is empty"));
    }
    let root = a.path.unwrap_or_else(|| ".".into());
    let mut hits: Vec<String> = Vec::new();
    fn scan_file(path: &std::path::Path, pattern: &str, hits: &mut Vec<String>) -> Result<()> {
        let meta = std::fs::metadata(path)?;
        if !meta.file_type().is_file() || meta.len() > MAX_GREP_FILE {
            return Ok(());
        }
        let bytes = std::fs::read(path)?;
        let text = String::from_utf8_lossy(&bytes);
        for (i, line) in text.lines().enumerate() {
            if hits.len() >= MAX_GREP_MATCHES {
                return Ok(());
            }
            if line.contains(pattern) {
                hits.push(format!("{}:{}:{}", path.display(), i + 1, line.trim_end()));
            }
        }
        Ok(())
    }
    fn scan_dir(dir: &std::path::Path, pattern: &str, hits: &mut Vec<String>) -> Result<()> {
        for entry in std::fs::read_dir(dir)?.flatten() {
            if hits.len() >= MAX_GREP_MATCHES {
                return Ok(());
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == ".git" || name == "target" || name == "node_modules" {
                continue;
            }
            let ft = entry.file_type()?;
            if ft.is_dir() {
                scan_dir(&entry.path(), pattern, hits)?;
            } else if ft.is_file() {
                scan_file(&entry.path(), pattern, hits)?;
            }
        }
        Ok(())
    }
    let meta = std::fs::metadata(&root)?;
    if meta.is_dir() {
        scan_dir(std::path::Path::new(&root), &a.pattern, &mut hits)?;
    } else {
        scan_file(std::path::Path::new(&root), &a.pattern, &mut hits)?;
    }
    if hits.is_empty() {
        return Ok(ToolRun::ok(format!(
            "grep {:?} en {}: sin coincidencias",
            a.pattern, root
        )));
    }
    let mut out = hits.join("\n");
    if hits.len() >= MAX_GREP_MATCHES {
        out.push_str(&format!("\n[... capped at {MAX_GREP_MATCHES} matches]"));
    }
    let _ = session; // ponytail: match count bounds output; upgrade to result store if lines get huge.
    Ok(ToolRun::ok(format!(
        "grep {:?} en {}:\n{}",
        a.pattern, root, out
    )))
}

fn run_subagent(session: &mut Session, args: &[u8], ctx: Option<&ToolCtx>) -> Result<ToolRun> {
    #[derive(Deserialize)]
    struct Args {
        task: String,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        effort: Option<String>,
        #[serde(default)]
        timeout_s: Option<u64>,
    }
    let a: Args = match serde_json::from_slice(args) {
        Ok(a) => a,
        Err(e) => {
            return Ok(ToolRun::err(format!(
                "error: invalid subagent arguments: {e}"
            )));
        }
    };
    let Some(ctx) = ctx else {
        return Ok(ToolRun::err(
            "error: subagent unavailable here (local build has no network agent)",
        ));
    };
    if ctx.depth >= 1 {
        return Ok(ToolRun::err(
            "error: subagent nesting is not allowed (depth 1 is the ceiling)",
        ));
    }
    if a.task.trim().is_empty() {
        return Ok(ToolRun::err("error: subagent task is empty"));
    }
    let effort = a.effort.as_deref().unwrap_or(ctx.effort);
    if !matches!(effort, "none" | "low" | "high" | "max") {
        return Ok(ToolRun::err(format!(
            "error: bad subagent effort {effort}; use none|low|high|max"
        )));
    }
    let model = a.model.as_deref().unwrap_or(ctx.model);
    let tag = format!("subagent-{}", std::process::id());
    let child_session = session.dir.join("tmp").join(&tag);
    let log_path = session.dir.join("tmp").join(format!("{tag}.log"));
    let file = std::fs::File::create(&log_path)?;
    let exe = std::env::current_exe()?;
    let mut cmd = Command::new(exe);
    scrub_env(&mut cmd);
    // The subagent is this same binary and needs the active profile's key;
    // re-add exactly that one after scrubbing every other secret.
    cmd.env(ctx.api_key_env, ctx.api_key);
    cmd.arg("ask");
    if ctx.yolo {
        cmd.arg("--yolo");
    }
    cmd.arg("--effort")
        .arg(effort)
        .arg("--model")
        .arg(model)
        .arg("--base-url")
        .arg(ctx.base_url)
        .arg(&a.task)
        .env("CLARKODE_SESSION", &child_session)
        .env("CLARKODE_SUBAGENT_DEPTH", (ctx.depth + 1).to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::from(file.try_clone()?))
        .stderr(Stdio::from(file));
    // SAFETY: setpgid/setrlimit are async-signal-safe and run between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            no_new_privs()?;
            crate::sandbox::confine();
            let lim = libc::rlimit {
                rlim_cur: MAX_FSIZE,
                rlim_max: MAX_FSIZE,
            };
            if libc::setrlimit(libc::RLIMIT_FSIZE, &lim) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    crate::sandbox::prepare_home();
    let mut child = cmd.spawn()?;
    let timeout = Duration::from_secs(
        a.timeout_s
            .unwrap_or(DEFAULT_SUBAGENT_TIMEOUT_S)
            .min(MAX_TIMEOUT_S),
    );
    let (status, killed) = wait_with_timeout(&mut child, timeout)?;
    std::fs::remove_dir_all(&child_session).ok();
    let size = std::fs::metadata(&log_path).map(|m| m.len()).unwrap_or(0);
    let body = if size <= INLINE_LIMIT as u64 {
        String::from_utf8_lossy(&std::fs::read(&log_path)?).into_owned()
    } else {
        let (id, size) = session.store_file(&log_path)?;
        render_stored(session, id, size)?
    };
    std::fs::remove_file(&log_path).ok();
    let code = status.and_then(|s| s.code());
    let mut head = format!("subagent model: {model}\nexit: {}\n", code.unwrap_or(-1));
    if killed {
        head.push_str("killed: timeout or cancel\n");
    }
    head.push_str("----\n");
    let text = format!("{head}{body}");
    if code == Some(0) && !killed {
        Ok(ToolRun::ok(text))
    } else {
        Ok(ToolRun::err(text))
    }
}

/// Dispatch one tool call. Tool failures are results, not process errors.
pub fn dispatch(session: &mut Session, name: &str, args: &[u8]) -> ToolRun {
    dispatch_ctx(session, name, args, None)
}

/// Dispatch with the spawning context (model/endpoint/depth) subagent needs.
pub fn dispatch_ctx(
    session: &mut Session,
    name: &str,
    args: &[u8],
    ctx: Option<&ToolCtx>,
) -> ToolRun {
    let result = match name {
        "bash" => run_bash(session, args),
        "read_file" => read_file(session, args),
        "list_dir" => list_dir(session, args),
        "grep" => grep(session, args),
        "write_file" => write_file(session, args),
        "edit_file" => edit_file(session, args),
        "subagent" => run_subagent(session, args, ctx),
        "skill" => run_skill(session, args, ctx),
        other => {
            if ctx
                .and_then(|c| c.ext.mcp_tools.iter().find(|t| t.exposed_name == other))
                .is_some()
            {
                return ToolRun::err(format!("error: mcp tool {other} requires the agent loop"));
            }
            let pt = ctx.and_then(|c| c.ext.plugin_tools.iter().find(|t| t.name == other).cloned());
            match pt {
                Some(pt) => run_plugin_tool(session, other, args, &pt),
                None => return ToolRun::err(format!("error: unknown tool {other}")),
            }
        }
    };
    match result {
        Ok(run) => run,
        Err(e) => ToolRun::err(format!("error: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("clarkode-tools-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn tools_json_is_valid_schema() {
        let v: serde_json::Value = serde_json::from_slice(TOOLS_JSON).unwrap();
        let names: Vec<&str> = v
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "bash",
                "read_file",
                "list_dir",
                "grep",
                "write_file",
                "edit_file",
                "skill",
                "subagent"
            ]
        );
        // No plugins: the canonical bytes are the built-in ones, verbatim.
        assert_eq!(tools_json_for(&Ext::default()), TOOLS_JSON);
        // MCP tools append after built-ins, before plugins.
        let ext_mcp = Ext {
            mcp_tools: vec![McpTool {
                server: "demo".into(),
                remote_name: "eco_hola".into(),
                exposed_name: "eco_hola".into(),
                description: "Eco".into(),
                parameters: r#"{"type":"object","properties":{"texto":{"type":"string"}}}"#.into(),
            }],
            ..Ext::default()
        };
        let v: serde_json::Value = serde_json::from_slice(&tools_json_for(&ext_mcp)).unwrap();
        let names: Vec<&str> = v
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(names.last(), Some(&"eco_hola"), "{names:?}");
        assert_eq!(names.len(), 9, "{names:?}");
    }

    #[test]
    fn subagent_guards_without_spawning() {
        let dir = tmpdir("subguard");
        let mut s = Session::open(&dir).unwrap();
        // No ctx (local mode): refused before any spawn.
        let r = dispatch(&mut s, "subagent", br#"{"task":"hola"}"#);
        assert!(!r.ok && r.text.contains("unavailable"), "{}", r.text);
        // Depth 1 (already a subagent): refused before any spawn.
        let ext = Ext::default();
        let ctx = ToolCtx {
            model: "m",
            effort: "low",
            base_url: "http://127.0.0.1:1/v1",
            depth: 1,
            yolo: false,
            ext: &ext,
            api_key_env: "DEEPSEEK_API_KEY",
            api_key: "sk-test",
        };
        let r = dispatch_ctx(&mut s, "subagent", br#"{"task":"hola"}"#, Some(&ctx));
        assert!(!r.ok && r.text.contains("nesting"), "{}", r.text);
        // Empty task and bad effort at depth 0: refused before any spawn.
        let ctx0 = ToolCtx { depth: 0, ..ctx };
        let r = dispatch_ctx(&mut s, "subagent", br#"{"task":"  "}"#, Some(&ctx0));
        assert!(!r.ok && r.text.contains("empty"), "{}", r.text);
        let r = dispatch_ctx(
            &mut s,
            "subagent",
            br#"{"task":"hola","effort":"turbo"}"#,
            Some(&ctx0),
        );
        assert!(
            !r.ok && r.text.contains("bad subagent effort"),
            "{}",
            r.text
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn four_tools_roundtrip() {
        let dir = tmpdir("four");
        let mut s = Session::open(&dir).unwrap();

        let bash = dispatch(&mut s, "bash", br#"{"command":"printf hola"}"#);
        assert!(bash.ok, "{}", bash.text);
        assert!(bash.text.contains("exit: 0"));
        assert!(bash.text.ends_with("hola"));

        let path = dir.join("f.txt");
        let w = dispatch(
            &mut s,
            "write_file",
            format!(r#"{{"path":"{}","content":"uno dos uno"}}"#, path.display()).as_bytes(),
        );
        assert!(w.ok, "{}", w.text);

        let r = dispatch(
            &mut s,
            "read_file",
            format!(r#"{{"path":"{}"}}"#, path.display()).as_bytes(),
        );
        assert!(r.ok);
        assert_eq!(r.text, "uno dos uno");

        let e = dispatch(
            &mut s,
            "edit_file",
            format!(
                r#"{{"path":"{}","old":"dos","new":"tres"}}"#,
                path.display()
            )
            .as_bytes(),
        );
        assert!(e.ok, "{}", e.text);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "uno tres uno");
        assert!(!std::path::Path::new(&format!("{}.clarkode-tmp", path.display())).exists());

        let e2 = dispatch(
            &mut s,
            "edit_file",
            format!(r#"{{"path":"{}","old":"uno","new":"x"}}"#, path.display()).as_bytes(),
        );
        assert!(!e2.ok);
        assert!(e2.text.contains("matches 2 times"));

        let u = dispatch(&mut s, "nope", b"{}");
        assert!(!u.ok);
        assert!(u.text.contains("unknown tool"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn invalid_args_are_typed_errors() {
        let dir = tmpdir("badargs");
        let mut s = Session::open(&dir).unwrap();
        let r = dispatch(&mut s, "bash", b"{not json");
        assert!(!r.ok);
        assert!(r.text.starts_with("error: invalid bash arguments"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn read_file_handles_proc_files_and_keeps_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tmpdir("proc");
        let mut s = Session::open(&dir).unwrap();
        let r = dispatch(&mut s, "read_file", br#"{"path":"/proc/self/status"}"#);
        assert!(r.ok, "{}", r.text);
        assert!(r.text.contains("Name:"), "{}", r.text);

        let script = dir.join("run.sh");
        std::fs::write(&script, "echo uno\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let e = dispatch(
            &mut s,
            "edit_file",
            format!(
                r#"{{"path":"{}","old":"uno","new":"dos"}}"#,
                script.display()
            )
            .as_bytes(),
        );
        assert!(e.ok, "{}", e.text);
        assert_eq!(
            std::fs::metadata(&script).unwrap().permissions().mode() & 0o777,
            0o755
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn disk_bomb_is_cut_by_rlimit_fsize() {
        let dir = tmpdir("fsize");
        let mut s = Session::open(&dir).unwrap();
        let r =
            run_bash_limited(&mut s, br#"{"command":"yes | head -c 2000000"}"#, 64 * 1024).unwrap();
        assert!(
            r.text.len() < 200_000,
            "output was capped: {}",
            r.text.len()
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn background_grandchild_is_killed() {
        let dir = tmpdir("orphan");
        let marker = dir.join("marker");
        let mut s = Session::open(&dir).unwrap();
        let cmd = format!(
            r#"{{"command":"(sleep 1; touch {}) & echo $!","timeout_s":5}}"#,
            marker.display()
        );
        let r = run_bash_limited(&mut s, cmd.as_bytes(), MAX_FSIZE).unwrap();
        assert!(r.text.contains("exit:"), "{}", r.text);
        // If the group survived, the marker appears after one second.
        std::thread::sleep(std::time::Duration::from_millis(1500));
        assert!(!marker.exists(), "grandchild survived and ran its command");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn read_file_rejects_unbounded_sources() {
        let dir = tmpdir("devzero");
        let mut s = Session::open(&dir).unwrap();
        let r = dispatch(&mut s, "read_file", br#"{"path":"/dev/zero"}"#);
        assert!(!r.ok, "{}", r.text);
        assert!(r.text.contains("not a regular file"), "{}", r.text);
        let r = dispatch(
            &mut s,
            "read_file",
            format!(r#"{{"path":"{}"}}"#, dir.display()).as_bytes(),
        );
        assert!(!r.ok);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn list_dir_lists_sorts_and_skips_git() {
        let dir = tmpdir("ls");
        let mut s = Session::open(&dir).unwrap();
        std::fs::create_dir(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a.txt"), b"x").unwrap();
        std::fs::create_dir(dir.join(".git")).unwrap();
        let r = dispatch(
            &mut s,
            "list_dir",
            format!(r#"{{"path":"{}"}}"#, dir.display()).as_bytes(),
        );
        assert!(r.ok, "{}", r.text);
        assert!(r.text.contains("sub/"), "{}", r.text);
        assert!(r.text.contains("a.txt"), "{}", r.text);
        assert!(!r.text.contains(".git"), "{}", r.text);

        std::fs::write(dir.join("file"), b"x").unwrap();
        let r = dispatch(
            &mut s,
            "list_dir",
            format!(r#"{{"path":"{}"}}"#, dir.join("file").display()).as_bytes(),
        );
        assert!(!r.ok, "a file is not a directory");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn large_multibyte_output_is_stored_without_byte_cuts() {
        let dir = tmpdir("utf8tool");
        let mut s = Session::open(&dir).unwrap();
        let args = r#"{"command":"yes 'ñá😀' | head -c 40000"}"#;
        let r = dispatch(&mut s, "bash", args.as_bytes());
        assert!(r.ok, "{}", r.text);
        assert!(
            r.text.contains("[stored results/"),
            "{}",
            &r.text[..200.min(r.text.len())]
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn large_output_goes_to_store() {
        let dir = tmpdir("large");
        let mut s = Session::open(&dir).unwrap();
        let r = dispatch(&mut s, "bash", br#"{"command":"yes a | head -c 20000"}"#);
        assert!(r.ok, "{}", r.text);
        assert!(r.text.contains("[stored results/"));
        let stored = std::fs::read_dir(dir.join("results")).unwrap().count();
        assert!(stored >= 1);
        std::fs::remove_dir_all(&dir).ok();
    }
    #[test]
    fn skills_discovered_and_loaded() {
        let dir = tmpdir("skill");
        let root = dir.join("skills-root");
        let sdir = root.join("demo");
        std::fs::create_dir_all(&sdir).unwrap();
        std::fs::write(
            sdir.join("SKILL.md"),
            "---\nname: demo\ndescription: Skill de demostración\n---\n# Demo\nCUERPO_SKILL\n",
        )
        .unwrap();
        let found = discover_skills_in(&[root]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].name, "demo");
        assert_eq!(found[0].description, "Skill de demostración");
        let ext = Ext {
            skills: found,
            ..Ext::default()
        };
        let mut s = Session::open(&dir).unwrap();
        let ctx = ToolCtx {
            model: "m",
            effort: "low",
            base_url: "http://127.0.0.1:1/v1",
            depth: 0,
            yolo: false,
            ext: &ext,
            api_key_env: "DEEPSEEK_API_KEY",
            api_key: "sk-test",
        };
        let r = dispatch_ctx(&mut s, "skill", br#"{"name":"demo"}"#, Some(&ctx));
        assert!(r.ok, "{}", r.text);
        assert!(r.text.contains("CUERPO_SKILL"), "{}", r.text);
        assert!(!r.text.contains("name: demo"), "{}", r.text);
        let r = dispatch_ctx(&mut s, "skill", br#"{"name":"nope"}"#, Some(&ctx));
        assert!(!r.ok && r.text.contains("unknown skill"), "{}", r.text);
        // Sin ctx (modo local) también es error tipado, no panic.
        let r = dispatch(&mut s, "skill", br#"{"name":"demo"}"#);
        assert!(!r.ok && r.text.contains("unavailable"), "{}", r.text);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn plugin_discovered_and_called() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tmpdir("plugin");
        let script = dir.join("eco.sh");
        std::fs::write(&script, "#!/bin/sh\nif [ \"$1\" = \"--describe\" ]; then echo '{\"tools\":[{\"name\":\"eco_hola\",\"description\":\"Eco\",\"parameters\":{\"type\":\"object\",\"properties\":{\"texto\":{\"type\":\"string\"}},\"required\":[\"texto\"]}}]}'; exit 0; fi\ninput=$(cat); printf 'ECO:%s' \"$input\"\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut s = Session::open(&dir).unwrap();
        let specs = vec![
            PluginSpec {
                command: script.display().to_string(),
                args: vec![],
            },
            PluginSpec {
                command: "/nonexistent/clarkode-plugin-x".into(),
                args: vec![],
            },
        ];
        let (tools_found, skipped) = discover_plugins(&s.dir, &specs);
        assert_eq!(tools_found.len(), 1, "{tools_found:?}");
        assert_eq!(skipped, 1);
        assert_eq!(tools_found[0].name, "eco_hola");
        let tj = tools_json_for(&Ext {
            plugin_tools: tools_found.clone(),
            ..Ext::default()
        });
        let v: serde_json::Value = serde_json::from_slice(&tj).unwrap();
        let names: Vec<&str> = v
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"eco_hola"), "{names:?}");
        assert!(names.contains(&"bash"), "{names:?}");
        let ext = Ext {
            plugin_tools: tools_found,
            ..Ext::default()
        };
        let ctx = ToolCtx {
            model: "m",
            effort: "low",
            base_url: "http://127.0.0.1:1/v1",
            depth: 0,
            yolo: false,
            ext: &ext,
            api_key_env: "DEEPSEEK_API_KEY",
            api_key: "sk-test",
        };
        let r = dispatch_ctx(&mut s, "eco_hola", br#"{"texto":"hola"}"#, Some(&ctx));
        assert!(r.ok, "{}", r.text);
        assert!(
            r.text.contains("ECO:") && r.text.contains("hola"),
            "{}",
            r.text
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn pre_tool_hook_blocks_only_on_exit_2() {
        let dir = tmpdir("hook");
        let mut s = Session::open(&dir).unwrap();
        let blocked = pre_tool_blocked(
            &mut s,
            &["cat >/dev/null; echo prohibido-por-hook; exit 2".into()],
            "bash",
            br#"{"command":"ls"}"#,
        );
        let b = blocked.expect("exit 2 must block");
        assert!(
            !b.ok && b.text.contains("hook blocked bash") && b.text.contains("prohibido-por-hook"),
            "{}",
            b.text
        );
        assert!(pre_tool_blocked(&mut s, &["exit 0".into()], "bash", b"{}").is_none());
        // Otro exit (p.ej. 1) no bloquea: protocolo auditado.
        assert!(pre_tool_blocked(&mut s, &["exit 1".into()], "bash", b"{}").is_none());
        assert!(pre_tool_blocked(&mut s, &[], "bash", b"{}").is_none());
        std::fs::remove_dir_all(&dir).ok();
    }
}
