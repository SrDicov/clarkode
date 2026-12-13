//! Key decoding: bytes from the terminal -> one `Key`.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Enter,
    /// Ctrl-J or a modified Enter: a line break inside the composer.
    Newline,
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
    BackTab,
    Esc,
    CtrlA,
    CtrlB,
    CtrlC,
    CtrlD,
    CtrlE,
    CtrlF,
    CtrlK,
    CtrlL,
    CtrlN,
    CtrlO,
    CtrlP,
    CtrlT,
    CtrlU,
    CtrlW,
    CtrlY,
    CtrlZ,
    CtrlHome,
    CtrlEnd,
    CtrlLeft,
    CtrlRight,
    AltB,
    AltD,
    AltF,
    AltBackspace,
    AltLeft,
    AltRight,
    AltDelete,
    Mouse(Mouse),
    Resize,
}

/// One SGR mouse report (1006). Coordinates are 1-based.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mouse {
    pub x: usize,
    pub y: usize,
    pub button: MouseButton,
    /// True for press, false for release.
    pub press: bool,
    /// Motion bit set (a drag).
    pub motion: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    WheelUp,
    WheelDown,
    Other,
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

/// Can more bytes turn `buf` into a sequence we understand? Used to decide
/// whether an incomplete escape deserves a longer wait instead of becoming
/// a bare Esc (which would leak the rest of the sequence as text).
pub fn could_extend(buf: &[u8]) -> bool {
    if buf.first() != Some(&0x1b) {
        return false;
    }
    if buf.len() == 1 {
        return true;
    }
    match buf[1] {
        b'[' => {}
        b'O' => return buf.len() == 2,
        _ => return false, // Alt+Enter and friends are complete
    }
    let body = &buf[2..];
    if body.is_empty() {
        return true;
    }
    if let Some(params) = body.strip_prefix(b"<") {
        // SGR mouse: digits and semicolons, then M or m.
        return params.iter().all(|b| b.is_ascii_digit() || *b == b';') && params.len() < 24;
    }
    if PASTE_START.starts_with(&buf[1..]) {
        return true;
    }
    // Numeric CSI parameter list: the final byte may still be in flight.
    body.iter().all(|b| b.is_ascii_digit() || *b == b';') && body.len() < 8
}

/// Ctrl+letter reported by the Kitty protocol (CSI u).
fn ctrl_key(code: u32) -> Option<Key> {
    Some(match code {
        97 => Key::CtrlA,
        98 => Key::CtrlB,
        99 => Key::CtrlC,
        100 => Key::CtrlD,
        101 => Key::CtrlE,
        102 => Key::CtrlF,
        104 => Key::Backspace,
        107 => Key::CtrlK,
        108 => Key::CtrlL,
        110 => Key::CtrlN,
        111 => Key::CtrlO,
        112 => Key::CtrlP,
        116 => Key::CtrlT,
        117 => Key::CtrlU,
        119 => Key::CtrlW,
        121 => Key::CtrlY,
        122 => Key::CtrlZ,
        _ => return None,
    })
}

/// Alt+letter reported by the Kitty protocol (CSI u).
fn alt_key(code: u32) -> Option<Key> {
    Some(match code {
        98 => Key::AltB,
        100 => Key::AltD,
        102 => Key::AltF,
        127 => Key::AltBackspace,
        _ => return None,
    })
}

