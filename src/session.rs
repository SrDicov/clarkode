//! Append-only session log and the external result store.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::core::{
    Error, ImageRef, MAX_HISTORY_BYTES, RESULTS_BUDGET, Result, Role, StoredMessage,
    json_escape_into,
};

const KEEP_ARCHIVES: usize = 10;

/// Cumulative API usage of a session, persisted in the log so it survives
/// restarts and /session switches.
#[derive(Clone, Copy, Debug, Default)]
pub struct UsageTotals {
    pub in_tokens: u64,
    pub out_tokens: u64,
    pub cache_hit: u64,
    pub cache_miss: u64,
    pub cost_usd: f64,
}

#[derive(Deserialize)]
struct UsageLine {
    kind: String,
    #[serde(default, rename = "in")]
    in_tokens: u64,
    #[serde(default)]
    out: u64,
    #[serde(default)]
    hit: u64,
    #[serde(default)]
    miss: u64,
    #[serde(default)]
    cost: f64,
}

fn usage_line(input: u64, out: u64, hit: u64, miss: u64, cost: f64) -> String {
    // WAL payload: no trailing newline (JSONL legacy lines had one; the
    // parser tolerates either).
    format!(
        "{{\"seq\":0,\"kind\":\"usage\",\"in\":{input},\"out\":{out},\"hit\":{hit},\"miss\":{miss},\"cost\":{cost:.9}}}"
    )
}

fn fold_usage(t: &mut UsageTotals, line: &[u8]) {
    if let Ok(u) = serde_json::from_slice::<UsageLine>(line)
        && u.kind == "usage"
    {
        t.in_tokens += u.in_tokens;
        t.out_tokens += u.out;
        t.cache_hit += u.hit;
        t.cache_miss += u.miss;
        t.cost_usd += u.cost;
    }
}

/// Sum every usage record in the log. Metrics are not correctness-critical:
/// an unparsable line is skipped instead of failing the session.
fn replay_usage(path: &Path) -> UsageTotals {
    let mut t = UsageTotals::default();
    let Ok(f) = File::open(path) else {
        return t;
    };
    for line in BufReader::new(f)
        .split(b'\n')
        .map_while(std::result::Result::ok)
    {
        fold_usage(&mut t, &line);
    }
    t
}

fn fold_usage_payloads(t: &mut UsageTotals, records: &[crate::wal::WalRecord]) {
    for r in records {
        fold_usage(t, &r.payload);
    }
}
/// Fixed layout of a session directory.
pub const LOG_FILE: &str = "events.jsonl";
const LOCK_FILE: &str = ".lock";
const RESULTS_DIR: &str = "results";
const TMP_DIR: &str = "tmp";
/// Copy buffer for streaming a result into the store.
const COPY_BUF: usize = 64 * 1024;

/// Bytes already persisted in a session's log (0 if it does not exist).
const TITLE_FILE: &str = "title.txt";
/// Title persisted next to a named session (`<dir>/title.txt`, one line).
pub fn session_title(dir: &Path) -> Option<String> {
    std::fs::read_to_string(dir.join(TITLE_FILE))
        .ok()
        .map(|s| s.trim().lines().next().unwrap_or("").to_string())
        .filter(|s| !s.is_empty())
}

pub fn set_session_title(dir: &Path, title: &str) -> Result<()> {
    let clean: String = title.chars().take(120).collect();
    std::fs::write(dir.join(TITLE_FILE), format!("{clean}\n"))?;
    Ok(())
}

/// Metadata for the session picker; best-effort, never fails listing.
pub struct SessionInfo {
    pub title: Option<String>,
    pub msgs: usize,
    pub size: u64,
    pub cost_usd: f64,
}

pub fn session_info(dir: &Path) -> SessionInfo {
    let (msgs, u) = replay_session_dir(dir);
    SessionInfo {
        title: session_title(dir),
        msgs: msgs.len(),
        size: log_len(dir),
        cost_usd: u.cost_usd,
    }
}

/// Dual replay for a session directory: if `events.wal` exists it is the
/// live store; otherwise a legacy `events.jsonl` is replayed (and imported
/// into the WAL by the writer that opens the session). Returns messages
/// and folded usage.
fn replay_session_dir(dir: &Path) -> (Vec<StoredMessage>, UsageTotals) {
    let wal_path = dir.join(crate::wal::WAL_FILE);
    if wal_path.exists()
        && let Ok(r) = crate::wal::replay_wal(&wal_path)
    {
        let mut msgs = Vec::new();
        let mut usage = UsageTotals::default();
        for rec in &r.records {
            fold_usage(&mut usage, &rec.payload);
            apply_payload(&mut msgs, &rec.payload);
        }
        // Errors inside payloads were validated when written; a bad
        // payload here is corruption — surface nothing (best-effort
        // listing), the writer's open is strict via replay_wal CRC.
        return (msgs, usage);
    }
    let msgs = replay(&dir.join(LOG_FILE)).unwrap_or_default();
    let usage = replay_usage(&dir.join(LOG_FILE));
    (msgs, usage)
}

fn apply_payload(msgs: &mut Vec<StoredMessage>, payload: &[u8]) {
    if let Ok(Some(Replayed::Msg(m))) = parse_log_line(payload) {
        msgs.push(m);
    } else if let Ok(Some(Replayed::Compact(keep))) = parse_log_line(payload) {
        msgs.retain(|m: &StoredMessage| m.seq >= keep);
    } else if let Ok(Some(Replayed::Undo(drop_from))) = parse_log_line(payload) {
        msgs.retain(|m: &StoredMessage| m.seq < drop_from);
    }
}

