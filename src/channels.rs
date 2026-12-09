//! Control the agent from chat platforms.
//!
//! One trait, one adapter per platform, one registry. The bot loop in
//! `main.rs` only knows `Channel`, so a new platform is a new module plus one
//! registry entry, with no change to the loop.

use std::io::{BufRead, BufReader, Read, Write};
use std::time::Duration;

use serde::Deserialize;

use crate::UrlParts;
use crate::core::{Error, Result};
use crate::transport;

/// A message from a chat platform.
#[derive(Debug)]
pub struct Inbound {
    /// Chat to answer in (a group chat differs from the sender).
    pub chat: i64,
    pub text: String,
}

/// What the bot loop needs from a platform.
pub trait Channel {
    /// Messages waiting on the platform; blocks up to its long-poll window.
    fn poll(&mut self) -> Result<Vec<Inbound>>;
    fn send(&mut self, chat: i64, text: &str) -> Result<()>;
}

/// Platforms this build can open, by config name. One match arm per adapter.
pub const NAMES: &[&str] = &["telegram", "discord", "whatsapp"];

pub fn open(name: &str) -> Result<Box<dyn Channel>> {
    match name {
        "telegram" => Ok(Box::new(Telegram::from_env()?)),
        "discord" => Ok(Box::new(Discord::from_env()?)),
        "whatsapp" => Ok(Box::new(WhatsApp::from_env()?)),
        other => Err(Error::Config(format!(
            "unknown channel {other}; this build knows: {}",
            NAMES.join(", ")
        ))),
    }
}

/// Cap for one API response body.
const MAX_API_BODY: usize = 1 << 20;
/// Socket idle budget; it must exceed any platform long-poll window.
const IO_TIMEOUT: Duration = Duration::from_secs(120);

/// One HTTP request to the platform API. Returns status and body.
fn http_request(
    api: &UrlParts,
    method: &str,
    path: &str,
    auth: Option<&str>,
    body: Option<&[u8]>,
) -> Result<(u16, Vec<u8>)> {
    let mut conn = crate::connect_any(&api.host, api.port, api.tls, IO_TIMEOUT)?;
    transport::write_head(
        &mut conn,
        method,
        &api.host,
        path,
        auth,
        body.map(|b| b.len() as u64),
    )?;
    if let Some(b) = body {
        conn.write_all(b)?;
    }
    conn.flush()?;
    let mut reader = BufReader::new(conn);
    let head = transport::read_head(&mut reader)?;
    let mut body = transport::Body::new(&mut reader, &head);
    let bytes = transport::read_body_capped(&mut body, MAX_API_BODY)?;
    Ok((head.status, bytes))
}

// ---------------------------------------------------------------------------
// Telegram (official Bot API)

const TELEGRAM_API_BASE: &str = "https://api.telegram.org";
/// Telegram rejects messages longer than this.
const TELEGRAM_MAX_TEXT: usize = 4096;

/// Who may drive the agent. A bot with bash access is remote code execution,
/// so the default is to refuse to start without an explicit list.
#[derive(Debug, PartialEq)]
pub enum Allowed {
    Anyone,
    Users(Vec<i64>),
}

impl Allowed {
    fn parse(v: Option<&str>, var: &str) -> Result<Allowed> {
        match v.map(str::trim) {
            Some("*") => Ok(Allowed::Anyone),
            None | Some("") => Err(Error::Config(format!(
                "{var} is required: comma-separated user ids, or * for anyone"
            ))),
            Some(list) => {
                let users = list
                    .split(',')
                    .map(|x| {
                        x.trim()
                            .parse::<i64>()
                            .map_err(|_| Error::Config(format!("bad user id {x:?}")))
                    })
                    .collect::<Result<Vec<_>>>()?;
                Ok(Allowed::Users(users))
            }
        }
    }

    fn permits(&self, user: i64) -> bool {
        match self {
            Allowed::Anyone => true,
            Allowed::Users(u) => u.contains(&user),
        }
    }
}

pub struct Telegram {
    api: UrlParts,
    token: String,
    allowed: Allowed,
    offset: i64,
    poll_timeout_s: u32,
}

#[derive(Deserialize)]
struct Updates {
    ok: bool,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    result: Vec<Update>,
}

#[derive(Deserialize)]
struct Update {
    update_id: i64,
    #[serde(default)]
    message: Option<Message>,
}

#[derive(Deserialize)]
struct Message {
    #[serde(default)]
    from: Option<User>,
    chat: Chat,
    #[serde(default)]
    text: Option<String>,
}

#[derive(Deserialize)]
struct User {
    id: i64,
}

#[derive(Deserialize)]
struct Chat {
    id: i64,
}

impl Telegram {
    pub fn new(api: UrlParts, token: String, allowed: Allowed, poll_timeout_s: u32) -> Telegram {
        Telegram {
            api,
            token,
            allowed,
            offset: 0,
            poll_timeout_s,
        }
    }

    pub fn from_env() -> Result<Telegram> {
        let api = crate::parse_url(
            &std::env::var("TELEGRAM_API_BASE").unwrap_or_else(|_| TELEGRAM_API_BASE.to_string()),
        )?;
        let token = std::env::var("TELEGRAM_BOT_TOKEN")
            .map_err(|_| Error::Config("TELEGRAM_BOT_TOKEN is not set".into()))?;
        let allowed = Allowed::parse(
            std::env::var("TELEGRAM_ALLOWED_USERS").ok().as_deref(),
            "TELEGRAM_ALLOWED_USERS",
        )?;
        let poll_timeout_s = std::env::var("TELEGRAM_POLL_TIMEOUT_S")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(25u32);
        Ok(Telegram::new(api, token, allowed, poll_timeout_s))
    }

