//! HTTP/1.1 over a byte stream, and TLS with poll(2) + a signal self-pipe.
//!
//! One thread, no async runtime. Cancellation is a pipe written by the SIGINT
//! handler; every blocking wait polls the pipe alongside the socket.

use std::io;
#[cfg(feature = "tls")]
use std::io::{BufRead, Read, Write};
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
#[cfg(feature = "tls")]
use std::time::Duration;

/// Sentinel for "self-pipe not installed yet"; fds are never negative otherwise.
const NO_FD: RawFd = -1;
/// Scratch size for draining the cancellation pipe.
const CANCEL_DRAIN_BUF: usize = 32;

/// While set, network waits also poll stdin and queue what arrives, so the
/// TUI stays interactive during a turn without a second thread.
#[cfg(feature = "tls")]
static WATCH_INPUT: AtomicBool = AtomicBool::new(false);

std::thread_local! {
    /// Bytes read from stdin during a network wait (single thread, no lock).
    #[cfg(feature = "tls")]
    static PENDING_INPUT: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(feature = "tls")]
pub fn watch_input(on: bool) {
    WATCH_INPUT.store(on, Ordering::SeqCst);
}

/// Drain the bytes typed while a turn was running.
#[cfg(feature = "tls")]
pub fn take_input() -> Vec<u8> {
    PENDING_INPUT.with(|p| std::mem::take(&mut *p.borrow_mut()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(feature = "tls"), allow(dead_code))]
pub enum ConfirmAnswer {
    Yes,
    No,
    Always,
}

/// Wait for one `y`/`n`/`a` keypress on stdin (raw mode in the TUI, so a
/// single byte is enough). Returns `No` on cancel/EOF/other keys.
#[cfg(feature = "tls")]
pub fn confirm_answer() -> ConfirmAnswer {
    // Bytes already drained during the network wait may hold the answer.
    for b in take_input() {
        match b {
            b'y' | b'Y' => return ConfirmAnswer::Yes,
            b'a' | b'A' => return ConfirmAnswer::Always,
            b'n' | b'N' | 3 | 27 => return ConfirmAnswer::No,
            _ => {}
        }
    }
    loop {
        if cancelled() {
            return ConfirmAnswer::No;
        }
        // SAFETY: valid pollfd array; stdin is fd 0.
        let mut pfd = libc::pollfd {
            fd: libc::STDIN_FILENO,
            events: libc::POLLIN,
            revents: 0,
        };
        let n = unsafe { libc::poll(&mut pfd, 1, 10) };
        if n < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return ConfirmAnswer::No;
        }
        if n == 0 {
            continue;
        }
        let mut buf = [0u8; 1];
        // SAFETY: valid buffer, fd 0.
        let k = unsafe { libc::read(libc::STDIN_FILENO, buf.as_mut_ptr() as *mut libc::c_void, 1) };
        if k <= 0 {
            return ConfirmAnswer::No;
        }
        match buf[0] {
            b'y' | b'Y' => return ConfirmAnswer::Yes,
            b'a' | b'A' => return ConfirmAnswer::Always,
            b'n' | b'N' | 3 | 27 => return ConfirmAnswer::No,
            _ => {}
        }
    }
}

static SIGNAL_WRITE_FD: AtomicI32 = AtomicI32::new(NO_FD);
static SIGNAL_READ_FD: AtomicI32 = AtomicI32::new(NO_FD);
static CANCELLED: AtomicBool = AtomicBool::new(false);

// Async-signal-safe: atomic load + write(2) only.
extern "C" fn on_sigint(_sig: libc::c_int) {
    let fd = SIGNAL_WRITE_FD.load(Ordering::Relaxed);
    if fd != NO_FD {
        let b = b"x";
        // write(2) is async-signal-safe.
        // SAFETY: async-signal-safe write(2) of one static byte to a pipe fd;
        // no allocation, no locks, no Rust runtime.
        unsafe { libc::write(fd, b.as_ptr() as *const libc::c_void, 1) };
    }
}

