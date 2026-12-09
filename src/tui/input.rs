//! Key decoding: bytes from the terminal -> one `Key`.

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

/// Bracketed paste markers (DEC 2004).
pub const PASTE_START: &[u8] = b"\x1b[200~";
pub const PASTE_END: &[u8] = b"\x1b[201~";

/// Where a byte prefix stands relative to a bracketed paste.
#[derive(Debug, PartialEq, Eq)]
pub enum PasteState {
    /// Not a paste marker.
    No,
    /// Still a prefix of the start marker: keep buffering.
    Incomplete,
    /// The start marker is complete: the rest is literal pasted text.
    Start,
}

pub fn paste_state(buf: &[u8]) -> PasteState {
    if buf.starts_with(PASTE_START) && buf.len() >= PASTE_START.len() {
        PasteState::Start
    } else if PASTE_START.starts_with(buf) {
        PasteState::Incomplete
    } else {
        PasteState::No
    }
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
    fn paste_framing_states() {
        assert_eq!(paste_state(b"a"), PasteState::No);
        assert_eq!(paste_state(b"\x1b[20"), PasteState::Incomplete);
        assert_eq!(paste_state(b"\x1b[200~"), PasteState::Start);
        assert_eq!(paste_state(b"\x1b[200~hola"), PasteState::Start);
        assert_eq!(paste_state(b"\x1b[A"), PasteState::No);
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
    fn fuzz_key_parsing_never_panics() {
        let mut st = 0x9e37_79b9_7f4a_7c15;
        for _ in 0..5000 {
            let len = (crate::core::test_rand(&mut st) % 12) as usize;
            let input: Vec<u8> = (0..len)
                .map(|_| (crate::core::test_rand(&mut st) & 0xff) as u8)
                .collect();
            let _ = parse_key(&input);
        }
    }
}
