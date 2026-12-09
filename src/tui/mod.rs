//! Minimal full-screen TUI: alternate screen, raw mode, ANSI redraw.
//!
//! One thread. The agent runs inline and streams into the transcript through a
//! sink; Ctrl-C stays a real SIGINT (ISIG is kept on) so it cancels the running
//! request through the transport self-pipe.

use std::io::{self, Write};
use std::time::{Duration, Instant};

use crate::core::{Error, Result};
use crate::deepseek::Effort;
use crate::transport;
use crate::{Agent, AgentEvent};

mod input;
pub mod markdown;
pub mod media;
mod theme;

use input::{Key, Mouse, MouseButton, parse_key};
use theme::Style;

const MAX_DISPLAY_LINES: usize = 4000;
/// Prompts kept for Up/Down; older ones are dropped.
const MAX_HISTORY: usize = 1000;

const HELP: &str = "\n/help  /model <flash|pro>  /effort <none|low|high|max>  /status\n/plan [on|off|toggle]  /session [list|<nombre>|new <nombre>]  /rename <viejo> <nuevo>  /models  /img <ruta>\n/undo  /compact  /clear  /exit\natajos: Enter envía · Ctrl-C cancela · PgUp/PgDn scroll · ↑/↓ historial · Ctrl-U/W borra · Ctrl-D sale";
const SCROLL_STEP: usize = 5;
/// Bare Esc vs the start of a sequence: how long we wait for more bytes.
const ESC_WAIT: Duration = Duration::from_millis(20);
/// Minimum gap between streaming redraws.
const FRAME_INTERVAL: Duration = Duration::from_millis(16);
/// Longest escape sequence we buffer before giving up and treating it as Esc.
const MAX_KEY_SEQ: usize = 8;
/// If a paste stops arriving for this long, its end marker is lost: flush.
const PASTE_WATCHDOG: Duration = Duration::from_millis(100);
/// Cap for one pasted text.
const MAX_PASTE: usize = 1 << 20;
/// Composer grows from 1 to this many rows.
const MAX_COMPOSER_ROWS: usize = 6;

/// Every VT mode the TUI can enable, disabled in reverse order. Unsupported
/// modes are ignored by the terminal, so this is always safe to emit.
const TEARDOWN: &[u8] =
    b"\x1b[?1000l\x1b[?1006l\x1b[?2004l\x1b[<u\x1b[?2026l\x1b[?1049l\x1b[?25h\r\n";

/// Original termios, shared with the panic hook: with `panic = "abort"` the
/// `Drop` guard never runs, so the hook is the only chance to restore the tty.
static ORIG_TERMIOS: std::sync::Mutex<Option<libc::termios>> = std::sync::Mutex::new(None);
static RESIZED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Restore the tty from Drop or from the panic hook. It never touches stdio
/// locks: a panic can happen while stdout is locked, and the hook must not
/// deadlock. `try_lock` prefers no restore over a deadlock.
fn restore_terminal() {
    restore_terminal_fds(libc::STDOUT_FILENO, libc::STDIN_FILENO);
}

/// Testable core: restore `orig` termios on `tty_fd` and emit the escape
/// sequence on `out_fd`.
fn restore_terminal_fds(out_fd: libc::c_int, tty_fd: libc::c_int) {
    if let Ok(mut g) = ORIG_TERMIOS.try_lock()
        && let Some(orig) = g.take()
    {
        // SAFETY: `orig` came from tcgetattr on this tty.
        unsafe { libc::tcsetattr(tty_fd, libc::TCSANOW, &orig) };
    }
    // SAFETY: async-signal-safe write(2) of a static buffer; no allocation and
    // no Rust stdio lock, so it is safe inside a panic hook.
    unsafe {
        libc::write(
            out_fd,
            TEARDOWN.as_ptr() as *const libc::c_void,
            TEARDOWN.len(),
        );
    }
}

/// Current resident set size in KiB, read from procfs (0 if unavailable).
fn rss_kb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("VmRSS:"))
                .and_then(|v| v.split_whitespace().next())
                .and_then(|n| n.parse().ok())
        })
        .unwrap_or(0)
}

/// One transcript block: lines that fold as a unit and can be clicked.
#[derive(Debug)]
struct Block {
    lines: Vec<markdown::StyledLine>,
    /// Lines always visible when collapsed (0 = not collapsible).
    head: usize,
    collapsed: bool,
    /// Text the [copy] badge sends via OSC 52.
    copy: Option<String>,
}

impl Block {
    fn plain(line: markdown::StyledLine) -> Block {
        Block {
            lines: vec![line],
            head: 0,
            collapsed: false,
            copy: None,
        }
    }

    /// Lines of `lines` shown right now (an ellipsis row follows if fewer).
    fn shown(&self, details: bool) -> usize {
        if self.head == 0 || details || !self.collapsed {
            self.lines.len()
        } else {
            self.head.min(self.lines.len())
        }
    }
}

/// One row of the viewport, with where it came from so mouse clicks can map
/// screen coordinates back to a block.
#[derive(Clone, Debug, PartialEq)]
struct WindowRow {
    line: markdown::StyledLine,
    /// (block index, line index) when the row comes from the transcript.
    origin: Option<(usize, usize)>,
}

fn take_resized() -> bool {
    RESIZED.swap(false, std::sync::atomic::Ordering::SeqCst)
}

// Async-signal-safe: a lock-free atomic store only.
extern "C" fn on_sigwinch(_sig: libc::c_int) {
    RESIZED.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Hard word-wrap by character count (wide glyphs count as one).
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();
    for raw in text.split('\n') {
        let mut cur = String::new();
        let mut cur_w = 0;
        for word in raw.split_inclusive(' ') {
            let wlen = word.chars().count();
            if cur_w > 0 && cur_w + wlen > width {
                out.push(std::mem::take(&mut cur));
                cur_w = 0;
            }
            if wlen > width {
                for ch in word.chars() {
                    if cur_w == width {
                        out.push(std::mem::take(&mut cur));
                        cur_w = 0;
                    }
                    cur.push(ch);
                    cur_w += 1;
                }
            } else {
                cur.push_str(word);
                cur_w += wlen;
            }
        }
        out.push(cur);
    }
    out
}

/// Split raw assistant text into plain segments and fenced code segments.
/// `None` code = plain Markdown text.
fn split_fences(text: &str) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    let mut plain = String::new();
    let mut fence: Option<(String, String)> = None;
    for line in text.split_inclusive('\n') {
        let t = line.trim_start();
        if let Some(lang) = t.strip_prefix("```") {
            match fence.take() {
                None => {
                    if !plain.is_empty() {
                        out.push((std::mem::take(&mut plain), None));
                    }
                    fence = Some((lang.trim().to_string(), String::new()));
                }
                Some((lang, body)) => out.push((lang, Some(body))),
            }
        } else if let Some((_, body)) = fence.as_mut() {
            body.push_str(line);
        } else {
            plain.push_str(line);
        }
    }
    // Unterminated fence: streaming may still be inside it.
    if let Some((lang, body)) = fence {
        plain.push_str(&format!("```{lang}\n{body}"));
    }
    if !plain.is_empty() {
        out.push((plain, None));
    }
    out
}

/// Hard-wrap one styled line at `width`, keeping each span's style.
fn wrap_styled(line: &markdown::StyledLine, width: usize) -> Vec<markdown::StyledLine> {
    let width = width.max(1);
    let mut out = Vec::new();
    let mut cur: Vec<markdown::Span> = Vec::new();
    let mut cur_w = 0;
    for span in &line.spans {
        let mut chunk = String::new();
        for ch in span.text.chars() {
            let cw = markdown::char_width(ch);
            if cur_w > 0 && cur_w + cw > width {
                if !chunk.is_empty() {
                    cur.push(markdown::Span {
                        link: None,
                        style: span.style,
                        text: std::mem::take(&mut chunk),
                    });
                }
                out.push(markdown::StyledLine {
                    spans: std::mem::take(&mut cur),
                });
                cur_w = 0;
            }
            chunk.push(ch);
            cur_w += cw;
        }
        if !chunk.is_empty() {
            cur.push(markdown::Span {
                link: None,
                style: span.style,
                text: chunk,
            });
        }
    }
    out.push(markdown::StyledLine { spans: cur });
    out
}

