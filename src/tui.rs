//! Minimal full-screen TUI: alternate screen, raw mode, ANSI redraw.
//!
//! One thread. The agent runs inline and streams into the transcript through a
//! sink; Ctrl-C stays a real SIGINT (ISIG is kept on) so it cancels the running
//! request through the transport self-pipe.

use std::io::{self, Write};
use std::time::{Duration, Instant};

use crate::core::{Error, Result};
use crate::transport;
use crate::{Agent, AgentEvent};

const MAX_DISPLAY_LINES: usize = 4000;

const HELP: &str = "\n/help  /model <flash|pro>  /effort <none|low|high|max>  /status\n/undo  /compact  /clear  /exit\nateclas: Enter envía · Ctrl-C cancela · PgUp/PgDn scroll · ↑/↓ historial · Ctrl-U/W borra · Ctrl-D sale";
const SCROLL_STEP: usize = 5;

/// Original termios, shared with the panic hook: with `panic = "abort"` the
/// `Drop` guard never runs, so the hook is the only chance to restore the tty.
static ORIG_TERMIOS: std::sync::Mutex<Option<libc::termios>> = std::sync::Mutex::new(None);
static RESIZED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn restore_terminal() {
    if let Ok(mut g) = ORIG_TERMIOS.lock()
        && let Some(orig) = g.take()
    {
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &orig) };
    }
    let mut out = io::stdout();
    let _ = out.write_all(b"\x1b[?1049l\x1b[?25h\r\n");
    let _ = out.flush();
}

fn take_resized() -> bool {
    RESIZED.swap(false, std::sync::atomic::Ordering::SeqCst)
}

extern "C" fn on_sigwinch(_sig: libc::c_int) {
    RESIZED.store(true, std::sync::atomic::Ordering::SeqCst);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Enter,
    Backspace,
    Delete,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    PgUp,
    PgDn,
    Tab,
    Esc,
    CtrlC,
    CtrlD,
    CtrlL,
    CtrlU,
    CtrlW,
    CtrlZ,
    Resize,
}

/// Parse one key from `input`. `None` means the sequence is incomplete.
pub fn parse_key(input: &[u8]) -> Option<(Key, usize)> {
    let b = *input.first()?;
    let key = match b {
        0x03 => (Key::CtrlC, 1),
        0x04 => (Key::CtrlD, 1),
        0x0c => (Key::CtrlL, 1),
        0x15 => (Key::CtrlU, 1),
        0x17 => (Key::CtrlW, 1),
        0x1a => (Key::CtrlZ, 1),
        b'\r' | b'\n' => (Key::Enter, 1),
        0x7f | 0x08 => (Key::Backspace, 1),
        b'\t' => (Key::Tab, 1),
        0x1b => {
            // CSI / SS3 sequences; bare ESC when nothing follows.
            let seq: &[(&[u8], Key)] = &[
                (b"\x1b[A", Key::Up),
                (b"\x1b[B", Key::Down),
                (b"\x1b[C", Key::Right),
                (b"\x1b[D", Key::Left),
                (b"\x1b[H", Key::Home),
                (b"\x1b[F", Key::End),
                (b"\x1b[1~", Key::Home),
                (b"\x1b[4~", Key::End),
                (b"\x1b[3~", Key::Delete),
                (b"\x1b[5~", Key::PgUp),
                (b"\x1b[6~", Key::PgDn),
                (b"\x1bOA", Key::Up),
                (b"\x1bOB", Key::Down),
                (b"\x1bOC", Key::Right),
                (b"\x1bOD", Key::Left),
            ];
            if let Some((full, key)) = seq.iter().find(|(full, _)| input.starts_with(full)) {
                (*key, full.len())
            } else if seq.iter().any(|(full, _)| full.starts_with(input)) {
                return None; // could still be a prefix
            } else {
                (Key::Esc, 1)
            }
        }
        b if b < 0x20 => return None,
        b if b < 0x80 => (Key::Char(b as char), 1),
        _ => {
            let want = match b {
                0xc0..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf7 => 4,
                _ => return None,
            };
            if input.len() < want {
                return None;
            }
            let s = std::str::from_utf8(&input[..want]).ok()?;
            (Key::Char(s.chars().next()?), want)
        }
    };
    Some(key)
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

fn truncate(s: &str, width: usize) -> String {
    s.chars().take(width).collect()
}

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    None,
    Submit,
    Quit,
}