/// Install the SIGINT self-pipe. Process-wide; the fds live until exit.
pub fn install() -> io::Result<()> {
    let mut fds = [0i32; 2];
    // SAFETY: `fds` is a valid two-element array that pipe2 fills on success.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    SIGNAL_READ_FD.store(fds[0], Ordering::SeqCst);
    SIGNAL_WRITE_FD.store(fds[1], Ordering::SeqCst);
    // SAFETY: zeroed sigaction is initialized before use; sigemptyset receives
    // a valid mask pointer; the handler has the right C signature.
    unsafe {
        // No SA_RESTART: a blocking read must return EINTR so the UI can react.
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_sigint as *const () as libc::sighandler_t;
        sa.sa_flags = 0;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    Ok(())
}

/// Clear the cancellation flag before a new turn.
pub fn reset_cancel() {
    CANCELLED.store(false, Ordering::SeqCst);
}

pub fn cancelled() -> bool {
    if CANCELLED.load(Ordering::Relaxed) {
        return true;
    }
    let pipe = SIGNAL_READ_FD.load(Ordering::Relaxed);
    if pipe != NO_FD && drain_cancel(pipe) {
        CANCELLED.store(true, Ordering::SeqCst);
    }
    CANCELLED.load(Ordering::Relaxed)
}

fn drain_cancel(pipe: RawFd) -> bool {
    let mut b = [0u8; CANCEL_DRAIN_BUF];
    // SAFETY: `b` is a valid writable buffer and `pipe` is a live, nonblocking fd.
    let n = unsafe { libc::read(pipe, b.as_mut_ptr() as *mut libc::c_void, b.len()) };
    n > 0
}

/// Poll `fd` for `events`, waking also on SIGINT.
#[cfg(feature = "tls")]
pub fn wait_fd(fd: RawFd, events: i16, timeout: Duration) -> io::Result<()> {
    let cancel_fd = SIGNAL_READ_FD.load(Ordering::Relaxed);
    // Up to three sources: the fd we wait for, the cancel pipe, stdin.
    let mut fds = [libc::pollfd {
        fd,
        events,
        revents: 0,
    }; 3];
    let mut n = 1;
    let cancel_at = if cancel_fd != NO_FD {
        fds[n] = libc::pollfd {
            fd: cancel_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        n += 1;
        Some(n - 1)
    } else {
        None
    };
    let stdin_at = if WATCH_INPUT.load(Ordering::Relaxed) {
        fds[n] = libc::pollfd {
            fd: libc::STDIN_FILENO,
            events: libc::POLLIN,
            revents: 0,
        };
        n += 1;
        Some(n - 1)
    } else {
        None
    };
    let nfds = n;
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        let ms = left.as_millis().min(i32::MAX as u128) as i32;
        // SAFETY: fds is a valid array of `nfds` pollfd entries for the call.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), nfds as libc::nfds_t, ms) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                if cancelled() {
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
                }
                continue;
            }
            return Err(e);
        }
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "i/o timeout"));
        }
        if let Some(i) = cancel_at
            && fds[i].revents & libc::POLLIN != 0
        {
            drain_cancel(cancel_fd);
            CANCELLED.store(true, Ordering::SeqCst);
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        if let Some(i) = stdin_at
            && fds[i].revents != 0
        {
            let mut buf = [0u8; 256];
            // SAFETY: valid buffer, fd 0 is stdin.
            let k = unsafe {
                libc::read(
                    libc::STDIN_FILENO,
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len(),
                )
            };
            if k > 0 {
                PENDING_INPUT.with(|p| p.borrow_mut().extend_from_slice(&buf[..k as usize]));
            } else if k == 0 {
                // EOF/closed: stop polling it or poll would spin on POLLHUP.
                fds[i].fd = NO_FD;
            }
        }
        if fds[0].revents != 0 {
            return Ok(());
        }
    }
}

// ---------------------------------------------------------------------------
// HTTP/1.1

#[cfg(feature = "tls")]
#[derive(Debug)]
pub struct Head {
    pub status: u16,
    pub content_type: Option<String>,
    pub content_length: Option<u64>,
    pub chunked: bool,
    pub retry_after: Option<u64>,
}

/// User-Agent built from the crate version, never a literal.
#[cfg(feature = "tls")]
pub const USER_AGENT: &str = concat!("clarkode/", env!("CARGO_PKG_VERSION"));

/// Write an HTTP/1.1 head. `body_len` is `Some` for requests with a body.
#[cfg(feature = "tls")]
pub fn write_head<W: Write>(
    w: &mut W,
    method: &str,
    host: &str,
    path: &str,
    auth: Option<&str>,
    body_len: Option<u64>,
) -> io::Result<()> {
    write!(
        w,
        "{method} {path} HTTP/1.1\r\n\
         Host: {host}\r\n\
         User-Agent: {USER_AGENT}\r\n\
         Accept: text/event-stream\r\n\
         Accept-Encoding: identity\r\n"
    )?;
    if let Some(auth) = auth {
        write!(w, "Authorization: {auth}\r\n")?;
    }
    if let Some(len) = body_len {
        write!(
            w,
            "Content-Type: application/json\r\nContent-Length: {len}\r\n"
        )?;
    }
    write!(w, "Connection: keep-alive\r\n\r\n")
}

