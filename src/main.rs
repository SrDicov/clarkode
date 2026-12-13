//! Clarkode: a minimal DeepSeek agent harness. One thread, one wire shape,
//! bounded buffers, no async runtime.

// The local-only build uses a subset of these modules; the rest is the network
// harness, compiled out by the `tls` feature. Keeping one source avoids a fork.
#[cfg(feature = "tls")]
mod channels;
#[cfg(feature = "tls")]
mod config;
#[cfg_attr(not(feature = "tls"), allow(dead_code))]
mod core;
#[cfg(feature = "tls")]
mod deepseek;
#[cfg(feature = "tls")]
mod mcp;
#[cfg_attr(not(feature = "tls"), allow(dead_code))]
mod sandbox;
#[cfg_attr(not(feature = "tls"), allow(dead_code))]
mod session;
// Phase A model is verified but not yet wired into the live store (Phase B).
#[allow(dead_code)]
mod slab;
#[cfg_attr(not(feature = "tls"), allow(dead_code))]
mod tools;
mod transport;
#[cfg(feature = "tls")]
mod tui;
// Phase B WAL is additive this release (JSONL stays the live store).
#[allow(dead_code)]
mod wal;

#[cfg(feature = "tls")]
use std::io::BufReader;
use std::io::{BufRead, Read, Write};
#[cfg(feature = "tls")]
use std::path::Path;
use std::path::PathBuf;
#[cfg(feature = "tls")]
use std::time::{Duration, Instant};

use crate::core::{Error, Result};
#[cfg(feature = "tls")]
use crate::core::{Role, StoredMessage};
#[cfg(feature = "tls")]
use crate::deepseek::{Effort, MODEL_FLASH, MODEL_PRO};
use crate::session::Session;

const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Session root used when no --session / CLARKODE_SESSION is given.
const DEFAULT_SESSION_DIR: &str = ".clarkode";
/// Cap for the system prompt (AGENTS.md / --system-file): it rides every request.
#[cfg(feature = "tls")]
const MAX_SYSTEM_FILE: usize = 64 * 1024;
/// Cap for an error response body we are willing to show.
#[cfg(feature = "tls")]
const MAX_ERROR_BODY: usize = 64 * 1024;

/// Model from the environment, falling back to the flash default.
#[cfg(feature = "tls")]
fn default_model() -> String {
    std::env::var("DEEPSEEK_MODEL").unwrap_or_else(|_| MODEL_FLASH.to_string())
}

/// Base URL from the environment, falling back to the public endpoint.
#[cfg(feature = "tls")]
fn base_url_env() -> String {
    std::env::var("DEEPSEEK_BASE_URL").unwrap_or_else(|_| deepseek::DEFAULT_BASE_URL.into())
}

fn sessions_root() -> PathBuf {
    PathBuf::from(DEFAULT_SESSION_DIR).join("sessions")
}

#[cfg(feature = "tls")]
const SYSTEM_PROMPT: &str = "You are Clarkode, a minimal coding agent in the user's terminal. \
You have tools: bash, read_file, list_dir, grep, write_file, edit_file, skill, subagent. Use subagent for one self-contained side task (isolated child, fresh session, same endpoint); it cannot nest. Work in the current directory. \
Inspect before editing; prefer small verifiable steps; verify with bash after changes. \
Never invent file contents. If a tool fails, read the error and adapt. \
Answer in the user's language, concise.";

/// One model delta: reasoning and content stay separate.
#[cfg(feature = "tls")]
pub enum Delta<'a> {
    Reasoning(&'a str),
    Content(&'a str),
}

/// Frontend events produced by one user turn.
#[cfg(feature = "tls")]
pub enum AgentEvent<'a> {
    Reasoning(&'a str),
    Content(&'a str),
    Status(&'a str),
    ToolStart(&'a str),
    ToolDone { ok: bool, preview: &'a str },
    Usage(core::Usage),
    Metrics(core::Metrics),
    TurnDone,
}

#[cfg(feature = "tls")]
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(feature = "tls")]
const IDLE_TIMEOUT: Duration = Duration::from_secs(120);
#[cfg(feature = "tls")]
const TURN_DEADLINE: Duration = Duration::from_secs(600);
/// Poll interval while sleeping between retries (keeps cancel responsive).
#[cfg(feature = "tls")]
const RETRY_POLL: Duration = Duration::from_millis(10);
/// Buffer for the request head + streamed body before it hits the socket.
#[cfg(feature = "tls")]
const WRITE_BUF: usize = 8192;
/// A model listing is a small request: never hang the TUI on it.
#[cfg(feature = "tls")]
const MODELS_TIMEOUT: Duration = Duration::from_secs(10);

fn main() {
    if let Err(e) = run() {
        eprintln!("clarkode: {e}");
        // POSIX: 130 = terminated by SIGINT.
        std::process::exit(if matches!(e, Error::Cancelled) {
            130
        } else {
            1
        });
    }
}

fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version" | "-V" | "version") => {
            println!("clarkode {VERSION}");
            Ok(())
        }
        Some("--help" | "-h" | "help") => help_cmd(args.get(1).map(String::as_str)),
        Some("migrate") => migrate_cmd(&args[1..]),
        Some("local") => local_mode(),
        Some("doctor") => doctor_cmd(&args[1..]),
        Some("setup") => setup_cmd(&args[1..]),
        Some("models") => models_cmd(&args[1..]),
        Some("sessions") => sessions_cmd(&args[1..]),
        Some("resume") => resume_cmd(&args[1..]),
        Some("mcp") => mcp_cmd(&args[1..]),
        Some("bot") => bot_cmd(&args[1..]),
        Some("tui") => tui_cmd(&args[1..]),
        Some("ask") => ask_cmd(&args[1..]),
        // Bare flags open the TUI, like `fx --model …`.
        Some(first) if first.starts_with('-') => tui_cmd(&args),
        None => default_mode(),
        Some(other) => Err(Error::Config(format!(
            "unknown command {other}; try: clarkode help"
        ))),
    }
}

/// Concise CLI help. Each topic is a static string: no formatting table.
fn help_cmd(topic: Option<&str>) -> Result<()> {
    match topic {
        Some("ask") => println!(concat!(
            "clarkode ask [flags] <prompt>\n",
            "\n  One answer and exit. Flags: -m/--model, -e/--effort, -s/--session,\n",
            "  --image <path>, --base-url <url>, --profile <n>, --system-file <path>, --yolo.\n",
            "  stdin: clarkode ask \"summarize\" < file.txt",
        )),
        Some("tui" | "resume") => println!(concat!(
            "clarkode [tui] [flags]\n",
            "\n  Open the TUI. Flags: -m/--model, -e/--effort, -s/--session <n>,\n",
            "  --base-url <url>, --profile <n>, --system-file <path>, --yolo.\n",
            "  clarkode resume <session> [flags]  resume a saved session.\n",
            "  clarkode --model pro --effort max  also opens the TUI.",
        )),
        Some("sessions") => println!(concat!(
            "clarkode sessions            list sessions and their size\n",
            "  clarkode sessions rm <n>      delete a session (not the active one)",
        )),
        Some("mcp") => println!(concat!(
            "clarkode mcp [list]          connect and list global MCP servers\n",
            "  clarkode mcp reload          reconnect (same as list, bypass cache)",
        )),
        Some("models") => println!(concat!(
            "clarkode models [--base-url <url>] [--profile <n>]\n",
            "  List the models the endpoint advertises.",
        )),
        Some("doctor") => println!(concat!(
            "clarkode doctor [--base-url <url>] [--model <m>] [--profile <n>]\n",
            "  Check config, API key and connectivity.",
        )),
        Some("setup") => println!(concat!(
            "clarkode setup [--base-url <url>] [--model <m>] [--profile <n>]\n",
            "  First run: write the global config with one profile.\n",
            "  It never stores the key: export DEEPSEEK_API_KEY=... afterwards.",
        )),
        Some("migrate") => println!(concat!(
            "clarkode migrate --from-jsonl [--session <dir>]\n",
            "  Migrate a frozen events.jsonl to the WAL store.",
        )),
        Some("bot") => println!(concat!(
            "clarkode bot [telegram|discord|whatsapp] [--profile <n>] [--yolo]\n",
            "  Telegram/Discord/WhatsApp use their allowlist as the security boundary.",
        )),
        Some("local") => println!(concat!(
            "clarkode local\n",
            "  Offline mode: tools over JSONL on stdin/stdout (build without the tls feature).",
        )),
        Some("keys" | "shortcuts") => {
            #[cfg(feature = "tls")]
            println!("{}", tui::KEYS);
            #[cfg(not(feature = "tls"))]
            println!("key bindings are shown in builds with the tls feature");
        }
        Some(other) => {
            return Err(Error::Config(format!(
                "no help for {other}; topics: ask tui resume sessions mcp models doctor setup migrate bot local keys"
            )));
        }
        None => {
            println!("clarkode {} — minimal DeepSeek agent", VERSION);
            println!(concat!(
                "\nUSAGE\n",
                "\n  clarkode [flags]                 open the TUI\n",
                "  clarkode ask [flags] <prompt>    one answer and exit\n",
                "  clarkode resume <session>        resume a session\n",
                "  clarkode sessions [rm <n>]       list or delete sessions\n",
                "  clarkode models                  endpoint models\n",
                "  clarkode mcp [list|reload]       MCP servers\n",
                "  clarkode doctor                  config, API key and connectivity\n",
                "  clarkode setup                   first-run global config\n",
                "  clarkode migrate --from-jsonl    migrate to the WAL store\n",
                "  clarkode bot [platform]          chat bots\n",
                "  clarkode local                   tools over JSONL, offline\n",
                "  clarkode help <topic>            help for one command\n",
                "\nGLOBAL FLAGS\n",
                "\n  -m, --model <m>   -e, --effort <none|low|high|max>\n",
                "  -s, --session <n> --base-url <url>  --profile <n>\n",
                "  --system-file <path>  --yolo  -h, --help  -V, --version\n",
                "\nInside the TUI: /help for commands, /keys for key bindings.",
            ));
        }
    }
    Ok(())
}

fn validate_session_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    if ok {
        Ok(())
    } else {
        Err(Error::Config(format!(
            "invalid session name {name:?}: use [A-Za-z0-9._-], not . or .."
        )))
    }
}

fn session_dirs() -> Vec<(String, PathBuf)> {
    let mut rows = vec![("default".to_string(), session_dir(None))];
    let root = sessions_root();
    if let Ok(entries) = std::fs::read_dir(&root) {
        for entry in entries.flatten() {
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false)
                && let Some(name) = entry.file_name().to_str()
            {
                rows.push((name.to_string(), entry.path()));
            }
        }
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    rows
}

fn session_dir(name: Option<&str>) -> PathBuf {
    if let Some(dir) = std::env::var_os("CLARKODE_SESSION") {
        return PathBuf::from(dir);
    }
    match name {
        Some(n) => named_session_dir(n),
        None => PathBuf::from(DEFAULT_SESSION_DIR),
    }
}

fn named_session_dir(name: &str) -> PathBuf {
    sessions_root().join(name)
}

/// `clarkode sessions [rm <n>]`: filesystem only, no API key needed.
fn sessions_cmd(args: &[String]) -> Result<()> {
    let mut rm: Option<&str> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "rm" | "--rm" => {
                i += 1;
                let Some(name) = args.get(i) else {
                    return Err(Error::Config("sessions rm needs a session name".into()));
                };
                rm = Some(name);
            }
            other => {
                return Err(Error::Config(format!(
                    "unexpected sessions argument {other}; use: clarkode sessions [rm <n>]"
                )));
            }
        }
        i += 1;
    }
    if let Some(name) = rm {
        validate_session_name(name)?;
        let dir = named_session_dir(name);
        if !dir.is_dir() {
            return Err(Error::Session(format!("no such session {name}")));
        }
        crate::session::remove_session(&dir)?;
        println!("session {name} deleted");
        return Ok(());
    }
    let current = std::fs::canonicalize(session_dir(None)).ok();
    println!("sesiones en {}", sessions_root().display());
    for (name, dir) in session_dirs() {
        let is_current = current.is_some() && std::fs::canonicalize(&dir).ok() == current;
        let tag = if is_current {
            " [current]"
        } else if crate::session::lock_is_held(&dir) {
            " [locked]"
        } else {
            ""
        };
        let info = crate::session::session_info(&dir);
        let title = info
            .title
            .as_deref()
            .map(|t| format!(" · {t}"))
            .unwrap_or_default();
        println!(
            "  {name}{tag}{title} · {} msgs · {:.1} KiB · ${:.4}",
            info.msgs,
            info.size as f64 / 1024.0,
            info.cost_usd
        );
    }
    println!("\nclarkode resume <n> · clarkode sessions rm <n>");
    Ok(())
}

