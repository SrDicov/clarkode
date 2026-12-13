//! DeepSeek wire format (OpenAI-compatible chat completions) and SSE parsing.

use std::borrow::Cow;
use std::io::{self, Read, Write};
use std::str;

use serde::Deserialize;

use crate::core::{
    AssistantWire, Error, ImageRef, MAX_SSE_EVENT, MAX_SSE_LINE, MAX_TOOLS, MAX_TURN_BUF, Result,
    StoredMessage, ToolCall, Usage, json_escape_into,
};

pub const DEFAULT_BASE_URL: &str = "https://api.deepseek.com";
pub const MODEL_FLASH: &str = "deepseek-flash";
pub const MODEL_PRO: &str = "deepseek-v4-pro";
pub const CHAT_PATH: &str = "/v1/chat/completions";
/// Read buffer for the SSE stream and initial capacity for base64 output.
const SSE_BUF: usize = 8192;
const B64_BUF: usize = 8192;

pub fn validate_model(model: &str) -> Result<()> {
    match model {
        MODEL_FLASH | MODEL_PRO => Ok(()),
        "deepseek-chat" | "deepseek-reasoner" => Err(Error::Config(format!(
            "legacy model {model} was retired on 2026-07-24; use {MODEL_FLASH} or {MODEL_PRO}"
        ))),
        other => Err(Error::Config(format!(
            "unknown model {other}; use {MODEL_FLASH} or {MODEL_PRO}"
        ))),
    }
}

/// Only the pro model is known to reject images; other providers are
/// assumed to support them (a wrong assumption fails loudly at the API).
pub fn supports_vision(model: &str) -> bool {
    model != MODEL_PRO
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effort {
    None,
    Low,
    High,
    Max,
}

impl Effort {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "none" => Some(Effort::None),
            "low" => Some(Effort::Low),
            "high" => Some(Effort::High),
            "max" => Some(Effort::Max),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Effort::None => "none",
            Effort::Low => "low",
            Effort::High => "high",
            Effort::Max => "max",
        }
    }

    /// Ctrl-T: default -> low -> high -> max -> default.
    pub fn cycle(self) -> Self {
        match self {
            Effort::None => Effort::Low,
            Effort::Low => Effort::High,
            Effort::High => Effort::Max,
            Effort::Max => Effort::None,
        }
    }
}

// ---------------------------------------------------------------------------
// Pricing: USD per 1M tokens, from api-docs.deepseek.com/quick_start/pricing

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Price {
    pub hit: f64,
    pub miss: f64,
    pub out: f64,
}

const FLASH_OFFPEAK: Price = Price {
    hit: 0.003,
    miss: 0.15,
    out: 0.6,
};
const FLASH_PEAK: Price = Price {
    hit: 0.006,
    miss: 0.3,
    out: 1.2,
};
const PRO_OFFPEAK: Price = Price {
    hit: 0.022,
    miss: 0.66,
    out: 1.98,
};
const PRO_PEAK: Price = Price {
    hit: 0.044,
    miss: 1.32,
    out: 3.96,
};

pub fn price_per_million(model: &str, peak: bool) -> Option<Price> {
    match (model, peak) {
        (MODEL_FLASH, false) => Some(FLASH_OFFPEAK),
        (MODEL_FLASH, true) => Some(FLASH_PEAK),
        (MODEL_PRO, false) => Some(PRO_OFFPEAK),
        (MODEL_PRO, true) => Some(PRO_PEAK),
        _ => None,
    }
}

/// Peak: 01:00-04:00 and 06:00-10:00 UTC, Monday to Friday.
/// ponytail: Chinese public holidays are not modelled, so a holiday hour is
/// billed as peak (an overestimate, never an undercount).
pub fn is_peak_utc(secs_since_epoch: u64) -> bool {
    let days = secs_since_epoch / 86_400;
    let hour = (secs_since_epoch % 86_400) / 3_600;
    let weekday = (days + 4) % 7; // 0 = Sunday; 1970-01-01 was a Thursday
    (1..=5).contains(&weekday) && matches!(hour, 1..=3 | 6..=9)
}

/// Cost of one request in USD. Without cache fields the whole input is a miss.
pub fn cost_usd(model: &str, peak: bool, u: &Usage) -> f64 {
    let Some(p) = price_per_million(model, peak) else {
        return 0.0;
    };
    let miss = if u.cache_hit + u.cache_miss > 0 {
        u.cache_miss
    } else {
        u.prompt_tokens
    };
    (u.cache_hit as f64 * p.hit + miss as f64 * p.miss + u.completion_tokens as f64 * p.out) / 1e6
}

// ---------------------------------------------------------------------------
// SSE

pub struct SseReader<R> {
    r: R,
    buf: [u8; SSE_BUF],
    pos: usize,
    cap: usize,
    line: Vec<u8>,
    data: Vec<u8>,
    event: Vec<u8>,
    skip_lf: bool,
    eof: bool,
    /// Cancellation source; a function pointer so tests can inject one
    /// without touching the process-wide signal state.
    cancel: fn() -> bool,
}

pub struct SseEvent<'a> {
    pub data: &'a [u8],
}

impl std::fmt::Debug for SseEvent<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SseEvent")
            .field("data", &String::from_utf8_lossy(self.data))
            .finish()
    }
}

impl<R: Read> SseReader<R> {
    pub fn new(r: R) -> Self {
        SseReader {
            r,
            buf: [0; SSE_BUF],
            pos: 0,
            cap: 0,
            line: Vec::new(),
            data: Vec::new(),
            event: Vec::new(),
            skip_lf: false,
            eof: false,
            cancel: crate::transport::cancelled,
        }
    }

    #[cfg(test)]
    fn with_cancel(mut self, cancel: fn() -> bool) -> Self {
        self.cancel = cancel;
        self
    }

