//! Phase B binary WAL (ironfd §3): append-only records, 32 B header,
//! CRC32C, `pwritev` + `fdatasync` group commit, fail-stop on sync error.
//! Live store since cutover: `session::Session` appends here; payloads are
//! the exact former JSONL lines, so legacy `events.jsonl` sessions import
//! on first open (frozen afterwards, archived by `/clear`).

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::FileExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use crate::core::{Error, MAX_HISTORY_BYTES, Result};
use crate::session::LOG_FILE;

pub const WAL_FILE: &str = "events.wal";
const MAGIC: &[u8; 4] = b"IFDW";
const VERSION: u8 = 1;
pub const HEADER_LEN: usize = 32;
// Record kinds (ironfd §3). Migrated JSONL lines ride as KIND_MSG.
pub const KIND_TURN_START: u8 = 0;
pub const KIND_MSG: u8 = 1;
pub const KIND_LLM_DELTA: u8 = 2;
pub const KIND_TOOL_INTENT: u8 = 3;
pub const KIND_TOOL_RESULT: u8 = 4;
pub const KIND_AUDIT: u8 = 5;

/// Binary record header: exactly 32 B. CRC covers header bytes [0..28]
/// (CRC field zeroed by construction) followed by the payload.
#[repr(C)]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct WalRecordHeader {
    pub magic: [u8; 4],
    pub version: u8,
    pub kind: u8,
    pub flags: u16,
    pub lsn: u64,
    pub session_id: u64,
    pub payload_len: u32,
    pub crc32c: u32,
}

const fn crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0x82F6_3B78
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

static CRC_TABLE: [u32; 256] = crc_table();

/// CRC32C (Castagnoli), reflected. ponytail: software table only; add the
/// SSE4.2/ARMv8 hardware path only with a before/after profile (GAP §7).
pub fn crc32c(data: &[u8]) -> u32 {
    crc32c_update(0xFFFF_FFFF, data) ^ 0xFFFF_FFFF
}