    fn path(&self, method: &str) -> String {
        format!("{}/bot{}/{method}", self.api.prefix, self.token)
    }
}

/// Parse a getUpdates body, advancing the offset and filtering senders.
fn parse_updates(body: &[u8], offset: &mut i64, allowed: &Allowed) -> Result<Vec<Inbound>> {
    let u: Updates = serde_json::from_slice(body)?;
    if !u.ok {
        return Err(Error::Api(
            u.description.unwrap_or_else(|| "telegram error".into()),
        ));
    }
    let mut out = Vec::new();
    for up in u.result {
        // Confirm every update, allowed or not, or it comes back forever.
        *offset = (*offset).max(up.update_id + 1);
        let Some(m) = up.message else { continue };
        let Some(text) = m.text else { continue };
        let user = m.from.map(|f| f.id).unwrap_or(m.chat.id);
        if !allowed.permits(user) {
            eprintln!("clarkode: ignored message from user {user}");
            continue;
        }
        out.push(Inbound {
            chat: m.chat.id,
            text,
        });
    }
    Ok(out)
}

fn send_body(chat: i64, text: &str) -> String {
    serde_json::json!({ "chat_id": chat, "text": text }).to_string()
}

/// Split on char boundaries so no part exceeds the platform limit.
fn split_message(text: &str, max: usize) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = text;
    while rest.len() > max {
        let mut cut = max;
        while !rest.is_char_boundary(cut) {
            cut -= 1;
        }
        let (a, b) = rest.split_at(cut);
        out.push(a);
        rest = b;
    }
    out.push(rest);
    out
}

impl Channel for Telegram {
    fn poll(&mut self) -> Result<Vec<Inbound>> {
        let path = format!(
            "{}?offset={}&timeout={}",
            self.path("getUpdates"),
            self.offset,
            self.poll_timeout_s
        );
        let (status, body) = http_request(&self.api, "GET", &path, None, None)?;
        if status != 200 {
            return Err(Error::Http {
                status,
                body: String::from_utf8_lossy(&body).into_owned(),
            });
        }
        parse_updates(&body, &mut self.offset, &self.allowed)
    }

