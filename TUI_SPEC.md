# TUI_SPEC - Clarkode terminal interface

Status: design. Derived from a source-code audit of the harnesses cloned in
`/mnt/disk-c/Proyectos` (deepseek-harness, FreeHand, fx, hermes-agent) plus the
current `clarkode` implementation. No Rust was modified to write this.

## 0. Goal and non-goals

Goal: make `clarkode` a usable daily terminal agent - readable Markdown, real
mouse, honest live metrics, paste, images when the terminal can show them -
inside the existing philosophy:

- 1 thread, synchronous I/O, `poll(2)` + self-pipe. No async runtime.
- No new dependency. `libc`, `serde`, `serde_json`, `rustls`+ring, `webpki-roots`.
- Static musl binary, `panic=abort`, instant start, tiny RSS.

Non-goals (verified as bloat in the audits, rejected): a shadow VT emulator
(fx keeps a 5.9k-line one), flexbox layout (hermes: TypeScript Yoga port),
interned cell pools with damage rectangles (hermes), a plugin framework
(hermes has 20 platform plugins and 61k lines of Python), Node/Python/TS
runtimes in the loop, syntax grammars (Shiki costs 120-175 ms warm-up in
deepseek-harness), graphics protocol queries that can hang.

## 1. Startup and modes

- `clarkode` with no subcommand:
  - `isatty(0) && isatty(1)` -> full-screen TUI (alternate screen).
  - otherwise -> one-shot pipe mode: read all of stdin as the prompt, run one
    turn, print the answer to stdout, diagnostics to stderr. `echo "x" | clarkode`
    must work and exit 0. Empty stdin -> usage on stderr, exit 2.
- Explicit subcommands are unchanged: `tui`, `ask`, `local`, `doctor`, `models`,
  `bot`. `clarkode tui` without a TTY is an error (it cannot draw).
- Precedence for options stays as `parse_flags` defines it.

Rationale: FreeHand gates interactivity on stdin being a tty and the
alternate screen on both (`cli.py:687-690`, `ui.py:1235-1241`); fx refuses to
start without a TTY (`app_entry_runtime.zig:243-255`). Pipe mode is what makes
the tool composable in UNIX terms.

## 2. Module layout (`src/tui/`)

Only what has a job; `tui.rs` becomes `tui/mod.rs`.

| File | Owns | Does not own |
|---|---|---|
| `mod.rs` | `Tui` state, command dispatch (`Command`, `CommandHost`), run loop, `AgentEvent` handling | drawing, parsing, markdown |
| `theme.rs` | one `Style` enum, ANSI SGR per style, one palette table | layout |
| `render.rs` | frame assembly, regions (`Rect`), hit-testing (`Rect::contains`), the single `write_all` per frame | input |
| `input.rs` | `parse_key`, bracketed paste, SGR mouse decoding, composer editing state | drawing |
| `markdown.rs` | pure `render(&str, width) -> Vec<StyledLine>`; inline and block rules; code lexer | terminal state |
| `media.rs` | image references, half-block painter, metadata cards | network |

`layout.rs` is not created: the four regions are computed in `render.rs`
(`header`, `transcript`, `composer`, `footer`) and a fifth (`popup`) only when
the command menu is open. Adding a theme = one table in `theme.rs`; adding a
command = `Command` + one match arm; adding a widget = a `Rect` plus a paint
function.

## 3. Terminal capabilities and safety

- Capability decisions come from environment heuristics only - never from a
  query that can block if the terminal does not answer (hermes'
  `terminalGraphics.ts:15-41` is env-only for this reason):
  - `TERM`/`TERM_PROGRAM`/`NO_COLOR`/`CLARKODE_*` overrides.
  - Kitty/Sixel graphics: only for terminals known to support it
    (kitty, Ghostty, WezTerm). `foot` (the only terminal on this machine,
    1.28.0) supports neither: verified against its man page and terminfo.
  - TrueColor: SGR 38;2;r;g;b is used unconditionally; terminals without it
    fall back to the nearest 256-color automatically? No - degrade to default
    colors when `TERM` is `dumb` or `NO_COLOR` is set.
- Modes enabled on entry (all in the alternate screen): `?1049h` alt screen,
  `?25l` hide cursor (shown at the composer), `?2004h` bracketed paste,
  `?1000h?1006h` SGR mouse (wheel + buttons). `?2026h/l` synchronized output
  around every frame - unsupported terminals ignore unknown private modes,
  so no detection is needed; `CLARKODE_SYNC=0` disables it if a terminal
  misbehaves.
- Keyboard enhancement: `\x1b[>1u` (Kitty) is NOT pushed (partial support is
  worse than none); CSI-u sequences are parsed if a terminal sends them.
  Multiline input is `Ctrl-J` or `Alt+Enter`, both universal. `Shift+Enter`
  works only where the terminal sends a distinct sequence (documented cut).