fn crc32c_update(mut crc: u32, data: &[u8]) -> u32 {
    for &b in data {
        crc = CRC_TABLE[((crc ^ u32::from(b)) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc
}

impl WalRecordHeader {
    pub fn encode_into(&self, out: &mut [u8; HEADER_LEN]) {
        out[0..4].copy_from_slice(&self.magic);
        out[4] = self.version;
        out[5] = self.kind;
        out[6..8].copy_from_slice(&self.flags.to_le_bytes());
        out[8..16].copy_from_slice(&self.lsn.to_le_bytes());
        out[16..24].copy_from_slice(&self.session_id.to_le_bytes());
        out[24..28].copy_from_slice(&self.payload_len.to_le_bytes());
        out[28..32].copy_from_slice(&self.crc32c.to_le_bytes());
    }

    pub fn decode(bytes: &[u8]) -> Option<WalRecordHeader> {
        let raw: &[u8; HEADER_LEN] = bytes.first_chunk()?;
        let get_u16 = |at: usize| u16::from_le_bytes([raw[at], raw[at + 1]]);
        let get_u32 =
            |at: usize| u32::from_le_bytes([raw[at], raw[at + 1], raw[at + 2], raw[at + 3]]);
        let get_u64 = |at: usize| {
            let mut b = [0u8; 8];
            b.copy_from_slice(&raw[at..at + 8]);
            u64::from_le_bytes(b)
        };
        let mut magic = [0u8; 4];
        magic.copy_from_slice(&raw[0..4]);
        Some(WalRecordHeader {
            magic,
            version: raw[4],
            kind: raw[5],
            flags: get_u16(6),
            lsn: get_u64(8),
            session_id: get_u64(16),
            payload_len: get_u32(24),
            crc32c: get_u32(28),
        })
    }

    fn compute_crc(&self, payload: &[u8]) -> u32 {
        let mut head = [0u8; HEADER_LEN];
        let mut zeroed = *self;
        zeroed.crc32c = 0;
        zeroed.encode_into(&mut head);
        crc32c_update(crc32c_update(0xFFFF_FFFF, &head[..28]), payload) ^ 0xFFFF_FFFF
    }

    fn valid(&self, payload: &[u8]) -> bool {
        self.magic == *MAGIC && self.version == VERSION && self.compute_crc(payload) == self.crc32c
    }
}

#[derive(Clone, Debug)]
pub struct WalRecord {
    pub header: WalRecordHeader,
    pub payload: Vec<u8>,
}

#[derive(Clone, Debug, Default)]
pub struct WalReplay {
    pub records: Vec<WalRecord>,
    /// Offset just past the last valid record (the truncation point).
    pub valid_len: u64,
    /// True when a torn/corrupt tail was found and excluded.
    pub truncated: bool,
}

/// Scan a WAL file. Stops at the first incomplete header, incomplete
/// payload, or CRC mismatch — everything from there on is a torn tail.
pub fn replay_wal(path: &Path) -> Result<WalReplay> {
    let mut out = WalReplay::default();
    let Ok(mut f) = File::open(path) else {
        return Ok(out);
    };
    let mut offset = 0u64;
    loop {
        f.seek(SeekFrom::Start(offset))?;
        let mut head = [0u8; HEADER_LEN];
        match f.read_exact(&mut head) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                // Clean EOF exactly at `offset` is not truncation; only
                // leftover bytes past the last good record are a torn tail.
                let mut probe = [0u8; 1];
                f.seek(SeekFrom::Start(offset))?;
                out.truncated = matches!(f.read(&mut probe), Ok(1));
                break;
            }
            Err(e) => return Err(e.into()),
        }
        let Some(header) = WalRecordHeader::decode(&head) else {
            out.truncated = true;
            break;
        };
        if header.payload_len as u64 > MAX_HISTORY_BYTES {
            out.truncated = true;
            break;
        }
        let mut payload = vec![0u8; header.payload_len as usize];
        match f.read_exact(&mut payload) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                out.truncated = true;
                break;
            }
            Err(e) => return Err(e.into()),
        }
        if !header.valid(&payload) {
            out.truncated = true;
            break;
        }
        offset += HEADER_LEN as u64 + u64::from(header.payload_len);
        out.valid_len = offset;
        out.records.push(WalRecord { header, payload });
    }
    Ok(out)
}

fn fdatasync_file(f: &File) -> io::Result<()> {
    loop {
        // SAFETY: `f` is a live fd owned by the caller for the call.
        if unsafe { libc::fdatasync(f.as_raw_fd()) } == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

fn pwritev_all(f: &File, blob: &[u8], offset: u64) -> io::Result<()> {
    let mut written = 0usize;
    while written < blob.len() {
        let iov = libc::iovec {
            // SAFETY: `blob` outlives the call; the slice is remainingsized.
            iov_base: unsafe { blob.as_ptr().add(written) } as *mut libc::c_void,
            iov_len: blob.len() - written,
        };
        // SAFETY: valid fd, readable iovec of `blob.len()-written` bytes.
        let n = unsafe {
            libc::pwritev(
                f.as_raw_fd(),
                &iov,
                1,
                libc::off_t::try_from(offset).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "wal offset overflow")
                })? + written as libc::off_t,
            )
        };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "wal pwritev zero"));
        }
        written += n as usize;
    }
    Ok(())
}

/// Append-only writer with group commit per batch: one `pwritev` for the
/// whole batch, one `fdatasync`, LSNs become durable only after sync.
/// Any sync/write failure poisons the writer (fail-stop): the file is
/// truncated back to the last committed offset and later appends refuse.
pub struct WalWriter {
    file: File,
    path: PathBuf,
    next_lsn: u64,
    committed_len: u64,
    poisoned: bool,
    syncer: fn(&File) -> io::Result<()>,
}