pub struct Tui {
    header: String,
    display: Vec<String>,
    stream: String,
    input: Vec<char>,
    cursor: usize,
    history: Vec<String>,
    hist_idx: Option<usize>,
    scroll: usize,
    status: String,
    last_usage: Option<crate::core::Usage>,
    draw_error: Option<io::Error>,
}

impl Tui {
    pub fn new(header: String) -> Tui {
        Tui {
            header,
            display: Vec::new(),
            stream: String::new(),
            input: Vec::new(),
            cursor: 0,
            history: Vec::new(),
            hist_idx: None,
            scroll: 0,
            status: "listo".into(),
            last_usage: None,
            draw_error: None,
        }
    }

    fn trim_display(&mut self) {
        let over = self.display.len().saturating_sub(MAX_DISPLAY_LINES);
        if over > 0 {
            self.display.drain(..over);
        }
    }

    pub fn push_line(&mut self, s: impl Into<String>) {
        let s = s.into();
        for line in s.split('\n') {
            self.display.push(line.to_string());
        }
        self.trim_display();
        self.scroll = 0;
    }

    pub fn push_stream(&mut self, s: &str) {
        self.stream.push_str(s);
        self.scroll = 0;
    }

    pub fn commit_stream(&mut self) {
        if !self.stream.is_empty() {
            let s = std::mem::take(&mut self.stream);
            self.push_line(s);
        }
    }

    pub fn on_event(&mut self, ev: AgentEvent<'_>) {
        match ev {
            AgentEvent::Content(s) => self.push_stream(s),
            AgentEvent::Status(s) => self.status = s.to_string(),
            AgentEvent::ToolStart(name) => {
                self.commit_stream();
                self.push_line(format!("⚙ {name}"));
            }
            AgentEvent::ToolDone { ok, preview } => {
                self.push_line(format!("  {} {preview}", if ok { "✓" } else { "✗" }));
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
            Key::Tab | Key::Esc | Key::CtrlL | Key::CtrlZ | Key::Resize => Action::None,
        }
    }

    pub fn take_prompt(&mut self) -> String {
        let prompt: String = self.input.iter().collect();
        self.history.push(prompt.clone());
        self.hist_idx = None;
        self.input.clear();
        self.cursor = 0;
        prompt
    }

    fn input_offset(&self, cols: usize) -> usize {
        let avail = cols.saturating_sub(3).max(1);
        if self.cursor >= avail {
            self.cursor + 1 - avail
        } else {
            0
        }
    }

    fn visible(&self, height: usize, width: usize) -> Vec<String> {
        let stream = if self.stream.is_empty() {
            Vec::new()
        } else {
            wrap(&self.stream, width)
        };
        let want = height + self.scroll;
        let mut rev: Vec<String> = Vec::with_capacity(want);
        for line in stream.iter().rev() {
            if rev.len() >= want {
                break;
            }
            rev.push(line.clone());
        }
        for line in self.display.iter().rev() {
            if rev.len() >= want {
                break;
            }
            for l in wrap(line, width).iter().rev() {
                if rev.len() >= want {
                    break;
                }
                rev.push(l.clone());
            }
        }
        let mut window: Vec<String> = rev.into_iter().skip(self.scroll).take(height).collect();
        window.reverse();
        while window.len() < height {
            window.insert(0, String::new());
        }
        window
    }

    pub fn frame(&self, rows: usize, cols: usize) -> Vec<String> {
        let rows = rows.max(3);
        let mut out = Vec::with_capacity(rows);
        out.push(truncate(&self.header, cols));
        let height = rows - 3;
        out.extend(self.visible(height, cols));
        let offset = self.input_offset(cols);
        let input: String = self
            .input
            .iter()
            .skip(offset)
            .take(cols.saturating_sub(3))
            .collect();
        out.push(truncate(&format!("› {input}"), cols));
        let right = "[PgUp/PgDn] scroll  [Ctrl-D] salir";
        let left = format!(" {}", self.status);
        let pad = cols.saturating_sub(left.chars().count() + right.chars().count());
        out.push(truncate(&format!("{left}{}{right}", " ".repeat(pad)), cols));
        out
    }

    pub fn cursor(&self, rows: usize, cols: usize) -> (usize, usize) {
        let rows = rows.max(3);
        let offset = self.input_offset(cols);
        let col = 3 + self.cursor.saturating_sub(offset);
        (rows - 1, col.min(cols.max(1)))
    }

    fn draw(&mut self, term: &mut Terminal) -> io::Result<()> {
        let (rows, cols) = term.size();
        let (rows, cols) = (rows as usize, cols as usize);
        let frame = self.frame(rows, cols);
        let mut out = String::with_capacity(rows * (cols + 8) + 32);
        out.push_str("\x1b[H");
        for (i, line) in frame.iter().enumerate() {
            if i == 0 {
                out.push_str("\x1b[7m");
            }
            out.push_str(line);
            if i == 0 {
                out.push_str("\x1b[0m");
            }
            out.push_str("\x1b[K");
            if i + 1 < frame.len() {
                out.push_str("\r\n");
            }
        }
        let (r, c) = self.cursor(rows, cols);
        out.push_str(&format!("\x1b[{r};{c}H"));
        term.write_all(out.as_bytes())
    }
}

enum In {
    Byte(u8),
    Resize,
}

struct Terminal {
    rows: u16,
    cols: u16,
}

impl Terminal {
    fn enter() -> io::Result<Terminal> {
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(0, &mut t) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let orig = t;
        if let Ok(mut g) = ORIG_TERMIOS.lock() {
            *g = Some(orig);
        }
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
        out.write_all(b"\x1b[?1049h\x1b[?25h\x1b[2J")?;
        out.flush()?;
        Ok(term)
    }