/// Tests never talk to the real network: loopback fixtures only.
#[cfg(all(test, feature = "tls"))]
fn assert_loopback(addr: &std::net::SocketAddr) {
    assert!(
        addr.ip().is_loopback(),
        "tests must only connect to loopback, got {addr}"
    );
}

/// Plain-TCP connection with the same timeout policy as the TLS one.
#[cfg(feature = "tls")]
pub fn connect_plain(
    host: &str,
    port: u16,
    connect_timeout: Duration,
    idle_timeout: Duration,
) -> io::Result<std::net::TcpStream> {
    use std::net::ToSocketAddrs;
    let addr = (host, port)
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no address for host"))?;
    #[cfg(test)]
    assert_loopback(&addr);
    let sock = std::net::TcpStream::connect_timeout(&addr, connect_timeout)?;
    sock.set_read_timeout(Some(idle_timeout))?;
    sock.set_write_timeout(Some(idle_timeout))?;
    sock.set_nodelay(true)?;
    Ok(sock)
}

/// Chunk copied between the socket/TLS layer and the caller's buffer.
#[cfg(feature = "tls")]
const READ_BUF: usize = 4096;

/// Longest single header line and whole head we accept.
#[cfg(feature = "tls")]
const MAX_HEAD_LINE: usize = 8 * 1024;
#[cfg(feature = "tls")]
const MAX_HEAD: usize = 64 * 1024;

#[cfg(feature = "tls")]
/// Read one line, refusing to buffer more than `max` bytes. `read_until`
/// would grow the whole line first, so the cap has to be applied per fill.
pub(crate) fn read_line_capped<R: BufRead>(
    r: &mut R,
    out: &mut Vec<u8>,
    max: usize,
) -> io::Result<()> {
    loop {
        let buf = r.fill_buf()?;
        if buf.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed while reading http head",
            ));
        }
        let (take, done) = match buf.iter().position(|&b| b == b'\n') {
            Some(i) => (i + 1, true),
            None => (buf.len(), false),
        };
        if out.len() + take > max {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "http line too long",
            ));
        }
        out.extend_from_slice(&buf[..take]);
        r.consume(take);
        if done {
            return Ok(());
        }
    }
}

#[cfg(feature = "tls")]
pub fn read_head<R: BufRead>(r: &mut R) -> io::Result<Head> {
    let mut line = Vec::new();
    read_line_capped(r, &mut line, MAX_HEAD_LINE)?;
    let text = String::from_utf8_lossy(&line);
    let mut parts = text.split_whitespace();
    let _version = parts.next();
    let status: u16 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad status line"))?;
    let mut head = Head {
        status,
        content_type: None,
        content_length: None,
        chunked: false,
        retry_after: None,
    };
    let mut total = line.len();
    loop {
        line.clear();
        read_line_capped(r, &mut line, MAX_HEAD_LINE)?;
        total += line.len();
        if total > MAX_HEAD {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "http head too large",
            ));
        }
        if line == b"\r\n" || line == b"\n" {
            break;
        }
        let text = String::from_utf8_lossy(&line);
        let Some((name, value)) = text.split_once(':') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim();
        match name.as_str() {
            "content-type" => head.content_type = Some(value.to_string()),
            "content-length" => head.content_length = value.parse().ok(),
            "transfer-encoding" => head.chunked = value.to_ascii_lowercase().contains("chunked"),
            "retry-after" => head.retry_after = value.parse().ok(),
            _ => {}
        }
    }
    Ok(head)
}

#[cfg(feature = "tls")]
enum Mode {
    Length,
    Chunked,
    Close,
}

#[cfg(feature = "tls")]
pub struct Body<'a, R: BufRead> {
    r: &'a mut R,
    mode: Mode,
    left: u64,
    done: bool,
}

#[cfg(feature = "tls")]
impl<'a, R: BufRead> Body<'a, R> {
    pub fn new(r: &'a mut R, head: &Head) -> Self {
        if head.chunked {
            Body {
                r,
                mode: Mode::Chunked,
                left: 0,
                done: false,
            }
        } else if let Some(n) = head.content_length {
            Body {
                r,
                mode: Mode::Length,
                left: n,
                done: false,
            }
        } else {
            Body {
                r,
                mode: Mode::Close,
                left: 0,
                done: false,
            }
        }
    }
}

