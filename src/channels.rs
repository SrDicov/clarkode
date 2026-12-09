//! Control the agent from chat platforms.
//!
//! One trait, one adapter per platform, one registry. The bot loop in
//! `main.rs` only knows `Channel`, so a new platform is a new module plus one
//! registry entry, with no change to the loop.

use std::io::{BufReader, Write};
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
pub const NAMES: &[&str] = &["telegram"];

pub fn open(name: &str) -> Result<Box<dyn Channel>> {
    match name {
        "telegram" => Ok(Box::new(Telegram::from_env()?)),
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
    body: Option<&[u8]>,
) -> Result<(u16, Vec<u8>)> {
    let mut conn = crate::connect_any(&api.host, api.port, api.tls, IO_TIMEOUT)?;
    transport::write_head(
        &mut conn,
        method,
        &api.host,
        path,
        None,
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
    fn parse(v: Option<&str>) -> Result<Allowed> {
        match v.map(str::trim) {
            Some("*") => Ok(Allowed::Anyone),
            None | Some("") => Err(Error::Config(
                "TELEGRAM_ALLOWED_USERS is required: comma-separated user ids, or * for anyone"
                    .into(),
            )),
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
        let allowed = Allowed::parse(std::env::var("TELEGRAM_ALLOWED_USERS").ok().as_deref())?;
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
        let (status, body) = http_request(&self.api, "GET", &path, None)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowed_list_is_strict() {
        assert_eq!(Allowed::parse(Some("*")).unwrap(), Allowed::Anyone);
        assert_eq!(
            Allowed::parse(Some("1, 2")).unwrap(),
            Allowed::Users(vec![1, 2])
        );
        assert!(Allowed::parse(None).is_err(), "no allowlist, no bot");
        assert!(Allowed::parse(Some("")).is_err());
        assert!(Allowed::parse(Some("1,x")).is_err());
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
    fn registry_rejects_unknown_platforms() {
        match open("myspace") {
            Err(Error::Config(m)) => assert!(m.contains("telegram"), "{m}"),
            Err(e) => panic!("expected config error, got {e}"),
            Ok(_) => panic!("expected config error, got a channel"),
        }
        assert_eq!(NAMES, ["telegram"]);
    }
}