/// `clarkode resume <n> [flags]`: sugar for `tui --session <n>`.
fn resume_cmd(args: &[String]) -> Result<()> {
    let (name, rest) = match args.first() {
        Some(first) if !first.starts_with('-') => (Some(first.as_str()), &args[1..]),
        _ => (None, args),
    };
    let mut forwarded: Vec<String> = Vec::with_capacity(rest.len() + 2);
    if let Some(name) = name {
        forwarded.push("--session".into());
        forwarded.push(name.to_string());
    }
    forwarded.extend(rest.iter().cloned());
    tui_cmd(&forwarded)
}

// ---------------------------------------------------------------------------
// local-only mode: tools over JSONL stdin/stdout, no network

const MAX_LOCAL_LINE: usize = 1 << 20;

fn local_mode() -> Result<()> {
    transport::install()?;
    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    run_local(
        std::io::BufReader::new(stdin.lock()),
        &mut out,
        &session_dir(None),
    )
}

fn run_local<R: BufRead, W: Write>(
    mut reader: R,
    out: &mut W,
    dir: &std::path::Path,
) -> Result<()> {
    let mut session = Session::open(dir)?;
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = (&mut reader)
            .take((MAX_LOCAL_LINE + 1) as u64)
            .read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        if buf.len() > MAX_LOCAL_LINE {
            // Resync to the next newline instead of buffering an unbounded line.
            if buf.last() != Some(&b'\n') {
                let mut sink = Vec::new();
                reader.read_until(b'\n', &mut sink)?;
            }
            writeln!(
                out,
                "{}",
                serde_json::json!({"ok": false, "output": "error: request line too large"})
            )?;
            out.flush()?;
            continue;
        }
        let line = String::from_utf8_lossy(&buf);
        if line.trim().is_empty() {
            continue;
        }
        // A Ctrl-C cancels one command, not the rest of the session.
        transport::reset_cancel();
        #[derive(serde::Deserialize)]
        struct Req {
            tool: String,
            #[serde(default)]
            args: serde_json::Value,
        }
        let reply = match serde_json::from_str::<Req>(&line) {
            Ok(req) => {
                let args = serde_json::to_vec(&req.args)?;
                let run = tools::dispatch(&mut session, &req.tool, &args);
                serde_json::json!({ "ok": run.ok, "output": run.text })
            }
            Err(e) => {
                serde_json::json!({ "ok": false, "output": format!("error: invalid request: {e}") })
            }
        };
        writeln!(out, "{reply}")?;
        out.flush()?;
    }
    session.sync()?;
    Ok(())
}

// ---------------------------------------------------------------------------
// CLI

#[cfg(feature = "tls")]
struct AskArgs {
    prompt: String,
    effort: Effort,
    image: Option<PathBuf>,
    model: Option<String>,
    session: Option<String>,
    system_file: Option<PathBuf>,
    base_url: Option<String>,
    profile: Option<String>,
    yolo: bool,
}

/// Strict validation only applies to the stock DeepSeek endpoint.
#[cfg(feature = "tls")]
fn check_model_for(base: &BaseUrl, model: &str, has_images: bool) -> Result<()> {
    if base.is_deepseek() {
        check_model_switch(model, has_images)?;
    }
    Ok(())
}

/// Pure rule shared by the agent and the TUI dispatcher tests.
#[cfg(feature = "tls")]
fn check_model_switch(model: &str, has_images: bool) -> Result<()> {
    deepseek::validate_model(model)?;
    if !deepseek::supports_vision(model) && has_images {
        return Err(Error::Config(format!(
            "{model} does not support images already in this session"
        )));
    }
    Ok(())
}

/// Tools that mutate state: hard-blocked while plan mode is on.
#[cfg(feature = "tls")]
fn plan_denied(name: &str) -> bool {
    matches!(name, "bash" | "write_file" | "edit_file" | "subagent")
}

/// H-1: Plan must also block extension tools. MCP/plugin names are
/// server-chosen (`fs__write_file`, …) so a builtin-name match misses
/// them, and the MCP branch bypasses `permission_denied` entirely.
/// Extensions have no provably-safe read-only subset, so Plan denies
/// the whole extension surface (simpler and safer than a whitelist).
#[cfg(feature = "tls")]
fn plan_denied_ext(name: &str, ext: &tools::Ext) -> bool {
    plan_denied(name)
        || ext.mcp_tools.iter().any(|t| t.exposed_name == name)
        || ext.plugin_tools.iter().any(|t| t.name == name)
}

#[cfg(feature = "tls")]
fn parse_model(s: &str) -> Result<String> {
    const ALIASES: &[(&str, &str)] = &[("flash", MODEL_FLASH), ("pro", MODEL_PRO)];
    let m = ALIASES
        .iter()
        .find(|(alias, _)| *alias == s)
        .map(|(_, model)| *model)
        .unwrap_or(s);
    // Other providers have arbitrary names; only DeepSeek's are known here.
    if m.starts_with("deepseek") {
        deepseek::validate_model(m)?;
    }
    Ok(m.to_string())
}

/// Flags shared by every CLI command. `parse_flags` rejects anything the
/// command does not accept, so the four commands cannot drift apart.
#[cfg(feature = "tls")]
#[derive(Default)]
struct CliArgs {
    base_url: Option<String>,
    model: Option<String>,
    effort: Option<Effort>,
    session: Option<String>,
    system_file: Option<PathBuf>,
    image: Option<PathBuf>,
    profile: Option<String>,
    yolo: bool,
    words: Vec<String>,
}

#[cfg(feature = "tls")]
fn parse_flags(args: &[String], allowed: &[&str]) -> Result<CliArgs> {
    let mut out = CliArgs::default();
    let mut i = 0;
    while i < args.len() {
        // Short aliases are the ones fx users type; the allowed list stays long.
        let raw = args[i].as_str();
        let flag = match raw {
            "-m" => "--model",
            "-e" => "--effort",
            "-s" => "--session",
            "-f" => "--system-file",
            "-p" => "--profile",
            "-y" => "--yolo",
            other => other,
        };
        if !flag.starts_with("--") {
            out.words.push(raw.to_string());
            i += 1;
            continue;
        }
        if !allowed.contains(&flag) {
            return Err(Error::Config(format!("unknown option {flag}")));
        }
        if flag == "--yolo" {
            out.yolo = true;
            i += 1;
            continue;
        }
        i += 1;
        let value = args
            .get(i)
            .ok_or_else(|| Error::Config(format!("{flag} needs a value")))?;
        match flag {
            "--base-url" => out.base_url = Some(value.clone()),
            "--model" => out.model = Some(parse_model(value)?),
            "--effort" => {
                out.effort = Some(Effort::parse(value).ok_or_else(|| {
                    Error::Config(format!("bad effort {value}; use none|low|high|max"))
                })?)
            }
            "--session" => {
                validate_session_name(value)?;
                out.session = Some(value.clone());
            }
            "--system-file" => out.system_file = Some(PathBuf::from(value)),
            "--image" => out.image = Some(PathBuf::from(value)),
            "--profile" => out.profile = Some(value.clone()),
            _ => {}
        }
        i += 1;
    }
    Ok(out)
}

#[cfg(feature = "tls")]
fn parse_ask(args: &[String]) -> Result<AskArgs> {
    let a = parse_flags(
        args,
        &[
            "--effort",
            "--session",
            "--system-file",
            "--image",
            "--model",
            "--base-url",
            "--profile",
            "--yolo",
        ],
    )?;
    if a.words.is_empty() {
        return Err(Error::Config("ask needs a prompt".into()));
    }
    Ok(AskArgs {
        prompt: a.words.join(" "),
        effort: a.effort.unwrap_or(Effort::High),
        image: a.image,
        model: a.model,
        session: a.session,
        system_file: a.system_file,
        base_url: a.base_url,
        profile: a.profile,
        yolo: a.yolo,
    })
}

// ---------------------------------------------------------------------------
// Agent (network)

#[cfg(feature = "tls")]
struct BaseUrl {
    host: String,
    port: u16,
    path: String,
    tls: bool,
}

#[cfg(feature = "tls")]
/// Scheme, host, port and path prefix of an http(s) URL.
#[cfg(feature = "tls")]
pub(crate) struct UrlParts {
    pub host: String,
    pub port: u16,
    pub tls: bool,
    pub prefix: String,
}

#[cfg(feature = "tls")]
pub(crate) fn parse_url(s: &str) -> Result<UrlParts> {
    let (rest, tls, default_port) = if let Some(r) = s.strip_prefix("https://") {
        (r, true, 443u16)
    } else if let Some(r) = s.strip_prefix("http://") {
        (r, false, 80u16)
    } else {
        return Err(Error::Config(format!(
            "unsupported base URL {s}: use http:// or https://"
        )));
    };
    let (hostport, prefix) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (
            h,
            p.parse::<u16>()
                .map_err(|_| Error::Config(format!("bad port in {s}")))?,
        ),
        None => (hostport, default_port),
    };
    if host.is_empty() {
        return Err(Error::Config(format!("bad base URL {s}")));
    }
    Ok(UrlParts {
        host: host.to_string(),
        port,
        tls,
        prefix: prefix.trim_end_matches('/').to_string(),
    })
}

#[cfg(feature = "tls")]
fn parse_base_url(s: &str) -> Result<BaseUrl> {
    let u = parse_url(s)?;
    Ok(BaseUrl {
        host: u.host,
        port: u.port,
        path: chat_path(&u.prefix),
        tls: u.tls,
    })
}

/// Join a base prefix with the chat path without duplicating `/v1`.
#[cfg(feature = "tls")]
fn chat_path(prefix: &str) -> String {
    let p = prefix.trim_end_matches('/');
    if p.ends_with("/v1") {
        format!("{p}/chat/completions")
    } else {
        format!("{p}{}", deepseek::CHAT_PATH)
    }
}

#[cfg(feature = "tls")]
impl BaseUrl {
    fn scheme(&self) -> &'static str {
        if self.tls { "https" } else { "http" }
    }

    /// True only for the stock DeepSeek endpoint, where model names are known.
    fn is_deepseek(&self) -> bool {
        self.tls && self.port == 443 && self.host == "api.deepseek.com"
    }

    /// Sibling endpoint of the chat path, e.g. `/v1/models`.
    fn endpoint(&self, tail: &str) -> String {
        format!(
            "{}{tail}",
            self.path.strip_suffix("/chat/completions").unwrap_or("")
        )
    }
}

/// Plain or TLS stream, chosen by the base URL scheme.
#[cfg(feature = "tls")]
pub(crate) enum Conn {
    Plain(std::net::TcpStream),
    Tls(Box<transport::TlsStream>),
}

#[cfg(feature = "tls")]
impl std::io::Read for Conn {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Conn::Plain(s) => s.read(buf),
            Conn::Tls(s) => s.read(buf),
        }
    }
}

#[cfg(feature = "tls")]
impl Conn {
    /// Adjust the read timeout (WebSocket heartbeats need a short one).
    pub fn set_read_timeout(&mut self, timeout: Duration) -> std::io::Result<()> {
        match self {
            Conn::Plain(s) => s.set_read_timeout(Some(timeout)),
            Conn::Tls(s) => {
                s.set_timeout(timeout);
                Ok(())
            }
        }
    }
}

#[cfg(feature = "tls")]
impl std::io::Write for Conn {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Conn::Plain(s) => s.write(buf),
            Conn::Tls(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Conn::Plain(s) => s.flush(),
            Conn::Tls(s) => s.flush(),
        }
    }
}

#[cfg(feature = "tls")]
pub(crate) fn connect_any(
    host: &str,
    port: u16,
    tls: bool,
    idle: Duration,
) -> std::io::Result<Conn> {
    if tls {
        transport::TlsStream::connect(host, port, CONNECT_TIMEOUT, idle)
            .map(|s| Conn::Tls(Box::new(s)))
    } else {
        transport::connect_plain(host, port, CONNECT_TIMEOUT, idle).map(Conn::Plain)
    }
}

#[cfg(feature = "tls")]
fn connect_stream_with(base: &BaseUrl, idle: Duration) -> std::io::Result<Conn> {
    connect_any(&base.host, base.port, base.tls, idle)
}

#[cfg(feature = "tls")]
fn connect_stream(base: &BaseUrl) -> std::io::Result<Conn> {
    connect_stream_with(base, IDLE_TIMEOUT)
}