#[cfg(feature = "tls")]
impl<R: BufRead> Read for Body<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.done || buf.is_empty() {
            return Ok(0);
        }
        match self.mode {
            Mode::Close => self.r.read(buf),
            Mode::Length => {
                if self.left == 0 {
                    self.done = true;
                    return Ok(0);
                }
                let want = buf.len().min(self.left as usize);
                let got = self.r.read(&mut buf[..want])?;
                if got == 0 {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short body"));
                }
                self.left -= got as u64;
                Ok(got)
            }
            Mode::Chunked => {
                if self.left == 0 {
                    let mut line = Vec::new();
                    read_line_capped(&mut self.r, &mut line, MAX_HEAD_LINE)?;
                    let text = String::from_utf8_lossy(&line);
                    let size_text = text.trim().split(';').next().unwrap_or("");
                    let size = usize::from_str_radix(size_text, 16).map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidData, "bad chunk size")
                    })?;
                    if size == 0 {
                        loop {
                            let mut t = Vec::new();
                            read_line_capped(&mut self.r, &mut t, MAX_HEAD_LINE)?;
                            if t == b"\r\n" || t == b"\n" {
                                break;
                            }
                        }
                        self.done = true;
                        return Ok(0);
                    }
                    self.left = size as u64;
                }
                let want = buf.len().min(self.left as usize);
                let got = self.r.read(&mut buf[..want])?;
                if got == 0 {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short chunk"));
                }
                self.left -= got as u64;
                if self.left == 0 {
                    let mut crlf = [0u8; 2];
                    self.r.read_exact(&mut crlf)?;
                }
                Ok(got)
            }
        }
    }
}

/// Read at most `max` bytes of an error body; never grows past it.
#[cfg(feature = "tls")]
pub fn read_body_capped<R: Read>(r: &mut R, max: usize) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = [0u8; READ_BUF];
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            break;
        }
        let room = max.saturating_sub(out.len());
        out.extend_from_slice(&buf[..n.min(room)]);
        if out.len() >= max {
            break;
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// TLS

#[cfg(feature = "tls")]
pub use tls::TlsStream;

#[cfg(feature = "tls")]
mod tls {
    use super::*;
    use std::net::{TcpStream, ToSocketAddrs};
    use std::os::fd::AsRawFd;

    pub struct TlsStream {
        sock: TcpStream,
        conn: rustls::ClientConnection,
        timeout: Duration,
    }

    impl TlsStream {
        /// Change the read/write wait budget (used by the WebSocket heartbeat).
        pub fn set_timeout(&mut self, timeout: Duration) {
            self.timeout = timeout;
        }

        /// TCP connect (10 s), then the TLS handshake under `idle` timeouts.
        pub fn connect(
            host: &str,
            port: u16,
            connect_timeout: Duration,
            idle: Duration,
        ) -> io::Result<TlsStream> {
            let addr = (host, port)
                .to_socket_addrs()?
                .next()
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no address"))?;
            #[cfg(test)]
            assert_loopback(&addr);
            let sock = TcpStream::connect_timeout(&addr, connect_timeout)?;
            sock.set_nonblocking(true)?;
            sock.set_nodelay(true)?;

            let mut roots = rustls::RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            let config = rustls::ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth();
            let name = rustls::pki_types::ServerName::try_from(host.to_string())
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
            let conn = rustls::ClientConnection::new(std::sync::Arc::new(config), name)
                .map_err(io::Error::other)?;

            let mut s = TlsStream {
                sock,
                conn,
                timeout: idle,
            };
            s.handshake(connect_timeout)?;
            Ok(s)
        }

        fn handshake(&mut self, timeout: Duration) -> io::Result<()> {
            let saved = self.timeout;
            self.timeout = timeout;
            let result = self.handshake_inner();
            self.timeout = saved;
            result
        }

        fn handshake_inner(&mut self) -> io::Result<()> {
            while self.conn.is_handshaking() {
                while self.conn.wants_write() {
                    match self.conn.write_tls(&mut self.sock) {
                        Ok(0) => {
                            return Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "tls handshake write",
                            ));
                        }
                        Ok(_) => {}
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            wait_fd(self.sock.as_raw_fd(), libc::POLLOUT, self.timeout)?
                        }
                        Err(e) => return Err(e),
                    }
                }
                if self.conn.wants_read() {
                    match self.conn.read_tls(&mut self.sock) {
                        Ok(0) => {
                            return Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "tls handshake read",
                            ));
                        }
                        Ok(_) => {
                            self.conn.process_new_packets().map_err(io::Error::other)?;
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            wait_fd(self.sock.as_raw_fd(), libc::POLLIN, self.timeout)?
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
            Ok(())
        }

        fn flush_tls(&mut self) -> io::Result<()> {
            while self.conn.wants_write() {
                match self.conn.write_tls(&mut self.sock) {
                    Ok(0) => {
                        return Err(io::Error::new(io::ErrorKind::WriteZero, "tls write zero"));
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        wait_fd(self.sock.as_raw_fd(), libc::POLLOUT, self.timeout)?
                    }
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        }
    }

    impl Read for TlsStream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            loop {
                match self.conn.reader().read(buf) {
                    Ok(n) => return Ok(n),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) => return Err(e),
                }
                if self.conn.wants_read() {
                    match self.conn.read_tls(&mut self.sock) {
                        Ok(0) => return Ok(0),
                        Ok(_) => {
                            self.conn.process_new_packets().map_err(io::Error::other)?;
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            wait_fd(self.sock.as_raw_fd(), libc::POLLIN, self.timeout)?
                        }
                        Err(e) => return Err(e),
                    }
                } else {
                    return Err(io::Error::new(io::ErrorKind::WouldBlock, "tls stalled"));
                }
            }
        }
    }

    impl Write for TlsStream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let n = self.conn.writer().write(buf)?;
            self.flush_tls()?;
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flush_tls()
        }
    }
}