/// Send text to the terminal clipboard via OSC 52. Terminals that ignore it
/// leave the user with Shift+drag, which the status line says.
fn copy_osc52(text: &str) {
    let mut b64 = Vec::new();
    crate::deepseek::base64_encode_into(text.as_bytes(), &mut b64);
    let seq = format!("\x1b]52;c;{}\x07", String::from_utf8_lossy(&b64));
    let mut out = std::io::stdout();
    let _ = out.write_all(seq.as_bytes());
    let _ = out.flush();
}

/// Display columns of a plain string.
fn display_cols(s: &str) -> usize {
    markdown::display_width(s)
}

fn truncate(s: &str, width: usize) -> String {
    s.chars().take(width).collect()
}

/// Compact token count for tight status lines: 923, 1.6k, 12.3k, 1.2M.
fn fmt_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1e6)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1e3)
    } else {
        n.to_string()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    None,
    Submit,
    Quit,
}

pub struct Tui {
    header: String,
    display: std::collections::VecDeque<Block>,
    lines_total: usize,
    details: bool,
    cols: usize,
    stream: String,
    input: Vec<char>,
    cursor: usize,
    history: Vec<String>,
    hist_idx: Option<usize>,
    scroll: usize,
    status: String,
    last_usage: Option<crate::core::Usage>,
    metrics: crate::core::Metrics,
    plan: bool,
    rss_kb: u64,
    /// Bytes typed during a turn that do not yet form a complete key.
    pending_input: Vec<u8>,
    /// Complete keys from during a turn, applied to the composer after it.
    queued: Vec<Key>,
    frame_buf: String,
    draw_error: Option<io::Error>,
}

impl Tui {
    pub fn new(header: String) -> Tui {
        Tui {
            header,
            display: std::collections::VecDeque::new(),
            lines_total: 0,
            details: false,
            cols: 80,
            stream: String::new(),
            input: Vec::new(),
            cursor: 0,
            history: Vec::new(),
            hist_idx: None,
            scroll: 0,
            status: "listo".into(),
            last_usage: None,
            metrics: crate::core::Metrics::default(),
            plan: false,
            rss_kb: 0,
            pending_input: Vec::new(),
            queued: Vec::new(),
            frame_buf: String::new(),
            draw_error: None,
        }
    }

    fn trim_display(&mut self) {
        while self.lines_total > MAX_DISPLAY_LINES {
            let over = self.display.pop_front().map(|b| b.lines.len()).unwrap_or(0);
            self.lines_total -= over;
        }
    }

    fn push_block(&mut self, block: Block) {
        self.lines_total += block.lines.len();
        self.display.push_back(block);
        self.trim_display();
        self.scroll = 0;
    }

    fn push_line(&mut self, s: impl Into<String>) {
        self.push_line_styled(Style::Plain, s);
    }

    fn push_line_styled(&mut self, style: Style, s: impl Into<String>) {
        let s = s.into();
        for line in s.split('\n') {
            self.push_block(Block::plain(markdown::StyledLine {
                spans: vec![markdown::Span {
                    link: None,
                    style,
                    text: line.to_string(),
                }],
            }));
        }
    }

    fn push_error(&mut self, s: impl Into<String>) {
        self.push_line_styled(Style::Error, s);
    }

    fn clear_display(&mut self) {
        self.display.clear();
        self.stream.clear();
        self.scroll = 0;
    }

    /// Keys typed while the turn was running: scrolling and details apply
    /// immediately, the rest is queued for the composer after the turn.
    fn drain_live_input(&mut self) {
        let mut bytes = std::mem::take(&mut self.pending_input);
        bytes.extend(transport::take_input());
        let mut rest = &bytes[..];
        while !rest.is_empty() {
            match parse_key(rest) {
                Some((key, used)) => {
                    rest = &rest[used..];
                    match key {
                        Key::PgUp => self.scroll = self.scroll.saturating_add(SCROLL_STEP),
                        Key::PgDn => self.scroll = self.scroll.saturating_sub(SCROLL_STEP),
                        Key::CtrlO => self.details = !self.details,
                        Key::CtrlC | Key::Resize => {}
                        other => self.queued.push(other),
                    }
                }
                None => break,
            }
        }
        self.pending_input = rest.to_vec();
    }

    /// Paint an image (half blocks) or its metadata card into the transcript.
    fn show_media(&mut self, path: &str, rows: usize) {
        if path.trim().is_empty() {
            self.push_error("uso: /img <ruta>");
            return;
        }
        match media::preview(
            std::path::Path::new(path.trim()),
            self.cols,
            rows.saturating_sub(3),
        ) {
            media::Preview::Lines(lines) => {
                for line in lines {
                    self.push_block(Block::plain(line));
                }
            }
            media::Preview::Card(card) => self.push_block(Block::plain(markdown::StyledLine {
                spans: vec![markdown::Span {
                    link: None,
                    style: Style::Dim,
                    text: card,
                }],
            })),
        }
    }

    fn set_plan(&mut self, plan: bool) {
        self.plan = plan;
    }

    /// Refresh the resident-set number shown in the footer.
    fn refresh_rss(&mut self) {
        self.rss_kb = rss_kb();
    }

    /// Insert pasted text literally: no byte is interpreted as a key.
    pub fn insert_text(&mut self, s: &str) {
        for c in s.chars() {
            self.input.insert(self.cursor, c);
            self.cursor += 1;
        }
    }

    pub fn push_stream(&mut self, s: &str) {
        self.stream.push_str(s);
        self.scroll = 0;
    }

    pub fn commit_stream(&mut self) {
        if self.stream.is_empty() {
            return;
        }
        let s = std::mem::take(&mut self.stream);
        for (lang, code) in split_fences(&s) {
            match code {
                None => {
                    for line in markdown::render(&lang, self.cols) {
                        self.push_block(Block::plain(line));
                    }
                }
                Some(code) => {
                    let md = format!("```{lang}\n{code}```");
                    let mut lines = markdown::render(&md, self.cols);
                    if let Some(first) = lines.first_mut() {
                        first.spans.push(markdown::Span {
                            link: None,
                            style: Style::Dim,
                            text: " [copy]".into(),
                        });
                    }
                    let block = Block {
                        lines,
                        head: 1,
                        collapsed: false,
                        copy: Some(code),
                    };
                    self.push_block(block);
                }
            }
        }
    }

    pub fn on_event(&mut self, ev: AgentEvent<'_>) {
        match ev {
            AgentEvent::Reasoning(_) => self.status = "thinking...".into(),
            AgentEvent::Content(s) => {
                self.status = "generating...".into();
                self.push_stream(s);
            }
            AgentEvent::Status(s) => self.status = s.to_string(),
            AgentEvent::ToolStart(name) => {
                self.commit_stream();
                self.status = format!("tool: {name}...");
                self.push_block(Block {
                    lines: vec![markdown::StyledLine {
                        spans: vec![markdown::Span {
                            link: None,
                            style: Style::Tool,
                            text: format!("⚙ {name}"),
                        }],
                    }],
                    head: 1,
                    collapsed: false,
                    copy: None,
                });
            }
            AgentEvent::ToolDone { ok, preview } => {
                self.status = "thinking...".into();
                let body = markdown::StyledLine {
                    spans: vec![markdown::Span {
                        link: None,
                        style: Style::Tool,
                        text: format!("  {} {preview}", if ok { "✓" } else { "✗" }),
                    }],
                };
                match self.display.back_mut() {
                    Some(b) if b.head > 0 => {
                        b.lines.push(body);
                        self.lines_total += 1;
                    }
                    _ => self.push_block(Block::plain(body)),
                }
            }
            AgentEvent::Usage(u) => {
                self.last_usage = Some(u);
                self.status = format!(
                    "cache {}/{} · prompt {} · completion {}",
                    u.cache_hit,
                    u.cache_hit + u.cache_miss,
                    u.prompt_tokens,
                    u.completion_tokens
                );
            }
            AgentEvent::Metrics(m) => self.metrics = m,
            AgentEvent::TurnDone => {
                self.commit_stream();
                self.status = "listo".into();
            }
        }
    }