#[cfg(feature = "tls")]
fn user_message(prompt: &str, image: Option<&Path>, model: &str) -> Result<StoredMessage> {
    if let Some(p) = image {
        if !deepseek::supports_vision(model) {
            return Err(Error::Config(format!(
                "model {model} does not support images; use {MODEL_FLASH}"
            )));
        }
        let size = std::fs::metadata(p)?.len();
        let mut wire = Vec::new();
        wire.extend_from_slice(br#"{"type":"text","text":"#);
        core::json_escape_into(prompt, &mut wire);
        wire.push(b'}');
        return Ok(StoredMessage {
            seq: 0,
            role: Role::User,
            wire: wire.into_boxed_slice(),
            reasoning: None,
            image: Some(core::ImageRef {
                path: p.to_path_buf(),
                size,
                mime: session::mime_for(p),
            }),
        });
    }
    let mut wire = Vec::new();
    wire.extend_from_slice(br#""content":"#);
    core::json_escape_into(prompt, &mut wire);
    Ok(StoredMessage::simple(
        0,
        Role::User,
        wire.into_boxed_slice(),
    ))
}

#[cfg(feature = "tls")]
fn tool_result_wire(id: &str, content: &str) -> Box<[u8]> {
    let mut out = Vec::new();
    out.extend_from_slice(br#""tool_call_id":"#);
    core::json_escape_into(id, &mut out);
    out.extend_from_slice(br#","content":"#);
    core::json_escape_into(content, &mut out);
    out.into_boxed_slice()
}

#[cfg(feature = "tls")]
enum Sent {
    Done(
        core::AssistantWire,
        Vec<core::ToolCall>,
        core::Usage,
        Option<f64>,
    ),
    Retry {
        status: Option<u16>,
        after: Option<u64>,
        msg: String,
    },
}

#[cfg(feature = "tls")]
struct Agent {
    session: Session,
    system_json: Box<[u8]>,
    model: String,
    effort: Effort,
    base: BaseUrl,
    base_url: String,
    api_key_env: String,
    api_key: String,
    last_usage: Option<core::Usage>,
    metrics: core::Metrics,
    plan_mode: bool,
    depth: u32,
    permissions: config::Permissions,
    yolo: bool,
    interactive: bool,
    profile_name: String,
    supports_vision: Option<bool>,
    supports_effort: bool,
    goal: Option<String>,
    ext: tools::Ext,
    tools_json: Box<[u8]>,
    pre_tool_hooks: Vec<String>,
    mcp_servers: Vec<mcp::McpServer>,
    ignored_project_executables: usize,
}

#[cfg(feature = "tls")]
fn subagent_depth() -> u32 {
    // ponytail: env var set by the parent's subagent spawn; 0 elsewhere.
    std::env::var("CLARKODE_SUBAGENT_DEPTH")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

#[cfg(feature = "tls")]
impl Agent {
    #[allow(clippy::too_many_arguments)]
    fn new_cfg(
        model: Option<String>,
        effort: Effort,
        session: &Path,
        system_file: Option<&Path>,
        base_url: Option<&str>,
        profile: Option<&str>,
        yolo: bool,
        interactive: bool,
    ) -> Result<Agent> {
        let cfg = config::load()?;
        let (profile_name, prof) = cfg.selected_for(profile);
        let permissions = cfg.permissions();
        let goal = cfg.goal.clone();
        let supports_vision = prof.supports_vision;
        let supports_effort = prof.supports_reasoning_effort.unwrap_or(true);
        let api_key_env = prof
            .api_key_env
            .as_deref()
            .unwrap_or("DEEPSEEK_API_KEY")
            .to_string();
        let api_key = std::env::var(&api_key_env).map_err(|_| {
            Error::Config(format!("{api_key_env} is not set; run `clarkode doctor`"))
        })?;
        let url = base_url
            .map(str::to_string)
            .or_else(|| prof.base_url.clone())
            .unwrap_or_else(base_url_env);
        let model = model
            .or_else(|| prof.default_model.clone())
            .unwrap_or_else(default_model);
        let base = parse_base_url(&url)?;
        let depth = subagent_depth();
        if base.is_deepseek() {
            deepseek::validate_model(&model)?;
        }
        let session = Session::open(session)?;
        // Extensions are discovered and frozen here, once per session open:
        // skills index rides the system prompt, plugin tools ride
        // tools_json. Neither mutates afterwards (cache prefix stability).
        let (pre_tool_hooks, global_plugins) = config::load_global_executables()?;
        let (ext, mcp_servers) = {
            let skills = tools::discover_skills_in(&tools::skill_roots());
            let specs: Vec<tools::PluginSpec> = global_plugins
                .iter()
                .map(|pl| tools::PluginSpec {
                    command: pl.command.clone(),
                    args: pl.args.clone(),
                })
                .collect();
            let (plugin_tools, skipped) = tools::discover_plugins(&session.dir, &specs);
            let mcp_specs: Vec<mcp::McpSpec> = config::load_global_mcp_servers()?
                .into_iter()
                .map(|(name, c)| mcp::McpSpec {
                    name,
                    command: c.command,
                    args: c.args,
                    env: c.env,
                })
                .collect();
            let occupied: Vec<&str> = tools::BUILTIN_TOOL_NAMES
                .iter()
                .copied()
                .chain(plugin_tools.iter().map(|t| t.name.as_str()))
                .collect();
            let (mcp_servers, mcp_tools, mcp_skipped) =
                mcp::discover_mcp_servers(&mcp_specs, &occupied);
            let ext = tools::Ext {
                skills,
                plugin_tools,
                skipped_plugins: skipped,
                mcp_tools,
                mcp_skipped,
            };
            (ext, mcp_servers)
        };
        let tools_json: Box<[u8]> = tools::tools_json_for(&ext).into_boxed_slice();
        let mut system = SYSTEM_PROMPT.to_string();
        let extra = match system_file {
            Some(p) => Some(std::fs::read_to_string(p)?),
            None => std::fs::read_to_string("AGENTS.md").ok(),
        };
        if let Some(extra) = extra {
            if extra.len() > MAX_SYSTEM_FILE {
                return Err(Error::Cap {
                    what: "system file",
                    limit: MAX_SYSTEM_FILE,
                });
            }
            system.push_str("\n\n");
            system.push_str(&extra);
        }
        if !ext.skills.is_empty() {
            system.push_str("\n\nAvailable skills (tool `skill` loads one by name):");
            for s in &ext.skills {
                let desc: String = s.description.chars().take(120).collect();
                system.push_str(&format!("\n- {}: {}", s.name, desc.trim()));
            }
        }
        if let Some(g) = &goal {
            system.push_str("\n\nGoal: ");
            system.push_str(g);
        }
        let mut sys = Vec::new();
        sys.extend_from_slice(br#"{"role":"system","content":"#);
        core::json_escape_into(&system, &mut sys);
        sys.push(b'}');
        let usage = session.usage;
        Ok(Agent {
            session,
            system_json: sys.into_boxed_slice(),
            model,
            effort,
            base_url: url,
            base,
            api_key_env,
            api_key,
            last_usage: None,
            metrics: core::Metrics {
                in_tokens: usage.in_tokens,
                out_tokens: usage.out_tokens,
                cache_hit: usage.cache_hit,
                cache_miss: usage.cache_miss,
                cost_usd: usage.cost_usd,
                ..core::Metrics::default()
            },
            plan_mode: false,
            depth,
            permissions,
            yolo,
            interactive,
            profile_name,
            supports_vision,
            supports_effort,
            goal,
            ext,
            tools_json,
            pre_tool_hooks,
            mcp_servers,
            ignored_project_executables: cfg.ignored_project_executables,
        })
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn effort(&self) -> Effort {
        self.effort
    }

    fn set_model(&mut self, model: &str) -> Result<()> {
        // DeepSeek names are validated; other providers announce their own
        // list through /models, so any name they accept is allowed.
        check_model_for(
            &self.base,
            model,
            self.session.messages.iter().any(|m| m.image.is_some()),
        )?;
        if self.supports_vision == Some(false)
            && self.session.messages.iter().any(|m| m.image.is_some())
        {
            return Err(Error::Config(format!(
                "{model} does not support images (profile supports_vision=false)"
            )));
        }
        self.model = model.to_string();
        Ok(())
    }

    fn set_effort(&mut self, effort: Effort) {
        self.effort = effort;
    }

    fn effort_opt(&self) -> Option<Effort> {
        if self.supports_effort {
            Some(self.effort)
        } else {
            None
        }
    }

    /// `deny` is a user rule: neither `--yolo` nor an "always" answer overrides it.
    fn permission_outcome(decision: config::Decision, yolo: bool) -> config::Decision {
        match decision {
            config::Decision::Deny => config::Decision::Deny,
            _ if yolo => config::Decision::Allow,
            d => d,
        }
    }

    /// Some(run) = this call must be refused (deny, or ask unanswered).
    fn permission_denied(
        &mut self,
        tool: &str,
        args: &[u8],
        sink: &mut dyn FnMut(AgentEvent<'_>),
    ) -> Option<tools::ToolRun> {
        let subject = tools::subject(tool, args);
        match Self::permission_outcome(self.permissions.decision(tool, &subject), self.yolo) {
            config::Decision::Allow => None,
            config::Decision::Deny => Some(tools::ToolRun {
                ok: false,
                text: format!("error: permission denied for {tool} {subject} (deny in config)"),
            }),
            config::Decision::Ask => {
                if !self.interactive {
                    return Some(tools::ToolRun {
                        ok: false,
                        text: format!(
                            "error: {tool} {subject} requires confirmation (TUI interactiva o --yolo)"
                        ),
                    });
                }
                let prompt = format!("permitir {tool} {subject}? [y/n/a]");
                sink(AgentEvent::Status(&prompt));
                use transport::ConfirmAnswer::*;
                match transport::confirm_answer() {
                    Yes => None,
                    Always => {
                        self.yolo = true;
                        None
                    }
                    No => Some(tools::ToolRun {
                        ok: false,
                        text: format!("error: permission rejected for {tool} {subject}"),
                    }),
                }
            }
        }
    }

    fn permissions_report(&self) -> String {
        let mut out = format!(
            "profile: {}\n{}",
            self.profile_name,
            self.permissions.report()
        );
        if self.yolo {
            out.push_str("\n  --yolo: activo (salta ask; deny sigue activo)");
        }
        if self.ignored_project_executables > 0 {
            out.push_str(&format!(
                "\n  ignored project executables (hooks/plugins/mcp from .clarkode/config.json): {}",
                self.ignored_project_executables
            ));
        }
        if !self.pre_tool_hooks.is_empty() {
            out.push_str(&format!(
                "\n  hooks pre_tool: {}",
                self.pre_tool_hooks.join(", ")
            ));
        }
        if !self.ext.skills.is_empty() {
            let names: Vec<&str> = self.ext.skills.iter().map(|s| s.name.as_str()).collect();
            out.push_str(&format!("\n  skills: {}", names.join(", ")));
        }
        if !self.ext.plugin_tools.is_empty() {
            let names: Vec<&str> = self
                .ext
                .plugin_tools
                .iter()
                .map(|t| t.name.as_str())
                .collect();
            out.push_str(&format!("\n  plugin tools: {}", names.join(", ")));
        }
        if !self.ext.mcp_tools.is_empty() {
            let names: Vec<&str> = self
                .ext
                .mcp_tools
                .iter()
                .map(|t| t.exposed_name.as_str())
                .collect();
            out.push_str(&format!("\n  mcp tools: {}", names.join(", ")));
        }
        if self.ext.mcp_skipped > 0 {
            out.push_str(&format!(
                "\n  mcp servers omitidos: {}",
                self.ext.mcp_skipped
            ));
        }
        if self.ext.skipped_plugins > 0 {
            out.push_str(&format!(
                "\n  plugins omitidos: {}",
                self.ext.skipped_plugins
            ));
        }
        out
    }

    fn goal_text(&self) -> String {
        self.goal
            .clone()
            .unwrap_or_else(|| "no goal (use /goal <text>)".into())
    }

    fn set_goal(&mut self, goal: Option<&str>) -> Result<String> {
        let path = config::set_goal(goal)?;
        self.goal = goal
            .map(str::trim)
            .filter(|g| !g.is_empty())
            .map(str::to_string);
        Ok(match &self.goal {
            Some(g) => format!(
                "goal: {g} (guardado en {}; aplica a sesiones nuevas)",
                path.display()
            ),
            None => format!("goal eliminado ({}", path.display()),
        })
    }

    fn init_project(&mut self) -> Result<String> {
        let mut s = config::init_project()?;
        s.push_str(" (restart to reload profile/permissions)");
        Ok(s)
    }

    fn learn(&mut self, fact: &str) -> Result<String> {
        config::learn(fact)
    }

    fn plan_mode(&self) -> bool {
        self.plan_mode
    }

    fn set_plan_mode(&mut self, on: bool) {
        self.plan_mode = on;
    }

    fn models(&self) -> Result<String> {
        let models = fetch_models(&self.base, &self.api_key)?;
        let mut out = format!(
            "models at {}://{}:{}{}:",
            self.base.scheme(),
            self.base.host,
            self.base.port,
            self.base.endpoint("/models")
        );
        for m in &models {
            out.push('\n');
            out.push_str(&m.line(m.id == self.model));
        }
        Ok(out)
    }

    fn session_rows(&self) -> Vec<(String, std::path::PathBuf)> {
        session_dirs()
    }

    fn session_list(&self) -> Result<String> {
        let current = std::fs::canonicalize(&self.session.dir).ok();
        let mut out = String::from("sesiones:");
        for (name, dir) in self.session_rows() {
            let is_current = current.is_some() && std::fs::canonicalize(&dir).ok() == current;
            let tag = if is_current {
                " [current]"
            } else if crate::session::lock_is_held(&dir) {
                " [locked]"
            } else {
                ""
            };
            let info = crate::session::session_info(&dir);
            let title = info
                .title
                .as_deref()
                .map(|t| format!(" \u{00b7} {t}"))
                .unwrap_or_default();
            out.push_str(&format!(
                "\n  {name}{tag}{title} \u{00b7} {} msgs \u{00b7} {:.1} KiB \u{00b7} ${:.4}",
                info.msgs,
                info.size as f64 / 1024.0,
                info.cost_usd
            ));
        }
        out.push_str("\n/ session <name> switches \u{00b7} /session new <n> creates \u{00b7} /session rm <n> deletes \u{00b7} /rename <new> renames the current one");
        Ok(out)
    }

    fn remove_session(&mut self, name: &str) -> Result<String> {
        validate_session_name(name)?;
        let dir = named_session_dir(name);
        let current = std::fs::canonicalize(&self.session.dir).ok();
        if current.is_some() && current == std::fs::canonicalize(&dir).ok() {
            return Err(Error::Config(
                "cannot remove the active session; switch with /session first".into(),
            ));
        }
        if !dir.is_dir() {
            return Err(Error::Session(format!("no such session {name}")));
        }
        crate::session::remove_session(&dir)?;
        Ok(format!("session {name} deleted"))
    }

    fn switch_session(&mut self, name: Option<&str>) -> Result<String> {
        let target = match name {
            Some(n) => {
                validate_session_name(n)?;
                named_session_dir(n)
            }
            None => session_dir(None),
        };
        let label = name.unwrap_or("default");
        let current = std::fs::canonicalize(&self.session.dir).ok();
        if current.is_some() && std::fs::canonicalize(&target).ok() == current {
            return Ok(format!("already in session {label}"));
        }
        self.session = Session::open(&target)?;
        self.reseed_metrics();
        Ok(format!("session: {label}"))
    }

    fn rename_session(&mut self, old: &str, new: &str) -> Result<String> {
        validate_session_name(old)?;
        validate_session_name(new)?;
        let from = named_session_dir(old);
        let current = std::fs::canonicalize(&self.session.dir).ok();
        if current.is_some() && current == std::fs::canonicalize(&from).ok() {
            // Active session: rename in place and keep working there.
            let to = named_session_dir(new);
            self.session.relabel(&to, new)?;
            return Ok(format!("session {old} renamed to {new} (current)"));
        }
        crate::session::rename_session(&sessions_root(), old, new)?;
        let to = named_session_dir(new);
        crate::session::set_session_title(&to, new)?;
        Ok(format!("session {old} renamed to {new}"))
    }

    /// /rename <nuevo> with no old name: rename the active session.
    fn rename_current(&mut self, new: &str) -> Result<String> {
        validate_session_name(new)?;
        let label = self
            .session_rows()
            .into_iter()
            .find(|(_, d)| {
                std::fs::canonicalize(d).ok() == std::fs::canonicalize(&self.session.dir).ok()
            })
            .map(|(n, _)| n)
            .unwrap_or_else(|| "default".into());
        if label == "default" {
            // The default dir has no name to move to; set a title instead and
            // move the contents into a named session.
            let to = named_session_dir(new);
            if to.exists() {
                return Err(Error::Session(format!("session {new} already exists")));
            }
            let from = self.session.dir.clone();
            self.session.relabel(&to, new)?;
            let _ = from;
            return Ok(format!("default session renamed to {new} (current)"));
        }
        self.rename_session(&label.clone(), new)
    }

    fn new_session(&mut self, name: &str) -> Result<String> {
        validate_session_name(name)?;
        let target = named_session_dir(name);
        if crate::session::log_len(&target) > 0 {
            return Err(Error::Config(format!(
                "session {name} already exists; use /session {name}"
            )));
        }
        self.session = Session::open(&target)?;
        self.reseed_metrics();
        Ok(format!("new session: {name}"))
    }

    fn clear(&mut self) -> Result<String> {
        let archived = self.session.clear()?;
        self.reseed_metrics();
        Ok(archived.display().to_string())
    }

    /// In-memory counters mirror the session totals; reset after they change.
    fn reseed_metrics(&mut self) {
        let u = self.session.usage;
        self.metrics = core::Metrics {
            in_tokens: u.in_tokens,
            out_tokens: u.out_tokens,
            cache_hit: u.cache_hit,
            cache_miss: u.cache_miss,
            cost_usd: u.cost_usd,
            ..core::Metrics::default()
        };
    }

    fn compact(&mut self) -> Result<usize> {
        let Some(keep) = core::turn_boundary(&self.session.messages) else {
            return Ok(0);
        };
        self.session.compact(keep)
    }

    fn undo(&mut self) -> Result<usize> {
        self.session.undo_last_turn()
    }

    fn status(&self) -> String {
        let usage = self.last_usage.unwrap_or_default();
        let total = self.metrics.cache_hit + self.metrics.cache_miss;
        let pct = (self.metrics.cache_hit * 100)
            .checked_div(total)
            .unwrap_or(0);
        let mut out = format!(
            "model {} · effort {} · plan {} · profile {} · {} msgs · {:.1}/{:.1} KiB history · session cache {}/{} ({pct}%) · last turn: prompt {} (cache {}/{})",
            self.model,
            self.effort.as_str(),
            if self.plan_mode { "on" } else { "off" },
            self.profile_name,
            self.session.messages.len(),
            self.session.history_bytes() as f64 / 1024.0,
            self.session.history_limit() as f64 / 1024.0,
            self.metrics.cache_hit,
            total,
            usage.prompt_tokens,
            usage.cache_hit,
            usage.cache_hit + usage.cache_miss
        );
        if !self.mcp_servers.is_empty() {
            let live: Vec<&str> = self
                .mcp_servers
                .iter()
                .map(|s| if s.dead() { "muerto" } else { "vivo" })
                .collect();
            out.push_str(&format!(
                " · mcp {} servers ({} tools) [{}]",
                self.mcp_servers.len(),
                self.ext.mcp_tools.len(),
                live.join("/")
            ));
        }
        out
    }

    fn mcp_list(&self) -> String {
        if self.mcp_servers.is_empty() {
            return "mcp: no servers (global config: mcpServers)".into();
        }
        let mut out = String::new();
        for srv in &self.mcp_servers {
            let state = if srv.dead() { "muerto" } else { "vivo" };
            out.push_str(&format!(
                "\n- {} [{state}] {} tools",
                srv.name(),
                srv.tool_count()
            ));
            for t in self.ext.mcp_tools.iter().filter(|t| t.server == srv.name()) {
                out.push_str(&format!("\n  - {} ({})", t.exposed_name, t.remote_name));
            }
        }
        if self.ext.mcp_skipped > 0 {
            out.push_str(&format!("\n  omitidos: {}", self.ext.mcp_skipped));
        }
        out
    }

    /// `/mcp reload`: reconnect from the global config, rebuild tools_json.
    /// History keeps old wire bytes; new calls use the new tool set.
    /// ponytail: this invalidates the cache prefix after the next request.
    fn mcp_reload(&mut self) -> Result<String> {
        self.mcp_servers.clear();
        let specs: Vec<mcp::McpSpec> = config::load_global_mcp_servers()?
            .into_iter()
            .map(|(name, c)| mcp::McpSpec {
                name,
                command: c.command,
                args: c.args,
                env: c.env,
            })
            .collect();
        let occupied: Vec<&str> = tools::BUILTIN_TOOL_NAMES
            .iter()
            .copied()
            .chain(self.ext.plugin_tools.iter().map(|t| t.name.as_str()))
            .collect();
        let (servers, mcp_tools, skipped) = mcp::discover_mcp_servers(&specs, &occupied);
        let n_tools = mcp_tools.len();
        self.ext.mcp_tools = mcp_tools;
        self.ext.mcp_skipped = skipped;
        self.mcp_servers = servers;
        self.tools_json = tools::tools_json_for(&self.ext).into_boxed_slice();
        Ok(format!(
            "mcp reloaded: {} server(s), {n_tools} tools, {skipped} skipped (server cache invalidated on the next turn)",
            self.mcp_servers.len()
        ))
    }

    fn user_turn(
        &mut self,
        prompt: &str,
        image: Option<&Path>,
        sink: &mut dyn FnMut(AgentEvent<'_>),
    ) -> Result<()> {
        transport::reset_cancel();
        self.session.begin_user_turn();
        let msg = user_message(prompt, image, &self.model)?;
        self.session.append(msg)?;
        loop {
            let (wire, calls, usage, speed) = self.request(sink)?;
            self.last_usage = Some(usage);
            let m = &mut self.metrics;
            m.context_tokens = usage.prompt_tokens;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let cost = deepseek::cost_usd(&self.model, deepseek::is_peak_utc(now), &usage);
            self.session.record_usage(&usage, cost)?;
            m.in_tokens = self.session.usage.in_tokens;
            m.out_tokens = self.session.usage.out_tokens;
            m.cache_hit = self.session.usage.cache_hit;
            m.cache_miss = self.session.usage.cache_miss;
            m.cost_usd = self.session.usage.cost_usd;
            if let Some(tps) = speed {
                m.speed_tps = tps;
            }
            let snapshot = *m;
            sink(AgentEvent::Usage(usage));
            sink(AgentEvent::Metrics(snapshot));
            self.session.append(StoredMessage {
                seq: 0,
                role: Role::Assistant,
                wire: wire.body_json,
                reasoning: wire.reasoning_json,
                image: None,
            })?;
            if calls.is_empty() {
                self.session.sync()?;
                sink(AgentEvent::TurnDone);
                return Ok(());
            }
            let mut was_cancelled = false;
            for call in calls {
                let run = if was_cancelled || transport::cancelled() {
                    was_cancelled = true;
                    // Every tool_call needs a result or the next request is
                    // rejected: fill it instead of leaving a dangling call.
                    tools::ToolRun {
                        ok: false,
                        text: "error: cancelled by user".into(),
                    }
                } else {
                    sink(AgentEvent::ToolStart(&call.name));
                    let run = if self.plan_mode && plan_denied_ext(&call.name, &self.ext) {
                        tools::ToolRun {
                            ok: false,
                            text: "error: plan mode is read-only: bash, write_file, \
                                   edit_file, subagent and extension (MCP/plugin) tools are disabled; use read_file, list_dir or grep, or /plan off"
                                .into(),
                        }
                    } else if let Some(blocked) = tools::pre_tool_blocked(
                        &mut self.session,
                        &self.pre_tool_hooks,
                        &call.name,
                        &call.arguments,
                    ) {
                        blocked
                    } else if let Some(mt) = self
                        .ext
                        .mcp_tools
                        .iter()
                        .find(|t| t.exposed_name == *call.name)
                        .cloned()
                    {
                        match mcp::call_tool(&mut self.mcp_servers, &mt, &call.arguments) {
                            Ok((true, text)) => tools::ToolRun {
                                ok: false,
                                text: format!("error: mcp tool {}: {}", call.name, text),
                            },
                            Ok((false, text)) => tools::ToolRun { ok: true, text },
                            Err(e) => tools::ToolRun {
                                ok: false,
                                text: format!("error: mcp tool {}: {e}", call.name),
                            },
                        }
                    } else if let Some(denied) =
                        self.permission_denied(&call.name, &call.arguments, sink)
                    {
                        denied
                    } else {
                        let ctx = tools::ToolCtx {
                            model: &self.model,
                            effort: self.effort.as_str(),
                            base_url: &self.base_url,
                            depth: self.depth,
                            yolo: self.yolo,
                            ext: &self.ext,
                            api_key_env: &self.api_key_env,
                            api_key: &self.api_key,
                        };
                        tools::dispatch_ctx(
                            &mut self.session,
                            &call.name,
                            &call.arguments,
                            Some(&ctx),
                        )
                    };
                    sink(AgentEvent::ToolDone {
                        ok: run.ok,
                        preview: run.text.lines().next().unwrap_or(""),
                    });
                    if transport::cancelled() {
                        was_cancelled = true;
                    }
                    run
                };
                let wire = tool_result_wire(&call.id, &run.text);
                self.session
                    .append(StoredMessage::simple(0, Role::Tool, wire))?;
            }
            if was_cancelled {
                return Err(Error::Cancelled);
            }
        }
    }

    fn request(
        &mut self,
        sink: &mut dyn FnMut(AgentEvent<'_>),
    ) -> Result<(
        core::AssistantWire,
        Vec<core::ToolCall>,
        core::Usage,
        Option<f64>,
    )> {
        let len = deepseek::request_len_opt(
            &self.system_json,
            &self.session.messages,
            &self.tools_json,
            &self.model,
            self.effort_opt(),
        );
        with_retry(|s| self.send_once(len, s), sink)
    }

    fn send_once(
        &mut self,
        content_length: u64,
        sink: &mut dyn FnMut(AgentEvent<'_>),
    ) -> Result<Sent> {
        let mut partial: Vec<u8> = Vec::new();
        let stream = match connect_stream(&self.base) {
            Ok(s) => s,
            Err(e) => return retry_or_fatal(e),
        };
        let res = exchange(
            stream,
            &self.base,
            &self.api_key,
            &self.system_json,
            &self.session.messages,
            &self.tools_json,
            &self.model,
            self.effort_opt(),
            content_length,
            &mut |delta| {
                match delta {
                    Delta::Reasoning(text) | Delta::Content(text) => {
                        partial.extend_from_slice(text.as_bytes());
                    }
                }
                sink(match delta {
                    Delta::Reasoning(text) => AgentEvent::Reasoning(text),
                    Delta::Content(text) => AgentEvent::Content(text),
                })
            },
        );
        if matches!(&res, Err(Error::Cancelled)) {
            self.session.audit_partial(&partial)?;
        }
        res
    }
}

/// Retry policy loop, independent of the agent so it is testable with fixtures.
#[cfg(feature = "tls")]
fn with_retry<F>(
    mut send: F,
    sink: &mut dyn FnMut(AgentEvent<'_>),
) -> Result<(
    core::AssistantWire,
    Vec<core::ToolCall>,
    core::Usage,
    Option<f64>,
)>
where
    F: FnMut(&mut dyn FnMut(AgentEvent<'_>)) -> Result<Sent>,
{
    let mut attempt = 0u8;
    loop {
        match send(sink)? {
            Sent::Done(wire, calls, usage, speed) => return Ok((wire, calls, usage, speed)),
            Sent::Retry { status, after, msg } => {
                match core::retry_decision(status, after, true, attempt) {
                    core::Retry::After(d) => {
                        sink(AgentEvent::Status(&format!("{msg}; retry in {d:?}")));
                        let until = Instant::now() + d;
                        while Instant::now() < until {
                            if transport::cancelled() {
                                return Err(Error::Cancelled);
                            }
                            std::thread::sleep(
                                RETRY_POLL.min(until.saturating_duration_since(Instant::now())),
                            );
                        }
                        attempt += 1;
                    }
                    core::Retry::Never => {
                        return Err(Error::Api(format!(
                            "giving up after {attempt} retries: {msg}"
                        )));
                    }
                }
            }
        }
    }
}

#[cfg(feature = "tls")]
#[allow(clippy::too_many_arguments)]
fn exchange<S: std::io::Read + std::io::Write>(
    stream: S,
    base: &BaseUrl,
    api_key: &str,
    system_json: &[u8],
    messages: &[StoredMessage],
    tools_json: &[u8],
    model: &str,
    effort: Option<Effort>,
    content_length: u64,
    on_delta: &mut dyn FnMut(Delta<'_>),
) -> Result<Sent> {
    let mut stream = std::io::BufWriter::with_capacity(WRITE_BUF, stream);
    let auth = format!("Bearer {api_key}");
    if let Err(e) = transport::write_head(
        &mut stream,
        "POST",
        &base.host,
        &base.path,
        Some(&auth),
        Some(content_length),
    ) {
        return retry_or_fatal(e);
    }
    deepseek::write_request_opt(
        &mut stream,
        system_json,
        messages,
        tools_json,
        model,
        effort,
    )?;
    if let Err(e) = stream.flush() {
        return retry_or_fatal(e);
    }
    let stream = match stream.into_inner() {
        Ok(s) => s,
        Err(e) => return Err(Error::Io(e.into_error())),
    };
    let mut reader = BufReader::new(stream);
    let head = match transport::read_head(&mut reader) {
        Ok(h) => h,
        Err(e) => return retry_or_fatal(e),
    };
    if head.status != 200 {
        let mut body = transport::Body::new(&mut reader, &head);
        let text = transport::read_body_capped(&mut body, MAX_ERROR_BODY)
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default();
        if matches!(head.status, 408 | 429) || (500..=599).contains(&head.status) {
            return Ok(Sent::Retry {
                status: Some(head.status),
                after: head.retry_after,
                msg: format!("http {}: {}", head.status, text),
            });
        }
        return Err(Error::Http {
            status: head.status,
            body: text,
        });
    }
    let is_sse = head
        .content_type
        .as_deref()
        .map(|t| {
            t.trim()
                .to_ascii_lowercase()
                .starts_with("text/event-stream")
        })
        .unwrap_or(false);
    if !is_sse {
        let mut body = transport::Body::new(&mut reader, &head);
        let text = transport::read_body_capped(&mut body, MAX_ERROR_BODY)
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default();
        return Err(Error::Protocol(format!(
            "unexpected content-type {:?}: {text}",
            head.content_type
        )));
    }
    let mut body = transport::Body::new(&mut reader, &head);
    let mut sse = deepseek::SseReader::new(&mut body);
    let mut acc = deepseek::TurnAccumulator::default();
    let mut printed = 0usize;
    let mut reasoning_printed = 0usize;
    let mut first_delta: Option<Instant> = None;
    let start = Instant::now();
    while let Some(ev) = sse.next_event()? {
        if acc.done {
            break;
        }
        acc.on_event(ev.data)?;
        if acc.reasoning.len() > reasoning_printed {
            let text = std::str::from_utf8(&acc.reasoning[reasoning_printed..])
                .map_err(|_| Error::Protocol("reasoning is not UTF-8".into()))?;
            on_delta(Delta::Reasoning(text));
            reasoning_printed = acc.reasoning.len();
            first_delta.get_or_insert_with(Instant::now);
        }
        if acc.content.len() > printed {
            let text = std::str::from_utf8(&acc.content[printed..])
                .map_err(|_| Error::Protocol("content is not UTF-8".into()))?;
            on_delta(Delta::Content(text));
            printed = acc.content.len();
            first_delta.get_or_insert_with(Instant::now);
        }
        if start.elapsed() > TURN_DEADLINE {
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "turn deadline exceeded",
            )));
        }
    }
    let (wire, calls, usage) = acc.finish()?;
    // Generation speed: completion tokens over the time they took to stream,
    // excluding connection setup and time-to-first-token.
    // Below this window the response arrived buffered and the rate is noise.
    const MIN_SPEED_WINDOW_S: f64 = 0.05;
    let speed = first_delta.and_then(|t| {
        let secs = t.elapsed().as_secs_f64();
        (secs >= MIN_SPEED_WINDOW_S && usage.completion_tokens > 0)
            .then(|| usage.completion_tokens as f64 / secs)
    });
    Ok(Sent::Done(wire, calls, usage, speed))
}

#[cfg(feature = "tls")]
fn retry_or_fatal(e: std::io::Error) -> Result<Sent> {
    if transport::cancelled() {
        return Err(Error::Cancelled);
    }
    use std::io::ErrorKind::*;
    match e.kind() {
        Interrupted if transport::cancelled() => Err(Error::Cancelled),
        ConnectionRefused | ConnectionReset | BrokenPipe | TimedOut | UnexpectedEof
        | WouldBlock => Ok(Sent::Retry {
            status: None,
            after: None,
            msg: format!("connection: {e}"),
        }),
        _ => Err(Error::Io(e)),
    }
}

#[cfg(feature = "tls")]
fn setup_cmd(args: &[String]) -> Result<()> {
    let a = parse_flags(args, &["--base-url", "--model", "--profile"])?;
    if let Some(word) = a.words.first() {
        return Err(Error::Config(format!("unexpected argument {word}")));
    }
    let path = config::global_config_path()
        .ok_or_else(|| Error::Config("no HOME or XDG_CONFIG_HOME for the global config".into()))?;
    let profile = a.profile.as_deref().unwrap_or("default");
    let url = a.base_url.unwrap_or_else(base_url_env);
    let model = a.model.unwrap_or_else(default_model);
    println!(
        "{}",
        config::init_global(&path, profile, &url, &model, "DEEPSEEK_API_KEY")?
    );
    println!("next: export DEEPSEEK_API_KEY=... && clarkode doctor && clarkode tui");
    Ok(())
}

#[cfg(feature = "tls")]
fn doctor_cmd(args: &[String]) -> Result<()> {
    let a = parse_flags(args, &["--base-url", "--model", "--profile"])?;
    if let Some(word) = a.words.first() {
        return Err(Error::Config(format!("unexpected argument {word}")));
    }
    transport::install()?;
    let cfg = config::load()?;
    let (profile_name, prof) = cfg.selected_for(a.profile.as_deref());
    let model = a
        .model
        .or_else(|| prof.default_model.clone())
        .unwrap_or_else(default_model);
    let url = a
        .base_url
        .or_else(|| prof.base_url.clone())
        .unwrap_or_else(base_url_env);
    let base = parse_base_url(&url)?;
    if base.is_deepseek() {
        deepseek::validate_model(&model)?;
    }
    let key_var = prof.api_key_env.as_deref().unwrap_or("DEEPSEEK_API_KEY");
    let key = std::env::var_os(key_var).is_some();
    let started = Instant::now();
    let stream = connect_stream(&base)?;
    let elapsed = started.elapsed();
    drop(stream);
    println!("model: {model}");
    println!(
        "base: {}://{}:{}{}",
        base.scheme(),
        base.host,
        base.port,
        base.path
    );
    println!("profile: {profile_name}");
    println!("session: {}", session_dir(None).display());
    println!("api key: {}", if key { "present" } else { "MISSING" });
    println!(
        "{}: ok, connected in {elapsed:?}",
        if base.tls { "tls" } else { "http" }
    );
    if !key {
        return Err(Error::Config(format!(
            "api key MISSING: export {key_var} for profile {profile_name} (endpoint {url})"
        )));
    }
    let api_key = std::env::var(key_var).unwrap_or_default();
    match fetch_models(&base, &api_key) {
        Ok(models) => println!("models: ok ({} en el endpoint)", models.len()),
        Err(Error::Http { status, .. }) if matches!(status, 401 | 403) => {
            return Err(Error::Config(format!(
                "{key_var} is rejected by {url} (HTTP {status}); check the key or the profile"
            )));
        }
        Err(e) => println!("models: aviso: {e}"),
    }
    Ok(())
}

fn migrate_cmd(args: &[String]) -> Result<()> {
    // clarkode migrate --from-jsonl [--session <dir>]
    // ponytail: one session dir per invocation; loop over a sessions root
    // only if operators ever migrate a whole archive at once.
    let mut session: Option<PathBuf> = None;
    let mut from_jsonl = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--from-jsonl" => from_jsonl = true,
            "--session" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    return Err(Error::Config("--session needs a directory".into()));
                };
                session = Some(PathBuf::from(v));
            }
            other => {
                return Err(Error::Config(format!(
                    "unexpected migrate argument {other}; use: clarkode migrate --from-jsonl [--session <dir>]"
                )));
            }
        }
        i += 1;
    }
    if !from_jsonl {
        return Err(Error::Config("clarkode migrate needs --from-jsonl".into()));
    }
    let dir = session.unwrap_or_else(|| session_dir(None));
    if crate::session::lock_is_held(&dir) {
        return Err(Error::Session(format!(
            "{} is locked by another process; close it before migrating",
            dir.display()
        )));
    }
    let n = wal::migrate_dir(&dir)?;
    println!(
        "migrated {n} records: {} -> {}",
        dir.join(crate::session::LOG_FILE).display(),
        dir.join(wal::WAL_FILE).display()
    );
    println!(
        "events.jsonl kept frozen as legacy; sessions now append to events.wal (dual replay on open)"
    );
    Ok(())
}

#[cfg(not(feature = "tls"))]
fn setup_cmd(_args: &[String]) -> Result<()> {
    Err(Error::Config(
        "this build is local-only (no tls); edit the config file directly".into(),
    ))
}

#[cfg(not(feature = "tls"))]
fn doctor_cmd(_args: &[String]) -> Result<()> {
    Err(Error::Config(
        "this build is local-only (no tls); use: clarkode local".into(),
    ))
}

/// One entry of `GET /models`, with the metadata providers commonly send.
#[cfg(feature = "tls")]
#[derive(Debug, PartialEq, Eq)]
struct ModelInfo {
    id: String,
    context: Option<u64>,
    max_output: Option<u64>,
    input: Vec<String>,
    reasoning: bool,
    tools: bool,
}

#[cfg(feature = "tls")]
fn num(v: &serde_json::Value, keys: &[&str]) -> Option<u64> {
    keys.iter().find_map(|k| v[k].as_u64())
}

#[cfg(feature = "tls")]
fn parse_models(body: &[u8]) -> Result<Vec<ModelInfo>> {
    let v: serde_json::Value = serde_json::from_slice(body)?;
    // Some providers answer with the array itself instead of {"data":[...]}.
    let data = match v.as_array() {
        Some(a) => a,
        None => v["data"]
            .as_array()
            .ok_or_else(|| Error::Protocol("model listing without data array".into()))?,
    };
    let mut out: Vec<ModelInfo> = data
        .iter()
        .filter_map(|m| {
            let id = m["id"].as_str()?.to_string();
            let meta = &m["metadata"];
            let pick = |keys: &[&str]| num(m, keys).or_else(|| num(meta, keys));
            let input = m["input_modalities"]
                .as_array()
                .or_else(|| meta["input_modalities"].as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            Some(ModelInfo {
                id,
                context: pick(&["context_length", "context_window"]),
                max_output: pick(&["max_output"]),
                input,
                reasoning: m["reasoning"]
                    .as_bool()
                    .or(meta["reasoning"].as_bool())
                    .unwrap_or(false),
                tools: m["tool_call"]
                    .as_bool()
                    .or(meta["tool_call"].as_bool())
                    .unwrap_or(false),
            })
        })
        .collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}

#[cfg(feature = "tls")]
fn fmt_count(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1e6)
    } else if n >= 1_000 {
        format!("{:.0}k", n as f64 / 1e3)
    } else {
        n.to_string()
    }
}

#[cfg(feature = "tls")]
impl ModelInfo {
    fn line(&self, current: bool) -> String {
        let mut s = format!("{}{}", if current { "* " } else { "  " }, self.id);
        if let Some(c) = self.context {
            s.push_str(&format!(" · ctx {}", fmt_count(c)));
        }
        if let Some(o) = self.max_output {
            s.push_str(&format!(" · out {}", fmt_count(o)));
        }
        if !self.input.is_empty() {
            s.push_str(&format!(" · {}", self.input.join(",")));
        }
        if self.reasoning {
            s.push_str(" · reasoning");
        }
        if self.tools {
            s.push_str(" · tools");
        }
        s
    }
}

/// Fetch and format the endpoint's model list.
#[cfg(feature = "tls")]
fn fetch_models(base: &BaseUrl, api_key: &str) -> Result<Vec<ModelInfo>> {
    let mut stream = connect_stream_with(base, MODELS_TIMEOUT)?;
    let auth = format!("Bearer {api_key}");
    transport::write_head(
        &mut stream,
        "GET",
        &base.host,
        &base.endpoint("/models"),
        Some(&auth),
        None,
    )?;
    stream.flush()?;
    let mut reader = BufReader::new(stream);
    let head = transport::read_head(&mut reader)?;
    let mut body = transport::Body::new(&mut reader, &head);
    let text = transport::read_body_capped(&mut body, 256 * 1024)?;
    if head.status != 200 {
        return Err(Error::Http {
            status: head.status,
            body: String::from_utf8_lossy(&text).into_owned(),
        });
    }
    parse_models(&text)
}

#[cfg(feature = "tls")]
fn models_cmd(args: &[String]) -> Result<()> {
    transport::install()?;
    let mut base_url = None;
    let mut profile = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--profile" => {
                i += 1;
                profile = Some(
                    args.get(i)
                        .ok_or_else(|| Error::Config("--profile needs a value".into()))?
                        .clone(),
                );
            }
            "--base-url" => {
                i += 1;
                base_url = Some(
                    args.get(i)
                        .ok_or_else(|| Error::Config("--base-url needs a value".into()))?
                        .clone(),
                );
            }
            other => return Err(Error::Config(format!("unknown models option {other}"))),
        }
        i += 1;
    }
    let cfg = config::load()?;
    let (_, prof) = cfg.selected_for(profile.as_deref());
    let url = base_url
        .or_else(|| prof.base_url.clone())
        .unwrap_or_else(base_url_env);
    let base = parse_base_url(&url)?;
    let key_var = prof.api_key_env.as_deref().unwrap_or("DEEPSEEK_API_KEY");
    let api_key =
        std::env::var(key_var).map_err(|_| Error::Config(format!("{key_var} is not set")))?;
    let models = fetch_models(&base, &api_key)?;
    let current = prof.default_model.clone().unwrap_or_else(default_model);
    for m in &models {
        println!("{}", m.line(m.id == current));
    }
    eprintln!(
        "{} models at {}://{}:{}{}",
        models.len(),
        base.scheme(),
        base.host,
        base.port,
        base.endpoint("/models")
    );
    Ok(())
}

#[cfg(feature = "tls")]
fn cli_sink() -> impl FnMut(AgentEvent<'_>) {
    |ev| match ev {
        AgentEvent::Reasoning(_) => {}
        AgentEvent::Content(s) => {
            print!("{s}");
            let _ = std::io::stdout().flush();
        }
        AgentEvent::Status(s) => eprintln!("clarkode: {s}"),
        AgentEvent::ToolStart(n) => eprintln!("[tool] {n}"),
        AgentEvent::ToolDone { ok, preview } => {
            eprintln!("[{}] {preview}", if ok { "ok" } else { "error" })
        }
        AgentEvent::Usage(u) => eprintln!(
            "[usage] prompt={} completion={} reasoning={} cache_hit={} cache_miss={}",
            u.prompt_tokens, u.completion_tokens, u.reasoning_tokens, u.cache_hit, u.cache_miss
        ),
        AgentEvent::Metrics(m) => eprintln!(
            "[session] ctx={} speed={:.1}t/s in={} out={} cost=${:.4}",
            m.context_tokens, m.speed_tps, m.in_tokens, m.out_tokens, m.cost_usd
        ),
        AgentEvent::TurnDone => println!(),
    }
}

#[cfg(feature = "tls")]
fn mcp_cmd(args: &[String]) -> Result<()> {
    for arg in args {
        match arg.as_str() {
            "list" | "reload" => {}
            other => {
                return Err(Error::Config(format!(
                    "unexpected mcp argument {other}; use: clarkode mcp [list|reload]"
                )));
            }
        }
    }
    let specs: Vec<mcp::McpSpec> = config::load_global_mcp_servers()?
        .into_iter()
        .map(|(name, c)| mcp::McpSpec {
            name,
            command: c.command,
            args: c.args,
            env: c.env,
        })
        .collect();
    if specs.is_empty() {
        println!("mcp: no servers (global config: mcpServers)");
        return Ok(());
    }
    let (servers, tools, skipped) = mcp::discover_mcp_servers(&specs, tools::BUILTIN_TOOL_NAMES);
    for srv in &servers {
        println!(
            "{} [{}] {} tools",
            srv.name(),
            if srv.dead() { "muerto" } else { "vivo" },
            srv.tool_count()
        );
        for t in tools.iter().filter(|t| t.server == srv.name()) {
            println!("  {} ({})", t.exposed_name, t.remote_name);
        }
    }
    if skipped > 0 {
        println!("omitidos: {skipped}");
    }
    Ok(())
}

#[cfg(feature = "tls")]
fn tui_cmd(args: &[String]) -> Result<()> {
    let a = parse_flags(
        args,
        &[
            "--model",
            "--effort",
            "--session",
            "--system-file",
            "--base-url",
            "--profile",
            "--yolo",
        ],
    )?;
    if let Some(word) = a.words.first() {
        return Err(Error::Config(format!("unexpected argument {word}")));
    }
    transport::install()?;
    let mut agent = Agent::new_cfg(
        a.model,
        a.effort.unwrap_or(Effort::High),
        &session_dir(a.session.as_deref()),
        a.system_file.as_deref(),
        a.base_url.as_deref(),
        a.profile.as_deref(),
        a.yolo,
        true,
    )?;
    tui::run(&mut agent)
}

#[cfg(feature = "tls")]
fn ask_cmd(args: &[String]) -> Result<()> {
    let a = parse_ask(args)?;
    transport::install()?;
    let mut agent = Agent::new_cfg(
        a.model,
        a.effort,
        &session_dir(a.session.as_deref()),
        a.system_file.as_deref(),
        a.base_url.as_deref(),
        a.profile.as_deref(),
        a.yolo,
        false,
    )?;
    let mut sink = cli_sink();
    agent.user_turn(&a.prompt, a.image.as_deref(), &mut sink)
}

/// Drive the agent from chat platforms. The allowlist in the adapter is the
/// security boundary: an allowed user gets the same bash access as the owner.
/// Each chat gets its own Agent (own session dir), so two users/groups never
/// interleave histories. Poll/send errors are logged, never fatal (except
/// Ctrl-C cancellation).
#[cfg(feature = "tls")]
fn bot_cmd(args: &[String]) -> Result<()> {
    transport::install()?;
    let (list, rest): (String, &[String]) = match args.first() {
        Some(first) if !first.starts_with("--") => (first.clone(), &args[1..]),
        _ => (
            std::env::var("CLARKODE_CHANNELS").unwrap_or_else(|_| "telegram".into()),
            args,
        ),
    };
    let bot_args = parse_flags(rest, &["--profile", "--yolo", "--model", "--base-url"])?;
    if let Some(word) = bot_args.words.first() {
        return Err(Error::Config(format!("unexpected argument {word}")));
    }
    let names: Vec<&str> = list
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if names.is_empty() {
        return Err(Error::Config("no channel configured".into()));
    }
    let mut platforms: Vec<Box<dyn channels::Channel>> = names
        .iter()
        .map(|n| channels::open(n))
        .collect::<Result<_>>()?;
    // ponytail: one Agent per chat in memory, capped; sessions persist on disk
    // under .clarkode/sessions/bot-<chat> so a restart keeps the history.
    // Upgrade: evict LRU when the map grows past a few hundred chats.
    let mut agents: std::collections::HashMap<i64, Agent> = std::collections::HashMap::new();
    eprintln!("clarkode: bot en {}", names.join(", "));
    loop {
        for platform in &mut platforms {
            if transport::cancelled() {
                return Ok(());
            }
            let inbound = match platform.poll() {
                Ok(v) => v,
                Err(Error::Io(e))
                    if e.kind() == std::io::ErrorKind::Interrupted && transport::cancelled() =>
                {
                    return Ok(());
                }
                Err(e) => {
                    eprintln!("clarkode: poll error (bot sigue): {e}");
                    std::thread::sleep(std::time::Duration::from_secs(1));
                    continue;
                }
            };
            for msg in inbound {
                let agent = match agents.get_mut(&msg.chat) {
                    Some(a) => a,
                    None => {
                        let dir = sessions_root().join(format!("bot-{}", msg.chat));
                        match Agent::new_cfg(
                            bot_args.model.clone(),
                            Effort::High,
                            &dir,
                            None,
                            bot_args.base_url.as_deref(),
                            bot_args.profile.as_deref(),
                            bot_args.yolo,
                            false,
                        ) {
                            Ok(a) => agents.entry(msg.chat).or_insert(a),
                            Err(e) => {
                                eprintln!("clarkode: agent error chat {}: {e}", msg.chat);
                                continue;
                            }
                        }
                    }
                };
                if let Some(cmd) = msg.text.trim().strip_prefix('/') {
                    let mut out = String::new();
                    let quit = match tui::parse_command(cmd) {
                        Ok(cmd) => tui::execute_command(cmd, agent, &mut |t| {
                            out.push_str(t);
                            out.push('\n');
                        }),
                        Err(e) => {
                            out.push_str(&format!("· {e}"));
                            false
                        }
                    };
                    if let Err(e) = platform.send(msg.chat, out.trim_end()) {
                        eprintln!("clarkode: send error chat {}: {e}", msg.chat);
                    }
                    if quit {
                        return Ok(());
                    }
                    continue;
                }
                let mut reply = String::new();
                let result = {
                    let mut sink = |ev: AgentEvent| {
                        if let AgentEvent::Content(s) = ev {
                            reply.push_str(s);
                        }
                    };
                    agent.user_turn(&msg.text, None, &mut sink)
                };
                if let Err(e) = result {
                    if matches!(e, Error::Cancelled) && transport::cancelled() {
                        return Ok(());
                    }
                    reply.push_str(&format!("· error: {e}"));
                }
                if reply.trim().is_empty() {
                    reply = "· (no response)".into();
                }
                if let Err(e) = platform.send(msg.chat, &reply) {
                    eprintln!("clarkode: send error chat {}: {e}", msg.chat);
                }
            }
        }
    }
}

#[cfg(feature = "tls")]
fn is_tty(fd: libc::c_int) -> bool {
    // SAFETY: isatty only inspects the descriptor number.
    unsafe { libc::isatty(fd) == 1 }
}

/// No subcommand: the TUI on a terminal, one-shot when piped.
#[cfg(feature = "tls")]
fn default_mode() -> Result<()> {
    if is_tty(0) && is_tty(1) {
        tui_cmd(&[])
    } else {
        pipe_mode()
    }
}

#[cfg(not(feature = "tls"))]
fn default_mode() -> Result<()> {
    Err(Error::Config(
        "this build is local-only (no tls); use: clarkode local".into(),
    ))
}

/// Cap for a prompt read from stdin.
#[cfg(feature = "tls")]
const MAX_PIPE_PROMPT: u64 = 1 << 20;

/// One-shot mode for pipes: stdin is the prompt, the answer goes to stdout.
#[cfg(feature = "tls")]
fn pipe_mode() -> Result<()> {
    transport::install()?;
    let mut prompt = String::new();
    std::io::stdin()
        .take(MAX_PIPE_PROMPT)
        .read_to_string(&mut prompt)?;
    if prompt.trim().is_empty() {
        eprintln!("clarkode: usage: clarkode [ask <prompt> | tui | local | doctor | models | bot]");
        std::process::exit(2);
    }
    let mut agent = Agent::new_cfg(
        None,
        Effort::High,
        &session_dir(None),
        None,
        None,
        None,
        false,
        false,
    )?;
    let mut sink = cli_sink();
    agent.user_turn(prompt.trim(), None, &mut sink)
}

#[cfg(not(feature = "tls"))]
fn mcp_cmd(_args: &[String]) -> Result<()> {
    Err(Error::Config(
        "this build is local-only (no tls); use: clarkode local".into(),
    ))
}

#[cfg(not(feature = "tls"))]
fn tui_cmd(_args: &[String]) -> Result<()> {
    Err(Error::Config(
        "this build is local-only (no tls); use: clarkode local".into(),
    ))
}

#[cfg(not(feature = "tls"))]
fn ask_cmd(_args: &[String]) -> Result<()> {
    Err(Error::Config(
        "this build is local-only (no tls); use: clarkode local".into(),
    ))
}

#[cfg(not(feature = "tls"))]
fn bot_cmd(_args: &[String]) -> Result<()> {
    Err(Error::Config(
        "this build is local-only (no tls); use: clarkode local".into(),
    ))
}

#[cfg(not(feature = "tls"))]
fn models_cmd(_args: &[String]) -> Result<()> {
    Err(Error::Config(
        "this build is local-only (no tls); use: clarkode local".into(),
    ))
}

#[cfg(all(test, feature = "tls"))]
mod tests {
    use super::*;

    #[cfg(feature = "tls")]
    #[test]
    fn session_names_are_sanitized() {
        assert!(validate_session_name("trabajo").is_ok());
        assert!(validate_session_name("a.b_c-1").is_ok());
        assert!(validate_session_name("").is_err());
        assert!(validate_session_name("..").is_err());
        assert!(validate_session_name("../fuera").is_err());
        assert!(validate_session_name("a/b").is_err());
    }

    #[cfg(feature = "tls")]
    #[test]
    fn short_flags_match_long_flags() {
        let args: Vec<String> = ["-m", "flash", "-e", "max", "-s", "trabajo", "-y"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let a = parse_flags(&args, &["--model", "--effort", "--session", "--yolo"]).unwrap();
        assert_eq!(a.model.as_deref(), Some(MODEL_FLASH));
        assert_eq!(a.effort, Some(Effort::Max));
        assert_eq!(a.session.as_deref(), Some("trabajo"));
        assert!(a.yolo);
    }

    #[test]
    fn yolo_skips_ask_but_not_deny() {
        use config::Decision::*;
        assert_eq!(Agent::permission_outcome(Deny, true), Deny);
        assert_eq!(Agent::permission_outcome(Deny, false), Deny);
        assert_eq!(Agent::permission_outcome(Ask, true), Allow);
        assert_eq!(Agent::permission_outcome(Ask, false), Ask);
        assert_eq!(Agent::permission_outcome(Allow, false), Allow);
    }

    #[cfg(feature = "tls")]
    #[test]
    fn model_switch_respects_vision() {
        assert!(check_model_switch(MODEL_FLASH, true).is_ok());
        assert!(check_model_switch(MODEL_PRO, false).is_ok());
        assert!(check_model_switch(MODEL_PRO, true).is_err());
        assert!(check_model_switch("deepseek-chat", false).is_err());
    }

    #[cfg(feature = "tls")]
    #[test]
    fn system_prompt_lists_every_tool() {
        // The prompt names tools by hand; this test is the drift alarm.
        let v: serde_json::Value = serde_json::from_slice(tools::TOOLS_JSON).unwrap();
        for t in v.as_array().unwrap() {
            let name = t["function"]["name"].as_str().unwrap();
            assert!(
                SYSTEM_PROMPT.contains(name),
                "SYSTEM_PROMPT does not mention tool {name}"
            );
        }
    }

    #[cfg(feature = "tls")]
    #[test]
    fn model_validation_is_endpoint_scoped() {
        let ds = parse_base_url("https://api.deepseek.com").unwrap();
        assert!(check_model_for(&ds, MODEL_FLASH, false).is_ok());
        assert!(check_model_for(&ds, "muse-ember-1.1-free", false).is_err());
        assert!(check_model_for(&ds, MODEL_PRO, true).is_err());
        let other = parse_base_url("http://127.0.0.1:8090/v1").unwrap();
        assert!(check_model_for(&other, "muse-ember-1.1-free", true).is_ok());
    }

    #[cfg(feature = "tls")]
    #[test]
    fn plan_mode_denies_only_mutations() {
        for name in ["bash", "write_file", "edit_file"] {
            assert!(plan_denied(name), "{name} must be blocked in plan mode");
        }
        for name in ["read_file", "list_dir"] {
            assert!(!plan_denied(name), "{name} must stay available");
        }
        // H-1: extension tools (MCP/plugin) are denied too, even when
        // their exposed name hides the mutation behind a server prefix.
        let ext = tools::Ext {
            mcp_tools: vec![tools::McpTool {
                server: "fs".into(),
                remote_name: "write_file".into(),
                exposed_name: "fs__write_file".into(),
                description: String::new(),
                parameters: "{}".into(),
            }],
            plugin_tools: vec![tools::PluginTool {
                name: "deploy".into(),
                description: String::new(),
                parameters: "{}".into(),
                command: "deploy".into(),
                args: Vec::new(),
            }],
            ..Default::default()
        };
        assert!(
            plan_denied_ext("fs__write_file", &ext),
            "MCP mutating tool must be blocked"
        );
        assert!(
            plan_denied_ext("deploy", &ext),
            "plugin tool must be blocked"
        );
        assert!(
            !plan_denied_ext("read_file", &ext),
            "builtin read must stay available"
        );
        assert!(!plan_denied_ext("unknown_tool", &ext));
    }

    #[cfg(feature = "tls")]
    #[test]
    fn base_url_parsing() {
        let b = parse_base_url("https://api.deepseek.com").unwrap();
        assert_eq!(b.host, "api.deepseek.com");
        assert_eq!(b.port, 443);
        assert_eq!(b.path, "/v1/chat/completions");
        let b = parse_base_url("https://example.com:8443/prefix/").unwrap();
        assert_eq!(b.host, "example.com");
        assert_eq!(b.port, 8443);
        assert_eq!(b.path, "/prefix/v1/chat/completions");
        assert!(b.tls && !b.is_deepseek());
        // Plain HTTP is a first-class provider now.
        let b = parse_base_url("http://107.173.248.231:8090/v1").unwrap();
        assert!(!b.tls, "plain http");
        assert_eq!(b.host, "107.173.248.231");
        assert_eq!(b.port, 8090);
        assert_eq!(b.path, "/v1/chat/completions", "no doubled /v1");
        assert_eq!(b.endpoint("/models"), "/v1/models");
        assert!(!b.is_deepseek());
        let b = parse_base_url("http://example.com").unwrap();
        assert_eq!(b.port, 80, "http default port");
        assert!(parse_base_url("ftp://example.com").is_err());
    }

    #[test]
    fn local_mode_handles_hostile_jsonl() {
        let dir = std::env::temp_dir().join(format!("clarkode-local-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut input = Vec::new();
        input.extend_from_slice(b"not json\n");
        let giant = vec![b'x'; MAX_LOCAL_LINE + 10];
        input.extend_from_slice(&giant);
        input.push(b'\n');
        input.extend_from_slice(br#"{"tool":"bash","args":{"command":"printf hi"}}"#);
        input.push(b'\n');
        input.extend_from_slice(br#"{"tool":"nope","args":{}}"#);
        input.push(b'\n');
        // last line: no trailing newline
        input.extend_from_slice(br#"{"tool":"bash","args":{"command":"printf tail"}}"#);
        let mut out = Vec::new();
        run_local(std::io::BufReader::new(&input[..]), &mut out, &dir).unwrap();
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 5, "{text}");
        assert!(lines[0].contains("invalid request"));
        assert!(lines[1].contains("too large"));
        assert!(lines[2].contains("hi"), "{}", lines[2]);
        assert!(lines[3].contains("unknown tool"), "{}", lines[3]);
        assert!(
            lines[4].contains("tail"),
            "EOF without newline is processed: {}",
            lines[4]
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(feature = "tls")]
    #[test]
    fn zero_byte_image_request_is_consistent() {
        let path = std::env::temp_dir().join(format!("clarkode-empty-{}.png", std::process::id()));
        std::fs::write(&path, b"").unwrap();
        let msgs = [user_message("x", Some(&path), MODEL_FLASH).unwrap()];
        let want = deepseek::request_len(b"{}", &msgs, b"[]", MODEL_FLASH, Effort::None);
        let mut out = Vec::new();
        deepseek::write_request(&mut out, b"{}", &msgs, b"[]", MODEL_FLASH, Effort::None).unwrap();
        assert_eq!(out.len() as u64, want);
        assert!(String::from_utf8(out).unwrap().contains(";base64,\""));
        std::fs::remove_file(&path).ok();
    }

    #[cfg(feature = "tls")]
    #[test]
    fn image_messages_are_model_gated() {
        let img = std::env::temp_dir().join(format!("clarkode-img-{}.png", std::process::id()));
        std::fs::write(&img, b"png").unwrap();
        let m = user_message("mira", Some(&img), MODEL_FLASH).unwrap();
        assert_eq!(m.image.as_ref().unwrap().mime.as_ref(), "image/png");
        assert!(matches!(
            user_message("mira", Some(&img), MODEL_PRO),
            Err(Error::Config(_))
        ));
        std::fs::remove_file(&img).ok();
    }

    #[cfg(feature = "tls")]
    #[test]
    fn flags_parse_once_for_every_command() {
        let args: Vec<String> = [
            "--base-url",
            "http://x:1/v1",
            "--model",
            "m",
            "--effort",
            "low",
            "--session",
            "s",
            "--system-file",
            "/tmp/s",
            "--image",
            "/tmp/i.png",
            "hola",
            "mundo",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let all = parse_flags(
            &args,
            &[
                "--base-url",
                "--model",
                "--effort",
                "--session",
                "--system-file",
                "--image",
            ],
        )
        .unwrap();
        assert_eq!(all.base_url.as_deref(), Some("http://x:1/v1"));
        assert_eq!(all.model.as_deref(), Some("m"));
        assert_eq!(all.effort, Some(Effort::Low));
        assert_eq!(all.session.as_deref(), Some("s"));
        assert_eq!(all.words, ["hola", "mundo"]);
        // A command that does not accept a flag rejects it instead of ignoring it.
        assert!(parse_flags(&args, &["--base-url"]).is_err());
        assert!(parse_flags(&["--base-url".into()], &["--base-url"]).is_err());
        assert!(parse_flags(&["--effort".into(), "bogus".into()], &["--effort"]).is_err());
        assert!(parse_flags(&["--session".into(), "../x".into()], &["--session"]).is_err());
    }

    #[cfg(feature = "tls")]
    #[test]
    fn model_listing_parses_metadata() {
        let body = br#"{"data":[
          {"id":"b-model","context_length":262144,"max_output":32000,"reasoning":false,
           "tool_call":true,"metadata":{"input_modalities":["text"]}},
          {"id":"a-model","context_window":4096,"metadata":{"context_window":4096,
           "max_output":1000,"reasoning":true,"input_modalities":["text","image"]}},
          {"no_id":true}
        ]}"#;
        let models = parse_models(body).unwrap();
        assert_eq!(models.len(), 2, "entries without id are skipped");
        assert_eq!(models[0].id, "a-model", "sorted");
        assert_eq!(models[0].context, Some(4096));
        assert_eq!(models[0].max_output, Some(1000));
        assert_eq!(models[0].input, ["text", "image"]);
        assert!(models[0].reasoning);
        assert!(!models[0].tools);
        assert_eq!(models[1].id, "b-model");
        assert!(models[1].tools);
        let line = models[0].line(true);
        assert!(line.starts_with("* a-model"), "{line}");
        assert!(line.contains("ctx 4k"), "{line}");
        assert!(line.contains("text,image"), "{line}");
        assert!(parse_models(br#"{"data":[]}"#).unwrap().is_empty());
        assert_eq!(
            parse_models(br#"[{"id":"solo"}]"#).unwrap()[0].id,
            "solo",
            "bare array"
        );
        assert!(parse_models(br#"{"nope":1}"#).is_err());
        assert_eq!(fmt_count(4_194_304), "4.2M");
        assert_eq!(fmt_count(262_144), "262k");
        assert_eq!(fmt_count(999), "999");
    }

    #[cfg(feature = "tls")]
    #[test]
    fn model_aliases_and_legacy_rejection() {
        assert_eq!(parse_model("flash").unwrap(), MODEL_FLASH);
        assert_eq!(parse_model("pro").unwrap(), MODEL_PRO);
        assert!(parse_model("deepseek-chat").is_err());
        assert!(parse_model("deepseek-reasoner").is_err());
    }

    #[cfg(feature = "tls")]
    /// Full multi-step exchange over TCP: reasoning + tool call -> resend with an
    /// identical message prefix -> final answer -> drop reasoning on the next
    /// user turn.
    #[test]
    fn e2e_tcp_loopback_multi_step() {
        use std::io::Read as _;
        use std::net::{TcpListener, TcpStream};
        use std::sync::Arc;

        fn read_request(sock: &mut TcpStream) -> Vec<u8> {
            let mut s = sock.try_clone().unwrap();
            let mut r = BufReader::new(&mut s);
            let mut len = 0usize;
            let mut line = String::new();
            loop {
                line.clear();
                r.read_line(&mut line).unwrap();
                if line == "\r\n" || line == "\n" || line.is_empty() {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
            }
            let mut body = vec![0u8; len];
            r.read_exact(&mut body).unwrap();
            body
        }

        fn respond(sock: &mut TcpStream, sse: &str) {
            write!(
                sock,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{sse}",
                sse.len()
            )
            .unwrap();
            sock.flush().unwrap();
        }

        fn serve_once(
            listener: Arc<TcpListener>,
            sse: &'static str,
        ) -> std::thread::JoinHandle<Vec<u8>> {
            std::thread::spawn(move || {
                let (mut sock, _) = listener.accept().unwrap();
                let req = read_request(&mut sock);
                respond(&mut sock, sse);
                req
            })
        }

        fn messages_part(body: &[u8]) -> &[u8] {
            let marker = b"\"messages\":[";
            let start = body
                .windows(marker.len())
                .position(|w| w == marker)
                .unwrap()
                + marker.len();
            let end_marker = b"],\"tools\":";
            let end = body[start..]
                .windows(end_marker.len())
                .position(|w| w == end_marker)
                .unwrap()
                + start;
            &body[start..end]
        }

        fn turn(
            addr: std::net::SocketAddr,
            session: &Session,
            system: &[u8],
        ) -> (core::AssistantWire, Vec<core::ToolCall>) {
            let sock = TcpStream::connect(addr).unwrap();
            let base = BaseUrl {
                host: "127.0.0.1".into(),
                port: addr.port(),
                path: deepseek::CHAT_PATH.into(),
                tls: false,
            };
            let len = deepseek::request_len(
                system,
                &session.messages,
                tools::TOOLS_JSON,
                MODEL_FLASH,
                Effort::High,
            );
            match super::exchange(
                sock,
                &base,
                "test-key",
                system,
                &session.messages,
                tools::TOOLS_JSON,
                MODEL_FLASH,
                Some(Effort::High),
                len,
                &mut |_d: Delta<'_>| {},
            )
            .unwrap()
            {
                Sent::Done(wire, calls, _, _) => (wire, calls),
                Sent::Retry { msg, .. } => panic!("unexpected retry: {msg}"),
            }
        }

        const SSE_TOOL: &str = concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"pienso \"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\\\"printf hi\\\"}\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}\n\n",
            "data: [DONE]\n\n"
        );
        const SSE_FINAL: &str = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"final\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );

        let dir = std::env::temp_dir().join(format!("clarkode-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let listener = Arc::new(TcpListener::bind("127.0.0.1:0").unwrap());
        let addr = listener.local_addr().unwrap();
        let system = br#"{"role":"system","content":"test"}"#;
        let mut session = Session::open(&dir).unwrap();
        session
            .append(StoredMessage::simple(
                0,
                Role::User,
                br#""content":"hola""#.to_vec().into_boxed_slice(),
            ))
            .unwrap();

        // Step 1: tool call with reasoning.
        let h = serve_once(listener.clone(), SSE_TOOL);
        let (wire, calls) = turn(addr, &session, system);
        let req1 = h.join().unwrap();
        assert_eq!(calls.len(), 1);
        assert!(wire.reasoning_json.is_some());
        session
            .append(StoredMessage {
                seq: 0,
                role: Role::Assistant,
                wire: wire.body_json,
                reasoning: wire.reasoning_json,
                image: None,
            })
            .unwrap();
        let run = tools::dispatch(&mut session, &calls[0].name, &calls[0].arguments);
        assert!(run.ok, "{}", run.text);
        session
            .append(StoredMessage::simple(
                0,
                Role::Tool,
                tool_result_wire(&calls[0].id, &run.text),
            ))
            .unwrap();

        // Step 2: same prefix, reasoning still resent, final answer.
        let h = serve_once(listener.clone(), SSE_FINAL);
        let (wire2, calls2) = turn(addr, &session, system);
        let req2 = h.join().unwrap();
        assert!(calls2.is_empty());
        assert!(
            messages_part(&req2).starts_with(messages_part(&req1)),
            "prefix must be byte-identical"
        );
        assert!(
            String::from_utf8_lossy(&req2).contains("\"reasoning_content\":\"pienso \""),
            "reasoning is resent inside the tool sub-turn"
        );
        session
            .append(StoredMessage {
                seq: 0,
                role: Role::Assistant,
                wire: wire2.body_json,
                reasoning: wire2.reasoning_json,
                image: None,
            })
            .unwrap();

        // Step 3: a new user turn drops the stored reasoning.
        session.begin_user_turn();
        session
            .append(StoredMessage::simple(
                0,
                Role::User,
                br#""content":"sigue""#.to_vec().into_boxed_slice(),
            ))
            .unwrap();
        let h = serve_once(listener.clone(), SSE_FINAL);
        let _ = turn(addr, &session, system);
        let req3 = h.join().unwrap();
        assert!(
            !String::from_utf8_lossy(&req3).contains("reasoning_content"),
            "reasoning must be dropped at the next user turn"
        );
        // Cache invariant: the prefix may only be APPENDED to, except for the
        // protocol-mandated reasoning drop on the last assistant message.
        let body2: serde_json::Value = serde_json::from_slice(&req2).unwrap();
        let body3: serde_json::Value = serde_json::from_slice(&req3).unwrap();
        let m2 = body2["messages"].as_array().unwrap().clone();
        let m3 = body3["messages"].as_array().unwrap().clone();
        assert!(m3.len() > m2.len(), "a user turn only appends messages");
        let mut expected = m2.clone();
        let last = expected
            .iter()
            .rposition(|m| m["role"] == "assistant")
            .unwrap();
        expected[last]
            .as_object_mut()
            .unwrap()
            .remove("reasoning_content");
        assert_eq!(
            &m3[..expected.len()],
            &expected[..],
            "the reasoning drop is the ONLY mutation of history"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn e2e_sse_loopback_100_turns_no_panic() {
        // Phase C gate: 100 sequential SSE turns over loopback TCP through
        // the real `exchange` path. No panics, no retry masquerading as done.
        use std::io::Read as _;
        use std::net::{TcpListener, TcpStream};
        use std::sync::Arc;

        const SSE: &str = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let listener = Arc::new(TcpListener::bind("127.0.0.1:0").unwrap());
        let addr = listener.local_addr().unwrap();
        let server = {
            let listener = listener.clone();
            std::thread::spawn(move || {
                for _ in 0..100 {
                    let (mut sock, _) = listener.accept().unwrap();
                    // Drain the full request (headers + Content-Length body).
                    let mut s = sock.try_clone().unwrap();
                    let mut r = BufReader::new(&mut s);
                    let mut len = 0usize;
                    let mut line = String::new();
                    loop {
                        line.clear();
                        r.read_line(&mut line).unwrap();
                        if line == "\r\n" || line == "\n" || line.is_empty() {
                            break;
                        }
                        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                            len = v.trim().parse().unwrap();
                        }
                    }
                    let mut body = vec![0u8; len];
                    r.read_exact(&mut body).unwrap();
                    drop(r);
                    write!(
                        sock,
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{SSE}",
                        SSE.len()
                    )
                    .unwrap();
                    sock.flush().unwrap();
                }
            })
        };
        let system = br#"{"role":"system","content":"test"}"#;
        let messages = vec![StoredMessage::simple(
            0,
            Role::User,
            br#""content":"hola""#.to_vec().into_boxed_slice(),
        )];
        let base = BaseUrl {
            host: "127.0.0.1".into(),
            port: addr.port(),
            path: deepseek::CHAT_PATH.into(),
            tls: false,
        };
        for turn in 0..100 {
            let sock = TcpStream::connect(addr).unwrap();
            let len = deepseek::request_len(
                system,
                &messages,
                tools::TOOLS_JSON,
                MODEL_FLASH,
                Effort::High,
            );
            match super::exchange(
                sock,
                &base,
                "test-key",
                system,
                &messages,
                tools::TOOLS_JSON,
                MODEL_FLASH,
                Some(Effort::High),
                len,
                &mut |_d: Delta<'_>| {},
            )
            .unwrap()
            {
                Sent::Done(wire, calls, _, _) => {
                    assert!(calls.is_empty(), "turn {turn}: unexpected tool calls");
                    assert!(
                        String::from_utf8_lossy(&wire.body_json).contains("ok"),
                        "turn {turn}: body={}",
                        String::from_utf8_lossy(&wire.body_json)
                    );
                }
                Sent::Retry { msg, .. } => panic!("turn {turn}: unexpected retry: {msg}"),
            }
        }
        server.join().unwrap();
    }

    #[test]
    fn e2e_retry_after_429_then_success() {
        use std::io::Read as _;
        use std::net::{TcpListener, TcpStream};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = Arc::new(TcpListener::bind("127.0.0.1:0").unwrap());
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(AtomicUsize::new(0));
        let server = {
            let listener = listener.clone();
            let seen = seen.clone();
            std::thread::spawn(move || {
                for attempt in 0..2 {
                    let (mut sock, _) = listener.accept().unwrap();
                    seen.fetch_add(1, Ordering::SeqCst);
                    // drain the request
                    let mut s = sock.try_clone().unwrap();
                    let mut r = BufReader::new(&mut s);
                    let mut len = 0usize;
                    let mut line = String::new();
                    loop {
                        line.clear();
                        r.read_line(&mut line).unwrap();
                        if line == "\r\n" || line == "\n" || line.is_empty() {
                            break;
                        }
                        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                            len = v.trim().parse().unwrap();
                        }
                    }
                    let mut body = vec![0u8; len];
                    r.read_exact(&mut body).unwrap();
                    if attempt == 0 {
                        let body = r#"{"error":{"message":"slow down"}}"#;
                        write!(sock, "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
                    } else {
                        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                        write!(sock, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{sse}", sse.len()).unwrap();
                    }
                    sock.flush().unwrap();
                }
            })
        };
        let base = BaseUrl {
            host: "127.0.0.1".into(),
            port: addr.port(),
            path: deepseek::CHAT_PATH.into(),
            tls: false,
        };
        let mut statuses = Vec::new();
        let out = with_retry(
            |_sink| {
                let sock = TcpStream::connect(addr).unwrap();
                let len =
                    deepseek::request_len(b"{}", &[], tools::TOOLS_JSON, MODEL_FLASH, Effort::High);
                exchange(
                    sock,
                    &base,
                    "k",
                    b"{}",
                    &[],
                    tools::TOOLS_JSON,
                    MODEL_FLASH,
                    Some(Effort::High),
                    len,
                    &mut |_d| {},
                )
            },
            &mut |ev| {
                if let AgentEvent::Status(s) = ev {
                    statuses.push(s.to_string());
                }
            },
        )
        .unwrap();
        server.join().unwrap();
        assert_eq!(seen.load(Ordering::SeqCst), 2, "one retry");
        assert!(statuses.iter().any(|s| s.contains("retry")), "{statuses:?}");
        assert_eq!(&*out.0.body_json, br#""content":"ok""#);
    }
}
