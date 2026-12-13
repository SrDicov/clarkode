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
mod render;
mod theme;

use input::{Key, Mouse, MouseButton, parse_key};
#[cfg(test)]
use render::{WindowRow, fmt_tokens, truncate};
use theme::Style;

const MAX_DISPLAY_LINES: usize = 4000;
/// Prompts kept for Up/Down; older ones are dropped.
const MAX_HISTORY: usize = 1000;
/// Command/argument suggestions live on the stack, never on the heap.
const MAX_POPUP_ITEMS: usize = 32;
/// Two presses of Ctrl-C or Esc within this window act as a confirm.
const DOUBLE_PRESS: Duration = Duration::from_secs(3);

const HELP: &str = "\
/help  /keys  /model <flash|pro>  /effort <none|low|high|max>  /status
/plan|/mode [on|off|toggle]  /session [list|new <n>|rm <n>|<n>]  /resume
/rename [<old>] <new>  /models  /img|/image <path>
/init  /learn <text>  /goal [<text>|off]  /permissions  /mcp [list|reload]
/undo  /compact  /clear|/new  /exit|/quit
type / for the palette · Tab completes · Enter sends · Ctrl-C cancels";

/// Full key map. One string, printed by `/keys` (and listed by /help).
pub const KEYS: &str = "\
Enter sends · Shift/Alt+Enter or Ctrl-J newline · \\ + Enter newline
/ palette · Tab completes · ↑/↓ popup, then history · Ctrl-N next
←/→ char · Alt/ Ctrl-←/→ word · Home/End line · Ctrl-Home/End draft
Ctrl-A/E line start/end · Ctrl-K kill to end · Ctrl-U to start
Ctrl-W previous word · Alt-D/Alt-Del next word · Ctrl-Y pastes
Ctrl-C clears the draft; empty twice exits · Ctrl-D delete or exit
Esc twice clears · Ctrl-O details · Shift-Tab plan · Ctrl-T effort
Ctrl-P model · Ctrl-L redraw · PgUp/PgDn scroll · wheel and click";
const SCROLL_STEP: usize = 5;
/// Bare Esc vs the start of a sequence: how long we wait for more bytes.
const ESC_WAIT: Duration = Duration::from_millis(20);
/// A partial escape that could still complete (CSI, mouse, paste): longer.
const SEQUENCE_WAIT: Duration = Duration::from_millis(200);
/// Minimum gap between streaming redraws.
const FRAME_INTERVAL: Duration = Duration::from_millis(16);
/// Longest escape sequence we buffer before giving up and treating it as Esc.
const MAX_KEY_SEQ: usize = 8;
/// If a paste stops arriving for this long, its end marker is lost: flush.
const PASTE_WATCHDOG: Duration = Duration::from_millis(100);
/// Cap for one pasted text.
const MAX_PASTE: usize = 1 << 20;
/// Private-use range used for atomic paste tokens (one char each).
const PASTE_BASE: u32 = 0xE000;
const MAX_PASTES: usize = 6400;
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

/// Stack-only suggestion list: the `/` palette is rebuilt every frame, so it
/// must not allocate. `rank` orders exact names, prefixes and subsequences.
#[derive(Clone, Copy)]
struct Popup {
    items: [(&'static str, &'static str); MAX_POPUP_ITEMS],
    len: usize,
}

impl Popup {
    fn empty() -> Popup {
        Popup {
            items: [("", ""); MAX_POPUP_ITEMS],
            len: 0,
        }
    }

    fn push(&mut self, item: (&'static str, &'static str)) {
        if self.len < MAX_POPUP_ITEMS {
            self.items[self.len] = item;
            self.len += 1;
        }
    }

    fn len(&self) -> usize {
        self.len
    }

    fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn get(&self, i: usize) -> Option<(&'static str, &'static str)> {
        (i < self.len).then(|| self.items[i])
    }
}

/// 0 = exact (any case), 1 = prefix, 2 = letters in order, None = no match.
fn fuzzy_rank(name: &str, frag: &[char]) -> Option<u8> {
    if frag.is_empty() {
        return Some(2);
    }
    let mut chars = name.chars();
    let mut exact = true;
    for f in frag {
        match chars.next() {
            Some(c) if c.eq_ignore_ascii_case(f) => {}
            _ => {
                exact = false;
                break;
            }
        }
    }
    if exact && chars.next().is_none() {
        return Some(0);
    }
    if frag.len() <= name.chars().count()
        && name
            .chars()
            .zip(frag)
            .all(|(c, f)| c.eq_ignore_ascii_case(f))
    {
        return Some(1);
    }
    let mut want = frag.iter();
    let mut next = want.next();
    for c in name.chars() {
        if let Some(f) = next
            && c.eq_ignore_ascii_case(f)
        {
            next = want.next();
        }
    }
    next.is_none().then_some(2)
}

/// Terminals where the Kitty keyboard protocol is safe to enable. `foot` is
/// not on the list: CSI-u is parsed if it arrives, but we do not push a mode
/// that terminal may only half support. Env only, never a query.
fn kitty_allowlisted(term: &str, program: &str) -> bool {
    let term = term.to_ascii_lowercase();
    let program = program.to_ascii_lowercase();
    ["kitty", "wezterm", "ghostty"]
        .iter()
        .any(|t| term.contains(t) || program.contains(t))
}

fn take_resized() -> bool {
    RESIZED.swap(false, std::sync::atomic::Ordering::SeqCst)
}