    pub fn handle_key(&mut self, key: Key) -> Action {
        match key {
            Key::Char(c) => {
                self.input.insert(self.cursor, c);
                self.cursor += 1;
                Action::None
            }
            Key::Backspace => {
                if self.cursor > 0 {
                    self.cursor -= 1;
                    self.input.remove(self.cursor);
                }
                Action::None
            }
            Key::Delete => {
                if self.cursor < self.input.len() {
                    self.input.remove(self.cursor);
                }
                Action::None
            }
            Key::Left => {
                self.cursor = self.cursor.saturating_sub(1);
                Action::None
            }
            Key::Right => {
                self.cursor = (self.cursor + 1).min(self.input.len());
                Action::None
            }
            Key::Home => {
                self.cursor = 0;
                Action::None
            }
            Key::End => {
                self.cursor = self.input.len();
                Action::None
            }
            Key::CtrlU => {
                self.input.clear();
                self.cursor = 0;
                Action::None
            }
            Key::CtrlW => {
                while self.cursor > 0 && self.input[self.cursor - 1].is_whitespace() {
                    self.cursor -= 1;
                    self.input.remove(self.cursor);
                }
                while self.cursor > 0 && !self.input[self.cursor - 1].is_whitespace() {
                    self.cursor -= 1;
                    self.input.remove(self.cursor);
                }
                Action::None
            }
            Key::Up => {
                if !self.history.is_empty() {
                    let idx = match self.hist_idx {
                        Some(i) => i.saturating_sub(1),
                        None => self.history.len() - 1,
                    };
                    self.hist_idx = Some(idx);
                    self.input = self.history[idx].chars().collect();
                    self.cursor = self.input.len();
                }
                Action::None
            }
            Key::Down => {
                match self.hist_idx {
                    Some(i) if i + 1 < self.history.len() => {
                        self.hist_idx = Some(i + 1);
                        self.input = self.history[i + 1].chars().collect();
                    }
                    _ => {
                        self.hist_idx = None;
                        self.input.clear();
                    }
                }
                self.cursor = self.input.len();
                Action::None
            }
            Key::PgUp => {
                self.scroll = self.scroll.saturating_add(SCROLL_STEP);
                Action::None
            }
            Key::PgDn => {
                self.scroll = self.scroll.saturating_sub(SCROLL_STEP);
                Action::None
            }
            Key::Enter => {
                if self.input.is_empty() {
                    Action::None
                } else {
                    Action::Submit
                }
            }
            Key::CtrlD => {
                if self.input.is_empty() {
                    Action::Quit
                } else {
                    Action::None
                }
            }
            Key::CtrlC => {
                self.input.clear();
                self.cursor = 0;
                Action::None
            }
            Key::CtrlO => {
                self.details = !self.details;
                Action::None
            }
            Key::Tab | Key::Esc | Key::CtrlL | Key::CtrlZ | Key::Mouse(_) | Key::Resize => {
                Action::None
            }
        }
    }

    pub fn take_prompt(&mut self) -> String {
        let prompt: String = self.input.iter().collect();
        self.history.push(prompt.clone());
        if self.history.len() > MAX_HISTORY {
            self.history.drain(..self.history.len() - MAX_HISTORY);
        }
        self.hist_idx = None;
        self.input.clear();
        self.cursor = 0;
        prompt
    }

    /// Logical composer lines: the input split at real newlines.
    fn input_lines(&self) -> Vec<String> {
        let text: String = self.input.iter().collect();
        let mut lines: Vec<String> = text.split('\n').map(str::to_string).collect();
        if lines.is_empty() {
            lines.push(String::new());
        }
        lines
    }

    /// (first visible line, number of visible lines): at most 6, following
    /// the cursor.
    fn composer_window(&self) -> (usize, usize) {
        let total = self.input_lines().len();
        let n = total.min(MAX_COMPOSER_ROWS);
        let cur = self.cursor_line();
        let start = if cur < n { 0 } else { cur + 1 - n };
        (start, n)
    }

    /// Index of the line that holds the cursor.
    fn cursor_line(&self) -> usize {
        self.input[..self.cursor]
            .iter()
            .filter(|c| **c == '\n')
            .count()
    }

    /// Rendered composer rows, one per logical line of the window.
    fn composer_rows(&self, cols: usize) -> Vec<String> {
        let lines = self.input_lines();
        let (start, n) = self.composer_window();
        let avail = cols.saturating_sub(2).max(1);
        (start..start + n)
            .map(|i| {
                let l = &lines[i];
                let mark = if i == 0 {
                    if self.plan { "◈ " } else { "› " }
                } else {
                    "  "
                };
                let shown = if display_cols(l) > avail {
                    l.chars().skip(display_cols(l) - avail).collect()
                } else {
                    l.clone()
                };
                truncate(&format!("{mark}{shown}"), cols)
            })
            .collect()
    }

    /// The visible transcript rows, bottom-anchored, each tagged with where it
    /// came from (blocks are indexed from the front of the deque).
    fn window(&self, height: usize, width: usize) -> Vec<WindowRow> {
        let want = height + self.scroll;
        let mut rev: Vec<WindowRow> = Vec::with_capacity(want);
        if !self.stream.is_empty() {
            for l in wrap(&self.stream, width).iter().rev() {
                if rev.len() >= want {
                    break;
                }
                rev.push(WindowRow {
                    line: markdown::StyledLine {
                        spans: vec![markdown::Span {
                            link: None,
                            style: Style::Assistant,
                            text: l.clone(),
                        }],
                    },
                    origin: None,
                });
            }
        }
        'outer: for (bi, block) in self.display.iter().enumerate().rev() {
            let shown = block.shown(self.details);
            if shown < block.lines.len() {
                if rev.len() >= want {
                    break;
                }
                rev.push(WindowRow {
                    line: markdown::StyledLine {
                        spans: vec![markdown::Span {
                            link: None,
                            style: Style::Dim,
                            text: format!("  … {} more (click)", block.lines.len() - shown),
                        }],
                    },
                    origin: Some((bi, shown)),
                });
            }
            for (li, line) in block.lines[..shown].iter().enumerate().rev() {
                for l in wrap_styled(line, width).into_iter().rev() {
                    if rev.len() >= want {
                        break 'outer;
                    }
                    rev.push(WindowRow {
                        line: l,
                        origin: Some((bi, li)),
                    });
                }
            }
        }
        let mut window: Vec<WindowRow> = rev.into_iter().skip(self.scroll).take(height).collect();
        window.reverse();
        while window.len() < height {
            window.insert(
                0,
                WindowRow {
                    line: markdown::StyledLine { spans: Vec::new() },
                    origin: None,
                },
            );
        }
        window
    }

    /// Handle one mouse report. Coordinates are 1-based terminal cells.
    fn on_mouse(&mut self, m: Mouse, rows: usize, cols: usize) {
        let rows = rows.max(3);
        let (_, n) = self.composer_window();
        let height = rows - 2 - n;
        match m.button {
            MouseButton::WheelUp => self.scroll = self.scroll.saturating_add(3),
            MouseButton::WheelDown => self.scroll = self.scroll.saturating_sub(3),
            MouseButton::Left if m.press => {
                if (2..2 + height).contains(&m.y) {
                    let row = m.y - 2;
                    let window = self.window(height, cols);
                    let Some((bi, li)) = window.get(row).and_then(|w| w.origin) else {
                        return;
                    };
                    let Some(block) = self.display.get_mut(bi) else {
                        return;
                    };
                    if block.head > 0 {
                        block.collapsed = !block.collapsed;
                    }
                    if let Some(text) = block.copy.clone() {
                        copy_osc52(&text);
                        self.status = "copiado (OSC 52); si no, Shift+arrastrar".into();
                    }
                    let _ = li;
                } else if (2 + height..2 + height + n).contains(&m.y) {
                    // Composer click: move the cursor to that cell.
                    let line = self.composer_window().0 + (m.y - 2 - height);
                    let lines = self.input_lines();
                    let Some(text) = lines.get(line) else { return };
                    let avail = cols.saturating_sub(2).max(1);
                    if display_cols(text) > avail {
                        return; // scrolled row: the mapping would lie
                    }
                    let mut idx: usize = lines[..line].iter().map(|l| l.chars().count() + 1).sum();
                    idx += m.x.saturating_sub(3).min(text.chars().count());
                    self.cursor = idx.min(self.input.len());
                }
            }
            _ => {}
        }
    }

    fn footer(&self, cols: usize) -> String {
        let m = self.metrics;
        let total = m.cache_hit + m.cache_miss;
        let pct = m
            .cache_hit
            .checked_mul(100)
            .and_then(|n| n.checked_div(total))
            .unwrap_or(0);
        let right = format!(
            "ctx {} · {:.0}t/s · in {} out {} · ${:.4} · cache {}% · {:.1}MiB",
            fmt_tokens(m.context_tokens as u64),
            m.speed_tps,
            fmt_tokens(m.in_tokens),
            fmt_tokens(m.out_tokens),
            m.cost_usd,
            pct,
            self.rss_kb as f64 / 1024.0
        );
        let left = format!(" {}{}", if self.plan { "PLAN · " } else { "" }, self.status);
        // The metrics are the point of the footer: cut the status, not them.
        let left = truncate(&left, cols.saturating_sub(right.chars().count()));
        let pad = cols.saturating_sub(left.chars().count() + right.chars().count());
        truncate(&format!("{left}{}{right}", " ".repeat(pad)), cols)
    }

    #[cfg(test)]
    fn frame(&self, rows: usize, cols: usize) -> Vec<String> {
        self.frame_styled(rows, cols)
            .iter()
            .map(|l| l.spans.iter().map(|s| s.text.as_str()).collect())
            .collect()
    }

    fn frame_styled(&self, rows: usize, cols: usize) -> Vec<markdown::StyledLine> {
        let rows = rows.max(3);
        let mut out = Vec::with_capacity(rows);
        let plain = |s: String| markdown::StyledLine {
            spans: vec![markdown::Span {
                link: None,
                style: Style::Plain,
                text: s,
            }],
        };
        out.push(plain(truncate(&self.header, cols)));
        let (_, n) = self.composer_window();
        let height = rows - 2 - n;
        out.extend(self.window(height, cols).into_iter().map(|w| w.line));
        for row in self.composer_rows(cols) {
            out.push(plain(row));
        }
        out.push(plain(truncate(&self.footer(cols), cols)));
        out
    }

    pub fn cursor(&self, rows: usize, cols: usize) -> (usize, usize) {
        let rows = rows.max(3);
        let (start, n) = self.composer_window();
        let line = self.cursor_line();
        let col_in_line = self.input[..self.cursor]
            .iter()
            .rev()
            .take_while(|c| **c != '\n')
            .count();
        // 1-based ANSI row of the composer line that holds the cursor.
        let input_row = rows - n + (line - start);
        (input_row, (3 + col_in_line).min(cols.max(1)))
    }

    fn draw(&mut self, term: &mut Terminal) -> io::Result<()> {
        self.refresh_rss();
        let (rows, cols) = term.size();
        let (rows, cols) = (rows as usize, cols as usize);
        self.cols = cols;
        let frame = self.frame_styled(rows, cols);
        // Synchronized output: the terminal paints the frame atomically.
        // Unknown private modes are ignored, so no capability query is needed.
        let sync = std::env::var_os("CLARKODE_SYNC").is_none_or(|v| v != "0");
        let mut out = std::mem::take(&mut self.frame_buf);
        out.clear();
        if sync {
            out.push_str("\x1b[?2026h");
        }
        out.push_str("\x1b[H");
        for (i, line) in frame.iter().enumerate() {
            if i == 0 {
                out.push_str("\x1b[7m");
            }
            for span in &line.spans {
                if let Some(url) = &span.link {
                    out.push_str(&format!("\x1b]8;;{url}\x1b\\"));
                }
                let styled = theme::write_style(span.style, &mut out);
                out.push_str(&span.text);
                if styled {
                    out.push_str("\x1b[0m");
                }
                if span.link.is_some() {
                    out.push_str("\x1b]8;;\x1b\\");
                }
            }
            if i == 0 {
                out.push_str("\x1b[0m");
            }
            out.push_str("\x1b[K");
            if i + 1 < frame.len() {
                out.push_str("\r\n");
            }
        }
        // Clear below: after a resize the old frame may be taller.
        out.push_str("\x1b[J");
        let (r, c) = self.cursor(rows, cols);
        out.push_str(&format!("\x1b[{r};{c}H"));
        if sync {
            out.push_str("\x1b[?2026l");
        }
        let res = term.write_all(out.as_bytes());
        self.frame_buf = out;
        res
    }
}

