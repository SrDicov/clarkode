//! Shared types and policy: messages, errors, retry. No I/O.

use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

/// Hard cap on tool calls accumulated per assistant turn.
pub const MAX_TOOLS: u32 = 32;
/// Results at or below this size stay inline in the transcript.
pub const INLINE_LIMIT: usize = 16 * 1024;
/// Disk budget for the external result store (FIFO eviction).
pub const RESULTS_BUDGET: u64 = 64 * 1024 * 1024;
/// SSE line and event caps.
pub const MAX_SSE_LINE: usize = 1 << 20;
pub const MAX_SSE_EVENT: usize = 1 << 20;
/// Per-buffer cap while accumulating one assistant turn.
pub const MAX_TURN_BUF: usize = 4 << 20;
/// In-RAM transcript cap; beyond this the session refuses to grow.
pub const MAX_HISTORY_BYTES: u64 = 16 << 20;

#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    Json(serde_json::Error),
    Http { status: u16, body: String },
    Api(String),
    Protocol(String),
    Session(String),
    Tool(String),
    Config(String),
    TooManyToolCalls { index: u32, max: u32 },
    Cap { what: &'static str, limit: usize },
    Cancelled,
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "io: {e}"),
            Error::Json(e) => write!(f, "json: {e}"),
            Error::Http { status, body } => {
                write!(f, "http {status}: {body}")?;
                if matches!(status, 401 | 403) {
                    write!(
                        f,
                        " (authentication failed: check the API key for the active profile; run `clarkode doctor`)"
                    )?;
                }
                Ok(())
            }
            Error::Api(m) => write!(f, "api: {m}"),
            Error::Protocol(m) => write!(f, "protocol: {m}"),
            Error::Session(m) => write!(f, "session: {m}"),
            Error::Tool(m) => write!(f, "tool: {m}"),
            Error::Config(m) => write!(f, "config: {m}"),
            Error::TooManyToolCalls { index, max } => {
                write!(f, "too many tool calls: index {index} >= max {max}")
            }
            Error::Cap { what, limit } => write!(f, "{what} exceeds {limit} bytes"),
            Error::Cancelled => write!(f, "cancelled"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::Json(e)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
    Tool,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "user" => Some(Role::User),
            "assistant" => Some(Role::Assistant),
            "tool" => Some(Role::Tool),
            _ => None,
        }
    }
}

/// Reference to an image on disk. Bytes are streamed, never stored.
#[derive(Clone, Debug)]
pub struct ImageRef {
    pub path: PathBuf,
    pub size: u64,
    pub mime: Box<str>,
}

/// One message of the canonical transcript.
///
/// `wire` holds the message's JSON fields (without the enclosing braces and
/// without the role). `reasoning` holds the exact `"reasoning_content":...`
/// field for assistant messages, kept only while the tool sub-turn is open.
#[derive(Debug)]
pub struct StoredMessage {
    pub seq: u32,
    pub role: Role,
    pub wire: Box<[u8]>,
    pub reasoning: Option<Box<[u8]>>,
    pub image: Option<ImageRef>,
}

impl StoredMessage {
    pub fn simple(seq: u32, role: Role, wire: Box<[u8]>) -> Self {
        StoredMessage {
            seq,
            role,
            wire,
            reasoning: None,
            image: None,
        }
    }
}

/// Assistant message split so the reasoning field can be dropped on its own.
#[derive(Debug)]
pub struct AssistantWire {
    pub reasoning_json: Option<Box<[u8]>>,
    pub body_json: Box<[u8]>,
}

#[derive(Clone, Debug)]
pub struct ToolCall {
    pub id: Box<str>,
    pub name: Box<str>,
    /// Raw JSON text exactly as the model produced it: never re-serialized.
    pub arguments: Box<[u8]>,
}

#[derive(Clone, Debug)]
pub enum ToolOutput {
    Inline(Box<str>),
    Stored { preview: Box<str> },
}

impl ToolOutput {
    pub fn text(&self) -> &str {
        match self {
            ToolOutput::Inline(s) => s,
            ToolOutput::Stored { preview } => preview,
        }
    }
}