- Restore on exit, Drop and panic hook (async-signal-safe `libc::write` only,
  no stdio locks), always the full teardown in this order:
  `\x1b[?1000l\x1b[?1006l\x1b[?2004l\x1b[<u\x1b[?2026l\x1b[?1049l\x1b[?25h`
  then `tcsetattr`. A pty test asserts every mode is off after a panic.
- Resize: `SIGWINCH` handler only sets an atomic; the loop reparses the size and
  repaints. A shrink clears below the frame (`\x1b[J`, already done).

## 4. Regions and mouse contract

Screen (rows top to bottom): header 1 row, transcript flexible, popup (only
while `/` menu is open, max 6 rows), composer 1-6 rows, footer 1 row.

- Mouse events: SGR `\x1b[<b;x;yM/m`. Button 0 press = click, 64/65 = wheel
  up/down, 0 with motion bit = drag.
- Wheel: scroll transcript 3 lines per tick; while streaming the same applies
  (no special case).
- Click targets (hit-testing in paint order, last painted wins):
  1. transcript block header rows: toggle collapse of a tool/reasoning block;
  2. popup rows: select that command;
  3. composer: place the cursor at the clicked column/row;
  4. footer `[copy]` badge on a code block: copy that block via OSC 52.
- Copy: `[copy]` writes OSC 52 (`\x1b]52;c;<base64>\x07`); if the terminal does
  not support it, the badge prints "Copia con Shift+arrastrar" instead of
  silently doing nothing. `Shift`+drag always keeps native selection: we never
  enable motion tracking (`1002/1003`), only buttons+wheel (`1000`).
- Everything is disabled and restored on exit; no mouse sequence leaks.

## 5. Input

- `parse_key` extended: CSI-u (`\x1b[<code>;<mod>u`) for Enter with modifiers,
  `\x1b[200~`/`\x1b[201~` paste framing (content inserted literally, no Enter
  interpreted inside), SGR mouse, existing CSI/SS3.
- Paste: bounded at 1 MiB (same cap as one SSE line); a paste ending without
  its end marker is flushed when no bytes follow for 100 ms (fx
  `paste_framing.zig`, hermes watchdog). Pastes over 5 lines collapse to
  `[pasted N lines]` as an atomic editing unit.
- Composer: 1-6 rows, wraps by display width, `Ctrl-J`/`Alt+Enter` newline,
  `Enter` submits, history Up/Down, `Ctrl-U/W`, `Home/End`.
- During a turn stdin is multiplexed in the same `poll(2)` as the network so
  PgUp/PgDn/wheel/Ctrl-O still work while the model streams.

## 6. Markdown renderer (`markdown.rs`)

Pure function, no terminal state: `render(text, width) -> Vec<StyledLine>`.

- Streaming: the transcript keeps the settled text plus the in-flight tail.
  Blocks separated by a blank line are frozen and cached; only the tail is
  re-rendered each frame. An open fence renders as a code block with an "open"
  marker. (fx clones parser state for a provisional render,
  `assistant_presentation.zig:272-342`; we do the cheaper tail-only version.)
- Security: model output is sanitized first. Control bytes (C0 except `\n\t`,
  C1, invalid UTF-8) become visible escapes (`\x1b` -> `^[`) so a reply can
  never emit terminal sequences (fx `assistant_presentation.zig:440-444`).
- Blocks: ATX headings (bold + accent), bullet/numbered/task lists, nested
  quotes (`│`), tables with column alignment (buffered until the block closes),
  horizontal rules, fenced code (see 7), footnotes as plain lines.
- Inline: `**bold**`, `*italic*`, `` `code` ``, `[text](url)` -> OSC 8 link
  with the text visible and the URL dim, bare URLs dim.
- Diffs: inside a ```diff fence (and for `edit_file` tool results), `-` lines
  red, `+` green, context dim, hunk headers bold.
- Display width: one compact `wcwidth` table (`char_width`) with zero-width
  marks, combining ranges and wide East-Asian/emoji ranges. Never
  `chars().count()` for layout.

## 7. Code highlighting

A hand-written lexer, no grammar engine: per-language profile tables
(keywords, line comment, block comment, strings, numbers) for
`rust, c, sh, python, js/ts, json, yaml, toml, sql, zig, go` plus a default
plain profile. Cost is one O(n) scan per visible block at paint time; blocks
longer than 200 lines are highlighted only for their first 200 lines and the
rest stays plain (`… N lines not highlighted`). Unknown language = plain.
(fx does exactly this with `code_highlight_languages.zig`; hermes does it with
a regex tokenizer for 8 languages, `syntax.ts:12-117`.)

## 8. Media (`media.rs`)

- Images (PNG only in v1): a minimal decoder - zlib inflate (stored, fixed and
  dynamic Huffman), PNG filters 0-4, 8-bit RGB/RGBA/gray, non-interlaced only -
  downscaled to at most the visible cell box, painted with `▀`/`▄` half-blocks
  and truecolor. Decoded once per path+size+mtime+width into a small LRU
  (8 entries), never per frame. Kitty graphics (only when the terminal is in
  the known list) transmits the file once and paints placeholders; Sixel is
  not implemented.
- Decoder hardening (mandatory): a decompression bomb must be impossible -
  reject any IDAT stream that expands past 16 MiB or any image past
  4096x4096 px, before allocating pixel buffers; reject interlaced PNG,
  bit depths other than 8, and unknown chunk types; the decoder is part of
  the deterministic 5000-iteration fuzz gate. Every rejection (JPEG, WebP,
  GIF, interlaced PNG, malformed data, limit hit) falls back to the metadata
  card `▧ name · WxH · size`, never an error and never a panic.
- `foot` note: Sixel/OSC 52 may be announced at runtime (DA1) even when
  terminfo does not list them; v1 does not depend on either - half-blocks
  TrueColor are the universal path and capability gates are env-only.
- Any other format (JPEG/WebP/GIF/PDF/audio/video) renders a metadata card:
  `▧ name · type · size` with an OSC 8 `file://` link and `[open]` running
  `xdg-open` (only on click). No ffmpeg, no SDL, no image crate.