enum In {
    Byte(u8),
    Resize,
}

/// One decoded input event.
enum Event {
    Key(Key),
    Paste(String),
}

struct Terminal {
    rows: u16,
    cols: u16,
}

impl Terminal {
    fn enter() -> io::Result<Terminal> {
        // SAFETY: termios is a plain C struct; zeroed is a valid initial state
        // that tcgetattr overwrites on success.
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: fd 0 is the terminal and `t` is a valid out pointer.
        if unsafe { libc::tcgetattr(0, &mut t) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let orig = t;
        if let Ok(mut g) = ORIG_TERMIOS.lock() {
            *g = Some(orig);
        }
        // SAFETY: `t` came from tcgetattr; we only flip documented flag bits and
        // install a handler with the correct C signature.
        unsafe {
            // Keep ISIG on: Ctrl-C must stay a real SIGINT so it cancels the
            // running request through the transport self-pipe.
            t.c_lflag &= !(libc::ICANON | libc::ECHO | libc::IEXTEN);
            // Ctrl-Z must not suspend us while the tty is raw.
            t.c_cc[libc::VSUSP] = 0;
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_sigwinch as *const () as libc::sighandler_t;
            sa.sa_flags = 0; // no SA_RESTART: read() must return EINTR
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(libc::SIGWINCH, &sa, std::ptr::null_mut());
            t.c_iflag &= !(libc::IXON | libc::ICRNL | libc::BRKINT | libc::INPCK | libc::ISTRIP);
            t.c_oflag &= !libc::OPOST;
            t.c_cc[libc::VMIN] = 1;
            t.c_cc[libc::VTIME] = 0;
            libc::tcsetattr(0, libc::TCSANOW, &t);
        }
        let mut term = Terminal { rows: 24, cols: 80 };
        term.update_size();
        let mut out = io::stdout();
        out.write_all(b"\x1b[?1049h\x1b[?25h\x1b[2J\x1b[?2004h\x1b[?1000h\x1b[?1006h")?;
        out.flush()?;
        Ok(term)
    }

    fn update_size(&mut self) {
        // SAFETY: winsize is a plain C struct and ioctl fills it on success.
        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        // SAFETY: fd 1 is stdout's terminal; TIOCGWINSZ expects a winsize pointer.
        if unsafe { libc::ioctl(1, libc::TIOCGWINSZ, &mut ws) } == 0
            && ws.ws_row > 0
            && ws.ws_col > 0
        {
            self.rows = ws.ws_row;
            self.cols = ws.ws_col;
        }
    }

    fn size(&mut self) -> (u16, u16) {
        self.update_size();
        (self.rows, self.cols)
    }

    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        let mut out = io::stdout();
        out.write_all(bytes)?;
        out.flush()
    }

    fn read_byte(&mut self) -> io::Result<In> {
        loop {
            let mut b = [0u8; 1];
            // SAFETY: `b` is a valid one-byte buffer and fd 0 is stdin.
            let n = unsafe { libc::read(0, b.as_mut_ptr() as *mut libc::c_void, 1) };
            if n == 1 {
                return Ok(In::Byte(b[0]));
            }
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "stdin closed"));
            }
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                if transport::cancelled() {
                    transport::reset_cancel();
                    return Ok(In::Byte(0x03));
                }
                if take_resized() {
                    return Ok(In::Resize);
                }
                continue;
            }
            return Err(e);
        }
    }

    fn read_event(&mut self) -> io::Result<Event> {
        let mut buf = Vec::with_capacity(8);
        loop {
            if buf.first() == Some(&0x1b) && buf.len() == 1 {
                // Bare Esc vs the start of a sequence: wait briefly.
                match transport::wait_fd(0, libc::POLLIN, ESC_WAIT) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                        return Ok(Event::Key(Key::Esc));
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                        return Ok(Event::Key(Key::CtrlC));
                    }
                    Err(e) => return Err(e),
                }
            }
            match self.read_byte()? {
                In::Byte(b) => buf.push(b),
                In::Resize => return Ok(Event::Key(Key::Resize)),
            }
            match input::paste_state(&buf) {
                input::PasteState::Incomplete => continue,
                input::PasteState::Start => return Ok(Event::Paste(self.read_paste()?)),
                input::PasteState::No => {}
            }
            if let Some((key, _used)) = parse_key(&buf) {
                return Ok(Event::Key(key));
            }
            if buf.len() > MAX_KEY_SEQ {
                return Ok(Event::Key(Key::Esc));
            }
        }
    }

    /// Read pasted text up to the end marker, or until the watchdog fires.
    fn read_paste(&mut self) -> io::Result<String> {
        let mut text: Vec<u8> = Vec::new();
        loop {
            if text.ends_with(input::PASTE_END) {
                text.truncate(text.len() - input::PASTE_END.len());
                break;
            }
            if text.len() > MAX_PASTE {
                break;
            }
            match transport::wait_fd(0, libc::POLLIN, PASTE_WATCHDOG) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::TimedOut => break, // lost end marker
                Err(e) if e.kind() == io::ErrorKind::Interrupted => break,
                Err(e) => return Err(e),
            }
            match self.read_byte()? {
                In::Byte(b) => text.push(b),
                In::Resize => {}
            }
        }
        Ok(String::from_utf8_lossy(&text).into_owned())
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        restore_terminal();
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Help,
    Model(Option<String>),
    Effort(Option<String>),
    Status,
    Plan(Option<String>),
    Session(Option<String>),
    Models,
    Img(Option<String>),
    Rename(Option<String>),
    Undo,
    Compact,
    Clear,
    Exit,
}