#[cfg(all(test, feature = "tls"))]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn head(raw: &[u8]) -> Head {
        let mut r = Cursor::new(raw.to_vec());
        read_head(&mut r).unwrap()
    }

    #[cfg(feature = "tls")]
    #[test]
    fn parses_status_and_headers() {
        let h =
            head(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nRetry-After: 5\r\n\r\n");
        assert_eq!(h.status, 200);
        assert_eq!(h.content_type.as_deref(), Some("text/event-stream"));
        assert_eq!(h.retry_after, Some(5));
        assert!(!h.chunked);
    }

    #[cfg(feature = "tls")]
    #[test]
    fn parses_429_retry_after() {
        let h = head(b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 7\r\nContent-Type: application/json\r\n\r\n");
        assert_eq!(h.status, 429);
        assert_eq!(h.retry_after, Some(7));
    }

    #[cfg(feature = "tls")]
    #[test]
    fn chunked_and_content_length_bodies() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nhola\r\n4\r\n que\r\n0\r\n\r\n";
        let mut r = Cursor::new(raw.to_vec());
        let h = read_head(&mut r).unwrap();
        assert!(h.chunked);
        let mut body = Body::new(&mut r, &h);
        let mut out = String::new();
        body.read_to_string(&mut out).unwrap();
        assert_eq!(out, "hola que");

        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello";
        let mut r = Cursor::new(raw.to_vec());
        let h = read_head(&mut r).unwrap();
        let mut body = Body::new(&mut r, &h);
        let mut out = String::new();
        body.read_to_string(&mut out).unwrap();
        assert_eq!(out, "hello");
    }

    #[cfg(feature = "tls")]
    #[test]
    fn oversized_lines_are_rejected() {
        let mut raw = b"HTTP/1.1 200 OK\r\nX-Big: ".to_vec();
        raw.extend(std::iter::repeat_n(b'a', 100 * 1024));
        raw.extend_from_slice(b"\r\n\r\n");
        let mut r = Cursor::new(raw);
        let e = read_head(&mut r).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);

        let mut raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        raw.extend(std::iter::repeat_n(b'f', 100 * 1024));
        let mut r = Cursor::new(raw);
        let h = read_head(&mut r).unwrap();
        let mut body = Body::new(&mut r, &h);
        let mut out = Vec::new();
        let e = body.read_to_end(&mut out).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn chunked_edge_cases() {
        // extension after the size
        let raw =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4;ext=1\r\nhola\r\n0\r\n\r\n";
        let mut r = Cursor::new(raw.to_vec());
        let h = read_head(&mut r).unwrap();
        let mut body = Body::new(&mut r, &h);
        let mut out = String::new();
        body.read_to_string(&mut out).unwrap();
        assert_eq!(out, "hola");

        // EOF mid-chunk
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nab";
        let mut r = Cursor::new(raw.to_vec());
        let h = read_head(&mut r).unwrap();
        let mut body = Body::new(&mut r, &h);
        let mut out = Vec::new();
        assert!(body.read_to_end(&mut out).is_err());

        // chunk size overflow
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffffffff\r\n";
        let mut r = Cursor::new(raw.to_vec());
        let h = read_head(&mut r).unwrap();
        let mut body = Body::new(&mut r, &h);
        let mut out = Vec::new();
        match body.read_to_end(&mut out) {
            Err(e) => assert_eq!(e.kind(), io::ErrorKind::InvalidData),
            Ok(_) => panic!("overflow must fail"),
        }
    }

    #[test]
    fn wait_fd_hup_returns_without_spinning() {
        let mut fds = [0i32; 2];
        // SAFETY: socketpair fills fds on success; both ends are owned here.
        assert_eq!(
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) },
            0
        );
        // SAFETY: closing the peer end we own.
        unsafe { libc::close(fds[1]) };
        let start = std::time::Instant::now();
        wait_fd(fds[0], libc::POLLIN, Duration::from_secs(2)).unwrap();
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "HUP returns promptly, no spin: {:?}",
            start.elapsed()
        );
        let mut b = [0u8; 8];
        // SAFETY: valid fd and buffer.
        let n = unsafe { libc::read(fds[0], b.as_mut_ptr() as *mut libc::c_void, b.len()) };
        assert_eq!(n, 0, "HUP reads as EOF");
        // SAFETY: closing our end once.
        unsafe { libc::close(fds[0]) };
    }

    #[test]
    fn wait_fd_waits_for_writability_then_write_succeeds() {
        let mut fds = [0i32; 2];
        // SAFETY: socketpair fills fds on success; both ends are owned here.
        assert_eq!(
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) },
            0
        );
        // SAFETY: fcntl on our own fd.
        unsafe { libc::fcntl(fds[0], libc::F_SETFL, libc::O_NONBLOCK) };
        let big = vec![0u8; 64 * 1024];
        let mut filled = false;
        for _ in 0..10_000 {
            // SAFETY: valid fd and buffer.
            let n = unsafe { libc::write(fds[0], big.as_ptr() as *const libc::c_void, big.len()) };
            if n < 0 {
                assert_eq!(
                    std::io::Error::last_os_error().kind(),
                    io::ErrorKind::WouldBlock,
                    "only WouldBlock can stop the fill"
                );
                filled = true;
                break;
            }
        }
        assert!(filled, "send buffer filled -> WouldBlock observed");
        let peer = fds[1];
        let reader = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            let mut b = vec![0u8; 1 << 20];
            // SAFETY: peer fd lives until join; buffer is valid.
            unsafe { libc::read(peer, b.as_mut_ptr() as *mut libc::c_void, b.len()) }
        });
        let start = std::time::Instant::now();
        wait_fd(fds[0], libc::POLLOUT, Duration::from_secs(2)).unwrap();
        assert!(
            start.elapsed() >= Duration::from_millis(50),
            "POLLOUT waited for the peer to drain: {:?}",
            start.elapsed()
        );
        let mut wrote = false;
        for _ in 0..100 {
            // SAFETY: valid fd and buffer.
            let n = unsafe { libc::write(fds[0], big.as_ptr() as *const libc::c_void, 1) };
            if n == 1 {
                wrote = true;
                break;
            }
            wait_fd(fds[0], libc::POLLOUT, Duration::from_secs(2)).unwrap();
        }
        assert!(wrote, "write succeeds after POLLOUT");
        reader.join().unwrap();
        // SAFETY: closing both ends once.
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }

    #[test]
    fn fuzz_http_never_panics() {
        let mut st = 0x1234_5678_9abc_def1;
        for _ in 0..5000 {
            let len = (crate::core::test_rand(&mut st) % 2048) as usize;
            let input: Vec<u8> = (0..len)
                .map(|_| (crate::core::test_rand(&mut st) & 0xff) as u8)
                .collect();
            let mut r = Cursor::new(input);
            if let Ok(h) = read_head(&mut r) {
                let mut body = Body::new(&mut r, &h);
                let mut sink = [0u8; 256];
                for _ in 0..8 {
                    match body.read(&mut sink) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
            }
        }
    }

    #[test]
    fn error_body_is_capped() {
        let data = vec![b'x'; 100_000];
        let got = read_body_capped(&mut Cursor::new(data), 64 * 1024).unwrap();
        assert_eq!(got.len(), 64 * 1024);
    }
}