    fn update_size(&mut self) {
        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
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

    fn read_key(&mut self) -> io::Result<Key> {
        let mut buf = Vec::with_capacity(8);
        loop {
            if buf.first() == Some(&0x1b) && buf.len() == 1 {
                // Bare Esc vs the start of a sequence: wait briefly.
                match transport::wait_fd(0, libc::POLLIN, Duration::from_millis(20)) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::TimedOut => return Ok(Key::Esc),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => return Ok(Key::CtrlC),
                    Err(e) => return Err(e),
                }
            }
            match self.read_byte()? {
                In::Byte(b) => buf.push(b),
                In::Resize => return Ok(Key::Resize),
            }
            if let Some((key, _used)) = parse_key(&buf) {
                return Ok(key);
            }
            if buf.len() > 8 {
                return Ok(Key::Esc);
            }
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        restore_terminal();
    }
}

fn run_command(cmd: &str, agent: &mut Agent, tui: &mut Tui) -> bool {
    let mut parts = cmd.split_whitespace();
    let name = parts.next().unwrap_or("");
    let arg = parts.next();
    let outcome = match name {
        "help" => Ok(HELP.to_string()),
        "model" => match arg {
            Some(m) => crate::parse_model(m).and_then(|m| {
                agent.set_model(&m)?;
                Ok(format!("model: {m} (la caché del servidor es por modelo)"))
            }),
            None => Ok(format!("model: {}", agent.model())),
        },
        "effort" => match arg {
            Some(e) => match crate::deepseek::Effort::parse(e) {
                Some(e) => {
                    agent.set_effort(e);
                    Ok(format!("effort: {}", e.as_str()))
                }
                None => Err(Error::Config(format!(
                    "bad effort {e}; use none|low|high|max"
                ))),
            },
            None => Ok(format!("effort: {}", agent.effort().as_str())),
        },
        "status" => Ok(agent.status()),
        "clear" => agent
            .clear()
            .map(|p| format!("sesión limpiada; log archivado en {p}")),
        "compact" => agent.compact().map(|n| match n {
            0 => "nada que compactar".to_string(),
            n => format!("compactado: {n} mensajes antiguos eliminados"),
        }),
        "undo" => agent.undo().map(|n| match n {
            0 => "nada que deshacer".to_string(),
            n => format!("deshecho el último turno: {n} mensajes eliminados"),
        }),
        "exit" | "quit" => return true,
        other => Ok(format!("comando desconocido /{other}; prueba /help")),
    };
    match outcome {
        Ok(text) => tui.push_line(text),
        Err(e) => tui.push_line(format!("· {e}")),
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
        tui.draw(&mut term)?;
        let key = match term.read_key() {
            Ok(k) => k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        match tui.handle_key(key) {
            Action::Quit => return Ok(()),
            Action::None => {}
            Action::Submit => {
                let prompt = tui.take_prompt();
                tui.push_line(format!("› {prompt}"));
                if let Some(cmd) = prompt.strip_prefix('/') {
                    if run_command(cmd, agent, &mut tui) {
                        return Ok(());
                    }
                    continue;
                }
                tui.status = "generando…".into();
                tui.draw(&mut term)?;
                let mut last = Instant::now() - Duration::from_millis(20);
                let mut sink = |ev: AgentEvent<'_>| {
                    let structural = !matches!(ev, AgentEvent::Content(_));
                    tui.on_event(ev);
                    if structural || last.elapsed() >= Duration::from_millis(16) {
                        last = Instant::now();
                        if let Err(e) = tui.draw(&mut term) {
                            tui.draw_error = Some(e);
                        }
                    }
                };
                let result = agent.user_turn(&prompt, None, &mut sink);
                drop(sink);
                if let Some(e) = tui.draw_error.take() {
                    return Err(e.into());
                }
                match result {
                    Ok(()) => {}
                    Err(Error::Cancelled) => {
                        tui.commit_stream();
                        tui.push_line("· cancelado");
                    }
                    Err(e) => {
                        tui.commit_stream();
                        tui.push_line(format!("· error: {e}"));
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

    fn text(k: Key) -> char {
        match k {
            Key::Char(c) => c,
            other => panic!("expected char, got {other:?}"),
        }
    }

    #[test]
    fn key_parsing() {
        assert_eq!(parse_key(b"a").unwrap().0, Key::Char('a'));
        assert_eq!(parse_key(b"\x1b[A").unwrap().0, Key::Up);
        assert_eq!(parse_key(b"\x1b[3~").unwrap().0, Key::Delete);
        assert_eq!(parse_key(b"\x1b[5~").unwrap().0, Key::PgUp);
        assert_eq!(parse_key(b"\r").unwrap().0, Key::Enter);
        assert_eq!(parse_key(b"\x7f").unwrap().0, Key::Backspace);
        assert_eq!(parse_key(b"\x03").unwrap().0, Key::CtrlC);
        assert_eq!(parse_key(b"\x04").unwrap().0, Key::CtrlD);
        assert!(parse_key(b"\x1b[").is_none(), "incomplete CSI waits");
        assert_eq!(text(parse_key("ñ".as_bytes()).unwrap().0), 'ñ');
        assert!(
            parse_key(&"ñ".as_bytes()[..1]).is_none(),
            "split UTF-8 waits"
        );
        assert!(
            parse_key(b"\x1b").is_none(),
            "bare Esc is ambiguous: read_key resolves it with a 20 ms poll"
        );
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
    fn scroll_moves_the_viewport() {
        let mut t = Tui::new("h".into());
        for i in 0..30 {
            t.push_line(format!("l{i}"));
        }
        let height = 5;
        let bottom = t.visible(height, 20);
        assert_eq!(bottom.last().unwrap(), "l29");
        t.handle_key(Key::PgUp);
        let up = t.visible(height, 20);
        assert_eq!(up.last().unwrap(), "l24");
        t.handle_key(Key::PgDn);
        assert_eq!(t.visible(height, 20), bottom);
        t.push_line("nuevo");
        assert_eq!(
            t.visible(height, 20).last().unwrap(),
            "nuevo",
            "new output resets scroll"
        );
    }

    #[test]
    fn streaming_text_is_wrapped_into_view() {
        let mut t = Tui::new("h".into());
        t.push_stream("hola mundo largo");
        let v = t.visible(10, 6);
        let text = v.join("\n");
        assert!(text.contains("hola"), "{text}");
        assert!(text.contains("mundo"), "{text}");
        t.commit_stream();
        assert!(t.stream.is_empty());
        assert_eq!(t.display.last().unwrap(), "hola mundo largo");
        assert!(t.visible(10, 6).join("").contains("mundo"));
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
        assert!(t.display.iter().any(|l| l == "hola "), "{:?}", t.display);
        assert!(
            t.display.iter().any(|l| l.contains("bash")),
            "{:?}",
            t.display
        );
        assert_eq!(t.status, "listo");
    }
}