/// Pure parser: no I/O, no agent. Input is the text after the leading '/'.
pub fn parse_command(input: &str) -> Result<Command> {
    let input = input.trim_start();
    let (name, rest) = match input.split_once(char::is_whitespace) {
        Some((n, r)) => (n, r.trim()),
        None => (input, ""),
    };
    let first = || rest.split_whitespace().next().map(str::to_string);
    Ok(match name {
        "help" | "start" => Command::Help,
        "model" => Command::Model(first()),
        "effort" => Command::Effort(first()),
        "status" => Command::Status,
        "plan" => Command::Plan(if rest.is_empty() {
            None
        } else {
            Some(rest.to_string())
        }),
        "session" => Command::Session(if rest.is_empty() {
            None
        } else {
            Some(rest.to_string())
        }),
        "models" => Command::Models,
        "img" => Command::Img(if rest.is_empty() {
            None
        } else {
            Some(rest.to_string())
        }),
        "rename" => Command::Rename(if rest.is_empty() {
            None
        } else {
            Some(rest.to_string())
        }),
        "undo" => Command::Undo,
        "compact" => Command::Compact,
        "clear" => Command::Clear,
        "exit" | "quit" => Command::Exit,
        other => {
            return Err(Error::Config(format!(
                "comando desconocido /{other}; prueba /help"
            )));
        }
    })
}

/// The smallest surface the dispatcher needs from the agent.
pub trait CommandHost {
    fn model(&self) -> &str;
    fn set_model(&mut self, model: &str) -> Result<()>;
    fn effort(&self) -> Effort;
    fn set_effort(&mut self, effort: Effort);
    fn status(&self) -> String;
    fn plan_mode(&self) -> bool;
    fn set_plan_mode(&mut self, on: bool);
    fn models(&self) -> Result<String>;
    fn session_list(&self) -> Result<String>;
    fn switch_session(&mut self, name: Option<&str>) -> Result<String>;
    fn new_session(&mut self, name: &str) -> Result<String>;
    fn rename_session(&mut self, old: &str, new: &str) -> Result<String>;
    fn clear(&mut self) -> Result<String>;
    fn compact(&mut self) -> Result<usize>;
    fn undo(&mut self) -> Result<usize>;
}

impl CommandHost for Agent {
    fn model(&self) -> &str {
        Agent::model(self)
    }
    fn set_model(&mut self, model: &str) -> Result<()> {
        Agent::set_model(self, model)
    }
    fn effort(&self) -> Effort {
        Agent::effort(self)
    }
    fn set_effort(&mut self, effort: Effort) {
        Agent::set_effort(self, effort);
    }
    fn status(&self) -> String {
        Agent::status(self)
    }
    fn plan_mode(&self) -> bool {
        Agent::plan_mode(self)
    }
    fn set_plan_mode(&mut self, on: bool) {
        Agent::set_plan_mode(self, on);
    }
    fn models(&self) -> Result<String> {
        Agent::models(self)
    }
    fn session_list(&self) -> Result<String> {
        Agent::session_list(self)
    }
    fn switch_session(&mut self, name: Option<&str>) -> Result<String> {
        Agent::switch_session(self, name)
    }
    fn new_session(&mut self, name: &str) -> Result<String> {
        Agent::new_session(self, name)
    }
    fn rename_session(&mut self, old: &str, new: &str) -> Result<String> {
        Agent::rename_session(self, old, new)
    }
    fn clear(&mut self) -> Result<String> {
        Agent::clear(self)
    }
    fn compact(&mut self) -> Result<usize> {
        Agent::compact(self)
    }
    fn undo(&mut self) -> Result<usize> {
        Agent::undo(self)
    }
}

/// Execute a parsed command. Returns true when the UI should exit.
pub fn execute_command(
    cmd: Command,
    host: &mut dyn CommandHost,
    say: &mut dyn FnMut(&str),
) -> bool {
    let outcome = match cmd {
        Command::Help => Ok(HELP.to_string()),
        Command::Model(None) => Ok(format!("model: {}", host.model())),
        Command::Model(Some(m)) => crate::parse_model(&m).and_then(|m| {
            host.set_model(&m)?;
            Ok(format!("model: {m} (la caché del servidor es por modelo)"))
        }),
        Command::Effort(None) => Ok(format!("effort: {}", host.effort().as_str())),
        Command::Effort(Some(e)) => match Effort::parse(&e) {
            Some(e) => {
                host.set_effort(e);
                Ok(format!("effort: {}", e.as_str()))
            }
            None => Err(Error::Config(format!(
                "bad effort {e}; use none|low|high|max"
            ))),
        },
        Command::Status => Ok(host.status()),
        Command::Plan(arg) => match arg.as_deref() {
            None | Some("toggle" | "on" | "off") => {
                let on = match arg.as_deref() {
                    Some("on") => true,
                    Some("off") => false,
                    _ => !host.plan_mode(),
                };
                host.set_plan_mode(on);
                Ok(if on {
                    "plan mode: ON (solo lectura: bash/write/edit bloqueados)".to_string()
                } else {
                    "plan mode: OFF".to_string()
                })
            }
            Some(other) => Err(Error::Config(format!(
                "bad plan arg {other}; use on|off|toggle"
            ))),
        },
        Command::Models => host.models(),
        Command::Img(_) => Err(Error::Config("/img is rendered by the terminal UI".into())),
        Command::Session(arg) => match arg.as_deref() {
            None | Some("list") => host.session_list(),
            Some(rest) if rest.starts_with("new ") => host.new_session(rest[4..].trim()),
            Some(name) => host.switch_session(Some(name)),
        },
        Command::Rename(arg) => {
            let mut it = arg.as_deref().unwrap_or("").split_whitespace();
            match (it.next(), it.next(), it.next()) {
                (Some(old), Some(new), None) => host.rename_session(old, new),
                _ => Err(Error::Config("uso: /rename <viejo> <nuevo>".into())),
            }
        }
        Command::Clear => host
            .clear()
            .map(|p| format!("sesión limpiada; log archivado en {p}")),
        Command::Compact => host.compact().map(|n| match n {
            0 => "nada que compactar".to_string(),
            n => format!("compactado: {n} mensajes antiguos eliminados"),
        }),
        Command::Undo => host.undo().map(|n| match n {
            0 => "nada que deshacer".to_string(),
            n => format!("deshecho el último turno: {n} mensajes eliminados"),
        }),
        Command::Exit => return true,
    };
    match outcome {
        Ok(text) => say(&text),
        Err(e) => say(&format!("· {e}")),
    }
    false
}