    fn byte(&mut self) -> Result<Option<u8>> {
        if self.pos == self.cap {
            if self.eof {
                return Ok(None);
            }
            loop {
                match self.r.read(&mut self.buf) {
                    Ok(0) => {
                        self.eof = true;
                        return Ok(None);
                    }
                    Ok(n) => {
                        self.pos = 0;
                        self.cap = n;
                        break;
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                        if (self.cancel)() {
                            return Err(Error::Cancelled);
                        }
                        continue;
                    }
                    Err(e) => return Err(e.into()),
                }
            }
        }
        let b = self.buf[self.pos];
        self.pos += 1;
        Ok(Some(b))
    }

    fn end_line(&mut self) -> Result<bool> {
        let mut line = std::mem::take(&mut self.line);
        // A UTF-8 BOM before the first field would hide `data:`.
        if line.starts_with(&[0xEF, 0xBB, 0xBF]) {
            line.drain(..3);
        }
        let dispatched = if line.is_empty() {
            !self.data.is_empty() || !self.event.is_empty()
        } else if line[0] == b':' {
            false
        } else {
            let (field, mut value) = match line.iter().position(|&b| b == b':') {
                Some(i) => (&line[..i], &line[i + 1..]),
                None => (&line[..], &line[line.len()..]),
            };
            if value.first() == Some(&b' ') {
                value = &value[1..];
            }
            if field == b"data" {
                self.data.extend_from_slice(value);
                self.data.push(b'\n');
                if self.data.len() > MAX_SSE_EVENT {
                    self.line = line;
                    self.line.clear();
                    return Err(Error::Cap {
                        what: "sse event",
                        limit: MAX_SSE_EVENT,
                    });
                }
            } else if field == b"event" {
                self.event.extend_from_slice(value);
                if self.event.len() > MAX_SSE_EVENT {
                    return Err(Error::Cap {
                        what: "sse event",
                        limit: MAX_SSE_EVENT,
                    });
                }
            }
            false
        };
        self.line = line;
        self.line.clear();
        Ok(dispatched)
    }

    fn dispatch(&mut self) -> Result<SseEvent<'_>> {
        if self.data.last() == Some(&b'\n') {
            self.data.pop();
        }
        if str::from_utf8(&self.data).is_err() {
            return Err(Error::Protocol("sse event is not valid UTF-8".into()));
        }
        Ok(SseEvent { data: &self.data })
    }

    /// Next complete event. The returned slice borrows `self` until the next call.
    pub fn next_event(&mut self) -> Result<Option<SseEvent<'_>>> {
        self.data.clear();
        self.event.clear();
        loop {
            let Some(b) = self.byte()? else {
                return Ok(None);
            };
            if self.skip_lf {
                self.skip_lf = false;
                if b == b'\n' {
                    continue;
                }
            }
            match b {
                b'\r' => {
                    self.skip_lf = true;
                    if self.end_line()? {
                        return Ok(Some(self.dispatch()?));
                    }
                }
                b'\n' => {
                    if self.end_line()? {
                        return Ok(Some(self.dispatch()?));
                    }
                }
                _ => {
                    self.line.push(b);
                    if self.line.len() > MAX_SSE_LINE {
                        return Err(Error::Cap {
                            what: "sse line",
                            limit: MAX_SSE_LINE,
                        });
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Streaming chunk parsing

#[derive(Deserialize)]
struct WireEnvelope<'a> {
    #[serde(default, borrow)]
    choices: Vec<WireChoice<'a>>,
    #[serde(default)]
    usage: Option<WireUsage>,
    #[serde(default)]
    error: Option<WireError<'a>>,
}

#[derive(Deserialize)]
struct WireError<'a> {
    #[serde(default)]
    message: Option<Cow<'a, str>>,
    #[serde(default, rename = "type")]
    kind: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct WireChoice<'a> {
    #[serde(default)]
    delta: WireDelta<'a>,
    #[serde(default)]
    finish_reason: Option<Cow<'a, str>>,
}

#[derive(Deserialize, Default)]
struct WireDelta<'a> {
    #[serde(default)]
    reasoning_content: Option<Cow<'a, str>>,
    #[serde(default)]
    content: Option<Cow<'a, str>>,
    #[serde(default)]
    tool_calls: Option<Vec<WireToolCall<'a>>>,
}

#[derive(Deserialize)]
struct WireToolCall<'a> {
    #[serde(default)]
    index: u32,
    #[serde(default)]
    id: Option<Cow<'a, str>>,
    #[serde(default)]
    function: Option<WireFunction<'a>>,
}

#[derive(Deserialize)]
struct WireFunction<'a> {
    #[serde(default)]
    name: Option<Cow<'a, str>>,
    #[serde(default)]
    arguments: Option<Cow<'a, str>>,
}

#[derive(Deserialize, Default)]
struct WireUsage {
    #[serde(default)]
    prompt_tokens: u32,
    #[serde(default)]
    completion_tokens: u32,
    #[serde(default)]
    prompt_cache_hit_tokens: u32,
    #[serde(default)]
    prompt_cache_miss_tokens: u32,
    #[serde(default)]
    completion_tokens_details: Option<CompletionDetails>,
    #[serde(default)]
    prompt_tokens_details: Option<PromptDetails>,
}

#[derive(Deserialize, Default)]
struct CompletionDetails {
    #[serde(default)]
    reasoning_tokens: u32,
}

/// OpenAI-style cache report: providers other than DeepSeek put the hit here.
#[derive(Deserialize, Default)]
struct PromptDetails {
    #[serde(default)]
    cached_tokens: u32,
}