/// Live session counters for the footer and /status. Pure data.
#[derive(Clone, Copy, Debug, Default)]
pub struct Metrics {
    pub context_tokens: u32,
    pub speed_tps: f64,
    pub in_tokens: u64,
    pub out_tokens: u64,
    pub cache_hit: u64,
    pub cache_miss: u64,
    pub cost_usd: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub reasoning_tokens: u32,
    pub cache_hit: u32,
    pub cache_miss: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Retry {
    Never,
    After(Duration),
}

pub const BACKOFF_S: [u64; 6] = [1, 2, 4, 8, 16, 30];
pub const MAX_ATTEMPTS: u8 = 5;
/// Retry-After is honored but never longer than this.
pub const MAX_RETRY_AFTER_S: u64 = 60;

/// Pure retry policy. `status == None` means a connection reset before any
/// response. Retries only before the first content delta.
pub fn retry_decision(
    status: Option<u16>,
    retry_after_s: Option<u64>,
    before_first_delta: bool,
    attempt: u8,
) -> Retry {
    if !before_first_delta || attempt >= MAX_ATTEMPTS {
        return Retry::Never;
    }
    let retryable = match status {
        None => true,
        Some(408 | 429) => true,
        Some(s) if (500..=599).contains(&s) => true,
        Some(_) => false,
    };
    if !retryable {
        return Retry::Never;
    }
    if let Some(s) = retry_after_s {
        return Retry::After(Duration::from_secs(s.min(MAX_RETRY_AFTER_S)));
    }
    Retry::After(Duration::from_secs(
        BACKOFF_S[(attempt as usize) % BACKOFF_S.len()],
    ))
}

/// Sequence of the last user message: the only safe compaction boundary.
/// Tool calls and their results always live inside one user turn.
pub fn turn_boundary(messages: &[StoredMessage]) -> Option<u32> {
    messages
        .iter()
        .rposition(|m| m.role == Role::User)
        .map(|i| messages[i].seq)
}

/// Escape `s` as a JSON string (with quotes) into `out`.
pub fn json_escape_into(s: &str, out: &mut Vec<u8>) {
    out.push(b'"');
    for &b in s.as_bytes() {
        match b {
            b'"' => out.extend_from_slice(b"\\\""),
            b'\\' => out.extend_from_slice(b"\\\\"),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'\t' => out.extend_from_slice(b"\\t"),
            0x08 => out.extend_from_slice(b"\\b"),
            0x0c => out.extend_from_slice(b"\\f"),
            b if b < 0x20 => {
                const HEX: &[u8; 16] = b"0123456789abcdef";
                out.extend_from_slice(b"\\u00");
                out.push(HEX[(b >> 4) as usize]);
                out.push(HEX[(b & 0xf) as usize]);
            }
            b => out.push(b),
        }
    }
    out.push(b'"');
}

/// Deterministic xorshift for fuzz-style tests in any module.
#[cfg(test)]
pub fn test_rand(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_roundtrips_through_serde() {
        let cases = [
            "",
            "hola",
            "a\"b\\c",
            "line\nbreak\tand\r",
            "\u{0}\u{1}\u{1f}",
            "ñ€😀",
        ];
        for case in cases {
            let mut buf = Vec::new();
            json_escape_into(case, &mut buf);
            let back: String = serde_json::from_slice(&buf).expect("valid json string");
            assert_eq!(back, case, "escaped {buf:?}");
        }
    }
    #[test]
    fn turn_boundary_never_splits_tool_pairs() {
        let m = |seq, role| StoredMessage::simple(seq, role, Box::from(&b""[..]));
        // turn 1 complete, then the current turn: user -> assistant(tool) -> tool
        let msgs = vec![
            m(1, Role::User),
            m(2, Role::Assistant),
            m(3, Role::Tool),
            m(4, Role::User),
            m(5, Role::Assistant),
            m(6, Role::Tool),
        ];
        let keep = turn_boundary(&msgs).unwrap();
        assert_eq!(keep, 4);
        let tail: Vec<_> = msgs.iter().filter(|x| x.seq >= keep).collect();
        assert_eq!(tail[0].role, Role::User, "suffix starts at a user message");
        let calls = tail.iter().filter(|x| x.role == Role::Assistant).count();
        let results = tail.iter().filter(|x| x.role == Role::Tool).count();
        assert_eq!(calls, results, "no orphan tool call or result");
        assert_eq!(turn_boundary(&[]), None);
    }

    #[test]
    fn retry_policy() {
        use Retry::*;
        let d = |n| After(Duration::from_secs(n));
        assert_eq!(retry_decision(Some(429), None, true, 0), d(1));
        assert_eq!(retry_decision(Some(429), Some(7), true, 3), d(7));
        assert_eq!(retry_decision(Some(500), None, true, 2), d(4));
        assert_eq!(retry_decision(None, None, true, 0), d(1));
        assert_eq!(retry_decision(Some(400), None, true, 0), Never);
        assert_eq!(retry_decision(Some(429), None, false, 0), Never);
        assert_eq!(retry_decision(Some(429), None, true, MAX_ATTEMPTS), Never);
        assert_eq!(retry_decision(Some(429), Some(u64::MAX), true, 0), d(60));
    }

    #[test]
    fn http_auth_errors_point_at_doctor() {
        let hint = |status| {
            Error::Http {
                status,
                body: "denied".into(),
            }
            .to_string()
        };
        assert!(hint(401).contains("clarkode doctor"));
        assert!(hint(403).contains("clarkode doctor"));
        assert!(!hint(404).contains("clarkode doctor"));
    }
}