/// Parse one key from `input`. `None` means the sequence is incomplete.
pub fn parse_key(input: &[u8]) -> Option<(Key, usize)> {
    let b = *input.first()?;
    let key = match b {
        0x01 => (Key::CtrlA, 1),
        0x02 => (Key::CtrlB, 1),
        0x03 => (Key::CtrlC, 1),
        0x04 => (Key::CtrlD, 1),
        0x05 => (Key::CtrlE, 1),
        0x06 => (Key::CtrlF, 1),
        0x0b => (Key::CtrlK, 1),
        0x0c => (Key::CtrlL, 1),
        0x0e => (Key::CtrlN, 1),
        0x10 => (Key::CtrlP, 1),
        0x14 => (Key::CtrlT, 1),
        0x15 => (Key::CtrlU, 1),
        0x17 => (Key::CtrlW, 1),
        0x19 => (Key::CtrlY, 1),
        0x1a => (Key::CtrlZ, 1),
        0x0f => (Key::CtrlO, 1),
        b'\r' => (Key::Enter, 1),
        b'\n' => (Key::Newline, 1),
        0x7f | 0x08 => (Key::Backspace, 1),
        b'\t' => (Key::Tab, 1),
        0x1b => {
            // SGR mouse: ESC [ < b ; x ; y M (press) or m (release).
            if input.starts_with(b"\x1b[<") {
                let end = input.iter().position(|b| *b == b'M' || *b == b'm')?;
                let text = std::str::from_utf8(&input[3..end]).ok()?;
                let mut it = text.split(';');
                let b: u32 = it.next()?.parse().ok()?;
                let x: usize = it.next()?.parse().ok()?;
                let y: usize = it.next()?.parse().ok()?;
                if it.next().is_some() {
                    return None;
                }
                let button = match b & 0b1100_0011 {
                    0 => MouseButton::Left,
                    1 => MouseButton::Middle,
                    2 => MouseButton::Right,
                    64 => MouseButton::WheelUp,
                    65 => MouseButton::WheelDown,
                    _ => MouseButton::Other,
                };
                let mouse = Mouse {
                    x,
                    y,
                    button,
                    press: input[end] == b'M',
                    motion: b & 32 != 0,
                };
                return Some((Key::Mouse(mouse), end + 1));
            }
            // CSI / SS3 sequences; bare ESC when nothing follows.
            // Kitty keyboard (CSI u) is parsed when a terminal sends it; the
            // protocol is only enabled for terminals on the allowlist.
            if input.starts_with(b"\x1b[")
                && let Some(end) = input.iter().position(|b| *b == b'u')
            {
                let body = std::str::from_utf8(&input[2..end]).unwrap_or("");
                let mut it = body.split(';');
                let code: u32 = it.next().and_then(|c| c.parse().ok()).unwrap_or(27);
                // 1-based modifier set: shift=1, alt=2, ctrl=4, super=8.
                let mods = it
                    .next()
                    .and_then(|c| c.split(':').next())
                    .and_then(|c| c.parse::<u32>().ok())
                    .unwrap_or(1)
                    .saturating_sub(1);
                let (shift, alt, ctrl) = (mods & 1 != 0, mods & 2 != 0, mods & 4 != 0);
                let key = if code == 9 && shift {
                    Key::BackTab
                } else if code == 13 || code == 10 {
                    Key::Newline
                } else if code == 27 {
                    Key::Esc
                } else if code == 127 {
                    Key::Backspace
                } else if ctrl {
                    ctrl_key(code).unwrap_or(Key::Esc)
                } else if alt {
                    alt_key(code).unwrap_or(Key::Esc)
                } else {
                    char::from_u32(code).map(Key::Char).unwrap_or(Key::Esc)
                };
                return Some((key, end + 1));
            }
            let seq: &[(&[u8], Key)] = &[
                (b"\x1b\r", Key::Newline),
                (b"\x1bZ", Key::BackTab),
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
                // Modifier arrows and home/end (xterm CSI 1;N X).
                (b"\x1b[1;3D", Key::AltLeft),
                (b"\x1b[1;5D", Key::CtrlLeft),
                (b"\x1b[1;3C", Key::AltRight),
                (b"\x1b[1;5C", Key::CtrlRight),
                (b"\x1b[1;5H", Key::CtrlHome),
                (b"\x1b[1;5F", Key::CtrlEnd),
                (b"\x1b[3;3~", Key::AltDelete),
                (b"\x1b[3;5~", Key::AltDelete),
                (b"\x1b[Z", Key::BackTab),
                // Alt+letter (ESC prefix), and Alt+Backspace.
                (b"\x1bb", Key::AltB),
                (b"\x1bf", Key::AltF),
                (b"\x1bd", Key::AltD),
                (b"\x1b\x7f", Key::AltBackspace),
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
    fn extension_guard_for_partial_sequences() {
        assert!(could_extend(b"\x1b"), "bare Esc may start anything");
        assert!(could_extend(b"\x1b["), "CSI start");
        assert!(could_extend(b"\x1b[<0;4"), "partial mouse report");
        assert!(could_extend(b"\x1b[200"), "partial paste marker");
        assert!(could_extend(b"\x1b[13;2"), "partial CSI-u");
        assert!(could_extend(b"\x1bO"), "SS3 start");
        assert!(!could_extend(b"\x1b[A"), "complete sequence");
        assert!(!could_extend(b"\x1b\r"), "Alt+Enter is complete");
        assert!(!could_extend(b"a"));
    }

    #[test]
    fn newline_keys() {
        assert_eq!(parse_key(b"\r").unwrap().0, Key::Enter);
        assert_eq!(parse_key(b"\n").unwrap().0, Key::Newline, "Ctrl-J");
        assert_eq!(parse_key(b"\x1b\r").unwrap().0, Key::Newline, "Alt+Enter");
        // Kitty CSI-u: 13 with any modifier is a newline.
        assert_eq!(parse_key(b"\x1b[13;2u").unwrap().0, Key::Newline);
        assert_eq!(parse_key(b"\x1b[13;3u").unwrap().0, Key::Newline);
        assert_eq!(parse_key(b"\x1b[97u").unwrap().0, Key::Char('a'));
        assert_eq!(parse_key(b"\x1b[27u").unwrap().0, Key::Esc);
    }

    #[test]
    fn mouse_sgr_sequences() {
        let (k, used) = parse_key(b"\x1b[<0;10;5M").unwrap();
        assert_eq!(used, 10);
        assert_eq!(
            k,
            Key::Mouse(Mouse {
                x: 10,
                y: 5,
                button: MouseButton::Left,
                press: true,
                motion: false,
            })
        );
        let (k, _) = parse_key(b"\x1b[<64;3;2M").unwrap();
        assert!(matches!(
            k,
            Key::Mouse(Mouse {
                button: MouseButton::WheelUp,
                ..
            })
        ));
        let (k, _) = parse_key(b"\x1b[<0;10;5m").unwrap();
        assert!(matches!(k, Key::Mouse(Mouse { press: false, .. })));
        let (k, _) = parse_key(b"\x1b[<32;4;4M").unwrap();
        assert!(matches!(
            k,
            Key::Mouse(Mouse {
                motion: true,
                button: MouseButton::Left,
                ..
            })
        ));
        assert!(parse_key(b"\x1b[<0;10").is_none(), "incomplete waits");
        assert!(parse_key(b"\x1b[<0;x;5M").is_none(), "garbage is rejected");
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
    fn modified_keys_and_ctrl_letters() {
        assert_eq!(parse_key(b"\x01").unwrap().0, Key::CtrlA);
        assert_eq!(parse_key(b"\x0b").unwrap().0, Key::CtrlK);
        assert_eq!(parse_key(b"\x14").unwrap().0, Key::CtrlT);
        assert_eq!(parse_key(b"\x19").unwrap().0, Key::CtrlY);
        assert_eq!(parse_key(b"\x08").unwrap().0, Key::Backspace, "Ctrl-H");
        assert_eq!(parse_key(b"\x1b[Z").unwrap().0, Key::BackTab);
        assert_eq!(parse_key(b"\x1b[1;5D").unwrap().0, Key::CtrlLeft);
        assert_eq!(parse_key(b"\x1b[1;3C").unwrap().0, Key::AltRight);
        assert_eq!(parse_key(b"\x1b[3;5~").unwrap().0, Key::AltDelete);
        assert_eq!(parse_key(b"\x1bb").unwrap().0, Key::AltB);
        assert_eq!(parse_key(b"\x1b\x7f").unwrap().0, Key::AltBackspace);
        // Kitty: shift+tab, ctrl+letter and alt+letter.
        assert_eq!(parse_key(b"\x1b[9;2u").unwrap().0, Key::BackTab);
        assert_eq!(parse_key(b"\x1b[97;5u").unwrap().0, Key::CtrlA);
        assert_eq!(parse_key(b"\x1b[98;3u").unwrap().0, Key::AltB);
        assert_eq!(parse_key(b"\x1b[107;5u").unwrap().0, Key::CtrlK);
        assert_eq!(parse_key(b"\x1b[116;5u").unwrap().0, Key::CtrlT);
        // A plain letter keeps its character.
        assert_eq!(parse_key(b"\x1b[98u").unwrap().0, Key::Char('b'));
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