impl From<WireUsage> for Usage {
    fn from(u: WireUsage) -> Self {
        let hit = u.prompt_cache_hit_tokens.max(
            u.prompt_tokens_details
                .map(|d| d.cached_tokens)
                .unwrap_or(0),
        );
        Usage {
            prompt_tokens: u.prompt_tokens,
            completion_tokens: u.completion_tokens,
            reasoning_tokens: u
                .completion_tokens_details
                .map(|d| d.reasoning_tokens)
                .unwrap_or(0),
            cache_hit: hit,
            cache_miss: if u.prompt_cache_miss_tokens > 0 {
                u.prompt_cache_miss_tokens
            } else if hit > 0 {
                u.prompt_tokens.saturating_sub(hit)
            } else {
                0
            },
        }
    }
}

#[derive(Default)]
struct ToolCallAcc {
    id: Option<Box<str>>,
    name: Option<Box<str>>,
    args: Vec<u8>,
}

/// Accumulates one assistant turn from SSE events. The three streams
/// (reasoning, content, tool calls) are independent: event order is not a contract.
#[derive(Default)]
pub struct TurnAccumulator {
    pub reasoning: Vec<u8>,
    pub content: Vec<u8>,
    calls: Vec<ToolCallAcc>,
    pub usage: Usage,
    pub finish: Option<Box<str>>,
    pub done: bool,
}

fn cap(what: &'static str, v: &[u8]) -> Result<()> {
    if v.len() > MAX_TURN_BUF {
        return Err(Error::Cap {
            what,
            limit: MAX_TURN_BUF,
        });
    }
    Ok(())
}

impl TurnAccumulator {
    pub fn on_event(&mut self, data: &[u8]) -> Result<()> {
        if data == b"[DONE]" {
            self.done = true;
            return Ok(());
        }
        let env: WireEnvelope = serde_json::from_slice(data)?;
        if let Some(e) = env.error {
            let msg = e.message.unwrap_or(Cow::Borrowed("provider error"));
            let kind = e.kind.map(|k| format!(" ({k})")).unwrap_or_default();
            return Err(Error::Api(format!("{msg}{kind}")));
        }
        for choice in env.choices {
            if let Some(r) = choice.delta.reasoning_content {
                self.reasoning.extend_from_slice(r.as_bytes());
                cap("reasoning", &self.reasoning)?;
            }
            if let Some(c) = choice.delta.content {
                self.content.extend_from_slice(c.as_bytes());
                cap("content", &self.content)?;
            }
            if let Some(calls) = choice.delta.tool_calls {
                for tc in calls {
                    if tc.index >= MAX_TOOLS {
                        return Err(Error::TooManyToolCalls {
                            index: tc.index,
                            max: MAX_TOOLS,
                        });
                    }
                    let idx = tc.index as usize;
                    if idx >= self.calls.len() {
                        self.calls.resize_with(idx + 1, ToolCallAcc::default);
                    }
                    let acc = &mut self.calls[idx];
                    if let Some(id) = tc.id.as_deref().filter(|id| !id.is_empty()) {
                        match &acc.id {
                            Some(prev) if **prev != *id => {
                                return Err(Error::Protocol(format!(
                                    "tool call {idx} id changed: {prev} -> {id}"
                                )));
                            }
                            Some(_) => {}
                            None => acc.id = Some(id.into()),
                        }
                    }
                    if let Some(f) = tc.function {
                        if let Some(name) = f.name.as_deref().filter(|name| !name.is_empty()) {
                            match &acc.name {
                                Some(prev) if **prev != *name => {
                                    return Err(Error::Protocol(format!(
                                        "tool call {idx} name changed: {prev} -> {name}"
                                    )));
                                }
                                Some(_) => {}
                                None => acc.name = Some(name.into()),
                            }
                        }
                        if let Some(args) = f.arguments {
                            acc.args.extend_from_slice(args.as_bytes());
                            cap("tool arguments", &acc.args)?;
                        }
                    }
                }
            }
            if let Some(f) = choice.finish_reason {
                self.finish = Some(f.as_ref().into());
            }
        }
        if let Some(u) = env.usage {
            self.usage = u.into();
        }
        Ok(())
    }

    /// Close the turn: build the immutable wire fragments and the calls to run.
    pub fn finish(self) -> Result<(AssistantWire, Vec<ToolCall>, Usage)> {
        if !self.done && self.finish.is_none() {
            return Err(Error::Protocol(
                "stream ended before finish_reason or [DONE]".into(),
            ));
        }
        let mut body = Vec::new();
        body.extend_from_slice(b"\"content\":");
        json_escape_into(
            str::from_utf8(&self.content)
                .map_err(|_| Error::Protocol("content is not UTF-8".into()))?,
            &mut body,
        );

        let mut calls = Vec::new();
        for acc in self.calls {
            let Some(id) = acc.id else {
                if acc.name.is_none() && acc.args.is_empty() {
                    continue;
                }
                return Err(Error::Protocol("tool call without id".into()));
            };
            let name = acc
                .name
                .ok_or_else(|| Error::Protocol(format!("tool call {id} without name")))?;
            calls.push(ToolCall {
                id,
                name,
                arguments: acc.args.into_boxed_slice(),
            });
        }
        if !calls.is_empty() {
            body.extend_from_slice(b",\"tool_calls\":[");
            for (i, c) in calls.iter().enumerate() {
                if i > 0 {
                    body.push(b',');
                }
                body.extend_from_slice(b"{\"id\":");
                json_escape_into(&c.id, &mut body);
                body.extend_from_slice(b",\"type\":\"function\",\"function\":{\"name\":");
                json_escape_into(&c.name, &mut body);
                body.extend_from_slice(b",\"arguments\":");
                json_escape_into(
                    str::from_utf8(&c.arguments)
                        .map_err(|_| Error::Protocol("arguments are not UTF-8".into()))?,
                    &mut body,
                );
                body.extend_from_slice(b"}}");
            }
            body.push(b']');
        }

        let reasoning_json = if self.reasoning.is_empty() {
            None
        } else {
            let mut v = Vec::new();
            v.extend_from_slice(b"\"reasoning_content\":");
            json_escape_into(
                str::from_utf8(&self.reasoning)
                    .map_err(|_| Error::Protocol("reasoning is not UTF-8".into()))?,
                &mut v,
            );
            Some(v.into_boxed_slice())
        };

        Ok((
            AssistantWire {
                reasoning_json,
                body_json: body.into_boxed_slice(),
            },
            calls,
            self.usage,
        ))
    }
}