pub fn run(agent: &mut Agent) -> Result<()> {
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        prev_hook(info);
    }));
    let header = format!(
        " clarkode {}  ·  {}  ·  effort {}",
        crate::VERSION,
        agent.model(),
        agent.effort().as_str()
    );
    let mut term = Terminal::enter()?;
    let mut tui = Tui::new(header);
    tui.push_line("Escribe un prompt. Ctrl-D sale, Ctrl-C cancela.");

    loop {
        tui.set_plan(agent.plan_mode());
        tui.draw(&mut term)?;
        let key = match term.read_event() {
            Ok(Event::Key(k)) => k,
            Ok(Event::Paste(text)) => {
                tui.insert_text(&text);
                continue;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        if let Key::Mouse(m) = key {
            let (rows, cols) = term.size();
            tui.on_mouse(m, rows as usize, cols as usize);
            continue;
        }
        match tui.handle_key(key) {
            Action::Quit => return Ok(()),
            Action::None => {}
            Action::Submit => {
                let prompt = tui.take_prompt();
                tui.push_line_styled(Style::User, format!("› {prompt}"));
                if let Some(cmd) = prompt.strip_prefix('/') {
                    match parse_command(cmd) {
                        Ok(Command::Img(path)) => {
                            let (rows, _) = term.size();
                            tui.show_media(path.as_deref().unwrap_or(""), rows as usize);
                        }
                        Ok(cmd) => {
                            let mut out = String::new();
                            let quit = execute_command(cmd, agent, &mut |t| {
                                out.push_str(t);
                                out.push('\n');
                            });
                            if prompt.starts_with("/session") {
                                tui.clear_display();
                            }
                            tui.push_line(out.trim_end());
                            if quit {
                                return Ok(());
                            }
                        }
                        Err(e) => tui.push_error(format!("· {e}")),
                    }
                    continue;
                }
                tui.status = "generando…".into();
                tui.draw(&mut term)?;
                let mut last = Instant::now() - FRAME_INTERVAL;
                let mut sink = |ev: AgentEvent<'_>| {
                    tui.drain_live_input();
                    let structural = !matches!(ev, AgentEvent::Content(_));
                    tui.on_event(ev);
                    if structural || last.elapsed() >= FRAME_INTERVAL {
                        last = Instant::now();
                        if let Err(e) = tui.draw(&mut term) {
                            tui.draw_error = Some(e);
                        }
                    }
                };
                transport::watch_input(true);
                let result = agent.user_turn(&prompt, None, &mut sink);
                transport::watch_input(false);
                drop(sink);
                // Apply what was typed during the turn.
                tui.drain_live_input();
                for key in std::mem::take(&mut tui.queued) {
                    if let Action::Quit = tui.handle_key(key) {
                        return Ok(());
                    }
                }
                tui.pending_input.clear();
                if let Some(e) = tui.draw_error.take() {
                    return Err(e.into());
                }
                match result {
                    Ok(()) => {}
                    Err(Error::Cancelled) => {
                        tui.commit_stream();
                        tui.push_error("· cancelado");
                    }
                    Err(e) => {
                        tui.commit_stream();
                        tui.push_error(format!("· error: {e}"));
                    }
                }
                tui.status = "listo".into();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pty tests share the global ORIG_TERMIOS; run them one at a time.
    static TTY_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn multibyte_editing_wrapping_and_cursor() {
        let mut t = Tui::new("h".into());
        for c in "ñá😀".chars() {
            t.handle_key(Key::Char(c));
        }
        assert_eq!(t.cursor, 3, "cursor counts chars, not bytes");
        let (_, col) = t.cursor(10, 10);
        assert!(col <= 10);
        t.handle_key(Key::Backspace);
        assert_eq!(t.input.iter().collect::<String>(), "ñá");
        for line in wrap("ñá😀 emoji — raya", 3) {
            assert!(line.chars().count() <= 3, "{line:?}");
        }
        assert_eq!(truncate("ñá😀x", 2), "ñá");

        let mut t = Tui::new("h".into());
        for c in "hola ñandú".chars() {
            t.handle_key(Key::Char(c));
        }
        t.handle_key(Key::CtrlW);
        assert_eq!(t.input.iter().collect::<String>(), "hola ");
    }

    #[test]
    fn wrapping_respects_width_and_newlines() {
        assert_eq!(wrap("hola mundo", 5), vec!["hola ", "mundo"]);
        assert_eq!(wrap("a\nb", 10), vec!["a", "b"]);
        assert_eq!(wrap("abcdefgh", 3), vec!["abc", "def", "gh"]);
        for line in wrap("una línea bastante larga con palabras", 7) {
            assert!(line.chars().count() <= 7, "{line:?}");
        }
    }

    fn tui() -> Tui {
        let mut t = Tui::new(" h".into());
        t.push_line("uno");
        t.push_line("dos");
        t
    }

    #[test]
    fn editing_and_history() {
        let mut t = Tui::new("h".into());
        for c in "hola".chars() {
            t.handle_key(Key::Char(c));
        }
        assert_eq!(t.input.iter().collect::<String>(), "hola");
        t.handle_key(Key::Left);
        t.handle_key(Key::Backspace);
        assert_eq!(t.input.iter().collect::<String>(), "hoa");
        t.handle_key(Key::CtrlU);
        assert!(t.input.is_empty());
        assert_eq!(
            t.handle_key(Key::Enter),
            Action::None,
            "empty line does not submit"
        );
        t.handle_key(Key::Char('x'));
        assert_eq!(t.handle_key(Key::Enter), Action::Submit);
        assert_eq!(t.take_prompt(), "x");
        t.handle_key(Key::Up);
        assert_eq!(t.input.iter().collect::<String>(), "x");
        t.handle_key(Key::Down);
        assert!(t.input.is_empty());
        assert_eq!(t.handle_key(Key::CtrlD), Action::Quit);
    }

    #[test]
    fn frame_has_exact_size_and_shows_tail() {
        let t = tui();
        let rows = 8;
        let cols = 20;
        let f = t.frame(rows, cols);
        assert_eq!(f.len(), rows);
        for line in &f {
            assert!(line.chars().count() <= cols, "{line:?}");
        }
        assert_eq!(f[0], " h");
        assert_eq!(f[rows - 2], "› ", "input row");
        assert!(f.contains(&"dos".to_string()), "{f:?}");
    }

    #[test]
    fn restore_writes_escape_and_restores_termios() {
        let _serial = TTY_TEST_LOCK.lock().unwrap();
        // SAFETY: plain POSIX pty setup on fds owned by this test.
        let (master, slave) = unsafe {
            let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
            assert!(master >= 0, "posix_openpt");
            assert_eq!(libc::grantpt(master), 0);
            assert_eq!(libc::unlockpt(master), 0);
            let name = libc::ptsname(master);
            assert!(!name.is_null());
            let slave = libc::open(name, libc::O_RDWR | libc::O_NOCTTY);
            assert!(slave >= 0, "open slave");
            (master, slave)
        };
        let mut orig: libc::termios = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::tcgetattr(slave, &mut orig) }, 0);
        *ORIG_TERMIOS.lock().unwrap() = Some(orig);
        let mut echoed = orig;
        echoed.c_lflag |= libc::ECHO;
        assert_eq!(unsafe { libc::tcsetattr(slave, libc::TCSANOW, &echoed) }, 0);

        restore_terminal_fds(slave, slave);

        let mut now: libc::termios = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::tcgetattr(slave, &mut now) }, 0);
        assert_eq!(
            now.c_lflag & libc::ECHO,
            orig.c_lflag & libc::ECHO,
            "termios restored"
        );

        let mut buf = [0u8; 64];
        let n = unsafe { libc::read(master, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        assert!(n > 0, "escape written");
        // The pty rewrites the final \n as \r\n (ONLCR), so compare the body.
        let body = &TEARDOWN[..TEARDOWN.len() - 2];
        assert!(
            buf[..n as usize].starts_with(body),
            "{:?}",
            &buf[..n as usize]
        );
        unsafe {
            libc::close(master);
            libc::close(slave);
        }
    }

    #[test]
    fn adversarial_input_is_safe() {
        let mut t = Tui::new("h".into());
        for _ in 0..10_000 {
            t.handle_key(Key::Char('a'));
        }
        let f = t.frame(24, 80);
        assert_eq!(f.len(), 24);
        assert!(f[22].contains('a'), "input row still renders the tail");
        assert!(parse_key(b"\x00").is_none(), "NUL is not a key");
        assert!(parse_key(&[0xff]).is_none(), "invalid UTF-8 lead waits");
        assert!(
            parse_key(b"\x1b]0;title\x07").is_some(),
            "OSC falls back to Esc"
        );
        assert!(
            parse_key(b"\x1b[999;999H").is_some(),
            "unknown CSI falls back"
        );
    }

    #[test]
    fn panic_hook_restores_terminal_on_real_panic() {
        let _serial = TTY_TEST_LOCK.lock().unwrap();
        // SAFETY: plain POSIX pty setup on fds owned by this test.
        let (master, slave) = unsafe {
            let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
            assert!(master >= 0);
            assert_eq!(libc::grantpt(master), 0);
            assert_eq!(libc::unlockpt(master), 0);
            let name = libc::ptsname(master);
            assert!(!name.is_null());
            let slave = libc::open(name, libc::O_RDWR | libc::O_NOCTTY);
            assert!(slave >= 0);
            (master, slave)
        };
        let mut orig: libc::termios = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::tcgetattr(slave, &mut orig) }, 0);
        *ORIG_TERMIOS.lock().unwrap() = Some(orig);
        let mut raw = orig;
        raw.c_lflag &= !libc::ECHO;
        assert_eq!(unsafe { libc::tcsetattr(slave, libc::TCSANOW, &raw) }, 0);

        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |_| restore_terminal_fds(slave, slave)));
        let result = std::panic::catch_unwind(|| panic!("boom"));
        std::panic::set_hook(prev);
        assert!(result.is_err(), "the panic must propagate");

        let mut now: libc::termios = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::tcgetattr(slave, &mut now) }, 0);
        assert_eq!(
            now.c_lflag & libc::ECHO,
            orig.c_lflag & libc::ECHO,
            "hook restored termios"
        );
        let mut buf = [0u8; 64];
        let n = unsafe { libc::read(master, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        assert!(n > 0);
        let body = &TEARDOWN[..TEARDOWN.len() - 2];
        assert!(
            buf[..n as usize].starts_with(body),
            "hook emits the full teardown: {:?}",
            &buf[..n as usize]
        );
        unsafe {
            libc::close(master);
            libc::close(slave);
        }
    }

    #[test]
    fn fuzz_wrap_respects_width() {
        let mut st = 0xabcdef01_23456789;
        for _ in 0..5000 {
            let width = (crate::core::test_rand(&mut st) % 40 + 1) as usize;
            let len = (crate::core::test_rand(&mut st) % 200) as usize;
            let text: String = (0..len)
                .map(|_| {
                    char::from_u32((crate::core::test_rand(&mut st) % 0x10ffff) as u32)
                        .unwrap_or('x')
                })
                .collect();
            for line in wrap(&text, width) {
                assert!(line.chars().count() <= width, "{line:?} > {width}");
            }
        }
    }

    #[test]
    fn degenerate_terminal_sizes_do_not_panic() {
        let t = tui();
        for (rows, cols) in [(0, 0), (1, 1), (5, 3), (300, 100)] {
            let f = t.frame(rows, cols);
            assert_eq!(f.len(), rows.max(3));
            let (r, c) = t.cursor(rows, cols);
            assert!(r >= 2, "cursor row inside the frame: {r}");
            assert!(c <= cols.max(1), "cursor col {c} <= {cols}");
        }
    }

    fn joined(l: &markdown::StyledLine) -> String {
        l.spans.iter().map(|s| s.text.as_str()).collect()
    }

    fn lines(v: Vec<WindowRow>) -> Vec<String> {
        v.iter().map(|w| joined(&w.line)).collect()
    }

    #[test]
    fn scroll_moves_the_viewport() {
        let mut t = Tui::new("h".into());
        for i in 0..30 {
            t.push_line(format!("l{i}"));
        }
        let height = 5;
        let bottom = lines(t.window(height, 20));
        assert_eq!(bottom.last().unwrap(), "l29");
        t.handle_key(Key::PgUp);
        let up = lines(t.window(height, 20));
        assert_eq!(up.last().unwrap(), "l24");
        t.handle_key(Key::PgDn);
        assert_eq!(lines(t.window(height, 20)), bottom);
        t.push_line("nuevo");
        assert_eq!(
            lines(t.window(height, 20)).last().unwrap(),
            "nuevo",
            "new output resets scroll"
        );
    }

    #[test]
    fn streaming_text_is_wrapped_into_view() {
        let mut t = Tui::new("h".into());
        t.push_stream("hola mundo largo");
        let text = lines(t.window(10, 6)).join("\n");
        assert!(text.contains("hola"), "{text}");
        assert!(text.contains("mundo"), "{text}");
        t.commit_stream();
        assert!(t.stream.is_empty());
        let last = t.display.back().unwrap().lines.last().unwrap();
        assert_eq!(joined(last), "hola mundo largo");
        assert!(lines(t.window(10, 6)).join("").contains("mundo"));
    }

    #[test]
    fn styles_survive_wrapping_and_render_ansi() {
        let mut t = Tui::new("h".into());
        t.push_line_styled(Style::User, "linea de usuario");
        t.push_error("boom");
        let f = t.frame_styled(6, 8);
        // wrapped fragments of a styled line keep the style
        let user = f
            .iter()
            .flat_map(|l| l.spans.iter())
            .filter(|s| s.style == Style::User)
            .count();
        assert!(user >= 2, "user line wraps into 2+ fragments: {f:?}");
        assert!(f.iter().any(|l| {
            l.spans
                .iter()
                .any(|s| s.style == Style::Error && s.text == "boom")
        }));
        assert_eq!(theme::ansi(Style::Error), "\x1b[31m");
        assert_eq!(theme::ansi(Style::Assistant), "");
    }

    fn mouse(button: MouseButton, x: usize, y: usize) -> Mouse {
        Mouse {
            x,
            y,
            button,
            press: true,
            motion: false,
        }
    }

    #[test]
    fn mouse_collapses_tool_blocks_and_scrolls() {
        let mut t = Tui::new("h".into());
        t.on_event(AgentEvent::ToolStart("bash"));
        t.on_event(AgentEvent::ToolDone {
            ok: true,
            preview: "ok",
        });
        // 10 rows: header, 7 transcript rows, composer, footer. The 2-line
        // block is bottom-anchored, so its header is screen row 7.
        t.on_mouse(mouse(MouseButton::Left, 1, 7), 10, 40);
        assert!(t.display.back().unwrap().collapsed, "header click folds it");
        let rows = lines(t.window(7, 40));
        assert!(rows.iter().any(|r| r.contains("more (click)")), "{rows:?}");

        t.on_mouse(mouse(MouseButton::WheelUp, 1, 3), 10, 40);
        assert_eq!(t.scroll, 3, "wheel scrolls 3 lines");
        t.on_mouse(mouse(MouseButton::WheelDown, 1, 3), 10, 40);
        assert_eq!(t.scroll, 0);
    }

    #[test]
    fn composer_click_places_the_cursor() {
        let mut t = Tui::new("h".into());
        for c in "hola".chars() {
            t.handle_key(Key::Char(c));
        }
        assert_eq!(t.cursor, 4);
        // Composer is the row above the footer; x=4 is after the first char.
        t.on_mouse(mouse(MouseButton::Left, 4, 9), 10, 40);
        assert_eq!(t.cursor, 1);
    }

    #[test]
    fn fences_split_for_copyable_blocks() {
        let segs = split_fences("antes\n```rust\nlet x = 1;\n```\ndespues\n");
        assert_eq!(segs.len(), 3);
        assert_eq!(segs[0].1, None);
        assert_eq!(segs[1].0, "rust");
        assert_eq!(segs[1].1.as_deref(), Some("let x = 1;\n"));
        assert_eq!(segs[2].1, None);
        // Unterminated fence: still streaming, so it stays text.
        let segs = split_fences("x\n```sh\nls");
        assert!(segs.iter().all(|s| s.1.is_none()), "{segs:?}");
        let text: String = segs.iter().map(|s| s.0.as_str()).collect();
        assert!(text.contains("```sh") && text.contains("ls"), "{text}");
    }

    #[test]
    fn clicking_a_code_block_copies_it() {
        let mut t = Tui::new("h".into());
        t.push_stream("```sh\nls\n```");
        t.commit_stream();
        assert!(t.display.back().unwrap().copy.is_some());
        assert!(joined(&t.display.back().unwrap().lines[0]).contains("[copy]"));
        // 10 rows, one 2-line block: header is row 7.
        t.on_mouse(mouse(MouseButton::Left, 1, 7), 10, 40);
        assert!(t.status.contains("copiado"), "{}", t.status);
    }

    #[test]
    fn footer_shows_context_speed_tokens_cost_and_cache() {
        let mut t = Tui::new("h".into());
        t.on_event(AgentEvent::Metrics(crate::core::Metrics {
            context_tokens: 1603,
            speed_tps: 42.4,
            in_tokens: 12_300,
            out_tokens: 2_100,
            cache_hit: 1408,
            cache_miss: 195,
            cost_usd: 0.0012,
        }));
        let footer = &t.frame(10, 120)[9];
        assert!(footer.contains("ctx 1.6k"), "{footer}");
        assert!(footer.contains("42t/s"), "{footer}");
        assert!(footer.contains("in 12.3k out 2.1k"), "{footer}");
        assert!(footer.contains("$0.0012"), "{footer}");
        assert!(footer.contains("cache 87%"), "{footer}");
        assert!(footer.contains("MiB"), "{footer}");
        // Narrow terminals keep the metrics and cut the status instead.
        let narrow = &t.frame(10, 60)[9];
        assert!(narrow.contains("$0.0012"), "{narrow}");
        assert_eq!(fmt_tokens(923), "923");
        assert_eq!(fmt_tokens(1_234_567), "1.2M");
    }

    #[test]
    fn cursor_follows_input_and_scrolls_horizontally() {
        let mut t = Tui::new("h".into());
        for c in "abcdefghij".chars() {
            t.handle_key(Key::Char(c));
        }
        let rows = 10;
        let cols = 8;
        let (r, c) = t.cursor(rows, cols);
        assert_eq!(r, rows - 1);
        assert!(c <= cols, "cursor inside the screen: {c}");
        let f = t.frame(rows, cols);
        assert!(
            f[rows - 2].contains('j'),
            "the visible window follows the cursor: {:?}",
            f[rows - 2]
        );
    }

    #[test]
    fn events_feed_the_transcript() {
        let mut t = Tui::new("h".into());
        t.on_event(AgentEvent::Content("hola "));
        t.on_event(AgentEvent::ToolStart("bash"));
        t.on_event(AgentEvent::ToolDone {
            ok: true,
            preview: "ok",
        });
        t.on_event(AgentEvent::TurnDone);
        assert!(
            t.display
                .iter()
                .flat_map(|b| b.lines.iter())
                .any(|l| joined(l) == "hola"),
            "{:?}",
            t.display
        );
        assert!(
            t.display
                .iter()
                .flat_map(|b| b.lines.iter())
                .any(|l| joined(l).contains("bash")),
            "{:?}",
            t.display
        );
        assert_eq!(t.status, "listo");
    }

    struct Fake {
        model: String,
        effort: Effort,
        images: bool,
        cleared: bool,
        plan: bool,
    }

    impl Fake {
        fn new() -> Fake {
            Fake {
                model: "deepseek-flash".into(),
                effort: Effort::High,
                images: false,
                cleared: false,
                plan: false,
            }
        }
    }

    impl CommandHost for Fake {
        fn model(&self) -> &str {
            &self.model
        }
        fn set_model(&mut self, model: &str) -> Result<()> {
            crate::check_model_switch(model, self.images)?;
            self.model = model.to_string();
            Ok(())
        }
        fn effort(&self) -> Effort {
            self.effort
        }
        fn set_effort(&mut self, effort: Effort) {
            self.effort = effort;
        }
        fn status(&self) -> String {
            format!("status {} {}", self.model, self.effort.as_str())
        }
        fn plan_mode(&self) -> bool {
            self.plan
        }
        fn set_plan_mode(&mut self, on: bool) {
            self.plan = on;
        }
        fn models(&self) -> Result<String> {
            Ok("modelos:\n* deepseek-flash · ctx 1.0M · tools".into())
        }
        fn session_list(&self) -> Result<String> {
            Ok("sesiones:\n  default [actual]\n  otra [locked]".into())
        }
        fn switch_session(&mut self, name: Option<&str>) -> Result<String> {
            if name == Some("ocupada") {
                return Err(Error::Session(
                    "ocupada is locked by another process".into(),
                ));
            }
            Ok(format!("sesión: {}", name.unwrap_or("default")))
        }
        fn new_session(&mut self, name: &str) -> Result<String> {
            Ok(format!("sesión nueva: {name}"))
        }
        fn rename_session(&mut self, old: &str, new: &str) -> Result<String> {
            if old == "activa" {
                return Err(Error::Config("cannot rename the active session".into()));
            }
            Ok(format!("sesión {old} renombrada a {new}"))
        }
        fn clear(&mut self) -> Result<String> {
            self.cleared = true;
            Ok("archivado".into())
        }
        fn compact(&mut self) -> Result<usize> {
            Ok(2)
        }
        fn undo(&mut self) -> Result<usize> {
            Ok(3)
        }
    }

    fn run_cmd(input: &str, host: &mut Fake) -> (bool, String) {
        let mut out = String::new();
        let cmd = parse_command(input).unwrap();
        let quit = execute_command(cmd, host, &mut |t| {
            out.push_str(t);
            out.push('\n');
        });
        (quit, out)
    }

    #[test]
    fn parses_every_command() {
        assert_eq!(parse_command("help").unwrap(), Command::Help);
        assert_eq!(parse_command("model").unwrap(), Command::Model(None));
        assert_eq!(
            parse_command("model pro").unwrap(),
            Command::Model(Some("pro".into()))
        );
        assert_eq!(
            parse_command("model pro extra").unwrap(),
            Command::Model(Some("pro".into()))
        );
        assert_eq!(
            parse_command("effort low").unwrap(),
            Command::Effort(Some("low".into()))
        );
        assert_eq!(parse_command("status").unwrap(), Command::Status);
        assert_eq!(parse_command("plan").unwrap(), Command::Plan(None));
        assert_eq!(
            parse_command("plan off").unwrap(),
            Command::Plan(Some("off".into()))
        );
        assert_eq!(parse_command("session").unwrap(), Command::Session(None));
        assert_eq!(
            parse_command("session new trabajo").unwrap(),
            Command::Session(Some("new trabajo".into()))
        );
        assert_eq!(parse_command("models").unwrap(), Command::Models);
        assert_eq!(parse_command("rename").unwrap(), Command::Rename(None));
        assert_eq!(
            parse_command("rename vieja nueva").unwrap(),
            Command::Rename(Some("vieja nueva".into()))
        );
        assert_eq!(parse_command("undo").unwrap(), Command::Undo);
        assert_eq!(parse_command("compact").unwrap(), Command::Compact);
        assert_eq!(parse_command("clear").unwrap(), Command::Clear);
        assert_eq!(parse_command("exit").unwrap(), Command::Exit);
        assert_eq!(parse_command("quit").unwrap(), Command::Exit);
        assert!(parse_command("nope").is_err());
        assert!(parse_command("").is_err());
    }

    #[test]
    fn executes_every_command() {
        let mut host = Fake::new();
        let (quit, out) = run_cmd("help", &mut host);
        assert!(!quit);
        assert!(out.contains("/model"));
        let (quit, _) = run_cmd("exit", &mut host);
        assert!(quit);
        let (_, out) = run_cmd("model", &mut host);
        assert!(out.contains("deepseek-flash"));
        let (_, out) = run_cmd("model pro", &mut host);
        assert!(out.contains("deepseek-v4-pro"));
        assert_eq!(host.model, "deepseek-v4-pro");
        let (_, out) = run_cmd("effort low", &mut host);
        assert!(out.contains("effort: low"));
        assert_eq!(host.effort, Effort::Low);
        let (_, out) = run_cmd("status", &mut host);
        assert!(out.contains("status deepseek-v4-pro low"));
        let (_, out) = run_cmd("clear", &mut host);
        assert!(host.cleared);
        assert!(out.contains("archivado"));
        let (_, out) = run_cmd("compact", &mut host);
        assert!(out.contains("compactado: 2"));
        let (_, out) = run_cmd("undo", &mut host);
        assert!(out.contains("deshecho"));

        let (_, out) = run_cmd("plan", &mut host);
        assert!(out.contains("ON"), "{out}");
        assert!(host.plan);
        let (_, out) = run_cmd("plan off", &mut host);
        assert!(out.contains("OFF"), "{out}");
        assert!(!host.plan);

        let (_, out) = run_cmd("session", &mut host);
        assert!(out.contains("[locked]"), "{out}");
        let (_, out) = run_cmd("session trabajo", &mut host);
        assert!(out.contains("sesión: trabajo"), "{out}");
        let (_, out) = run_cmd("session new otro", &mut host);
        assert!(out.contains("sesión nueva: otro"), "{out}");

        let (_, out) = run_cmd("models", &mut host);
        assert!(out.contains("deepseek-flash"), "{out}");
        let (_, out) = run_cmd("rename vieja nueva", &mut host);
        assert!(out.contains("renombrada a nueva"), "{out}");
        let (_, out) = run_cmd("rename sola", &mut host);
        assert!(out.contains("uso: /rename"), "{out}");
        let (_, out) = run_cmd("rename activa x", &mut host);
        assert!(out.contains("active session"), "{out}");
    }

    #[test]
    fn command_errors_are_reported_not_fatal() {
        let mut host = Fake::new();
        let (quit, out) = run_cmd("model deepseek-chat", &mut host);
        assert!(!quit);
        assert!(out.contains("retired"), "{out}");
        host.images = true;
        let (_, out) = run_cmd("model pro", &mut host);
        assert!(out.contains("does not support images"), "{out}");
        assert_eq!(host.model, "deepseek-flash", "model unchanged on error");
        let (_, out) = run_cmd("effort bogus", &mut host);
        assert!(out.contains("bad effort"), "{out}");
    }
}