- Degradation: no graphics support -> half-blocks; no TrueColor -> card;
  unreadable file -> card with the error.
- Compression note: the spec budget allows a decoder; the inflate is ~250
  lines and is the only real size risk, measured at gate time.

## 9. Agent blocks and status

- Reasoning: collapsed by default, `▸ thought · N B`, expandable with
  `Ctrl-O` or click.
- Tool call: one header row `⚙ bash · running` -> `✓ bash · exit 0 · 0.4s`
  (duration measured in `tools::dispatch`), body folded to 6 lines with
  `… N more (Ctrl-O)`.
- Errors: red, always visible, never folded.
- Footer (kept, extended): `PLAN · status │ ctx 1.6k · 42t/s · in 12.3k out
  2.1k · $0.0012 · cache 87% · 1.6MiB`.
- Header: `clarkode <version> · <model> · effort <x> · session <name>`.

## 10. Streaming and the single thread

The turn runs inline in the same thread (today's design). While it runs, the
loop polls `stdin` + socket; a `Content` delta appends to the tail buffer and
requests a frame at most every 16 ms (existing throttle). Key handling during
a turn is limited to scroll, Ctrl-O and Ctrl-C (cancel). Any other key is
queued in the input buffer for after the turn.

## 11. Theme

`theme.rs` holds exactly one table:

```rust
pub struct Theme { pub user: Style, pub assistant: Style, pub reasoning: Style,
                   pub tool: Style, pub tool_ok: Style, pub tool_err: Style,
                   pub error: Style, pub accent: Style, pub dim: Style, ... }
pub const DEFAULT: Theme = ...;
```

Colors are ANSI 0-15 only (the terminal owns the palette). `CLARKODE_THEME`
is not a thing: one theme, change the table. This is what FreeHand's single
palette dict (`style.py:48-170`) buys, without the three style systems.

## 12. Budgets and acceptance gates

- Binary: <= 2.5 MiB musl ideal; <= 3.5 MiB hard ceiling (only if the PNG
  decoder lands). Measure and report the exact size.
- RSS: < 8 MiB idle TUI, < 16 MiB during a streaming turn with a large
  transcript (measured with `/proc/self/status` VmHWM).
- `cargo fmt --check`; `cargo clippy --all-targets -- -D warnings` in both
  profiles; `cargo test` in both profiles.
- Unit tests: markdown (headings, lists, tables, quotes, fences, diffs,
  inline styles, control-byte sanitization, width of wide/zero-width chars),
  lexer (per language, unknown language, long block), paste framing (complete,
  truncated, oversized), mouse decoding + hit-testing (each region), width
  table vs known cases, image decode (tiny PNG fixture built in the test),
  restore sequence on panic over a pty, deterministic fuzz >= 5000 iterations
  over `parse_key`, markdown and mouse parsers.
- Real pty gate: default startup in a TTY opens the TUI; `/` popup; paste
  multiline; mouse click expands a block and wheel scrolls; resize; Ctrl-O;
  Ctrl-C; Ctrl-D; full teardown sequence present; exit 0.
- Non-TTY gate: `echo "hola" | clarkode` runs one turn and exits 0.

## 13. Declared cuts (with the upgrade path)

| Cut | Why | Upgrade |
|---|---|---|
| Shift+Enter as newline | Needs Kitty keyboard push, partial support on many terminals | Parse CSI-u (already) and document Ctrl-J/Alt+Enter |
| Sixel images | Not supported by foot; needs a decoder and palette mapping | `media.rs` painter behind the same capability gate |
| JPEG/WebP/GIF inline | A real decoder is not Ponytail-sized | metadata card today; add a decoder only with evidence |
| Kitty graphics in foot | foot does not implement it | capability list in `render.rs` |
| OSC 52 in foot | terminfo has no `Ms`; may be ignored | `[copy]` states the fallback explicitly |
| Hardware scroll (DECSTBM) | Only pays off with a diffing engine we do not have | rewrite frames as diffs first |
| Inline (non alt-screen) mode | Alt screen is simpler and already works | a `Layout` mode switch like fx's |