// ---------------------------------------------------------------------------
// Base64 streaming

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64_len(n: u64) -> u64 {
    4 * n.div_ceil(3)
}

pub fn base64_encode_into(input: &[u8], out: &mut Vec<u8>) {
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        out.push(B64[(b[0] >> 2) as usize]);
        out.push(B64[(((b[0] & 0x03) << 4) | (b[1] >> 4)) as usize]);
        out.push(if chunk.len() > 1 {
            B64[(((b[1] & 0x0f) << 2) | (b[2] >> 6)) as usize]
        } else {
            b'='
        });
        out.push(if chunk.len() > 2 {
            B64[(b[2] & 0x3f) as usize]
        } else {
            b'='
        });
    }
}

/// 6 KiB reads -> 8 KiB writes, constant memory.
pub fn write_image_data<W: Write>(w: &mut W, img: &ImageRef) -> Result<()> {
    const CHUNK: usize = 6 * 1024; // multiple of 3: no padding mid-stream
    let mut f = std::fs::File::open(&img.path)?;
    let mut buf = [0u8; CHUNK];
    let mut enc = Vec::with_capacity(B64_BUF);
    let mut total = 0u64;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        enc.clear();
        base64_encode_into(&buf[..n], &mut enc);
        w.write_all(&enc)?;
    }
    if total != img.size {
        return Err(Error::Tool(format!(
            "image {} changed size while streaming: {} != {}",
            img.path.display(),
            total,
            img.size
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Request building: exact lengths, zero-copy body

const B_MODEL: &[u8] = br#"{"model":""#;
const B_MESSAGES: &[u8] = br#"","messages":["#;
const B_TOOLS: &[u8] = br#"],"tools":"#;
const B_AFTER_TOOLS: &[u8] =
    br#","stream":true,"stream_options":{"include_usage":true},"reasoning_effort":""#;
const B_AFTER_TOOLS_NO_EFFORT: &[u8] = br#","stream":true,"stream_options":{"include_usage":true}"#;
const B_END: &[u8] = br#""}"#;
const B_END_NO_EFFORT: &[u8] = br#"}"#;

const MSG_OPEN: &[u8] = br#"{"role":""#;
const IMG_PREFIX: &[u8] = br#"{"role":"user","content":["#;
const IMG_MID: &[u8] = br#",{"type":"image_url","image_url":{"url":"data:"#;
const IMG_AFTER_MIME: &[u8] = br#";base64,"#;
const IMG_SUFFIX: &[u8] = br#""}}]}"#;

fn message_len(m: &StoredMessage) -> u64 {
    if let Some(img) = &m.image {
        (IMG_PREFIX.len()
            + m.wire.len()
            + IMG_MID.len()
            + img.mime.len()
            + IMG_AFTER_MIME.len()
            + base64_len(img.size) as usize
            + IMG_SUFFIX.len()) as u64
    } else {
        let mut n = (MSG_OPEN.len() + m.role.as_str().len() + 1 + 1) as u64;
        if let Some(r) = &m.reasoning {
            n += 1 + r.len() as u64;
        }
        if !m.wire.is_empty() {
            n += 1 + m.wire.len() as u64;
        }
        n
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn request_len(
    system_json: &[u8],
    messages: &[StoredMessage],
    tools_json: &[u8],
    model: &str,
    effort: Effort,
) -> u64 {
    request_len_opt(system_json, messages, tools_json, model, Some(effort))
}

/// Like `request_len`, but `None` omits `reasoning_effort` entirely (some
/// OpenAI-compatible providers reject unknown fields / the value "none").
pub fn request_len_opt(
    system_json: &[u8],
    messages: &[StoredMessage],
    tools_json: &[u8],
    model: &str,
    effort: Option<Effort>,
) -> u64 {
    let tail_len = match effort {
        Some(_) => B_AFTER_TOOLS.len() as u64,
        None => B_AFTER_TOOLS_NO_EFFORT.len() as u64,
    };
    let end_len = match effort {
        Some(_) => B_END.len() as u64,
        None => B_END_NO_EFFORT.len() as u64,
    };
    B_MODEL.len() as u64
        + model.len() as u64
        + B_MESSAGES.len() as u64
        + system_json.len() as u64
        + messages.iter().map(|m| 1 + message_len(m)).sum::<u64>()
        + B_TOOLS.len() as u64
        + tools_json.len() as u64
        + tail_len
        + effort.map(|e| e.as_str().len() as u64).unwrap_or(0)
        + end_len
}

fn write_message<W: Write>(w: &mut W, m: &StoredMessage) -> io::Result<()> {
    if let Some(img) = &m.image {
        w.write_all(IMG_PREFIX)?;
        w.write_all(&m.wire)?;
        w.write_all(IMG_MID)?;
        w.write_all(img.mime.as_bytes())?;
        w.write_all(IMG_AFTER_MIME)?;
        write_image_data(w, img).map_err(io::Error::other)?;
        w.write_all(IMG_SUFFIX)?;
    } else {
        w.write_all(MSG_OPEN)?;
        w.write_all(m.role.as_str().as_bytes())?;
        w.write_all(b"\"")?;
        if let Some(r) = &m.reasoning {
            w.write_all(b",")?;
            w.write_all(r)?;
        }
        if !m.wire.is_empty() {
            w.write_all(b",")?;
            w.write_all(&m.wire)?;
        }
        w.write_all(b"}")?;
    }
    Ok(())
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn write_request<W: Write>(
    w: &mut W,
    system_json: &[u8],
    messages: &[StoredMessage],
    tools_json: &[u8],
    model: &str,
    effort: Effort,
) -> Result<()> {
    write_request_opt(w, system_json, messages, tools_json, model, Some(effort))
}

/// Like `write_request`, but `None` omits `reasoning_effort`.
pub fn write_request_opt<W: Write>(
    w: &mut W,
    system_json: &[u8],
    messages: &[StoredMessage],
    tools_json: &[u8],
    model: &str,
    effort: Option<Effort>,
) -> Result<()> {
    w.write_all(B_MODEL)?;
    w.write_all(model.as_bytes())?;
    w.write_all(B_MESSAGES)?;
    w.write_all(system_json)?;
    for m in messages {
        w.write_all(b",")?;
        write_message(w, m)?;
    }
    w.write_all(B_TOOLS)?;
    w.write_all(tools_json)?;
    match effort {
        Some(e) => {
            w.write_all(B_AFTER_TOOLS)?;
            w.write_all(e.as_str().as_bytes())?;
            w.write_all(B_END)?;
        }
        None => {
            w.write_all(B_AFTER_TOOLS_NO_EFFORT)?;
            w.write_all(B_END_NO_EFFORT)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::Role;

    struct OneByte<'a>(&'a [u8]);
    impl Read for OneByte<'_> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            if self.0.is_empty() || out.is_empty() {
                return Ok(0);
            }
            out[0] = self.0[0];
            self.0 = &self.0[1..];
            Ok(1)
        }
    }

    fn events(input: &[u8]) -> Vec<String> {
        let mut r = SseReader::new(io::Cursor::new(input));
        let mut out = Vec::new();
        while let Some(ev) = r.next_event().unwrap() {
            out.push(String::from_utf8(ev.data.to_vec()).unwrap());
        }
        out
    }

    /// The layers below DeepSeek semantics (HTTP transport, generic SSE framing,
    /// session log) compose for any wire: a second provider only needs its own
    /// request writer and accumulator.
    #[test]
    fn wire_seam_composes_without_deepseek_semantics() {
        use crate::core::{Role, StoredMessage};
        use crate::session::Session;
        use crate::transport::{Body, read_head, write_head};
        use std::io::{BufReader, Write as _};
        use std::net::{TcpListener, TcpStream};

        const OTHER_SSE: &str = "event: ping\ndata: {\"otro\":\"wire\"}\n\ndata: segundo\n\n";
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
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
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{OTHER_SSE}",
                OTHER_SSE.len()
            )
            .unwrap();
            sock.flush().unwrap();
            req
        });

        let mut sock = TcpStream::connect(addr).unwrap();
        write_head(
            &mut sock,
            "POST",
            "127.0.0.1",
            "/otro/proveedor",
            Some("Bearer k"),
            Some(0),
        )
        .unwrap();
        sock.flush().unwrap();
        let mut r = BufReader::new(sock);
        let head = read_head(&mut r).unwrap();
        assert_eq!(head.status, 200);

        let dir = std::env::temp_dir().join(format!("clarkode-seam-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut session = Session::open(&dir).unwrap();
        let mut events = Vec::new();
        {
            let mut body = Body::new(&mut r, &head);
            let mut sse = SseReader::new(&mut body);
            while let Some(ev) = sse.next_event().unwrap() {
                events.push(String::from_utf8(ev.data.to_vec()).unwrap());
                session
                    .append(StoredMessage::simple(
                        0,
                        Role::User,
                        ev.data.to_vec().into_boxed_slice(),
                    ))
                    .unwrap();
            }
        }
        let req = server.join().unwrap();
        assert_eq!(events, ["{\"otro\":\"wire\"}", "segundo"]);
        assert_eq!(session.messages.len(), 2, "session persists any wire");
        let text = String::from_utf8(req).unwrap();
        assert!(text.starts_with("POST /otro/proveedor "), "{text}");
        assert!(text.contains("Host: 127.0.0.1"), "{text}");
        assert!(
            text.contains(crate::transport::USER_AGENT),
            "UA carries the real version: {text}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn pricing_per_model_and_period() {
        // 2026-12-09T00:00:00Z is a Wednesday (verified fixture).
        let wed = 1_796_774_400u64;
        assert!(is_peak_utc(wed + 2 * 3_600), "02:00 UTC weekday is peak");
        assert!(is_peak_utc(wed + 9 * 3_600 + 3_599), "09:59 UTC is peak");
        assert!(!is_peak_utc(wed + 10 * 3_600), "10:00 UTC ends the peak");
        assert!(!is_peak_utc(wed + 30 * 60), "00:30 is off-peak");
        assert!(!is_peak_utc(wed + 5 * 3_600), "05:00 gap is off-peak");
        let sat = wed + 3 * 86_400;
        assert!(!is_peak_utc(sat + 2 * 3_600), "weekend is always off-peak");

        let flash_peak = price_per_million(MODEL_FLASH, true).unwrap();
        let flash_off = price_per_million(MODEL_FLASH, false).unwrap();
        let pro_peak = price_per_million(MODEL_PRO, true).unwrap();
        assert_eq!(flash_off.miss * 2.0, flash_peak.miss, "off-peak is half");
        assert!(pro_peak.miss > flash_peak.miss, "pro costs more");
        assert_eq!(price_per_million("nope", true), None);
    }

    #[test]
    fn cost_splits_cache_hit_miss_and_output() {
        let u = |hit, miss, out| Usage {
            prompt_tokens: hit + miss,
            completion_tokens: out,
            reasoning_tokens: 0,
            cache_hit: hit,
            cache_miss: miss,
        };
        let p = price_per_million(MODEL_FLASH, true).unwrap();
        let c = cost_usd(MODEL_FLASH, true, &u(1_000_000, 0, 0));
        assert!((c - p.hit).abs() < 1e-9, "hit price: {c}");
        let c = cost_usd(MODEL_FLASH, true, &u(0, 1_000_000, 0));
        assert!((c - p.miss).abs() < 1e-9, "miss price: {c}");
        let c = cost_usd(MODEL_FLASH, true, &u(0, 0, 1_000_000));
        assert!((c - p.out).abs() < 1e-9, "output price: {c}");
        // No cache fields: the whole prompt is billed as a miss.
        let plain = Usage {
            prompt_tokens: 1_000_000,
            ..Usage::default()
        };
        let c = cost_usd(MODEL_FLASH, true, &plain);
        assert!((c - p.miss).abs() < 1e-9, "uncached prompt: {c}");
        assert_eq!(cost_usd("nope", true, &plain), 0.0);
    }

    #[test]
    fn sse_basic_and_multidata() {
        assert_eq!(
            events(b"event: x\ndata: a\ndata: b\n\n"),
            vec!["a\nb".to_string()]
        );
    }

    #[test]
    fn sse_crlf_and_cr() {
        assert_eq!(events(b"data: a\r\n\r\n"), vec!["a".to_string()]);
        assert_eq!(events(b"data: a\r\r"), vec!["a".to_string()]);
    }

    #[test]
    fn fuzz_sse_never_panics() {
        let mut st = 0x2545_f491_4f6c_dd1d;
        for _ in 0..5000 {
            let len = (crate::core::test_rand(&mut st) % 4096) as usize;
            let input: Vec<u8> = (0..len)
                .map(|_| (crate::core::test_rand(&mut st) & 0xff) as u8)
                .collect();
            let mut r = SseReader::new(io::Cursor::new(input));
            while let Ok(Some(_)) = r.next_event() {}
        }
    }

    #[test]
    fn sse_event_field_is_capped() {
        let mut input = Vec::new();
        // The payload, not the raw stream, is what is capped.
        for _ in 0..(MAX_SSE_EVENT / 1020 + 2) {
            input.extend_from_slice(b"event: ");
            input.extend(std::iter::repeat_n(b'x', 1020));
            input.push(b'\n');
        }
        input.push(b'\n');
        let mut r = SseReader::new(io::Cursor::new(input));
        match r.next_event() {
            Err(Error::Cap {
                what: "sse event", ..
            }) => {}
            other => panic!("expected an event cap, got {other:?}"),
        }
    }

    #[test]
    fn sse_cancel_on_eintr_stops_reading() {
        struct EintrForever;
        impl Read for EintrForever {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::from(io::ErrorKind::Interrupted))
            }
        }
        // Cancelled: the EINTR becomes a clean Cancelled error, not a spin.
        let mut r = SseReader::new(EintrForever).with_cancel(|| true);
        match r.next_event() {
            Err(Error::Cancelled) => {}
            other => panic!("expected cancellation, got {other:?}"),
        }
        // Not cancelled: it keeps retrying; a reader that then yields data
        // proves the loop is still alive.
        struct EintrOnce(bool);
        impl Read for EintrOnce {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                if !self.0 {
                    self.0 = true;
                    return Err(io::Error::from(io::ErrorKind::Interrupted));
                }
                out[..5].copy_from_slice(b"data:");
                Ok(5)
            }
        }
        let mut r = SseReader::new(EintrOnce(false)).with_cancel(|| false);
        assert_eq!(r.byte().unwrap(), Some(b'd'));
    }

    #[test]
    fn sse_retries_on_eintr_then_reads() {
        struct EintrOnce(bool);
        impl Read for EintrOnce {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                if !self.0 {
                    self.0 = true;
                    return Err(io::Error::from(io::ErrorKind::Interrupted));
                }
                out[..5].copy_from_slice(b"data:");
                Ok(5)
            }
        }
        let mut r = SseReader::new(EintrOnce(false));
        // The retry consumed the interruption; the next bytes are still read.
        assert_eq!(r.byte().unwrap(), Some(b'd'));
    }

    #[test]
    fn sse_utf8_bom_is_stripped() {
        assert_eq!(events(b"\xef\xbb\xbfdata: x\n\n"), vec!["x".to_string()]);
    }

    #[test]
    fn sse_comments_ignored() {
        assert_eq!(events(b": keepalive\ndata: x\n\n"), vec!["x".to_string()]);
    }

    #[test]
    fn sse_utf8_split_across_reads() {
        // 0xC3 0xB1 is "ñ": split every byte into its own read call.
        let input = "data: ñ\n\n".as_bytes();
        let mut r = SseReader::new(OneByte(input));
        let ev = r.next_event().unwrap().unwrap();
        assert_eq!(ev.data, "ñ".as_bytes());
        assert!(r.next_event().unwrap().is_none());
    }

    #[test]
    fn sse_done_and_eof_discards_partial() {
        assert_eq!(events(b"data: [DONE]\n\n"), vec!["[DONE]".to_string()]);
        assert_eq!(events(b"data: partial"), Vec::<String>::new());
    }

    #[test]
    fn sse_line_cap() {
        let mut input = b"data: ".to_vec();
        input.extend(std::iter::repeat_n(b'x', MAX_SSE_LINE + 10));
        input.extend_from_slice(b"\n\n");
        let mut r = SseReader::new(io::Cursor::new(input));
        match r.next_event() {
            Err(Error::Cap {
                what: "sse line", ..
            }) => {}
            other => panic!("expected line cap, got {other:?}"),
        }
    }

    #[test]
    fn sse_event_cap() {
        let mut input = Vec::new();
        for _ in 0..(MAX_SSE_EVENT / 1024 + 2) {
            input.extend_from_slice(b"data: ");
            input.extend(std::iter::repeat_n(b'x', 1024));
            input.push(b'\n');
        }
        input.push(b'\n');
        let mut r = SseReader::new(io::Cursor::new(input));
        match r.next_event() {
            Err(Error::Cap {
                what: "sse event", ..
            }) => {}
            other => panic!("expected event cap, got {other:?}"),
        }
    }

    fn chunk(json: &str) -> Vec<u8> {
        json.as_bytes().to_vec()
    }

    #[test]
    fn accumulates_reasoning_content_tools_in_any_order() {
        let mut acc = TurnAccumulator::default();
        acc.on_event(&chunk(r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"bash","arguments":"{\"comm"}}]}}]}"#)).unwrap();
        acc.on_event(&chunk(
            r#"{"choices":[{"delta":{"reasoning_content":"think "}}]}"#,
        ))
        .unwrap();
        acc.on_event(&chunk(r#"{"choices":[{"delta":{"content":"hola"}}]}"#))
            .unwrap();
        acc.on_event(&chunk(r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"and\":\"ls\"}"}}]}}]}"#)).unwrap();
        acc.on_event(&chunk(r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":10,"completion_tokens":5,"prompt_cache_hit_tokens":7,"prompt_cache_miss_tokens":3}}"#)).unwrap();
        let (wire, calls, _) = acc.finish().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(&*calls[0].arguments, br#"{"command":"ls"}"#);
        assert_eq!(&*wire.body_json, br#""content":"hola","tool_calls":[{"id":"c1","type":"function","function":{"name":"bash","arguments":"{\"command\":\"ls\"}"}}]"#);
        assert_eq!(
            &*wire.reasoning_json.unwrap(),
            br#""reasoning_content":"think ""#
        );
    }

    #[test]
    fn openai_style_cached_tokens_are_counted() {
        let mut acc = TurnAccumulator::default();
        acc.on_event(&chunk(r#"{"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":100,"completion_tokens":5,"prompt_tokens_details":{"cached_tokens":80}}}"#)).unwrap();
        let (_, _, usage) = acc.finish().unwrap();
        assert_eq!(usage.cache_hit, 80, "cached_tokens fallback");
        // DeepSeek's own field wins when both are present.
        let mut acc = TurnAccumulator::default();
        acc.on_event(&chunk(r#"{"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":100,"completion_tokens":5,"prompt_cache_hit_tokens":90,"prompt_cache_miss_tokens":10,"prompt_tokens_details":{"cached_tokens":80}}}"#)).unwrap();
        let (_, _, usage) = acc.finish().unwrap();
        assert_eq!(usage.cache_hit, 90);
    }

    #[test]
    fn rejects_too_many_tool_calls_without_modulo() {
        let mut acc = TurnAccumulator::default();
        let json = format!(
            r#"{{"choices":[{{"delta":{{"tool_calls":[{{"index":{MAX_TOOLS},"id":"x","function":{{"name":"bash","arguments":""}}}}]}}}}]}}"#
        );
        match acc.on_event(json.as_bytes()) {
            Err(Error::TooManyToolCalls { index, max }) => {
                assert_eq!(index, MAX_TOOLS);
                assert_eq!(max, MAX_TOOLS);
            }
            other => panic!("expected TooManyToolCalls, got {other:?}"),
        }
    }

    #[test]
    fn invalid_tool_args_are_preserved_raw() {
        let mut acc = TurnAccumulator::default();
        acc.on_event(&chunk(r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"bash","arguments":"{not json"}}]}}]}"#)).unwrap();
        acc.on_event(&chunk(
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
        ))
        .unwrap();
        let (_, calls, _) = acc.finish().unwrap();
        assert_eq!(&*calls[0].arguments, b"{not json");
    }

    #[test]
    fn truncated_stream_is_an_error() {
        let mut acc = TurnAccumulator::default();
        acc.on_event(&chunk(r#"{"choices":[{"delta":{"content":"corte"}}]}"#))
            .unwrap();
        match acc.finish() {
            Err(Error::Protocol(m)) => assert!(m.contains("finish_reason")),
            other => panic!("expected protocol error, got {other:?}"),
        }
    }

    #[test]
    fn provider_error_is_typed() {
        let mut acc = TurnAccumulator::default();
        match acc.on_event(br#"{"error":{"message":"rate limited","type":"rate_limit"}}"#) {
            Err(Error::Api(m)) => assert!(m.contains("rate limited")),
            other => panic!("expected api error, got {other:?}"),
        }
    }

    #[test]
    fn image_streaming_matches_whole_encode_at_edge_sizes() {
        for len in [0usize, 1, 2, 3, 6144, 6145] {
            let path =
                std::env::temp_dir().join(format!("clarkode-img-{len}-{}", std::process::id()));
            let bytes: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            std::fs::write(&path, &bytes).unwrap();
            let img = ImageRef {
                path: path.clone(),
                size: len as u64,
                mime: "image/png".into(),
            };
            let mut out = Vec::new();
            write_image_data(&mut out, &img).unwrap();
            let mut want = Vec::new();
            base64_encode_into(&bytes, &mut want);
            assert_eq!(out, want, "len {len}");
            assert_eq!(out.len() as u64, base64_len(len as u64));
            std::fs::remove_file(&path).ok();
        }
    }

    #[test]
    fn image_streaming_detects_size_change() {
        let path = std::env::temp_dir().join(format!("clarkode-img-chg-{}", std::process::id()));
        std::fs::write(&path, b"0123456789").unwrap();
        let img = ImageRef {
            path: path.clone(),
            size: 11,
            mime: "image/png".into(),
        };
        let mut out = Vec::new();
        match write_image_data(&mut out, &img) {
            Err(Error::Tool(m)) => assert!(m.contains("changed size"), "{m}"),
            other => panic!("expected size mismatch, got {other:?}"),
        }
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn base64_vectors() {
        let cases: &[(&[u8], &str)] = &[
            (b"", ""),
            (b"f", "Zg=="),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (b"foob", "Zm9vYg=="),
            (b"fooba", "Zm9vYmE="),
            (b"foobar", "Zm9vYmFy"),
        ];
        for (input, want) in cases {
            let mut out = Vec::new();
            base64_encode_into(input, &mut out);
            assert_eq!(std::str::from_utf8(&out).unwrap(), *want);
            assert_eq!(base64_len(input.len() as u64), want.len() as u64);
        }
    }

    fn sample_messages() -> Vec<StoredMessage> {
        vec![
            StoredMessage::simple(
                1,
                Role::User,
                br#""content":"hola""#.to_vec().into_boxed_slice(),
            ),
            StoredMessage {
                seq: 2,
                role: Role::Assistant,
                wire: br#""content":"ok","tool_calls":[]"#.to_vec().into_boxed_slice(),
                reasoning: Some(br#""reasoning_content":"pienso""#.to_vec().into_boxed_slice()),
                image: None,
            },
            StoredMessage::simple(
                3,
                Role::Tool,
                br#""tool_call_id":"c1","content":"salida""#
                    .to_vec()
                    .into_boxed_slice(),
            ),
        ]
    }

    #[test]
    fn request_len_matches_written_bytes() {
        let system = br#"{"role":"system","content":"eres un agente"}"#;
        let tools = br#"[{"type":"function","function":{"name":"bash"}}]"#;
        let msgs = sample_messages();
        let want = request_len(system, &msgs, tools, MODEL_FLASH, Effort::High);
        let mut out = Vec::new();
        write_request(&mut out, system, &msgs, tools, MODEL_FLASH, Effort::High).unwrap();
        assert_eq!(out.len() as u64, want);
        let v: serde_json::Value = serde_json::from_slice(&out).expect("request is valid JSON");
        assert_eq!(v["model"], MODEL_FLASH);
        assert_eq!(v["messages"].as_array().unwrap().len(), 4);
        assert_eq!(v["reasoning_effort"], "high");
        assert!(v.get("temperature").is_none());
    }

    #[test]
    fn request_len_opt_none_omits_reasoning_effort() {
        let system = br#"{"role":"system","content":"x"}"#;
        let msgs = sample_messages();
        let want = request_len_opt(system, &msgs, b"[]", MODEL_FLASH, None);
        let mut out = Vec::new();
        write_request_opt(&mut out, system, &msgs, b"[]", MODEL_FLASH, None).unwrap();
        assert_eq!(out.len() as u64, want);
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert!(v.get("reasoning_effort").is_none(), "{v}");
        assert_eq!(v["stream"], true);
    }

    #[test]
    fn request_len_matches_with_streamed_image() {
        let path = std::env::temp_dir().join(format!("clarkode-img-{}", std::process::id()));
        let bytes = vec![0xA5u8; 10_000];
        std::fs::write(&path, &bytes).unwrap();
        let img = ImageRef {
            path: path.clone(),
            size: bytes.len() as u64,
            mime: "image/png".into(),
        };
        let msgs = vec![StoredMessage {
            seq: 1,
            role: Role::User,
            wire: br#"{"type":"text","text":"mira"}"#.to_vec().into_boxed_slice(),
            reasoning: None,
            image: Some(img),
        }];
        let want = request_len(b"{}", &msgs, b"[]", MODEL_FLASH, Effort::None);
        let mut out = Vec::new();
        write_request(&mut out, b"{}", &msgs, b"[]", MODEL_FLASH, Effort::None).unwrap();
        assert_eq!(out.len() as u64, want);
        let expected_b64 = {
            let mut v = Vec::new();
            base64_encode_into(&bytes, &mut v);
            String::from_utf8(v).unwrap()
        };
        let s = String::from_utf8(out).unwrap();
        assert!(s.contains(&format!(";base64,{expected_b64}\"")));
        assert!(s.starts_with(r#"{"model":"deepseek-flash","messages":[{},{"role":"user","content":[{"type":"text","text":"mira"},{"type":"image_url""#));
        std::fs::remove_file(&path).ok();
    }

    /// 1M random streams through SseReader with random read splits.
    /// Run with: cargo test --release -- --ignored fuzz_sse_split_1m
    #[test]
    #[ignore = "1M iterations; run in release"]
    fn fuzz_sse_split_1m() {
        struct RandChunks<'a> {
            data: &'a [u8],
            pos: usize,
            st: &'a mut u64,
        }
        impl std::io::Read for RandChunks<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.pos >= self.data.len() {
                    return Ok(0);
                }
                let want = (crate::core::test_rand(self.st) % 17 + 1) as usize;
                let n = want.min(buf.len()).min(self.data.len() - self.pos);
                buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
                self.pos += n;
                Ok(n)
            }
        }
        let mut st = 0x5eed_1234_5678_9abc;
        for _ in 0..1_000_000 {
            let len = (crate::core::test_rand(&mut st) % 256) as usize;
            let data: Vec<u8> = (0..len)
                .map(|_| (crate::core::test_rand(&mut st) & 0xff) as u8)
                .collect();
            let mut r = SseReader::new(RandChunks {
                data: &data,
                pos: 0,
                st: &mut st,
            });
            while let Ok(Some(_)) = r.next_event() {}
        }
    }
}