impl WalWriter {
    /// Open (creating if needed) and recover: truncate any torn tail at
    /// the first invalid record, resume LSNs after the last valid one.
    pub fn open(path: &Path) -> Result<WalWriter> {
        let replayed = replay_wal(path)?;
        let next_lsn = replayed.records.last().map_or(1, |r| r.header.lsn + 1);
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)?;
        if replayed.truncated {
            file.set_len(replayed.valid_len)?;
        }
        Ok(WalWriter {
            file,
            path: path.to_path_buf(),
            next_lsn,
            committed_len: replayed.valid_len,
            poisoned: false,
            syncer: fdatasync_file,
        })
    }

    #[cfg(test)]
    fn with_syncer(mut self, syncer: fn(&File) -> io::Result<()>) -> WalWriter {
        self.syncer = syncer;
        self
    }

    pub fn next_lsn(&self) -> u64 {
        self.next_lsn
    }

    pub fn poisoned(&self) -> bool {
        self.poisoned
    }

    /// Encode + write + sync one batch as a group commit.
    pub fn append_batch(&mut self, items: &[(u8, u64, &[u8])]) -> Result<Vec<u64>> {
        if self.poisoned {
            return Err(Error::Session(format!(
                "wal {} is poisoned after a sync failure; reopen to recover",
                self.path.display()
            )));
        }
        let mut blob: Vec<u8> = Vec::new();
        let mut lsns = Vec::with_capacity(items.len());
        for &(kind, session_id, payload) in items {
            if payload.len() as u64 > MAX_HISTORY_BYTES {
                return Err(Error::Cap {
                    what: "wal payload",
                    limit: MAX_HISTORY_BYTES as usize,
                });
            }
            let lsn = self.next_lsn + lsns.len() as u64;
            #[allow(clippy::cast_possible_truncation)]
            let payload_len = payload.len() as u32;
            let mut header = WalRecordHeader {
                magic: *MAGIC,
                version: VERSION,
                kind,
                flags: 0,
                lsn,
                session_id,
                payload_len,
                crc32c: 0,
            };
            header.crc32c = header.compute_crc(payload);
            let mut head = [0u8; HEADER_LEN];
            header.encode_into(&mut head);
            blob.extend_from_slice(&head);
            blob.extend_from_slice(payload);
            lsns.push(lsn);
        }
        if blob.is_empty() {
            return Ok(lsns);
        }
        if let Err(e) = pwritev_all(&self.file, &blob, self.committed_len)
            .and_then(|()| (self.syncer)(&self.file))
        {
            // Fail-stop: roll the file back to the last durable offset.
            let _ = self.file.set_len(self.committed_len);
            let _ = self.file.write_at(&[], self.committed_len);
            self.poisoned = true;
            return Err(Error::Session(format!(
                "wal {} commit failed ({e}); truncated to last good LSN",
                self.path.display()
            )));
        }
        self.committed_len += blob.len() as u64;
        if let Some(last) = lsns.last() {
            self.next_lsn = last + 1;
        }
        Ok(lsns)
    }

    pub fn append(&mut self, kind: u8, session_id: u64, payload: &[u8]) -> Result<u64> {
        Ok(self.append_batch(&[(kind, session_id, payload)])?[0])
    }

    /// Durability point for callers that batch in memory (appends already
    /// fdatasync; this only surfaces a poisoned writer).
    pub fn sync(&self) -> Result<()> {
        if self.poisoned {
            return Err(Error::Session(format!(
                "wal {} is poisoned after a sync failure; reopen to recover",
                self.path.display()
            )));
        }
        (self.syncer)(&self.file)?;
        Ok(())
    }

    /// Close the current file and reopen `path` (used after the file was
    /// renamed away by clear, or replaced by compact's atomic rewrite).
    pub fn restart(&mut self, path: &Path) -> Result<()> {
        *self = Self::open(path)?;
        Ok(())
    }
}