/// Delete a session directory tree. Refuses while another process holds it.
pub fn remove_session(dir: &Path) -> Result<()> {
    if lock_is_held(dir) {
        return Err(Error::Session(format!(
            "{} is locked by another process",
            dir.display()
        )));
    }
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

pub fn log_len(dir: &Path) -> u64 {
    let wal = dir.join(crate::wal::WAL_FILE);
    if wal.exists() {
        return std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0);
    }
    std::fs::metadata(dir.join(LOG_FILE))
        .map(|m| m.len())
        .unwrap_or(0)
}

pub struct Session {
    pub dir: PathBuf,
    pub seq: u32,
    pub messages: Vec<StoredMessage>,
    wal: crate::wal::WalWriter,
    _lock: File,
    next_result: u64,
    results_bytes: u64,
    results_budget: u64,
    history_bytes: u64,
    history_limit: u64,
    pub usage: UsageTotals,
}

pub fn mime_for(path: &Path) -> Box<str> {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => "image/png".into(),
        Some("jpg" | "jpeg") => "image/jpeg".into(),
        Some("gif") => "image/gif".into(),
        Some("webp") => "image/webp".into(),
        _ => "application/octet-stream".into(),
    }
}

#[derive(Deserialize)]
struct LogLine {
    seq: u32,
    kind: String,
    #[serde(default)]
    keep_seq: Option<u32>,
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    wire: Option<String>,
    #[serde(default)]
    reasoning: Option<String>,
    #[serde(default)]
    image: Option<String>,
    #[serde(default)]
    image_size: Option<u64>,
}

enum Replayed {
    Msg(StoredMessage),
    Compact(u32),
    Undo(u32),
}

fn parse_log_line(line: &[u8]) -> Result<Option<Replayed>> {
    let l: LogLine = serde_json::from_slice(line)?;
    if l.kind == "compact" {
        return Ok(l.keep_seq.map(Replayed::Compact));
    }
    if l.kind == "undo" {
        return Ok(l.keep_seq.map(Replayed::Undo));
    }
    if l.kind != "msg" {
        return Ok(None);
    }
    let role = l
        .role
        .as_deref()
        .and_then(Role::parse)
        .ok_or_else(|| Error::Session("missing or unknown role".into()))?;
    let wire = l
        .wire
        .ok_or_else(|| Error::Session("missing wire".into()))?
        .into_bytes()
        .into_boxed_slice();
    let reasoning = l.reasoning.map(|r| r.into_bytes().into_boxed_slice());
    let image = l.image.map(|p| {
        let path = PathBuf::from(p);
        let mime = mime_for(&path);
        ImageRef {
            path,
            size: l.image_size.unwrap_or(0),
            mime,
        }
    });
    Ok(Some(Replayed::Msg(StoredMessage {
        seq: l.seq,
        role,
        wire,
        reasoning,
        image,
    })))
}

/// Replay the log. A torn final line is discarded; corruption mid-file is an
/// error naming the line number. Legacy JSONL only: live sessions replay
/// via `replay_session_dir`. Kept for `migrate` and old-session fallback.
pub fn replay(path: &Path) -> Result<Vec<StoredMessage>> {
    let f = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut r = BufReader::new(f);
    let mut out = Vec::new();
    let mut line = Vec::new();
    let mut lineno = 0u32;
    loop {
        line.clear();
        if r.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        lineno += 1;
        if line.last() != Some(&b'\n') {
            break; // torn write: the only line allowed to be incomplete
        }
        match parse_log_line(&line) {
            Ok(Some(Replayed::Msg(m))) => out.push(m),
            Ok(Some(Replayed::Compact(keep))) => out.retain(|m: &StoredMessage| m.seq >= keep),
            Ok(Some(Replayed::Undo(drop_from))) => {
                out.retain(|m: &StoredMessage| m.seq < drop_from)
            }
            Ok(None) => {}
            Err(e) => return Err(Error::Session(format!("events.jsonl line {lineno}: {e}"))),
        }
    }
    Ok(out)
}

/// Legacy JSONL lines of a session dir, torn tail dropped (same rules as
/// `wal::migrate_dir`). Used once to import a pre-cutover session into WAL.
fn legacy_jsonl_lines(dir: &Path) -> Vec<Vec<u8>> {
    let src = dir.join(LOG_FILE);
    let Ok(bytes) = std::fs::read(&src) else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            if i > start {
                lines.push(bytes[start..i].to_vec());
            }
            start = i + 1;
        }
    }
    lines
}

/// One writer per session directory. The lock lives on a fixed file so it
/// survives /clear rotating events.jsonl.
fn lock_session(dir: &Path) -> Result<File> {
    let path = dir.join(LOCK_FILE);
    let lock = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&path)?;
    // SAFETY: `lock` is an open file descriptor owned by this function; flock
    // only needs a valid fd and cannot cause memory unsafety.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(Error::Session(format!(
            "{} is locked by another process",
            path.display()
        )));
    }
    Ok(lock)
}

/// Whether a process holds the session lock. Opens a second handle and probes
/// `flock` without blocking; a missing `.lock` means the session is free.
pub fn lock_is_held(dir: &Path) -> bool {
    let path = dir.join(LOCK_FILE);
    let Ok(f) = OpenOptions::new().read(true).write(true).open(&path) else {
        return false;
    };
    // SAFETY: `f` is a valid fd owned here; flock only needs that.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return true;
    }
    // SAFETY: same fd; releasing the probe lock we just took.
    unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_UN) };
    false
}

/// Rename a session directory under `root`. Refuses to touch a locked session
/// or to overwrite an existing one.
pub fn rename_session(root: &Path, old: &str, new: &str) -> Result<()> {
    let from = root.join(old);
    let to = root.join(new);
    if !from.is_dir() {
        return Err(Error::Session(format!("no such session {old}")));
    }
    if to.exists() {
        return Err(Error::Session(format!("session {new} already exists")));
    }
    if lock_is_held(&from) {
        return Err(Error::Session(format!(
            "session {old} is locked by another process"
        )));
    }
    std::fs::rename(&from, &to)?;
    Ok(())
}