// Async-signal-safe: a lock-free atomic store only.
extern "C" fn on_sigwinch(_sig: libc::c_int) {
    RESIZED.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Split raw assistant text into plain segments and fenced code segments.
/// `None` code = plain Markdown text.
/// Byte length of the first complete Markdown block: it ends at a blank line
/// outside an open fence. `None` means the stream is still inside a block.
fn closed_block_len(s: &str) -> Option<usize> {
    let mut fence = false;
    let mut pos = 0;
    for line in s.split_inclusive('\n') {
        if line.trim_start().starts_with("```") {
            fence = !fence;
        }
        pos += line.len();
        if !fence && line.trim().is_empty() {
            return Some(pos);
        }
    }
    None
}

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
    /// Last text removed by Ctrl-K/U/W; Ctrl-Y inserts it again.
    yank: String,
    /// First Ctrl-C / Esc press, for the confirm-on-double-press hint.
    last_ctrl_c: Option<Instant>,
    last_esc: Option<Instant>,
    last_usage: Option<crate::core::Usage>,
    metrics: crate::core::Metrics,
    plan: bool,
    rss_kb: u64,
    /// Bytes typed during a turn that do not yet form a complete key.
    pending_input: Vec<u8>,
    /// Complete keys from during a turn, applied to the composer after it.
    queued: Vec<Key>,
    /// Selected row of the `/` popup.
    popup_sel: usize,
    /// Large pasted texts, referenced from the composer by one sentinel char.
    pastes: Vec<String>,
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
            status: "ready".into(),
            yank: String::new(),
            last_ctrl_c: None,
            last_esc: None,
            last_usage: None,
            metrics: crate::core::Metrics::default(),
            plan: false,
            rss_kb: 0,
            pending_input: Vec::new(),
            queued: Vec::new(),
            popup_sel: 0,
            pastes: Vec::new(),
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

    /// Commands or first-argument suggestions for what is typed. Returned by
    /// value on the stack: called several times per frame, never allocates.
    fn popup(&self) -> Popup {
        let mut p = Popup::empty();
        if self.input.first() != Some(&'/') {
            return p;
        }
        match self.input.iter().position(|c| c.is_whitespace()) {
            None => {
                let frag = &self.input[1..];
                for rank in 0..=2u8 {
                    for (name, desc) in COMMANDS {
                        if fuzzy_rank(name, frag) == Some(rank) {
                            p.push((name, desc));
                        }
                    }
                }
            }
            Some(ws) => {
                // Suggestions cover the first argument only; a second token
                // means the user knows what to type.
                if self.input[ws + 1..].iter().any(|c| c.is_whitespace()) {
                    return p;
                }
                let frag = &self.input[ws + 1..];
                let cmd = &self.input[1..ws];
                for (name, args) in ARGS {
                    if cmd.len() != name.len() {
                        continue;
                    }
                    let same = cmd.iter().enumerate().all(|(i, c)| {
                        name.as_bytes()
                            .get(i)
                            .is_some_and(|b| (*b as char).eq_ignore_ascii_case(c))
                    });
                    if !same {
                        continue;
                    }
                    for rank in 0..=2u8 {
                        for (arg, desc) in *args {
                            if fuzzy_rank(arg, frag) == Some(rank) {
                                p.push((arg, desc));
                            }
                        }
                    }
                }
            }
        }
        p
    }

    /// True while the palette is completing a command name, not an argument.
    fn popup_is_command(&self) -> bool {
        self.input.first() == Some(&'/') && !self.input.iter().any(|c| c.is_whitespace())
    }

    /// Insert the highlighted suggestion. Only runs on Tab/Enter, so the
    /// small format! allocation is off the per-frame path.
    fn complete_popup(&mut self) -> bool {
        let popup = self.popup();
        if popup.is_empty() {
            return false;
        }
        let (name, _) = popup
            .get(self.popup_sel.min(popup.len().saturating_sub(1)))
            .unwrap_or(("", ""));
        if self.popup_is_command() {
            self.input = format!("/{name} ").chars().collect();
        } else {
            let ws = self
                .input
                .iter()
                .position(|c| c.is_whitespace())
                .unwrap_or(0);
            let cmd: String = self.input[1..ws].iter().collect();
            self.input = format!("/{cmd} {name} ").chars().collect();
        }
        self.cursor = self.input.len();
        self.popup_sel = 0;
        true
    }

    /// The typed token already names the highlighted suggestion, so Enter
    /// submits instead of completing.
    fn popup_exact(&self) -> bool {
        let popup = self.popup();
        let start = if self.popup_is_command() {
            1
        } else {
            self.input
                .iter()
                .position(|c| c.is_whitespace())
                .map(|i| i + 1)
                .unwrap_or(self.input.len())
        };
        let typed = &self.input[start..];
        popup
            .get(self.popup_sel.min(popup.len().saturating_sub(1)))
            .is_some_and(|(name, _)| name.chars().eq(typed.iter().copied()))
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
            self.push_error("usage: /img <path>");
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
            media::Preview::Card(card) => {
                // A clickable file:// link where the terminal supports OSC 8.
                let abs = std::fs::canonicalize(path.trim())
                    .unwrap_or_else(|_| std::path::PathBuf::from(path.trim()));
                self.push_block(Block::plain(markdown::StyledLine {
                    spans: vec![markdown::Span {
                        style: Style::Dim,
                        text: card,
                        link: Some(format!("file://{}", abs.display())),
                    }],
                }));
            }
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

    /// Short pastes go in literally; a big one becomes one atomic token that
    /// a single backspace removes and that expands again on submit.
    pub fn insert_paste(&mut self, text: &str) {
        let idx = self.pastes.len();
        if (text.lines().count() > 5 || text.len() > 2048) && idx < MAX_PASTES {
            let c = char::from_u32(PASTE_BASE + idx as u32).unwrap_or('¶');
            self.pastes.push(text.to_string());
            self.input.insert(self.cursor, c);
            self.cursor += 1;
        } else {
            self.insert_text(text);
        }
    }

    fn paste_token(c: char) -> Option<usize> {
        let idx = (c as u32).checked_sub(PASTE_BASE)? as usize;
        (idx < MAX_PASTES).then_some(idx)
    }

    /// The text behind a sentinel, or the char itself.
    fn expand(&self, c: char) -> String {
        match Self::paste_token(c) {
            Some(i) if i < self.pastes.len() => self.pastes[i].clone(),
            _ => c.to_string(),
        }
    }

    pub fn push_stream(&mut self, s: &str) {
        self.stream.push_str(s);
        self.freeze_closed_blocks();
        self.scroll = 0;
    }

    /// Move every completed Markdown block (blank-line separated, fences
    /// closed) from the in-flight stream to the transcript, rendering it once.
    /// Only the open tail is re-rendered per frame.
    fn freeze_closed_blocks(&mut self) {
        while let Some(cut) = closed_block_len(&self.stream) {
            let block: String = self.stream.drain(..cut).collect();
            for line in markdown::render(&block, self.cols) {
                self.push_block(Block::plain(line));
            }
        }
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
                self.status = "ready".into();
            }
        }
    }

    /// Start of the logical line containing byte-position `i` (char index).
    fn line_start_at(&self, i: usize) -> usize {
        self.input[..i]
            .iter()
            .rposition(|c| *c == '\n')
            .map(|p| p + 1)
            .unwrap_or(0)
    }

    /// End of the logical line containing `i`, excluding the newline.
    fn line_end_at(&self, i: usize) -> usize {
        self.input[i..]
            .iter()
            .position(|c| *c == '\n')
            .map(|p| i + p)
            .unwrap_or(self.input.len())
    }

    /// Start of the word before the cursor, skipping whitespace first.
    fn prev_word_start(&self) -> usize {
        let mut i = self.cursor;
        while i > 0 && self.input[i - 1].is_whitespace() {
            i -= 1;
        }
        while i > 0 && !self.input[i - 1].is_whitespace() {
            i -= 1;
        }
        i
    }

    /// End of the word after the cursor, skipping whitespace first.
    fn next_word_end(&self) -> usize {
        let n = self.input.len();
        let mut i = self.cursor;
        while i < n && self.input[i].is_whitespace() {
            i += 1;
        }
        while i < n && !self.input[i].is_whitespace() {
            i += 1;
        }
        i
    }

    /// Up/Down inside a multi-line draft, keeping the column when possible.
    /// False means the cursor is already on the first/last line.
    fn move_line(&mut self, up: bool) -> bool {
        let start = self.line_start_at(self.cursor);
        let col = self.cursor - start;
        if up {
            if start == 0 {
                return false;
            }
            let prev = self.line_start_at(start - 1);
            let len = (start - 1) - prev;
            self.cursor = prev + col.min(len);
        } else {
            let end = self.line_end_at(self.cursor);
            if end == self.input.len() {
                return false;
            }
            let next = end + 1;
            let len = self.line_end_at(next) - next;
            self.cursor = next + col.min(len);
        }
        true
    }

    /// Remove `from..to` into the one-slot yank buffer.
    fn kill(&mut self, from: usize, to: usize) {
        if from < to {
            self.yank = self.input[from..to].iter().collect();
            self.input.drain(from..to);
            self.cursor = from;
            self.popup_sel = 0;
        }
    }

    fn delete_word_before(&mut self) {
        let start = self.prev_word_start();
        self.kill(start, self.cursor);
    }

    fn delete_word_after(&mut self) {
        let end = self.next_word_end();
        self.kill(self.cursor, end);
    }

    fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let idx = match self.hist_idx {
            Some(i) => i.saturating_sub(1),
            None => self.history.len() - 1,
        };
        self.hist_idx = Some(idx);
        self.input = self.history[idx].chars().collect();
        self.cursor = self.input.len();
    }

    fn history_next(&mut self) {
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
    }

    pub fn handle_key(&mut self, key: Key) -> Action {
        // An ordinary key breaks a pending double-press confirmation.
        if !matches!(key, Key::CtrlC | Key::Esc) {
            self.last_ctrl_c = None;
            self.last_esc = None;
        }
        match key {
            Key::Char(c) => {
                self.input.insert(self.cursor, c);
                self.cursor += 1;
                self.popup_sel = 0;
                Action::None
            }
            Key::Backspace | Key::AltBackspace => {
                if key == Key::AltBackspace {
                    self.delete_word_before();
                } else if self.cursor > 0 {
                    self.cursor -= 1;
                    self.input.remove(self.cursor);
                }
                self.popup_sel = 0;
                Action::None
            }
            Key::Delete => {
                if self.cursor < self.input.len() {
                    self.input.remove(self.cursor);
                }
                self.popup_sel = 0;
                Action::None
            }
            Key::Left | Key::CtrlB => {
                self.cursor = self.cursor.saturating_sub(1);
                Action::None
            }
            Key::Right | Key::CtrlF => {
                self.cursor = (self.cursor + 1).min(self.input.len());
                Action::None
            }
            Key::AltB | Key::CtrlLeft | Key::AltLeft => {
                self.cursor = self.prev_word_start();
                Action::None
            }
            Key::AltF | Key::CtrlRight | Key::AltRight => {
                self.cursor = self.next_word_end();
                Action::None
            }
            Key::Home | Key::CtrlA => {
                self.cursor = self.line_start_at(self.cursor);
                Action::None
            }
            Key::End | Key::CtrlE => {
                self.cursor = self.line_end_at(self.cursor);
                Action::None
            }
            Key::CtrlHome => {
                self.cursor = 0;
                Action::None
            }
            Key::CtrlEnd => {
                self.cursor = self.input.len();
                Action::None
            }
            Key::CtrlW => {
                self.delete_word_before();
                Action::None
            }
            Key::AltD | Key::AltDelete => {
                self.delete_word_after();
                Action::None
            }
            Key::CtrlK => {
                let end = self.line_end_at(self.cursor);
                self.kill(self.cursor, end);
                Action::None
            }
            Key::CtrlU => {
                let start = self.line_start_at(self.cursor);
                self.kill(start, self.cursor);
                Action::None
            }
            Key::CtrlY => {
                let yank = std::mem::take(&mut self.yank);
                let n = yank.chars().count();
                self.input.splice(self.cursor..self.cursor, yank.chars());
                self.cursor += n;
                self.yank = yank;
                Action::None
            }
            Key::Up => {
                if !self.popup().is_empty() {
                    self.popup_sel = self.popup_sel.saturating_sub(1);
                } else if !self.move_line(true) {
                    if self.cursor > 0 {
                        self.cursor = 0;
                    } else {
                        self.history_prev();
                    }
                }
                Action::None
            }
            Key::Down => {
                if !self.popup().is_empty() {
                    let n = self.popup().len();
                    self.popup_sel = (self.popup_sel + 1).min(n.saturating_sub(1));
                } else if !self.move_line(false) {
                    if self.cursor < self.input.len() {
                        self.cursor = self.input.len();
                    } else {
                        self.history_next();
                    }
                }
                Action::None
            }
            Key::CtrlN => {
                self.history_next();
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
            Key::Newline => {
                self.input.insert(self.cursor, '\n');
                self.cursor += 1;
                self.popup_sel = 0;
                Action::None
            }
            Key::Enter => {
                // `\` + Enter inserts a newline in every terminal.
                if self.cursor > 0 && self.input[self.cursor - 1] == '\\' {
                    self.cursor -= 1;
                    self.input.remove(self.cursor);
                    self.input.insert(self.cursor, '\n');
                    self.cursor += 1;
                    self.popup_sel = 0;
                    return Action::None;
                }
                if !self.popup().is_empty() && !self.popup_exact() {
                    self.complete_popup();
                    return Action::None;
                }
                if self.input.is_empty() {
                    Action::None
                } else {
                    Action::Submit
                }
            }
            Key::Tab => {
                self.complete_popup();
                Action::None
            }
            Key::BackTab => {
                if self.popup().is_empty() {
                    Action::TogglePlan
                } else {
                    self.popup_sel = self.popup_sel.saturating_sub(1);
                    Action::None
                }
            }
            Key::CtrlT => Action::CycleEffort,
            Key::CtrlP => {
                if self.input.is_empty() {
                    self.input = "/model ".chars().collect();
                    self.cursor = self.input.len();
                    self.popup_sel = 0;
                }
                Action::None
            }
            Key::CtrlD => {
                if self.input.is_empty() {
                    Action::Quit
                } else {
                    if self.cursor < self.input.len() {
                        self.input.remove(self.cursor);
                    }
                    Action::None
                }
            }
            Key::CtrlC => {
                if self.input.is_empty() {
                    if self
                        .last_ctrl_c
                        .take()
                        .is_some_and(|t| t.elapsed() < DOUBLE_PRESS)
                    {
                        return Action::Quit;
                    }
                    self.last_ctrl_c = Some(Instant::now());
                    self.status = "press Ctrl-C again to exit".into();
                } else {
                    self.input.clear();
                    self.cursor = 0;
                    self.last_ctrl_c = None;
                }
                Action::None
            }
            Key::CtrlO => {
                self.details = !self.details;
                Action::None
            }
            Key::CtrlL => {
                self.status = "redrawn".into();
                Action::None
            }
            Key::Esc => {
                if !self.popup().is_empty() {
                    self.input.clear();
                    self.cursor = 0;
                    self.last_esc = None;
                } else if !self.input.is_empty() {
                    if self
                        .last_esc
                        .take()
                        .is_some_and(|t| t.elapsed() < DOUBLE_PRESS)
                    {
                        self.input.clear();
                        self.cursor = 0;
                        self.status = "ready".into();
                    } else {
                        self.last_esc = Some(Instant::now());
                        self.status = "press Esc again to clear".into();
                    }
                }
                Action::None
            }
            Key::CtrlZ | Key::Mouse(_) | Key::Resize => Action::None,
        }
    }

    pub fn take_prompt(&mut self) -> String {
        let prompt: String = self.input.iter().map(|c| self.expand(*c)).collect();
        self.pastes.clear();
        self.history.push(prompt.clone());
        if self.history.len() > MAX_HISTORY {
            self.history.drain(..self.history.len() - MAX_HISTORY);
        }
        self.hist_idx = None;
        self.input.clear();
        self.cursor = 0;
        prompt
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    None,
    Submit,
    Quit,
    /// Shift-Tab: flip plan (read-only) mode.
    TogglePlan,
    /// Ctrl-T: cycle reasoning effort.
    CycleEffort,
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
        if kitty_allowlisted(
            &std::env::var("TERM").unwrap_or_default(),
            &std::env::var("TERM_PROGRAM").unwrap_or_default(),
        ) {
            // Disambiguated keys, so Shift+Enter is a real newline.
            out.write_all(b"\x1b[>1u")?;
        }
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
            if input::could_extend(&buf) {
                // Bare Esc vs the start of a sequence: wait briefly, but a
                // plausible prefix (CSI, mouse, paste) gets a longer window.
                let wait = if buf.len() == 1 {
                    ESC_WAIT
                } else {
                    SEQUENCE_WAIT
                };
                match transport::wait_fd(0, libc::POLLIN, wait) {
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

/// Every slash command with a one-line description. The parser below is the
/// source of truth for behaviour; a test keeps this table in sync.
pub const COMMANDS: &[(&str, &str)] = &[
    ("help", "help and key bindings"),
    ("keys", "full key map"),
    ("version", "installed version"),
    ("model", "model: flash|pro|<name>"),
    ("effort", "effort: none|low|high|max"),
    ("plan", "read-only mode on|off|toggle"),
    ("session", "list|new|rm|switch session"),
    ("rename", "rename the current session or <old> <new>"),
    ("models", "models the endpoint advertises"),
    ("img", "preview an image (alias image)"),
    (
        "init",
        "create .clarkode/config.json and AGENTS.md if missing",
    ),
    ("learn", "append a note to AGENTS.md"),
    ("goal", "goal: /goal [<text>|off]"),
    ("permissions", "current profile and permissions"),
    ("mcp", "MCP servers: list|reload"),
    ("status", "session status"),
    ("undo", "undo the last turn"),
    ("compact", "compact the history"),
    ("clear", "archive and open a new session (alias new)"),
    ("exit", "exit (alias quit)"),
];

/// First-argument suggestions for the palette. Static: no allocation.
const ARGS: &[(&str, &[(&str, &str)])] = &[
    (
        "model",
        &[("flash", "fast and cheap"), ("pro", "more reasoning")],
    ),
    (
        "effort",
        &[
            ("none", "no reasoning"),
            ("low", "short reasoning"),
            ("high", "normal reasoning"),
            ("max", "maximum reasoning"),
        ],
    ),
    (
        "plan",
        &[
            ("on", "read-only"),
            ("off", "normal access"),
            ("toggle", "toggle"),
        ],
    ),
    (
        "session",
        &[
            ("list", "list sessions"),
            ("new", "create a session"),
            ("rm", "delete a session"),
        ],
    ),
    (
        "mcp",
        &[("list", "servers and tools"), ("reload", "reconnect")],
    ),
    ("goal", &[("off", "clear the goal")]),
];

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
    Init,
    Learn(Option<String>),
    Goal(Option<String>),
    Permissions,
    Mcp(Option<String>),
    Keys,
    Version,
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
        "keys" | "keymap" => Command::Keys,
        "version" | "about" => Command::Version,
        "model" => Command::Model(first()),
        "effort" => Command::Effort(first()),
        "status" => Command::Status,
        "plan" | "mode" => Command::Plan(if rest.is_empty() {
            None
        } else {
            Some(rest.to_string())
        }),
        "session" | "sessions" | "resume" => Command::Session(if rest.is_empty() {
            None
        } else {
            Some(rest.to_string())
        }),
        "models" => Command::Models,
        "img" | "image" => Command::Img(if rest.is_empty() {
            None
        } else {
            Some(rest.to_string())
        }),
        "rename" => Command::Rename(if rest.is_empty() {
            None
        } else {
            Some(rest.to_string())
        }),
        "init" => Command::Init,
        "permissions" => Command::Permissions,
        "mcp" => Command::Mcp(if rest.is_empty() {
            None
        } else {
            Some(rest.to_string())
        }),
        "learn" => Command::Learn(if rest.is_empty() {
            None
        } else {
            Some(rest.to_string())
        }),
        "goal" => Command::Goal(if rest.is_empty() {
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
                "unknown command /{other}; try /help"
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
    fn rename_current(&mut self, new: &str) -> Result<String>;
    fn remove_session(&mut self, name: &str) -> Result<String>;
    fn clear(&mut self) -> Result<String>;
    fn compact(&mut self) -> Result<usize>;
    fn undo(&mut self) -> Result<usize>;
    fn init_project(&mut self) -> Result<String>;
    fn learn(&mut self, fact: &str) -> Result<String>;
    fn goal_text(&self) -> String;
    fn set_goal(&mut self, goal: Option<&str>) -> Result<String>;
    fn permissions_report(&self) -> String;
    fn mcp_list(&self) -> String;
    fn mcp_reload(&mut self) -> Result<String>;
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
    fn rename_current(&mut self, new: &str) -> Result<String> {
        Agent::rename_current(self, new)
    }
    fn remove_session(&mut self, name: &str) -> Result<String> {
        Agent::remove_session(self, name)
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
    fn init_project(&mut self) -> Result<String> {
        Agent::init_project(self)
    }
    fn learn(&mut self, fact: &str) -> Result<String> {
        Agent::learn(self, fact)
    }
    fn goal_text(&self) -> String {
        Agent::goal_text(self)
    }
    fn set_goal(&mut self, goal: Option<&str>) -> Result<String> {
        Agent::set_goal(self, goal)
    }
    fn permissions_report(&self) -> String {
        Agent::permissions_report(self)
    }
    fn mcp_list(&self) -> String {
        Agent::mcp_list(self)
    }
    fn mcp_reload(&mut self) -> Result<String> {
        Agent::mcp_reload(self)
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
        Command::Keys => Ok(KEYS.to_string()),
        Command::Version => Ok(format!("clarkode {}", crate::VERSION)),
        Command::Model(None) => Ok(format!("model: {}", host.model())),
        Command::Model(Some(m)) => crate::parse_model(&m).and_then(|m| {
            host.set_model(&m)?;
            Ok(format!("model: {m} (server cache is per model)"))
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
            Some(rest) if rest.starts_with("rm ") => host.remove_session(rest[3..].trim()),
            Some(rest) if rest == "new" || rest == "rm" => {
                Err(Error::Config(format!("usage: /session {rest} <name>")))
            }
            Some(name) => host.switch_session(Some(name)),
        },
        Command::Rename(arg) => {
            let mut it = arg.as_deref().unwrap_or("").split_whitespace();
            match (it.next(), it.next(), it.next()) {
                (Some(new), None, None) => host.rename_current(new),
                (Some(old), Some(new), None) => host.rename_session(old, new),
                _ => Err(Error::Config(
                    "usage: /rename <new> | /rename <old> <new>".into(),
                )),
            }
        }
        Command::Clear => host
            .clear()
            .map(|p| format!("session cleared; log archived at {p}")),
        Command::Compact => host.compact().map(|n| match n {
            0 => "nothing to compact".to_string(),
            n => format!("compacted: {n} old messages removed"),
        }),
        Command::Undo => host.undo().map(|n| match n {
            0 => "nothing to undo".to_string(),
            n => format!("undid the last turn: {n} messages removed"),
        }),
        Command::Init => host.init_project(),
        Command::Permissions => Ok(host.permissions_report()),
        Command::Mcp(arg) => match arg.as_deref() {
            None | Some("list") => Ok(host.mcp_list()),
            Some("reload") => host.mcp_reload(),
            Some(other) => Err(Error::Config(format!(
                "usage: /mcp list|reload (got: {other})"
            ))),
        },
        Command::Learn(None) => Err(Error::Config("usage: /learn <text>".into())),
        Command::Learn(Some(fact)) => host.learn(&fact),
        Command::Goal(None) => Ok(host.goal_text()),
        Command::Goal(Some(g)) => {
            let g = g.trim();
            if g == "off" || g == "clear" || g == "none" {
                host.set_goal(None)
            } else {
                host.set_goal(Some(g))
            }
        }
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
    tui.push_line_styled(
        Style::Heading,
        format!(" clarkode {} · {}", crate::VERSION, agent.model()),
    );
    tui.push_line_styled(
        Style::Dim,
        " Enter sends · \\+Enter or Ctrl-J newline · / commands (Tab) · ↑/↓ history · Shift-Tab plan · Ctrl-T effort · Ctrl-C clears/2× exits",
    );

    loop {
        tui.set_plan(agent.plan_mode());
        tui.draw(&mut term)?;
        let key = match term.read_event() {
            Ok(Event::Key(k)) => k,
            Ok(Event::Paste(text)) => {
                tui.insert_paste(&text);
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
            Action::TogglePlan => {
                let on = !agent.plan_mode();
                agent.set_plan_mode(on);
                tui.set_plan(on);
                tui.status = if on {
                    "plan ON · solo lectura".into()
                } else {
                    "plan OFF".into()
                };
            }
            Action::CycleEffort => {
                let next = agent.effort().cycle();
                agent.set_effort(next);
                tui.status = format!("effort: {}", next.as_str());
            }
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
                tui.status = "generating…".into();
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
                tui.status = "ready".into();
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
        assert_eq!(truncate("ñá😀x", 2), "ñá");

        let mut t = Tui::new("h".into());
        for c in "hola ñandú".chars() {
            t.handle_key(Key::Char(c));
        }
        t.handle_key(Key::CtrlW);
        assert_eq!(t.input.iter().collect::<String>(), "hola ");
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
        assert_eq!(
            t.input.iter().collect::<String>(),
            "a",
            "Ctrl-U kills to the start of the line"
        );
        t.handle_key(Key::CtrlK);
        assert!(t.input.is_empty());
        assert_eq!(
            t.handle_key(Key::Enter),
            Action::None,
            "empty line does not submit"
        );
        t.handle_key(Key::Char('x'));
        assert_eq!(t.handle_key(Key::Enter), Action::Submit);
        t.take_prompt();
        t.handle_key(Key::Up);
        assert_eq!(t.input.iter().collect::<String>(), "x");
        t.handle_key(Key::Up);
        assert_eq!(t.cursor, 0, "Up again moves to the start of the draft");
        t.handle_key(Key::Down);
        assert_eq!(t.cursor, t.input.len(), "Down moves to the end first");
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
    fn ctrl_o_toggles_details() {
        let mut t = Tui::new("h".into());
        assert!(!t.details);
        t.handle_key(Key::CtrlO);
        assert!(t.details);
        t.handle_key(Key::CtrlO);
        assert!(!t.details);
    }

    #[test]
    fn fuzz_render_never_panics() {
        let mut st = 0x0bad_cafe_1234_5678u64;
        let mut t = Tui::new("h".into());
        for _ in 0..5000 {
            let len = (crate::core::test_rand(&mut st) % 120) as usize;
            let text: String = (0..len)
                .map(|_| {
                    char::from_u32((crate::core::test_rand(&mut st) % 0x3000) as u32).unwrap_or('x')
                })
                .collect();
            let cols = (crate::core::test_rand(&mut st) % 60 + 1) as usize;
            let rows = (crate::core::test_rand(&mut st) % 30 + 3) as usize;
            t.push_line(text.clone());
            t.push_stream(&text);
            let _ = t.frame_styled(rows, cols);
            let _ = t.window(rows - 3, cols);
            t.commit_stream();
            if t.lines_total > 3500 {
                t.clear_display();
            }
        }
    }

    #[test]
    fn media_cards_link_to_the_file() {
        let mut t = Tui::new("h".into());
        t.show_media("/tmp/clarkode-no-such-file.jpg", 10);
        let span = &t.display.back().unwrap().lines[0].spans[0];
        assert_eq!(
            span.link.as_deref(),
            Some("file:///tmp/clarkode-no-such-file.jpg")
        );
        assert!(span.text.contains("no-such-file.jpg"), "{}", span.text);
        // An empty argument is a usage message, not a card.
        t.show_media("  ", 10);
        assert!(
            t.display.back().unwrap().lines[0].spans[0]
                .text
                .contains("usage:")
        );
    }

    #[test]
    fn long_pastes_are_one_atomic_token() {
        let mut t = Tui::new("h".into());
        let big = "linea\n".repeat(10);
        t.insert_paste(&big);
        assert_eq!(t.input.len(), 1, "one sentinel char");
        let shown = t
            .composer_rows(40)
            .iter()
            .map(joined)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(shown.contains("[pasted 10 lines]"), "{shown}");
        t.handle_key(Key::Backspace);
        assert!(t.input.is_empty(), "one backspace removes the paste");
        t.insert_paste(&big);
        assert_eq!(t.take_prompt(), big, "expanded on submit");
        assert!(t.pastes.is_empty(), "no leak after submit");
        t.insert_paste("dos\nlineas");
        assert!(t.input.len() > 1, "short pastes stay literal");
    }

    #[test]
    fn kitty_keyboard_only_on_known_terminals() {
        assert!(kitty_allowlisted("xterm-kitty", ""));
        assert!(kitty_allowlisted("", "WezTerm"));
        assert!(kitty_allowlisted("xterm-ghostty", ""));
        assert!(!kitty_allowlisted("foot", ""), "foot is not assumed");
        assert!(!kitty_allowlisted("xterm-256color", ""));
    }

    #[test]
    fn popup_filters_and_completes() {
        let mut t = Tui::new("h".into());
        t.handle_key(Key::Char('/'));
        assert!(t.popup().len() >= 5, "every command on a bare /");
        for c in "pla".chars() {
            t.handle_key(Key::Char(c));
        }
        let popup = t.popup();
        assert_eq!(popup.len(), 1);
        assert_eq!(popup.get(0).unwrap().0, "plan");
        t.handle_key(Key::Tab);
        assert_eq!(t.input.iter().collect::<String>(), "/plan ");
        assert_eq!(t.popup().len(), 3, "argument suggestions appear");
        assert_eq!(t.popup().get(0).unwrap().0, "on");
        // A fragment longer than any command matches nothing.
        for c in "xxxxxxxx".chars() {
            t.handle_key(Key::Char(c));
        }
        assert!(t.popup().is_empty());
        // Fuzzy: letters in order, exact names first.
        let mut t = Tui::new("h".into());
        for c in "/mdl".chars() {
            t.handle_key(Key::Char(c));
        }
        assert_eq!(t.popup().get(0).unwrap().0, "model");
        for c in " flash".chars() {
            t.handle_key(Key::Char(c));
        }
        assert_eq!(
            t.handle_key(Key::Enter),
            Action::Submit,
            "an exact argument submits"
        );
        // Escape clears an open popup line.
        let mut t = Tui::new("h".into());
        for c in "/he".chars() {
            t.handle_key(Key::Char(c));
        }
        t.handle_key(Key::Esc);
        assert!(t.input.is_empty());
        // The table and the parser cannot drift.
        for (name, _) in COMMANDS {
            assert!(
                parse_command(name).is_ok(),
                "table lists unparsable /{name}"
            );
        }
    }

    #[test]
    fn editor_moves_by_line_and_word_and_yank() {
        let mut t = Tui::new("h".into());
        t.insert_text("uno dos\ncuatro");
        // Ctrl-A/E act on the current line, not the whole draft.
        t.handle_key(Key::CtrlA);
        assert_eq!(t.cursor, 8);
        t.handle_key(Key::CtrlE);
        assert_eq!(t.cursor, 14);
        t.handle_key(Key::Up);
        assert_eq!(t.cursor, 6, "column 6 on the first line");
        t.handle_key(Key::Home);
        assert_eq!(t.cursor, 0);
        t.handle_key(Key::AltF);
        assert_eq!(t.cursor, 3);
        t.handle_key(Key::CtrlK);
        assert_eq!(t.input.iter().collect::<String>(), "uno\ncuatro");
        t.handle_key(Key::CtrlY);
        assert_eq!(t.input.iter().collect::<String>(), "uno dos\ncuatro");
        t.handle_key(Key::CtrlZ);
        assert_eq!(t.cursor, 7, "Ctrl-Z is not undo");
        // Word deletion and yank on a single line.
        let mut t = Tui::new("h".into());
        t.insert_text("uno dos");
        t.handle_key(Key::CtrlW);
        assert_eq!(t.input.iter().collect::<String>(), "uno ");
        t.handle_key(Key::CtrlY);
        assert_eq!(t.input.iter().collect::<String>(), "uno dos");
    }

    #[test]
    fn ctrl_c_and_esc_need_a_second_press() {
        let mut t = Tui::new("h".into());
        t.insert_text("borrador");
        assert_eq!(t.handle_key(Key::CtrlC), Action::None);
        assert!(t.input.is_empty(), "first Ctrl-C clears the draft");
        assert_eq!(t.handle_key(Key::CtrlC), Action::None);
        assert_eq!(t.handle_key(Key::CtrlC), Action::Quit);
        let mut t = Tui::new("h".into());
        t.insert_text("borrador");
        assert_eq!(t.handle_key(Key::Esc), Action::None);
        assert!(!t.input.is_empty(), "one Esc keeps the draft");
        assert_eq!(t.handle_key(Key::Esc), Action::None);
        assert!(t.input.is_empty());
        assert_eq!(t.handle_key(Key::BackTab), Action::TogglePlan);
        assert_eq!(t.handle_key(Key::CtrlT), Action::CycleEffort);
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
        assert!(t.status.contains("copied"), "{}", t.status);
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
        assert_eq!(t.status, "ready");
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
            Ok("models:\n* deepseek-flash · ctx 1.0M · tools".into())
        }
        fn session_list(&self) -> Result<String> {
            Ok("sessions:\n  default [current]\n  otra [locked]".into())
        }
        fn switch_session(&mut self, name: Option<&str>) -> Result<String> {
            if name == Some("ocupada") {
                return Err(Error::Session(
                    "ocupada is locked by another process".into(),
                ));
            }
            Ok(format!("session: {}", name.unwrap_or("default")))
        }
        fn new_session(&mut self, name: &str) -> Result<String> {
            Ok(format!("new session: {name}"))
        }
        fn rename_session(&mut self, old: &str, new: &str) -> Result<String> {
            Ok(format!("session {old} renamed to {new}"))
        }
        fn rename_current(&mut self, new: &str) -> Result<String> {
            Ok(format!("current session renamed to {new}"))
        }
        fn remove_session(&mut self, name: &str) -> Result<String> {
            if name == "actual" {
                return Err(Error::Config("cannot remove the active session".into()));
            }
            Ok(format!("session {name} deleted"))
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
        fn init_project(&mut self) -> Result<String> {
            Ok("init: fake".into())
        }
        fn learn(&mut self, fact: &str) -> Result<String> {
            if fact.trim().is_empty() {
                return Err(Error::Config("usage: /learn <text>".into()));
            }
            Ok(format!("aprendido en AGENTS.md: {fact}"))
        }
        fn goal_text(&self) -> String {
            "no goal (fake)".into()
        }
        fn set_goal(&mut self, goal: Option<&str>) -> Result<String> {
            Ok(match goal {
                Some(g) => format!("goal: {g} (fake)"),
                None => "goal cleared (fake)".into(),
            })
        }
        fn permissions_report(&self) -> String {
            "profile: default\npermissions: (fake)".into()
        }
        fn mcp_list(&self) -> String {
            "mcp: no servers (fake)".into()
        }
        fn mcp_reload(&mut self) -> Result<String> {
            Ok("mcp reloaded (fake)".into())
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
        assert_eq!(parse_command("init").unwrap(), Command::Init);
        assert_eq!(
            parse_command("learn usar tabs").unwrap(),
            Command::Learn(Some("usar tabs".into()))
        );
        assert_eq!(parse_command("learn").unwrap(), Command::Learn(None));
        assert_eq!(parse_command("goal").unwrap(), Command::Goal(None));
        assert_eq!(
            parse_command("goal terminar Fase 1").unwrap(),
            Command::Goal(Some("terminar Fase 1".into()))
        );
        assert_eq!(parse_command("permissions").unwrap(), Command::Permissions);
        assert_eq!(parse_command("mcp").unwrap(), Command::Mcp(None));
        assert_eq!(
            parse_command("mcp list").unwrap(),
            Command::Mcp(Some("list".into()))
        );
        assert_eq!(
            parse_command("mcp reload").unwrap(),
            Command::Mcp(Some("reload".into()))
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
        assert!(out.contains("archived"));
        let (_, out) = run_cmd("compact", &mut host);
        assert!(out.contains("compacted: 2"));
        let (_, out) = run_cmd("undo", &mut host);
        assert!(out.contains("undid"));

        let (_, out) = run_cmd("plan", &mut host);
        assert!(out.contains("ON"), "{out}");
        assert!(host.plan);
        let (_, out) = run_cmd("plan off", &mut host);
        assert!(out.contains("OFF"), "{out}");
        assert!(!host.plan);

        let (_, out) = run_cmd("session", &mut host);
        assert!(out.contains("[locked]"), "{out}");
        let (_, out) = run_cmd("session trabajo", &mut host);
        assert!(out.contains("session: trabajo"), "{out}");
        let (_, out) = run_cmd("session new otro", &mut host);
        assert!(out.contains("new session: otro"), "{out}");

        let (_, out) = run_cmd("models", &mut host);
        assert!(out.contains("deepseek-flash"), "{out}");
        let (_, out) = run_cmd("rename vieja nueva", &mut host);
        assert!(out.contains("renamed to nueva"), "{out}");
        let (_, out) = run_cmd("rename trabajo", &mut host);
        assert!(out.contains("current session renamed to trabajo"), "{out}");
        let (_, out) = run_cmd("session rm vieja", &mut host);
        assert!(out.contains("deleted"), "{out}");
        let (_, out) = run_cmd("session rm actual", &mut host);
        assert!(out.contains("active session"), "{out}");
        let (_, out) = run_cmd("session rm", &mut host);
        assert!(out.contains("usage: /session rm"), "{out}");
        let (_, out) = run_cmd("rename activa x", &mut host);
        assert!(out.contains("renamed to x"), "{out}");
        let (_, out) = run_cmd("init", &mut host);
        assert!(out.contains("init: fake"), "{out}");
        let (_, out) = run_cmd("permissions", &mut host);
        assert!(out.contains("profile: default"), "{out}");
        let (_, out) = run_cmd("learn", &mut host);
        assert!(out.contains("usage: /learn"), "{out}");
        let (_, out) = run_cmd("learn usar tabs", &mut host);
        assert!(out.contains("usar tabs"), "{out}");
        let (_, out) = run_cmd("goal", &mut host);
        assert!(out.contains("no goal"), "{out}");
        let (_, out) = run_cmd("goal terminar Fase 1", &mut host);
        assert!(out.contains("goal: terminar Fase 1"), "{out}");
        let (_, out) = run_cmd("goal off", &mut host);
        assert!(out.contains("goal cleared"), "{out}");
        let (_, out) = run_cmd("mcp", &mut host);
        assert!(out.contains("mcp:"), "{out}");
        let (_, out) = run_cmd("mcp list", &mut host);
        assert!(out.contains("no servers"), "{out}");
        let (_, out) = run_cmd("mcp reload", &mut host);
        assert!(out.contains("reloaded"), "{out}");
        let (_, out) = run_cmd("mcp foo", &mut host);
        assert!(out.contains("/mcp"), "{out}");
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