/// Convert `events.jsonl` in `dir` to `events.wal` (atomic tmp+rename).
/// Mirrors `session::replay` torn-tail rules: a final line without `\n`
/// is dropped, empty lines are skipped. The JSONL is left untouched.
/// ponytail: one record per line, session_id 0 (single-session files);
/// real session ids arrive with the live cutover.
pub fn migrate_dir(dir: &Path) -> Result<usize> {
    let src = dir.join(LOG_FILE);
    let bytes = std::fs::read(&src)
        .map_err(|e| Error::Session(format!("migrate: cannot read {}: {e}", src.display())))?;
    let mut lines: Vec<&[u8]> = Vec::new();
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            let line = &bytes[start..i];
            if !line.is_empty() {
                lines.push(line);
            }
            start = i + 1;
        }
    }
    // bytes[start..] without trailing '\n' = torn write: dropped, as replay.
    let tmp = dir.join(format!("{WAL_FILE}.tmp"));
    let dst = dir.join(WAL_FILE);
    let _ = std::fs::remove_file(&tmp);
    let count = {
        let mut w = WalWriter::open(&tmp)?;
        let items: Vec<(u8, u64, &[u8])> =
            lines.iter().map(|line| (KIND_MSG, 0u64, *line)).collect();
        w.append_batch(&items)?;
        lines.len()
    };
    std::fs::rename(&tmp, &dst)?;
    if let Ok(d) = File::open(dir) {
        d.sync_all().ok();
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{align_of, offset_of, size_of};

    fn tmpdir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("clarkode-wal-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn eio_sync(_f: &File) -> io::Result<()> {
        Err(io::Error::other("injected EIO"))
    }

    #[test]
    fn header_layout_is_32_bytes() {
        assert_eq!(size_of::<WalRecordHeader>(), 32);
        assert_eq!(offset_of!(WalRecordHeader, magic), 0);
        assert_eq!(offset_of!(WalRecordHeader, version), 4);
        assert_eq!(offset_of!(WalRecordHeader, kind), 5);
        assert_eq!(offset_of!(WalRecordHeader, flags), 6);
        assert_eq!(offset_of!(WalRecordHeader, lsn), 8);
        assert_eq!(offset_of!(WalRecordHeader, session_id), 16);
        assert_eq!(offset_of!(WalRecordHeader, payload_len), 24);
        assert_eq!(offset_of!(WalRecordHeader, crc32c), 28);
        let _ = align_of::<WalRecordHeader>();
    }

    #[test]
    fn crc32c_known_vector_and_bit_flip() {
        // Standard CRC32C check value for "123456789".
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
        let mut header = WalRecordHeader {
            magic: *MAGIC,
            version: VERSION,
            kind: KIND_MSG,
            flags: 0,
            lsn: 7,
            session_id: 3,
            payload_len: 5,
            crc32c: 0,
        };
        header.crc32c = header.compute_crc(b"hello");
        assert!(header.valid(b"hello"));
        let mut flipped = b"hello".to_vec();
        flipped[0] ^= 1;
        assert!(!header.valid(&flipped), "one flipped payload bit must fail");
        let mut bad_head = header;
        bad_head.lsn ^= 1;
        assert!(
            !bad_head.valid(b"hello"),
            "one flipped header bit must fail"
        );
    }

    #[test]
    fn write_replay_roundtrip_group_commit() {
        let dir = tmpdir("roundtrip");
        let path = dir.join(WAL_FILE);
        let mut w = WalWriter::open(&path).unwrap();
        let lsns = w
            .append_batch(&[
                (KIND_TURN_START, 9, b"turn"),
                (KIND_MSG, 9, b"hello"),
                (KIND_AUDIT, 9, b"audit"),
            ])
            .unwrap();
        assert_eq!(lsns, vec![1, 2, 3]);
        assert_eq!(w.next_lsn(), 4);
        drop(w);
        let r = replay_wal(&path).unwrap();
        assert!(!r.truncated);
        assert_eq!(r.records.len(), 3);
        assert_eq!(r.records[1].payload, b"hello");
        assert_eq!(r.records[2].header.kind, KIND_AUDIT);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn crash_truncated_tail_recovers_last_good_lsn() {
        let dir = tmpdir("crash");
        let path = dir.join(WAL_FILE);
        {
            let mut w = WalWriter::open(&path).unwrap();
            w.append(KIND_MSG, 1, b"uno").unwrap();
            w.append(KIND_MSG, 1, b"dos").unwrap();
            w.append(KIND_MSG, 1, b"tres-queue").unwrap();
        }
        // Simulate a crash mid-write of the last record.
        let len = std::fs::metadata(&path).unwrap().len();
        OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(len - 4)
            .unwrap();
        let r = replay_wal(&path).unwrap();
        assert!(r.truncated);
        assert_eq!(
            r.records.iter().map(|x| x.header.lsn).collect::<Vec<_>>(),
            vec![1, 2]
        );
        // Reopen truncates the torn tail and resumes after LSN 2.
        let mut w = WalWriter::open(&path).unwrap();
        assert_eq!(w.next_lsn(), 3);
        assert_eq!(w.append(KIND_MSG, 1, b"tres").unwrap(), 3);
        drop(w);
        let r = replay_wal(&path).unwrap();
        assert_eq!(r.records.len(), 3);
        assert_eq!(r.records[2].payload, b"tres");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn corrupt_crc_truncates_at_first_invalid_record() {
        let dir = tmpdir("corrupt");
        let path = dir.join(WAL_FILE);
        {
            let mut w = WalWriter::open(&path).unwrap();
            w.append(KIND_MSG, 1, b"uno").unwrap();
            w.append(KIND_MSG, 1, b"dos").unwrap();
            w.append(KIND_MSG, 1, b"tres").unwrap();
        }
        // Flip one payload bit in record 2 (offset of record 2 payload).
        let rec1 = HEADER_LEN as u64 + 3;
        let at = rec1 + HEADER_LEN as u64;
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let mut byte = [0u8; 1];
        f.read_exact_at(&mut byte, at).unwrap();
        byte[0] ^= 1;
        f.write_all_at(&byte, at).unwrap();
        drop(f);
        let r = replay_wal(&path).unwrap();
        assert!(r.truncated);
        assert_eq!(r.valid_len, rec1);
        assert_eq!(r.records.len(), 1);
        assert_eq!(r.records[0].payload, b"uno");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn sync_failure_poisons_writer_fail_stop() {
        let dir = tmpdir("eio");
        let path = dir.join(WAL_FILE);
        let mut w = WalWriter::open(&path).unwrap().with_syncer(eio_sync);
        let err = w.append(KIND_MSG, 1, b"uno");
        assert!(err.is_err(), "EIO on fdatasync must fail the commit");
        assert!(w.poisoned());
        assert!(
            w.append(KIND_MSG, 1, b"dos").is_err(),
            "poisoned writer must refuse further appends"
        );
        // Rolled back: nothing durable beyond the last good offset (0).
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
        drop(w);
        // A fresh writer recovers cleanly on the same file.
        let mut w = WalWriter::open(&path).unwrap();
        assert_eq!(w.append(KIND_MSG, 1, b"uno").unwrap(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn migrate_from_jsonl_preserves_replay_and_drops_torn_tail() {
        let dir = tmpdir("migrate");
        let line1 = br#"{"seq":1,"kind":"msg","role":"user","wire":"\"content\":\"uno\""}"#;
        let line2 = br#"{"seq":2,"kind":"msg","role":"assistant","wire":"\"content\":\"dos\""}"#;
        let mut j = Vec::new();
        j.extend_from_slice(line1);
        j.push(b'\n');
        j.extend_from_slice(line2);
        j.push(b'\n');
        j.extend_from_slice(br#"{"seq":3,"kind":"msg","role":"us"#); // torn
        std::fs::write(dir.join(LOG_FILE), &j).unwrap();

        assert_eq!(migrate_dir(&dir).unwrap(), 2);
        let r = replay_wal(&dir.join(WAL_FILE)).unwrap();
        assert!(!r.truncated);
        assert_eq!(r.records.len(), 2);
        assert_eq!(r.records[0].payload.as_slice(), &line1[..]);
        assert_eq!(r.records[1].payload.as_slice(), &line2[..]);
        assert_eq!(r.records[0].header.lsn, 1);
        assert_eq!(r.records[1].header.lsn, 2);
        // JSONL untouched: existing replay still works (transition release).
        let msgs = crate::session::replay(&dir.join(LOG_FILE)).unwrap();
        assert_eq!(msgs.len(), 2);
        // Idempotent: re-migrate yields the same records.
        assert_eq!(migrate_dir(&dir).unwrap(), 2);
        assert_eq!(replay_wal(&dir.join(WAL_FILE)).unwrap().records.len(), 2);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 1M random headers through decode+CRC validation: no panic.
    /// Run with: cargo test --release -- --ignored fuzz_wal_decode_1m
    #[test]
    #[ignore = "1M iterations; run in release"]
    fn fuzz_wal_decode_1m() {
        let mut st = 0x1234_5678_9abc_def0;
        for _ in 0..1_000_000 {
            let len = (crate::core::test_rand(&mut st) % 96) as usize;
            let bytes: Vec<u8> = (0..len)
                .map(|_| (crate::core::test_rand(&mut st) & 0xff) as u8)
                .collect();
            if let Some(h) = WalRecordHeader::decode(&bytes) {
                let _ = h.valid(&bytes);
            }
        }
    }
}

/// tear property tests: barriers over the WAL contract, not one example.
#[cfg(test)]
mod tear_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use tear_pbt::prelude::*;

    static TRIAL: AtomicU64 = AtomicU64::new(0);

    fn tmpdir() -> PathBuf {
        let n = TRIAL.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("clarkode-tear-wal-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn items(payloads: &[Vec<u8>]) -> Vec<(u8, u64, &[u8])> {
        payloads
            .iter()
            .map(|p| (KIND_MSG, 7, p.as_slice()))
            .collect()
    }

    /// Every batch appended and synced replays byte-for-byte, with LSNs
    /// starting at 1 and strictly increasing by one: no record is rewritten,
    /// reordered or lost.
    #[tear_pbt::test]
    fn wal_append_replay_roundtrip(cx: &mut PropCx, payloads: Vec<Vec<u8>>) {
        cx.target(payloads.len() as f64, "payloads");
        let dir = tmpdir();
        let path = dir.join(WAL_FILE);
        let mut w = WalWriter::open(&path).unwrap();
        let lsns = w.append_batch(&items(&payloads)).unwrap();
        let want: Vec<u64> = (1..=payloads.len() as u64).collect();
        prop_assert_eq!(lsns, want);
        w.sync().unwrap();
        drop(w);
        let replay = replay_wal(&path).unwrap();
        prop_assert_eq!(replay.records.len(), payloads.len());
        prop_assert!(!replay.truncated);
        for (rec, p) in replay.records.iter().zip(&payloads) {
            prop_assert_eq!(rec.header.kind, KIND_MSG);
            prop_assert_eq!(rec.header.session_id, 7);
            prop_assert_eq!(rec.payload.as_slice(), p.as_slice());
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Reopening a synced WAL keeps the old records byte-for-byte and the new
    /// LSNs continue where the old ones ended: a restart never rewrites or
    /// reuses durable history.
    #[tear_pbt::test]
    fn wal_reopen_preserves_prefix_and_continues_lsn(
        cx: &mut PropCx,
        first: Vec<Vec<u8>>,
        more: Vec<Vec<u8>>,
    ) {
        cx.target((first.len() + more.len()) as f64, "records");
        let dir = tmpdir();
        let path = dir.join(WAL_FILE);
        {
            let mut w = WalWriter::open(&path).unwrap();
            w.append_batch(&items(&first)).unwrap();
            w.sync().unwrap();
        }
        let mut w = WalWriter::open(&path).unwrap();
        let lsns = w.append_batch(&items(&more)).unwrap();
        let base = first.len() as u64;
        let want: Vec<u64> = (base + 1..=base + more.len() as u64).collect();
        prop_assert_eq!(lsns, want);
        w.sync().unwrap();
        drop(w);
        let replay = replay_wal(&path).unwrap();
        let all: Vec<Vec<u8>> = first.iter().chain(&more).cloned().collect();
        prop_assert_eq!(replay.records.len(), all.len());
        for (rec, p) in replay.records.iter().zip(&all) {
            prop_assert_eq!(rec.payload.as_slice(), p.as_slice());
        }
        std::fs::remove_dir_all(&dir).ok();
    }
}