impl Session {
    pub fn open(dir: &Path) -> Result<Session> {
        Self::open_with_budget(dir, RESULTS_BUDGET)
    }

    pub fn open_with_budget(dir: &Path, results_budget: u64) -> Result<Session> {
        let results = dir.join(RESULTS_DIR);
        std::fs::create_dir_all(&results)?;
        std::fs::create_dir_all(dir.join(TMP_DIR))?;
        let lock = lock_session(dir)?;
        let wal_path = dir.join(crate::wal::WAL_FILE);
        let wal_records = if wal_path.exists() {
            crate::wal::replay_wal(&wal_path)?.records
        } else {
            Vec::new()
        };
        // Legacy import: a pre-cutover session (or an empty WAL left by a
        // crashed first open) still has its history in events.jsonl. Import
        // it once into the WAL; the JSONL stays frozen on disk afterwards.
        // ponytail: import only when the WAL holds no records; /clear
        // archives any lingering JSONL so it can never resurrect.
        let (messages, usage, wal) = if wal_records.is_empty() && dir.join(LOG_FILE).exists() {
            let messages = replay(&dir.join(LOG_FILE))?;
            let usage = replay_usage(&dir.join(LOG_FILE));
            let lines = legacy_jsonl_lines(dir);
            let mut w = crate::wal::WalWriter::open(&wal_path)?;
            if !lines.is_empty() {
                let items: Vec<(u8, u64, &[u8])> = lines
                    .iter()
                    .map(|l| (crate::wal::KIND_MSG, 0, l.as_slice()))
                    .collect();
                w.append_batch(&items)?;
            }
            (messages, usage, w)
        } else {
            let mut usage = UsageTotals::default();
            fold_usage_payloads(&mut usage, &wal_records);
            let mut messages = Vec::new();
            for rec in &wal_records {
                match parse_log_line(&rec.payload).map_err(|e| {
                    Error::Session(format!("events.wal lsn {}: {e}", rec.header.lsn))
                })? {
                    Some(Replayed::Msg(m)) => messages.push(m),
                    Some(Replayed::Compact(keep)) => {
                        messages.retain(|m: &StoredMessage| m.seq >= keep)
                    }
                    Some(Replayed::Undo(drop_from)) => {
                        messages.retain(|m: &StoredMessage| m.seq < drop_from)
                    }
                    None => {}
                }
            }
            (messages, usage, crate::wal::WalWriter::open(&wal_path)?)
        };
        let seq = messages.last().map(|m| m.seq + 1).unwrap_or(1);
        let mut max_id = 0u64;
        let mut results_bytes = 0u64;
        for entry in std::fs::read_dir(&results)? {
            let entry = entry?;
            if let Some(id) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.strip_suffix(".txt"))
                .and_then(|n| n.parse::<u64>().ok())
            {
                max_id = max_id.max(id);
                results_bytes += entry.metadata()?.len();
            }
        }
        let history_bytes = messages
            .iter()
            .map(|m| (m.wire.len() + m.reasoning.as_ref().map(|r| r.len()).unwrap_or(0)) as u64)
            .sum();
        Ok(Session {
            dir: dir.to_path_buf(),
            seq,
            messages,
            wal,
            _lock: lock,
            next_result: max_id + 1,
            results_bytes,
            results_budget,
            history_bytes,
            history_limit: MAX_HISTORY_BYTES,
            usage,
        })
    }

    fn log_line(&self, m: &StoredMessage) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(br#"{"seq":"#);
        out.extend_from_slice(m.seq.to_string().as_bytes());
        out.extend_from_slice(br#","kind":"msg","role":"#);
        json_escape_into(m.role.as_str(), &mut out);
        out.extend_from_slice(br#","wire":"#);
        json_escape_into(std::str::from_utf8(&m.wire).unwrap_or(""), &mut out);
        if let Some(r) = &m.reasoning {
            out.extend_from_slice(br#","reasoning":"#);
            json_escape_into(std::str::from_utf8(r).unwrap_or(""), &mut out);
        }
        if let Some(img) = &m.image {
            out.extend_from_slice(br#","image":"#);
            json_escape_into(&img.path.to_string_lossy(), &mut out);
            out.extend_from_slice(br#","image_size":"#);
            out.extend_from_slice(img.size.to_string().as_bytes());
        }
        out.push(b'}');
        out
    }

    pub fn append(&mut self, mut msg: StoredMessage) -> Result<u32> {
        let size = (msg.wire.len() + msg.reasoning.as_ref().map(|r| r.len()).unwrap_or(0)) as u64;
        if self.history_bytes + size > self.history_limit {
            return Err(Error::Cap {
                what: "session history",
                limit: self.history_limit as usize,
            });
        }
        self.history_bytes += size;
        msg.seq = self.seq;
        self.seq += 1;
        let line = self.log_line(&msg);
        // WAL group-commit per append: durability matches the old
        // `sync()`-per-turn contract, with CRC+LSN instead of text lines.
        self.wal.append(crate::wal::KIND_MSG, 0, &line)?;
        self.messages.push(msg);
        Ok(self.seq - 1)
    }

    /// Rename this open session in place: move the directory, reopen the log
    /// and lock file handles at the new path (the old dir inode follows the
    /// rename, so only dir + paths change). Title is persisted too.
    pub fn relabel(&mut self, new_dir: &Path, title: &str) -> Result<()> {
        let new_dir = new_dir.to_path_buf();
        if new_dir.exists() {
            return Err(Error::Session(format!(
                "session {} already exists",
                new_dir.display()
            )));
        }
        if let Some(parent) = new_dir.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // The lock fd and log fd point at inodes that move with the rename,
        // so both keep working at the new path. Re-locking would deadlock
        // against ourselves (flock is per open-file-description).
        std::fs::rename(&self.dir, &new_dir)?;
        self.dir = new_dir;
        set_session_title(&self.dir, title)?;
        Ok(())
    }

    /// Archive the log and start an empty session (the lock moves to the new file).
    pub fn clear(&mut self) -> Result<PathBuf> {
        self.wal.sync()?;
        let wal_path = self.dir.join(crate::wal::WAL_FILE);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let archived = self.dir.join(format!("events.{stamp}.wal"));
        std::fs::rename(&wal_path, &archived)?;
        self.wal.restart(&wal_path)?;
        // A frozen pre-cutover JSONL would otherwise be re-imported as
        // history by the next open; archive it beside the WAL.
        let jsonl = self.dir.join(LOG_FILE);
        if jsonl.exists() {
            let legacy = self.dir.join(format!("events.{stamp}.jsonl"));
            let _ = std::fs::rename(&jsonl, &legacy);
        }
        self.prune_archives(KEEP_ARCHIVES)?;
        self.messages.clear();
        self.seq = 1;
        self.history_bytes = 0;
        self.usage = UsageTotals::default();
        Ok(archived)
    }

    /// Persistently drop messages older than `keep_seq` (turn-boundary compaction).
    /// The log is rewritten atomically so disk shrinks too, not just RAM.
    pub fn compact(&mut self, keep_seq: u32) -> Result<usize> {
        let before = self.messages.len();
        self.messages.retain(|m| m.seq >= keep_seq);
        let dropped = before - self.messages.len();
        if dropped == 0 {
            return Ok(0);
        }
        self.history_bytes = self
            .messages
            .iter()
            .map(|m| (m.wire.len() + m.reasoning.as_ref().map(|r| r.len()).unwrap_or(0)) as u64)
            .sum();
        self.rewrite_log()?;
        Ok(dropped)
    }

    /// Write only the live messages to a temp WAL, then rename over
    /// events.wal. The `.lock` file is untouched, so the session stays
    /// exclusively ours.
    fn rewrite_log(&mut self) -> Result<()> {
        let path = self.dir.join(crate::wal::WAL_FILE);
        let tmp = self.dir.join("events.wal.tmp");
        let _ = std::fs::remove_file(&tmp);
        {
            let mut w = crate::wal::WalWriter::open(&tmp)?;
            for m in &self.messages {
                let line = self.log_line(m);
                w.append(crate::wal::KIND_MSG, 0, &line)?;
            }
            // Usage lines are not messages: rewrite the totals as one record
            // so the session cost survives compaction and restart.
            let u = self.usage;
            let line = usage_line(
                u.in_tokens,
                u.out_tokens,
                u.cache_hit,
                u.cache_miss,
                u.cost_usd,
            );
            w.append(crate::wal::KIND_MSG, 0, line.as_bytes())?;
            w.sync()?;
        }
        std::fs::rename(&tmp, &path)?;
        self.wal.restart(&path)?;
        if let Ok(dir) = File::open(&self.dir) {
            dir.sync_all().ok();
        }
        Ok(())
    }

    /// Persistently drop the last user turn (user + assistant + tool results).
    pub fn undo_last_turn(&mut self) -> Result<usize> {
        let Some(start) = self.messages.iter().rposition(|m| m.role == Role::User) else {
            return Ok(0);
        };
        let drop_from = self.messages[start].seq;
        let before = self.messages.len();
        self.messages.retain(|m| m.seq < drop_from);
        let dropped = before - self.messages.len();
        if dropped > 0 {
            self.history_bytes = self
                .messages
                .iter()
                .map(|m| (m.wire.len() + m.reasoning.as_ref().map(|r| r.len()).unwrap_or(0)) as u64)
                .sum();
            let line = format!("{{\"seq\":0,\"kind\":\"undo\",\"keep_seq\":{drop_from}}}");
            self.wal.append(crate::wal::KIND_MSG, 0, line.as_bytes())?;
        }
        Ok(dropped)
    }

    /// Record a cancelled turn's partial assistant output as an inert audit
    /// record: replay ignores it (it is not a message) but the bytes that
    /// reached the user before Ctrl-C survive in the WAL.
    pub fn audit_partial(&mut self, partial: &[u8]) -> Result<()> {
        if partial.is_empty() {
            return Ok(());
        }
        let mut line = Vec::with_capacity(partial.len() + 32);
        line.extend_from_slice(br#"{"seq":0,"kind":"audit","partial":"#);
        json_escape_into(std::str::from_utf8(partial).unwrap_or(""), &mut line);
        line.push(b'}');
        self.wal.append(crate::wal::KIND_AUDIT, 0, &line)?;
        Ok(())
    }

    pub fn history_bytes(&self) -> u64 {
        self.history_bytes
    }

    /// Append a usage record and fold it into the session totals.
    pub fn record_usage(&mut self, u: &crate::core::Usage, cost_usd: f64) -> Result<()> {
        let input = if u.cache_hit + u.cache_miss > 0 {
            u.cache_hit + u.cache_miss
        } else {
            u.prompt_tokens
        };
        let line = usage_line(
            input as u64,
            u.completion_tokens as u64,
            u.cache_hit as u64,
            u.cache_miss as u64,
            cost_usd,
        );
        self.wal.append(crate::wal::KIND_MSG, 0, line.as_bytes())?;
        self.usage.in_tokens += input as u64;
        self.usage.out_tokens += u.completion_tokens as u64;
        self.usage.cache_hit += u.cache_hit as u64;
        self.usage.cache_miss += u.cache_miss as u64;
        self.usage.cost_usd += cost_usd;
        Ok(())
    }

    pub fn history_limit(&self) -> u64 {
        self.history_limit
    }

    /// Durability point: once per turn. WAL appends already fdatasync;
    /// this surfaces a poisoned writer.
    pub fn sync(&mut self) -> Result<()> {
        self.wal.sync()
    }

    /// Drop every stored reasoning field (start of a new user turn).
    pub fn begin_user_turn(&mut self) {
        for m in &mut self.messages {
            if let Some(r) = m.reasoning.take() {
                self.history_bytes = self.history_bytes.saturating_sub(r.len() as u64);
            }
        }
    }

    #[cfg(test)]
    pub fn set_history_limit(&mut self, limit: u64) {
        self.history_limit = limit;
    }

    fn prune_archives(&self, keep: usize) -> Result<()> {
        let mut archives: Vec<(u128, PathBuf)> = Vec::new();
        for entry in std::fs::read_dir(&self.dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(stamp) = name.to_str().and_then(|n| {
                let body = n.strip_prefix("events.")?;
                let body = body
                    .strip_suffix(".jsonl")
                    .or_else(|| body.strip_suffix(".wal"))?;
                body.parse::<u128>().ok()
            }) else {
                continue;
            };
            archives.push((stamp, entry.path()));
        }
        archives.sort_unstable();
        while archives.len() > keep {
            let (_, path) = archives.remove(0);
            std::fs::remove_file(path)?;
        }
        Ok(())
    }

    fn result_path(&self, id: u64) -> PathBuf {
        self.dir.join(RESULTS_DIR).join(format!("{id}.txt"))
    }

    fn commit_result(&mut self, id: u64, size: u64) -> Result<u64> {
        self.next_result = self.next_result.max(id + 1);
        self.results_bytes += size;
        self.evict()?;
        Ok(id)
    }

    /// Stream `r` into the result store without buffering it whole.
    pub fn store_reader<R: Read>(&mut self, r: &mut R) -> Result<(u64, u64)> {
        let id = self.next_result;
        let path = self.result_path(id);
        let mut f = File::create(&path)?;
        let mut buf = [0u8; COPY_BUF];
        let mut size = 0u64;
        loop {
            let n = r.read(&mut buf)?;
            if n == 0 {
                break;
            }
            f.write_all(&buf[..n])?;
            size += n as u64;
        }
        f.sync_data()?;
        self.commit_result(id, size)?;
        Ok((id, size))
    }

    #[cfg(test)]
    pub fn store_bytes(&mut self, bytes: &[u8]) -> Result<u64> {
        let (id, _) = self.store_reader(&mut &bytes[..])?;
        Ok(id)
    }

    pub fn store_file(&mut self, path: &Path) -> Result<(u64, u64)> {
        let mut f = File::open(path)?;
        self.store_reader(&mut f)
    }

    #[cfg(test)]
    pub fn load_result(&self, id: u64) -> Result<Vec<u8>> {
        Ok(std::fs::read(self.result_path(id))?)
    }

    /// Head+tail of a stored result, reading only those bytes.
    pub fn preview(&self, id: u64, head: usize, tail: usize) -> Result<String> {
        let path = self.result_path(id);
        let mut f = File::open(&path)?;
        let len = f.metadata()?.len() as usize;
        if len <= head + tail {
            let mut all = Vec::new();
            f.read_to_end(&mut all)?;
            return Ok(String::from_utf8_lossy(&all).into_owned());
        }
        let mut h = vec![0u8; head];
        f.read_exact(&mut h)?;
        f.seek(SeekFrom::End(-(tail as i64)))?;
        let mut t = vec![0u8; tail];
        f.read_exact(&mut t)?;
        Ok(format!(
            "{}\n...\n{}",
            String::from_utf8_lossy(&h),
            String::from_utf8_lossy(&t)
        ))
    }

    fn evict(&mut self) -> Result<()> {
        if self.results_bytes <= self.results_budget {
            return Ok(());
        }
        let mut files: Vec<(u64, u64)> = Vec::new();
        for entry in std::fs::read_dir(self.dir.join(RESULTS_DIR))? {
            let entry = entry?;
            if let Some(id) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.strip_suffix(".txt"))
                .and_then(|n| n.parse::<u64>().ok())
            {
                files.push((id, entry.metadata()?.len()));
            }
        }
        files.sort_unstable();
        for (id, size) in files {
            if self.results_bytes <= self.results_budget {
                break;
            }
            // ponytail: a single result larger than the budget is kept whole;
            // upgrade by splitting it into budget-sized chunks or rejecting it
            // at the tool boundary before storing.
            if id + 1 >= self.next_result {
                continue;
            }
            std::fs::remove_file(self.result_path(id))?;
            self.results_bytes = self.results_bytes.saturating_sub(size);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("clarkode-session-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    /// Reopen a dir just released by another Session: under parallel tests the
    /// flock can linger a few ms, so retry before failing.
    fn reopen(dir: &std::path::Path) -> Session {
        for _ in 0..200 {
            match Session::open(dir) {
                Ok(s) => return s,
                Err(e) if e.to_string().contains("locked") => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(e) => panic!("{e}"),
            }
        }
        panic!("{} stayed locked", dir.display());
    }

    fn msg(role: Role, wire: &[u8]) -> StoredMessage {
        StoredMessage::simple(0, role, wire.to_vec().into_boxed_slice())
    }

    #[test]
    fn append_and_replay_roundtrip() {
        let dir = tmpdir("roundtrip");
        {
            let mut s = Session::open(&dir).unwrap();
            s.append(msg(Role::User, br#""content":"hola""#)).unwrap();
            s.append(StoredMessage {
                seq: 0,
                role: Role::Assistant,
                wire: br#""content":"ok""#.to_vec().into_boxed_slice(),
                reasoning: Some(br#""reasoning_content":"pienso""#.to_vec().into_boxed_slice()),
                image: None,
            })
            .unwrap();
            s.append(StoredMessage {
                seq: 0,
                role: Role::User,
                wire: br#"{"type":"text","text":"mira"}"#.to_vec().into_boxed_slice(),
                reasoning: None,
                image: Some(ImageRef {
                    path: "/tmp/x.png".into(),
                    size: 1234,
                    mime: "image/png".into(),
                }),
            })
            .unwrap();
            s.sync().unwrap();
        }
        let s = reopen(&dir);
        assert_eq!(s.messages.len(), 3);
        assert_eq!(
            s.messages[1].reasoning.as_deref(),
            Some(&br#""reasoning_content":"pienso""#[..])
        );
        let img = s.messages[2].image.as_ref().unwrap();
        assert_eq!(img.path, PathBuf::from("/tmp/x.png"));
        assert_eq!(img.size, 1234);
        assert_eq!(&*img.mime, "image/png");
        assert_eq!(s.seq, 4);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn torn_wal_tail_is_discarded() {
        let dir = tmpdir("torn");
        let mut s = Session::open(&dir).unwrap();
        s.append(msg(Role::User, br#""content":"uno""#)).unwrap();
        s.sync().unwrap();
        drop(s);
        let mut f = OpenOptions::new()
            .append(true)
            .open(dir.join(crate::wal::WAL_FILE))
            .unwrap();
        f.write_all(b"IFDW\x01\x01\x00").unwrap();
        drop(f);
        let s = Session::open(&dir).unwrap();
        assert_eq!(s.messages.len(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn legacy_corruption_mid_file_errors_with_line() {
        // Pre-cutover JSONL corruption keeps the strict line-numbered error:
        // replay must never silently drop a valid-looking middle record.
        let dir = tmpdir("corrupt");
        std::fs::write(
            dir.join(LOG_FILE),
            b"{\"seq\":1,\"kind\":\"msg\",\"role\":\"user\",\"wire\":\"\\\"content\\\":\\\"uno\\\"\"}\nnot json\n{\"seq\":3,\"kind\":\"msg\",\"role\":\"user\",\"wire\":\"\\\"content\\\":\\\"tres\\\"\"}\n",
        )
        .unwrap();
        match Session::open(&dir) {
            Err(Error::Session(m)) => assert!(m.contains("line 2"), "{m}"),
            Err(e) => panic!("expected session error, got {e}"),
            Ok(_) => panic!("expected session error, got Ok"),
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn legacy_jsonl_session_imports_into_wal_on_open() {
        let dir = tmpdir("legacyimport");
        std::fs::write(
            dir.join(LOG_FILE),
            b"{\"seq\":1,\"kind\":\"msg\",\"role\":\"user\",\"wire\":\"\\\"content\\\":\\\"viejo\\\"\"}\n{\"seq\":2,\"kind\":\"msg\",\"role\":\"assistant\",\"wire\":\"\\\"content\\\":\\\"ok\\\"\"}\n",
        )
        .unwrap();
        let mut s = Session::open(&dir).unwrap();
        assert_eq!(s.messages.len(), 2);
        assert!(dir.join(crate::wal::WAL_FILE).exists(), "wal created");
        s.append(msg(Role::User, b"nuevo")).unwrap();
        drop(s);
        let s = Session::open(&dir).unwrap();
        assert_eq!(s.messages.len(), 3);
        assert_eq!(&*s.messages[2].wire, b"nuevo");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn only_one_writer_per_session() {
        let dir = tmpdir("lock");
        let first = Session::open(&dir).unwrap();
        match Session::open(&dir) {
            Err(Error::Session(m)) => assert!(m.contains("locked"), "{m}"),
            Ok(_) => panic!("second writer must be rejected"),
            Err(e) => panic!("unexpected error: {e}"),
        }
        drop(first);
        assert!(Session::open(&dir).is_ok());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rename_session_moves_only_free_directories() {
        let root = tmpdir("renameroot");
        let dir = root.join("vieja");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("events.jsonl"), b"x").unwrap();

        rename_session(&root, "vieja", "nueva").unwrap();
        assert!(!dir.exists());
        assert!(root.join("nueva").join("events.jsonl").exists());

        std::fs::create_dir_all(root.join("otra")).unwrap();
        match rename_session(&root, "nueva", "otra") {
            Err(Error::Session(m)) => assert!(m.contains("already exists"), "{m}"),
            other => panic!("expected collision error, got {other:?}"),
        }
        match rename_session(&root, "no-existe", "x") {
            Err(Error::Session(m)) => assert!(m.contains("no such"), "{m}"),
            other => panic!("expected missing error, got {other:?}"),
        }

        let held = Session::open(&root.join("nueva")).unwrap();
        match rename_session(&root, "nueva", "libre") {
            Err(Error::Session(m)) => assert!(m.contains("locked"), "{m}"),
            other => panic!("expected locked error, got {other:?}"),
        }
        drop(held);
        rename_session(&root, "nueva", "libre").unwrap();
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn usage_totals_survive_reopen() {
        let dir = tmpdir("usage");
        let u = crate::core::Usage {
            prompt_tokens: 150,
            completion_tokens: 20,
            reasoning_tokens: 0,
            cache_hit: 100,
            cache_miss: 50,
        };
        {
            let mut s = Session::open(&dir).unwrap();
            s.record_usage(&u, 0.000_25).unwrap();
            s.record_usage(&u, 0.000_25).unwrap();
            s.append(msg(Role::User, b"uno")).unwrap();
            s.append(msg(Role::User, b"dos")).unwrap();
            let keep = s.messages.last().unwrap().seq;
            assert_eq!(s.compact(keep).unwrap(), 1, "messages dropped");
            s.sync().unwrap();
        }
        // A parallel test can fork a child that briefly inherits this lock's
        // fd (flock is shared by the duplicated description until exec), so a
        // first open may see it busy for a few milliseconds.
        let mut s = None;
        for _ in 0..50 {
            match Session::open(&dir) {
                Ok(ok) => {
                    s = Some(ok);
                    break;
                }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(10)),
            }
        }
        let s = s.expect("lock is released after the writer is dropped");
        assert_eq!(s.usage.in_tokens, 300);
        assert_eq!(s.usage.out_tokens, 40);
        assert_eq!(s.usage.cache_hit, 200);
        assert_eq!(s.usage.cache_miss, 100);
        assert!((s.usage.cost_usd - 0.0005).abs() < 1e-12);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn lock_is_held_reflects_the_writer() {
        let dir = tmpdir("lockheld");
        let s = Session::open(&dir).unwrap();
        assert!(lock_is_held(&dir), "our own writer holds the lock");
        drop(s);
        assert!(!lock_is_held(&dir), "released after drop");
        assert!(!lock_is_held(&tmpdir("nolock")));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn undo_until_empty() {
        let dir = tmpdir("undoall");
        let mut s = Session::open(&dir).unwrap();
        s.append(msg(Role::User, b"a")).unwrap();
        s.append(msg(Role::Assistant, b"b")).unwrap();
        s.append(msg(Role::User, b"c")).unwrap();
        assert_eq!(s.undo_last_turn().unwrap(), 1);
        assert_eq!(s.undo_last_turn().unwrap(), 2);
        assert!(s.messages.is_empty());
        assert_eq!(s.undo_last_turn().unwrap(), 0);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn history_recovers_after_compact() {
        let dir = tmpdir("recover");
        let mut s = Session::open(&dir).unwrap();
        s.set_history_limit(10);
        s.append(msg(Role::User, b"12345")).unwrap();
        s.append(msg(Role::User, b"67890")).unwrap();
        assert!(s.append(msg(Role::User, b"x")).is_err(), "cap hit");
        let keep = s.messages.last().unwrap().seq;
        assert_eq!(s.compact(keep).unwrap(), 1);
        s.append(msg(Role::User, b"abc")).unwrap();
        assert_eq!(s.history_bytes(), 8);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn history_cap_rejects_growth() {
        let dir = tmpdir("histcap");
        let mut s = Session::open(&dir).unwrap();
        s.set_history_limit(12);
        s.append(msg(Role::User, b"12345")).unwrap();
        s.append(StoredMessage {
            seq: 0,
            role: Role::Assistant,
            wire: b"abc".to_vec().into_boxed_slice(),
            reasoning: Some(b"de".to_vec().into_boxed_slice()),
            image: None,
        })
        .unwrap();
        match s.append(msg(Role::User, b"6789")) {
            Err(Error::Cap {
                what: "session history",
                ..
            }) => {}
            other => panic!("expected history cap, got {other:?}"),
        }
        s.begin_user_turn();
        s.append(msg(Role::User, b"6789")).unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn clear_archives_and_resets() {
        let dir = tmpdir("clear");
        let mut s = Session::open(&dir).unwrap();
        s.append(msg(Role::User, b"uno")).unwrap();
        let archived = s.clear().unwrap();
        assert!(archived.exists());
        assert!(s.messages.is_empty());
        assert_eq!(s.seq, 1);
        s.append(msg(Role::User, b"dos")).unwrap();
        drop(s);
        let s = reopen(&dir);
        assert_eq!(s.messages.len(), 1, "only the post-clear session replays");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn compact_persists_across_replay() {
        let dir = tmpdir("compact");
        let mut s = Session::open(&dir).unwrap();
        s.append(msg(Role::User, b"11111")).unwrap();
        s.append(msg(Role::Assistant, b"22222")).unwrap();
        s.append(msg(Role::User, b"33333")).unwrap();
        let keep = s.messages.last().unwrap().seq;
        assert_eq!(s.compact(keep).unwrap(), 2);
        assert_eq!(s.messages.len(), 1);
        assert_eq!(s.history_bytes(), 5);
        drop(s);
        let s = Session::open(&dir).unwrap();
        assert_eq!(s.messages.len(), 1, "compaction survives replay");
        assert_eq!(&*s.messages[0].wire, b"33333");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn undo_drops_last_turn_and_survives_replay() {
        let dir = tmpdir("undo");
        let mut s = Session::open(&dir).unwrap();
        s.append(msg(Role::User, b"turno1")).unwrap();
        s.append(msg(Role::Assistant, b"resp1")).unwrap();
        s.append(msg(Role::User, b"turno2")).unwrap();
        s.append(msg(Role::Assistant, b"resp2")).unwrap();
        assert_eq!(s.undo_last_turn().unwrap(), 2);
        assert_eq!(s.messages.len(), 2);
        drop(s);
        let s = Session::open(&dir).unwrap();
        assert_eq!(s.messages.len(), 2);
        assert_eq!(&*s.messages[0].wire, b"turno1");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn clear_keeps_a_bounded_number_of_archives() {
        let dir = tmpdir("prune");
        let mut s = Session::open(&dir).unwrap();
        for i in 0..(KEEP_ARCHIVES + 3) {
            s.append(msg(Role::User, format!("m{i}").as_bytes()))
                .unwrap();
            std::thread::sleep(std::time::Duration::from_millis(2));
            s.clear().unwrap();
        }
        let archives = std::fs::read_dir(&dir)
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_str()
                    .and_then(|n| {
                        let body = n.strip_prefix("events.")?;
                        let body = body
                            .strip_suffix(".jsonl")
                            .or_else(|| body.strip_suffix(".wal"))?;
                        body.parse::<u128>().ok()
                    })
                    .is_some()
            })
            .count();
        assert_eq!(archives, KEEP_ARCHIVES);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn audit_partial_is_inert_on_replay() {
        let dir = tmpdir("audit");
        let mut s = Session::open(&dir).unwrap();
        s.append(msg(Role::User, b"pregunta")).unwrap();
        s.audit_partial(b"respuesta a medias").unwrap();
        s.audit_partial(b"").unwrap();
        drop(s);
        let s = Session::open(&dir).unwrap();
        assert_eq!(s.messages.len(), 1, "audit is not a message");
        assert_eq!(s.usage.in_tokens, 0, "audit is not usage");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn mixed_compact_and_undo_replay() {
        let dir = tmpdir("mixed");
        let mut s = Session::open(&dir).unwrap();
        s.append(msg(Role::User, b"t1")).unwrap();
        s.append(msg(Role::Assistant, b"a1")).unwrap();
        s.append(msg(Role::User, b"t2")).unwrap();
        s.append(msg(Role::Assistant, b"a2")).unwrap();
        s.append(msg(Role::User, b"t3")).unwrap();
        s.append(msg(Role::Assistant, b"a3")).unwrap();
        let keep = s.messages[4].seq; // t3
        s.compact(keep).unwrap();
        s.append(msg(Role::User, b"t4")).unwrap();
        s.append(msg(Role::Assistant, b"a4")).unwrap();
        s.undo_last_turn().unwrap();
        s.append(msg(Role::User, b"t5")).unwrap();
        drop(s);
        let s = Session::open(&dir).unwrap();
        let wires: Vec<&str> = s
            .messages
            .iter()
            .map(|m| std::str::from_utf8(&m.wire).unwrap())
            .collect();
        assert_eq!(wires, ["t3", "a3", "t5"]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn compact_rewrites_the_log_atomically() {
        let dir = tmpdir("compactdisk");
        let mut s = Session::open(&dir).unwrap();
        for i in 0..20 {
            s.append(msg(
                Role::User,
                format!("mensaje-{i:03}-xxxxxxxxxxxxxxxxxxxxxxxx").as_bytes(),
            ))
            .unwrap();
        }
        let before = std::fs::metadata(dir.join(crate::wal::WAL_FILE))
            .unwrap()
            .len();
        let keep = s.messages[15].seq;
        assert_eq!(s.compact(keep).unwrap(), 15);
        let after = std::fs::metadata(dir.join(crate::wal::WAL_FILE))
            .unwrap()
            .len();
        assert!(after < before, "disk must shrink: {after} < {before}");
        assert!(!dir.join("events.wal.tmp").exists());
        assert!(Session::open(&dir).is_err(), "lock survives the rewrite");
        drop(s);
        let s = Session::open(&dir).unwrap();
        assert_eq!(s.messages.len(), 5, "replay after compaction");
        let wires: Vec<String> = s
            .messages
            .iter()
            .map(|m| String::from_utf8(m.wire.to_vec()).unwrap())
            .collect();
        assert_eq!(wires[0], "mensaje-015-xxxxxxxxxxxxxxxxxxxxxxxx");
        assert_eq!(wires[4], "mensaje-019-xxxxxxxxxxxxxxxxxxxxxxxx");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn no_fd_leak_across_clear_and_compact() {
        fn fds_under(dir: &Path) -> usize {
            std::fs::read_dir("/proc/self/fd")
                .unwrap()
                .filter_map(|e| std::fs::read_link(e.ok()?.path()).ok())
                .filter(|p| p.starts_with(dir))
                .count()
        }
        let dir = tmpdir("fds");
        let mut s = Session::open(&dir).unwrap();
        for i in 0..50u32 {
            s.append(msg(Role::User, format!("m{i}").as_bytes()))
                .unwrap();
            if i % 2 == 0 {
                s.clear().unwrap();
            } else {
                let keep = s.messages.last().unwrap().seq;
                s.compact(keep).unwrap();
            }
        }
        assert!(fds_under(&dir) <= 2, "fd leak: {}", fds_under(&dir));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn fuzz_log_lines_never_panic() {
        let mut st = 0xdead_beef_cafe_f00d;
        for _ in 0..5000 {
            let len = (crate::core::test_rand(&mut st) % 1024) as usize;
            let input: Vec<u8> = (0..len)
                .map(|_| (crate::core::test_rand(&mut st) & 0xff) as u8)
                .collect();
            let _ = parse_log_line(&input);
        }
    }

    #[test]
    fn result_store_fifo() {
        let dir = tmpdir("fifo");
        let mut s = Session::open_with_budget(&dir, 10).unwrap();
        let a = s.store_bytes(b"aaaa").unwrap();
        let b = s.store_bytes(b"bbbb").unwrap();
        assert!(s.load_result(a).is_ok());
        let c = s.store_bytes(b"cccc").unwrap();
        assert!(s.load_result(a).is_err(), "oldest evicted");
        assert!(s.load_result(b).is_ok());
        assert!(s.load_result(c).is_ok());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn preview_handles_multibyte_at_cut_boundaries() {
        let dir = tmpdir("utf8preview");
        let mut s = Session::open(&dir).unwrap();
        let data: Vec<u8> = "ñ".repeat(10_000).into_bytes(); // 20 000 bytes
        let id = s.store_bytes(&data).unwrap();
        let p = s.preview(id, 1001, 1001).unwrap();
        assert!(p.contains("..."));
        assert!(p.starts_with('ñ') || p.starts_with('\u{fffd}'));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn preview_reads_head_and_tail() {
        let dir = tmpdir("preview");
        let mut s = Session::open(&dir).unwrap();
        let data: Vec<u8> = (0..10_000).map(|i| b'a' + (i % 26) as u8).collect();
        let id = s.store_bytes(&data).unwrap();
        let p = s.preview(id, 100, 100).unwrap();
        assert!(p.starts_with(&String::from_utf8_lossy(&data[..100]).to_string()));
        assert!(p.ends_with(&String::from_utf8_lossy(&data[9900..]).to_string()));
        assert!(p.contains("..."));
        std::fs::remove_dir_all(&dir).ok();
    }
}