    fn send(&mut self, chat: i64, text: &str) -> Result<()> {
        for part in split_message(text, TELEGRAM_MAX_TEXT) {
            let body = send_body(chat, part);
            let (status, resp) = http_request(
                &self.api,
                "POST",
                &self.path("sendMessage"),
                None,
                Some(body.as_bytes()),
            )?;
            if status != 200 {
                return Err(Error::Http {
                    status,
                    body: String::from_utf8_lossy(&resp).into_owned(),
                });
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// WebSocket (RFC 6455, client side): only what the Discord gateway needs

/// Cap for one WebSocket frame.
const MAX_WS_FRAME: usize = 1 << 20;
/// Idle budget while waiting for a frame: it is also the heartbeat tick.
const WS_TICK: Duration = Duration::from_secs(1);

fn random_bytes(buf: &mut [u8]) -> Result<()> {
    use std::io::Read as _;
    std::fs::File::open("/dev/urandom")?.read_exact(buf)?;
    Ok(())
}

fn is_wait(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

/// Encode one client frame (client frames must be masked).
fn ws_encode(opcode: u8, payload: &[u8], mask: [u8; 4]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 14);
    out.push(0x80 | opcode);
    let len = payload.len();
    if len < 126 {
        out.push(0x80 | len as u8);
    } else if len <= u16::MAX as usize {
        out.push(0x80 | 126);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(0x80 | 127);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    out.extend_from_slice(&mask);
    out.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
    out
}

/// Decode one frame. Server frames are unmasked; masking is tolerated.
fn ws_decode(r: &mut impl std::io::Read) -> Result<Option<(u8, Vec<u8>)>> {
    let mut h = [0u8; 2];
    if r.read(&mut h[..1])? == 0 {
        return Ok(None);
    }
    r.read_exact(&mut h[1..])?;
    let opcode = h[0] & 0x0f;
    let masked = h[1] & 0x80 != 0;
    let len = match h[1] & 0x7f {
        126 => {
            let mut b = [0u8; 2];
            r.read_exact(&mut b)?;
            u16::from_be_bytes(b) as usize
        }
        127 => {
            let mut b = [0u8; 8];
            r.read_exact(&mut b)?;
            u64::from_be_bytes(b) as usize
        }
        n => n as usize,
    };
    if len > MAX_WS_FRAME {
        return Err(Error::Cap {
            what: "websocket frame",
            limit: MAX_WS_FRAME,
        });
    }
    let mask = if masked {
        let mut m = [0u8; 4];
        r.read_exact(&mut m)?;
        Some(m)
    } else {
        None
    };
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)?;
    if let Some(m) = mask {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= m[i % 4];
        }
    }
    Ok(Some((opcode, payload)))
}

/// WebSocket client over one connected stream.
struct Ws {
    r: BufReader<crate::Conn>,
}

impl Ws {
    /// HTTP Upgrade. The 101 is not verified further: the host was chosen
    /// here and authenticated by TLS when the scheme is https.
    fn handshake(mut conn: crate::Conn, host: &str, path: &str) -> Result<Ws> {
        let mut key = [0u8; 16];
        random_bytes(&mut key)?;
        let mut b64 = Vec::new();
        crate::deepseek::base64_encode_into(&key, &mut b64);
        let key = String::from_utf8_lossy(&b64);
        write!(
            conn,
            "GET {path} HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        )?;
        conn.flush()?;
        let mut r = BufReader::new(conn);
        let head = transport::read_head(&mut r)?;
        if head.status != 101 {
            return Err(Error::Http {
                status: head.status,
                body: String::new(),
            });
        }
        Ok(Ws { r })
    }

    fn set_timeout(&mut self, t: Duration) -> Result<()> {
        self.r.get_mut().set_read_timeout(t)?;
        Ok(())
    }

    fn write(&mut self, opcode: u8, payload: &[u8]) -> Result<()> {
        let mut mask = [0u8; 4];
        random_bytes(&mut mask)?;
        let frame = ws_encode(opcode, payload, mask);
        self.r.get_mut().write_all(&frame)?;
        self.r.get_mut().flush()?;
        Ok(())
    }

    /// Next text message. `beat` runs whenever the socket stays idle for a
    /// tick, so the heartbeat is sent even between messages.
    fn next_text(&mut self, beat: &mut dyn FnMut(&mut Ws) -> Result<()>) -> Result<Option<String>> {
        loop {
            self.set_timeout(WS_TICK)?;
            match self.r.fill_buf() {
                Ok([]) => return Ok(None),
                Ok(_) => {}
                Err(e) if is_wait(&e) => {
                    beat(self)?;
                    continue;
                }
                Err(e) => return Err(e.into()),
            }
            self.set_timeout(IO_TIMEOUT)?;
            let Some((opcode, payload)) = ws_decode(&mut self.r)? else {
                return Ok(None);
            };
            match opcode {
                0x1 => return Ok(Some(String::from_utf8_lossy(&payload).into_owned())),
                0x9 => self.write(0xA, &payload)?, // ping -> pong
                0x8 => return Ok(None),            // closed
                _ => {}                            // binary/continuation: not needed
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Discord (official gateway + REST)

const DISCORD_API_BASE: &str = "https://discord.com";
const DISCORD_GATEWAY_URL: &str = "wss://gateway.discord.gg/?v=10&encoding=json";
/// GUILDS | GUILD_MESSAGES | DIRECT_MESSAGES | MESSAGE_CONTENT
const DISCORD_INTENTS: u32 = 1 | (1 << 9) | (1 << 12) | (1 << 15);

pub struct Discord {
    api: UrlParts,
    gateway: UrlParts,
    token: String,
    allowed: Allowed,
    ws: Option<Ws>,
    heartbeat: Duration,
    last_beat: std::time::Instant,
    seq: Option<i64>,
}

#[derive(Deserialize)]
struct GatewayEnvelope {
    op: u8,
    #[serde(default)]
    d: serde_json::Value,
    #[serde(default)]
    s: Option<i64>,
    #[serde(default)]
    t: Option<String>,
}

impl Discord {
    pub fn new(api: UrlParts, gateway: UrlParts, token: String, allowed: Allowed) -> Discord {
        Discord {
            api,
            gateway,
            token,
            allowed,
            ws: None,
            heartbeat: Duration::from_secs(40),
            last_beat: std::time::Instant::now(),
            seq: None,
        }
    }

    pub fn from_env() -> Result<Discord> {
        let api = crate::parse_url(
            &std::env::var("DISCORD_API_BASE").unwrap_or_else(|_| DISCORD_API_BASE.to_string()),
        )?;
        let gw = std::env::var("DISCORD_GATEWAY_URL")
            .unwrap_or_else(|_| DISCORD_GATEWAY_URL.to_string())
            .replacen("wss://", "https://", 1)
            .replacen("ws://", "http://", 1);
        let gateway = crate::parse_url(&gw)?;
        let token = std::env::var("DISCORD_BOT_TOKEN")
            .map_err(|_| Error::Config("DISCORD_BOT_TOKEN is not set".into()))?;
        let allowed = Allowed::parse(
            std::env::var("DISCORD_ALLOWED_USERS").ok().as_deref(),
            "DISCORD_ALLOWED_USERS",
        )?;
        Ok(Discord::new(api, gateway, token, allowed))
    }

    fn connect(&mut self) -> Result<()> {
        let conn = crate::connect_any(
            &self.gateway.host,
            self.gateway.port,
            self.gateway.tls,
            IO_TIMEOUT,
        )?;
        let path = if self.gateway.prefix.is_empty() {
            "/?v=10&encoding=json".to_string()
        } else {
            self.gateway.prefix.clone()
        };
        let mut ws = Ws::handshake(conn, &self.gateway.host, &path)?;
        // HELLO carries the heartbeat interval.
        loop {
            let text = ws.next_text(&mut |w| w.write(0x1, br#"{"op":1,"d":null}"#))?;
            let Some(text) = text else {
                return Err(Error::Protocol("gateway closed before hello".into()));
            };
            let env: GatewayEnvelope = serde_json::from_str(&text)?;
            if env.op == 10 {
                let ms = env.d["heartbeat_interval"].as_u64().unwrap_or(40_000);
                self.heartbeat = Duration::from_millis(ms.max(100));
                break;
            }
        }
        let identify = serde_json::json!({
            "op": 2,
            "d": {
                "token": self.token,
                "intents": DISCORD_INTENTS,
                "properties": {"os": "linux", "browser": "clarkode", "device": "clarkode"}
            }
        });
        ws.write(0x1, identify.to_string().as_bytes())?;
        self.last_beat = std::time::Instant::now();
        self.ws = Some(ws);
        Ok(())
    }

    fn heartbeat(&mut self) -> Result<()> {
        let d = self
            .seq
            .map(|s| s.to_string())
            .unwrap_or_else(|| "null".into());
        let frame = format!(r#"{{"op":1,"d":{d}}}"#);
        self.ws
            .as_mut()
            .ok_or_else(|| Error::Protocol("no gateway".into()))?
            .write(0x1, frame.as_bytes())?;
        self.last_beat = std::time::Instant::now();
        Ok(())
    }
}

impl Channel for Discord {
    fn poll(&mut self) -> Result<Vec<Inbound>> {
        if self.ws.is_none() {
            self.connect()?;
        }
        let mut out = Vec::new();
        loop {
            let since = self.last_beat;
            let interval = self.heartbeat;
            let seq = self.seq;
            let mut beat = false;
            let text = {
                let ws = self
                    .ws
                    .as_mut()
                    .ok_or_else(|| Error::Protocol("no gateway".into()))?;
                ws.next_text(&mut |w| {
                    if since.elapsed() >= interval {
                        beat = true;
                        let d = seq.map(|s| s.to_string()).unwrap_or_else(|| "null".into());
                        w.write(0x1, format!(r#"{{"op":1,"d":{d}}}"#).as_bytes())?;
                    }
                    Ok(())
                })?
            };
            if beat {
                self.last_beat = std::time::Instant::now();
            }
            let Some(text) = text else {
                self.ws = None;
                return Ok(out);
            };
            let env: GatewayEnvelope = serde_json::from_str(&text)?;
            if let Some(s) = env.s {
                self.seq = Some(s);
            }
            match env.op {
                0 if env.t.as_deref() == Some("MESSAGE_CREATE") => {
                    let author = env.d["author"]["id"]
                        .as_str()
                        .and_then(|s| s.parse::<i64>().ok())
                        .unwrap_or(0);
                    let is_bot = env.d["author"]["bot"].as_bool().unwrap_or(false);
                    let content = env.d["content"].as_str().unwrap_or("");
                    let chat = env.d["channel_id"]
                        .as_str()
                        .and_then(|s| s.parse::<i64>().ok())
                        .unwrap_or(0);
                    if !is_bot && !content.is_empty() {
                        if self.allowed.permits(author) {
                            out.push(Inbound {
                                chat,
                                text: content.to_string(),
                            });
                        } else {
                            eprintln!("clarkode: ignored message from user {author}");
                        }
                    }
                }
                7 => {
                    // Reconnect requested; the next poll starts a fresh gateway.
                    self.ws = None;
                    return Ok(out);
                }
                9 => {
                    self.ws = None;
                    return Err(Error::Protocol("discord session invalid".into()));
                }
                11 => {}                // heartbeat ack
                1 => self.heartbeat()?, // server asks for a beat now
                _ => {}
            }
            if !out.is_empty() {
                return Ok(out);
            }
        }
    }

    fn send(&mut self, chat: i64, text: &str) -> Result<()> {
        let path = format!("{}/api/v10/channels/{chat}/messages", self.api.prefix);
        let auth = format!("Bot {}", self.token);
        // Discord caps one message at 2000 chars; chunk like Telegram.
        for part in split_message(text, 2000) {
            let body = serde_json::json!({ "content": part }).to_string();
            let (status, resp) =
                http_request(&self.api, "POST", &path, Some(&auth), Some(body.as_bytes()))?;
            if status != 200 && status != 201 {
                return Err(Error::Http {
                    status,
                    body: String::from_utf8_lossy(&resp).into_owned(),
                });
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// WhatsApp Cloud (official Graph API + inbound webhook)

const WHATSAPP_API_BASE: &str = "https://graph.facebook.com";
const WHATSAPP_GRAPH_VERSION: &str = "v21.0";
/// Longest single request line or header we accept on the webhook.
const MAX_HTTP_LINE: usize = 8 * 1024;
/// How long one webhook wait blocks before yielding to the next channel.
const WEBHOOK_WAIT: Duration = Duration::from_secs(5);

pub struct WhatsApp {
    listener: std::net::TcpListener,
    api: UrlParts,
    token: String,
    verify_token: String,
    phone_id: String,
    allowed: Allowed,
    path: String,
}

/// One HTTP request on the webhook: method, target and body length.
fn read_request<R: BufRead>(r: &mut R) -> Result<Option<(String, String, usize)>> {
    let mut line = Vec::new();
    match transport::read_line_capped(r, &mut line, MAX_HTTP_LINE) {
        Ok(()) => {}
        // A client that closes without a line is not an error.
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let text = String::from_utf8_lossy(&line).into_owned();
    let mut parts = text.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("").to_string();
    let mut content_length = 0usize;
    let mut total = line.len();
    loop {
        line.clear();
        transport::read_line_capped(r, &mut line, MAX_HTTP_LINE)?;
        total += line.len();
        if total > MAX_API_BODY {
            return Err(Error::Cap {
                what: "http head",
                limit: MAX_API_BODY,
            });
        }
        if line == b"\r\n" || line == b"\n" {
            break;
        }
        let text = String::from_utf8_lossy(&line).to_ascii_lowercase();
        if let Some(v) = text.strip_prefix("content-length:") {
            content_length = v.trim().parse().unwrap_or(0);
        }
    }
    Ok(Some((method, target, content_length)))
}

fn parse_query(q: &str) -> std::collections::HashMap<String, String> {
    q.split('&')
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k.to_string(), url_decode(v)))
        .collect()
}

fn url_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 3 <= b.len() => {
                match u8::from_str_radix(&s[i + 1..i + 3], 16) {
                    Ok(v) => out.push(v),
                    Err(_) => out.push(b'%'),
                }
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn respond(sock: &mut impl Write, status: u16, body: &str) -> Result<()> {
    let reason = match status {
        200 => "OK",
        403 => "Forbidden",
        404 => "Not Found",
        _ => "Error",
    };
    write!(
        sock,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    sock.flush()?;
    Ok(())
}

/// Inbound text messages from a Meta webhook payload.
fn parse_whatsapp(body: &[u8], allowed: &Allowed) -> Result<Vec<Inbound>> {
    let v: serde_json::Value = serde_json::from_slice(body)?;
    let mut out = Vec::new();
    for entry in v["entry"].as_array().into_iter().flatten() {
        for change in entry["changes"].as_array().into_iter().flatten() {
            let value = &change["value"];
            for m in value["messages"].as_array().into_iter().flatten() {
                if m["type"].as_str() != Some("text") {
                    continue;
                }
                let Some(from) = m["from"].as_str().and_then(|f| f.parse::<i64>().ok()) else {
                    continue;
                };
                let text = m["text"]["body"].as_str().unwrap_or("");
                if text.is_empty() {
                    continue;
                }
                if allowed.permits(from) {
                    out.push(Inbound {
                        chat: from,
                        text: text.to_string(),
                    });
                } else {
                    eprintln!("clarkode: ignored message from user {from}");
                }
            }
        }
    }
    Ok(out)
}

impl WhatsApp {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        listener: std::net::TcpListener,
        api: UrlParts,
        token: String,
        verify_token: String,
        phone_id: String,
        allowed: Allowed,
        path: String,
    ) -> WhatsApp {
        WhatsApp {
            listener,
            api,
            token,
            verify_token,
            phone_id,
            allowed,
            path,
        }
    }

    pub fn from_env() -> Result<WhatsApp> {
        let bind = std::env::var("WHATSAPP_BIND").unwrap_or_else(|_| "127.0.0.1:8080".into());
        let listener = std::net::TcpListener::bind(&bind)
            .map_err(|e| Error::Config(format!("cannot bind webhook on {bind}: {e}")))?;
        let api = crate::parse_url(
            &std::env::var("WHATSAPP_API_BASE").unwrap_or_else(|_| WHATSAPP_API_BASE.to_string()),
        )?;
        let req = |name: &str| {
            std::env::var(name).map_err(|_| Error::Config(format!("{name} is not set")))
        };
        let token = req("WHATSAPP_ACCESS_TOKEN")?;
        let verify_token = req("WHATSAPP_VERIFY_TOKEN")?;
        let phone_id = req("WHATSAPP_PHONE_ID")?;
        let allowed = Allowed::parse(
            std::env::var("WHATSAPP_ALLOWED_USERS").ok().as_deref(),
            "WHATSAPP_ALLOWED_USERS",
        )?;
        let path = std::env::var("WHATSAPP_WEBHOOK_PATH").unwrap_or_else(|_| "/webhook".into());
        Ok(WhatsApp::new(
            listener,
            api,
            token,
            verify_token,
            phone_id,
            allowed,
            path,
        ))
    }

    fn handle(
        &mut self,
        reader: &mut BufReader<std::net::TcpStream>,
        sock: &mut std::net::TcpStream,
    ) -> Result<Vec<Inbound>> {
        let Some((method, target, len)) = read_request(reader)? else {
            return Ok(Vec::new());
        };
        let (path, query) = target.split_once('?').unwrap_or((target.as_str(), ""));
        if path != self.path {
            respond(sock, 404, "not found")?;
            return Ok(Vec::new());
        }
        match method.as_str() {
            "GET" => {
                // Meta's subscription check: echo the challenge if the token matches.
                let q = parse_query(query);
                if q.get("hub.mode").map(String::as_str) == Some("subscribe")
                    && q.get("hub.verify_token").map(String::as_str) == Some(&self.verify_token)
                {
                    respond(
                        sock,
                        200,
                        q.get("hub.challenge").map(String::as_str).unwrap_or(""),
                    )?;
                } else {
                    respond(sock, 403, "forbidden")?;
                }
                Ok(Vec::new())
            }
            "POST" => {
                if len > MAX_API_BODY {
                    respond(sock, 413, "too large")?;
                    return Err(Error::Cap {
                        what: "webhook body",
                        limit: MAX_API_BODY,
                    });
                }
                let mut body = vec![0u8; len];
                reader.read_exact(&mut body)?;
                let inbound = parse_whatsapp(&body, &self.allowed)?;
                // Meta retries unless the webhook is acknowledged first.
                respond(sock, 200, "ok")?;
                Ok(inbound)
            }
            _ => {
                respond(sock, 404, "not found")?;
                Ok(Vec::new())
            }
        }
    }
}

impl Channel for WhatsApp {
    fn poll(&mut self) -> Result<Vec<Inbound>> {
        use std::os::fd::AsRawFd;
        match transport::wait_fd(self.listener.as_raw_fd(), libc::POLLIN, WEBHOOK_WAIT) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        }
        let (mut sock, _) = self.listener.accept()?;
        sock.set_read_timeout(Some(IO_TIMEOUT))?;
        sock.set_write_timeout(Some(IO_TIMEOUT))?;
        let mut reader = BufReader::new(sock.try_clone()?);
        self.handle(&mut reader, &mut sock)
    }

    fn send(&mut self, chat: i64, text: &str) -> Result<()> {
        let path = format!(
            "{}/{}/{}/messages",
            self.api.prefix, WHATSAPP_GRAPH_VERSION, self.phone_id
        );
        let auth = format!("Bearer {}", self.token);
        // WhatsApp caps one text body at 4096 chars; chunk like Telegram.
        for part in split_message(text, 4096) {
            let body = serde_json::json!({
                "messaging_product": "whatsapp",
                "to": chat.to_string(),
                "type": "text",
                "text": { "body": part }
            })
            .to_string();
            let (status, resp) =
                http_request(&self.api, "POST", &path, Some(&auth), Some(body.as_bytes()))?;
            if status != 200 {
                return Err(Error::Http {
                    status,
                    body: String::from_utf8_lossy(&resp).into_owned(),
                });
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowed_list_is_strict() {
        assert_eq!(Allowed::parse(Some("*"), "X").unwrap(), Allowed::Anyone);
        assert_eq!(
            Allowed::parse(Some("1, 2"), "X").unwrap(),
            Allowed::Users(vec![1, 2])
        );
        assert!(Allowed::parse(None, "X").is_err(), "no allowlist, no bot");
        assert!(Allowed::parse(Some(""), "X").is_err());
        assert!(Allowed::parse(Some("1,x"), "X").is_err());
        assert!(Allowed::Users(vec![7]).permits(7));
        assert!(!Allowed::Users(vec![7]).permits(8));
        assert!(Allowed::Anyone.permits(8));
    }

    #[test]
    fn updates_filter_and_advance_the_offset() {
        let body = br#"{"ok":true,"result":[
            {"update_id":10,"message":{"from":{"id":1},"chat":{"id":-9},"text":"hola"}},
            {"update_id":11,"message":{"from":{"id":2},"chat":{"id":2},"text":"intruso"}},
            {"update_id":12,"message":{"from":{"id":1},"chat":{"id":1}}},
            {"update_id":13,"edited_message":{"chat":{"id":1}}}
        ]}"#;
        let mut offset = 0;
        let got = parse_updates(body, &mut offset, &Allowed::Users(vec![1])).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].chat, -9, "answers the group, not the sender");
        assert_eq!(got[0].text, "hola");
        assert_eq!(offset, 14, "every update is confirmed");
        let body = br#"{"ok":false,"description":"Unauthorized"}"#;
        match parse_updates(body, &mut offset, &Allowed::Anyone) {
            Err(Error::Api(m)) => assert!(m.contains("Unauthorized"), "{m}"),
            other => panic!("expected api error, got {other:?}"),
        }
    }

    #[test]
    fn send_body_is_json() {
        let v: serde_json::Value = serde_json::from_str(&send_body(42, "hola \"mundo\"")).unwrap();
        assert_eq!(v["chat_id"], 42);
        assert_eq!(v["text"], "hola \"mundo\"");
    }

    #[test]
    fn long_messages_split_on_char_boundaries() {
        let text = "ñ".repeat(3000); // 6000 bytes
        let parts = split_message(&text, TELEGRAM_MAX_TEXT);
        assert_eq!(parts.len(), 2);
        assert!(parts.iter().all(|p| p.len() <= TELEGRAM_MAX_TEXT));
        assert_eq!(parts.concat(), text);
        assert_eq!(split_message("corto", TELEGRAM_MAX_TEXT), vec!["corto"]);
    }

    #[test]
    fn poll_reads_one_update_from_a_real_socket() {
        use std::io::Read as _;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let sse = r#"{"ok":true,"result":[{"update_id":1,"message":{"from":{"id":5},"chat":{"id":5},"text":"hola"}}]}"#;
        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut req = Vec::new();
            let mut b = [0u8; 512];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = sock.read(&mut b).unwrap();
                req.extend_from_slice(&b[..n]);
            }
            write!(
                sock,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{sse}",
                sse.len()
            )
            .unwrap();
            sock.flush().unwrap();
            String::from_utf8_lossy(&req).into_owned()
        });
        let api = crate::parse_url(&format!("http://127.0.0.1:{}", addr.port())).unwrap();
        let mut t = Telegram::new(api, "TOKEN".into(), Allowed::Anyone, 1);
        let got = t.poll().unwrap();
        let req = server.join().unwrap();
        assert!(
            req.starts_with("GET /botTOKEN/getUpdates?offset=0&timeout=1 "),
            "{req}"
        );
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].text, "hola");
        assert_eq!(t.offset, 2);
    }

    #[test]
    fn ws_frames_roundtrip_at_every_length() {
        let mask = [1, 2, 3, 4];
        for len in [0usize, 1, 125, 126, 65535, 65536] {
            let payload: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            let frame = ws_encode(0x1, &payload, mask);
            let mut r = std::io::Cursor::new(frame);
            let (op, got) = ws_decode(&mut r).unwrap().unwrap();
            assert_eq!(op, 1);
            assert_eq!(got, payload, "len {len}");
        }
        // A masked frame decodes too; EOF is None.
        let frame = ws_encode(0x9, b"ping", mask);
        let mut r = std::io::Cursor::new(frame);
        assert_eq!(ws_decode(&mut r).unwrap().unwrap(), (9, b"ping".to_vec()));
        assert_eq!(
            ws_decode(&mut std::io::Cursor::new(Vec::new())).unwrap(),
            None
        );
    }

    #[test]
    fn ws_frame_size_is_capped() {
        let mut raw = vec![0x81u8, 0x7f];
        raw.extend_from_slice(&(MAX_WS_FRAME as u64 + 1).to_be_bytes());
        match ws_decode(&mut std::io::Cursor::new(raw)) {
            Err(Error::Cap {
                what: "websocket frame",
                ..
            }) => {}
            other => panic!("expected a cap, got {other:?}"),
        }
    }

    /// Minimal server-side WebSocket: 101, unmasked frames, masked client reads.
    fn ws_server_handshake(sock: &mut std::net::TcpStream) {
        use std::io::Read as _;
        let mut req = Vec::new();
        let mut b = [0u8; 512];
        while !req.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = sock.read(&mut b).unwrap();
            req.extend_from_slice(&b[..n]);
        }
        let text = String::from_utf8_lossy(&req);
        assert!(text.contains("Upgrade: websocket"), "{text}");
        assert!(text.contains("Sec-WebSocket-Key: "), "{text}");
        sock.write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n").unwrap();
        sock.flush().unwrap();
    }

    fn ws_server_send(sock: &mut std::net::TcpStream, opcode: u8, payload: &[u8]) {
        let mut out = vec![0x80 | opcode];
        if payload.len() < 126 {
            out.push(payload.len() as u8);
        } else {
            out.push(126);
            out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        }
        out.extend_from_slice(payload);
        sock.write_all(&out).unwrap();
        sock.flush().unwrap();
    }

    #[test]
    fn discord_gateway_receives_filters_and_heartbeats() {
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            ws_server_handshake(&mut sock);
            ws_server_send(
                &mut sock,
                0x1,
                br#"{"op":10,"d":{"heartbeat_interval":50}}"#,
            );
            // IDENTIFY must carry the token.
            let (op, payload) = ws_decode(&mut sock).unwrap().unwrap();
            assert_eq!(op, 0x1);
            let identify: serde_json::Value = serde_json::from_slice(&payload).unwrap();
            assert_eq!(identify["op"], 2);
            assert_eq!(identify["d"]["token"], "TOKEN");
            // One allowed and one stranger message.
            for (uid, text) in [("5", "hola"), ("9", "intruso")] {
                let ev = format!(
                    r#"{{"op":0,"s":7,"t":"MESSAGE_CREATE","d":{{"content":"{text}","channel_id":"44","author":{{"id":"{uid}","bot":false}}}}}}"#
                );
                ws_server_send(&mut sock, 0x1, ev.as_bytes());
            }
            // Idle client must beat within the interval.
            let mut beat = false;
            for _ in 0..6 {
                match ws_decode(&mut sock) {
                    Ok(Some((op, payload))) => {
                        let v: serde_json::Value = serde_json::from_slice(&payload).unwrap();
                        if op == 0x1 && v["op"] == 1 {
                            beat = true;
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(_) => break,
                }
            }
            assert!(beat, "client sent no heartbeat while idle");
            ws_server_send(&mut sock, 0x8, b"");
        });
        let api = crate::parse_url("http://127.0.0.1:1").unwrap();
        let gateway = crate::parse_url(&format!("http://127.0.0.1:{}", addr.port())).unwrap();
        let mut d = Discord::new(api, gateway, "TOKEN".into(), Allowed::Users(vec![5]));
        let got = d.poll().unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].chat, 44);
        assert_eq!(got[0].text, "hola");
        // Second poll blocks on the idle socket, beats, then sees the close.
        let rest = d.poll().unwrap();
        assert!(rest.is_empty());
        assert!(d.ws.is_none(), "closed gateway is dropped for reconnect");
        server.join().unwrap();
    }

    #[test]
    fn discord_send_uses_bot_auth() {
        use std::io::Read as _;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut req = Vec::new();
            let mut b = [0u8; 4096];
            loop {
                let n = sock.read(&mut b).unwrap();
                req.extend_from_slice(&b[..n]);
                let text = String::from_utf8_lossy(&req);
                if let Some(i) = text.find("\r\n\r\n")
                    && req.len()
                        >= i + 4
                            + text
                                .split("Content-Length: ")
                                .nth(1)
                                .and_then(|r| r.split('\r').next())
                                .and_then(|n| n.parse::<usize>().ok())
                                .unwrap_or(0)
                {
                    break;
                }
            }
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .unwrap();
            sock.flush().unwrap();
            String::from_utf8_lossy(&req).into_owned()
        });
        let api = crate::parse_url(&format!("http://127.0.0.1:{}", addr.port())).unwrap();
        let gateway = crate::parse_url("http://127.0.0.1:1").unwrap();
        let mut d = Discord::new(api, gateway, "TOKEN".into(), Allowed::Anyone);
        d.send(44, "hola").unwrap();
        let req = server.join().unwrap();
        assert!(
            req.starts_with("POST /api/v10/channels/44/messages "),
            "{req}"
        );
        assert!(req.contains("Authorization: Bot TOKEN"), "{req}");
        let body = req.split("\r\n\r\n").nth(1).unwrap();
        let v: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(v["content"], "hola");
    }

    #[test]
    fn whatsapp_payload_parses_text_and_filters() {
        let body = br#"{"object":"whatsapp_business_account","entry":[{"id":"1","changes":[{"field":"messages","value":{
            "messaging_product":"whatsapp","metadata":{"phone_number_id":"2"},
            "contacts":[{"wa_id":"555"}],
            "messages":[
                {"from":"555","id":"a","type":"text","text":{"body":"hola"}},
                {"from":"999","id":"b","type":"text","text":{"body":"intruso"}},
                {"from":"555","id":"c","type":"image","image":{"id":"x"}},
                {"from":"555","id":"d","type":"text","text":{"body":""}}
            ]}}]}]}"#;
        let got = parse_whatsapp(body, &Allowed::Users(vec![555])).unwrap();
        assert_eq!(got.len(), 1, "one allowed non-empty text");
        assert_eq!(got[0].chat, 555);
        assert_eq!(got[0].text, "hola");
        // Status callbacks carry no messages and must be ignored quietly.
        let status =
            br#"{"entry":[{"changes":[{"value":{"statuses":[{"id":"x","status":"read"}]}}]}]}"#;
        assert!(parse_whatsapp(status, &Allowed::Anyone).unwrap().is_empty());
    }

    #[test]
    fn query_keys_are_decoded() {
        let q = parse_query("hub.mode=subscribe&hub.verify_token=a%20b+c&hub.challenge=42");
        assert_eq!(q["hub.mode"], "subscribe");
        assert_eq!(q["hub.verify_token"], "a b c");
        assert_eq!(q["hub.challenge"], "42");
        assert_eq!(url_decode("100%"), "100%", "a stray percent is literal");
    }

    #[test]
    fn webhook_verifies_delivers_and_rejects() {
        use std::net::{TcpListener, TcpStream};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let api = crate::parse_url("http://127.0.0.1:1").unwrap();
        let mut wa = WhatsApp::new(
            listener,
            api,
            "T".into(),
            "VERIFY".into(),
            "11".into(),
            Allowed::Users(vec![555]),
            "/webhook".into(),
        );
        let client = |req: String| {
            std::thread::spawn(move || {
                use std::io::Read as _;
                let mut s = TcpStream::connect(addr).unwrap();
                s.write_all(req.as_bytes()).unwrap();
                let mut resp = Vec::new();
                s.read_to_end(&mut resp).unwrap();
                String::from_utf8_lossy(&resp).into_owned()
            })
        };

        let h = client(
            "GET /webhook?hub.mode=subscribe&hub.verify_token=VERIFY&hub.challenge=1234 HTTP/1.1\r\nHost: x\r\n\r\n".into(),
        );
        assert!(wa.poll().unwrap().is_empty());
        let resp = h.join().unwrap();
        assert!(resp.contains("200 OK") && resp.ends_with("1234"), "{resp}");

        let h = client(
            "GET /webhook?hub.mode=subscribe&hub.verify_token=WRONG&hub.challenge=1 HTTP/1.1\r\nHost: x\r\n\r\n".into(),
        );
        wa.poll().unwrap();
        assert!(h.join().unwrap().contains("403"));

        let body = r#"{"entry":[{"changes":[{"value":{"messages":[{"from":"555","type":"text","text":{"body":"hola"}}]}}]}]}"#;
        let h = client(format!(
            "POST /webhook HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ));
        let got = wa.poll().unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].text, "hola");
        assert!(h.join().unwrap().contains("200 OK"));

        let h = client("GET /nope HTTP/1.1\r\nHost: x\r\n\r\n".into());
        wa.poll().unwrap();
        assert!(h.join().unwrap().contains("404"));
    }

    #[test]
    fn whatsapp_send_uses_graph_api() {
        use std::io::Read as _;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut req = Vec::new();
            let mut b = [0u8; 4096];
            loop {
                let n = sock.read(&mut b).unwrap();
                req.extend_from_slice(&b[..n]);
                let text = String::from_utf8_lossy(&req);
                if let Some(i) = text.find("\r\n\r\n") {
                    let len = text
                        .split("Content-Length: ")
                        .nth(1)
                        .and_then(|r| r.split('\r').next())
                        .and_then(|n| n.parse::<usize>().ok())
                        .unwrap_or(0);
                    if req.len() >= i + 4 + len {
                        break;
                    }
                }
            }
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .unwrap();
            sock.flush().unwrap();
            String::from_utf8_lossy(&req).into_owned()
        });
        let webhook = TcpListener::bind("127.0.0.1:0").unwrap();
        let api = crate::parse_url(&format!("http://127.0.0.1:{}", addr.port())).unwrap();
        let mut wa = WhatsApp::new(
            webhook,
            api,
            "TOKEN".into(),
            "V".into(),
            "11".into(),
            Allowed::Anyone,
            "/webhook".into(),
        );
        wa.send(555, "hola").unwrap();
        let req = server.join().unwrap();
        assert!(req.starts_with("POST /v21.0/11/messages "), "{req}");
        assert!(req.contains("Authorization: Bearer TOKEN"), "{req}");
        let body = req.split("\r\n\r\n").nth(1).unwrap();
        let v: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(v["to"], "555");
        assert_eq!(v["text"]["body"], "hola");
    }

    #[test]
    fn registry_rejects_unknown_platforms() {
        match open("myspace") {
            Err(Error::Config(m)) => assert!(m.contains("telegram"), "{m}"),
            Err(e) => panic!("expected config error, got {e}"),
            Ok(_) => panic!("expected config error, got a channel"),
        }
        assert_eq!(NAMES, ["telegram", "discord", "whatsapp"]);
    }
}
