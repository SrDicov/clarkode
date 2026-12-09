# Clarkode - Rust agent harness

One binary crate (no library): `src/main.rs` is the crate root, owns the CLI,
the agent loop and the `AgentEvent`/`CommandHost` seams, and declares every
module. DeepSeek wire format, pricing table and the chat-platform bots live in
the modules below.

## Gates (all four before a commit)

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings          # also --no-default-features
cargo test                                        # also --no-default-features
cargo build --release --target x86_64-unknown-linux-musl
```

The pty gate is a manual python script (run the TUI in a pty, assert alt-screen
exit, resize, Ctrl-Z/C/D, exit 0), not a cargo test. Release budget: < 2 MiB.

## Hard constraints (do not "fix" these by adding dependencies)

- Allowed deps: `libc`, `serde`, `serde_json`, `rustls`+ring and `webpki-roots`
  (feature `tls` only). No tokio, hyper, reqwest, clap, regex, log, tracing,
  anyhow, thiserror.
- One thread, synchronous I/O, `poll(2)` + self-pipe for cancellation.
- HTTP/1.1 and TLS glue are hand-written in `src/transport.rs`; do not replace
  them with a crate. The same file serves plain `http://` endpoints.
- The release profile is deliberately tuned (`opt-level="s"`, fat LTO,
  `panic="abort"`, stripped): don't change it casually.
- `--no-default-features` (local-only build) must keep compiling: gate network
  code with `#[cfg(feature = "tls")]` and provide stub commands
  (`fn x_cmd(_args: &[String]) -> Result<()>`). Beware of inserting code
  between a `#[cfg(...)]` attribute and the item it decorates.

## Layout that is not obvious from filenames

- `src/deepseek.rs` - DeepSeek wire (request writer + SSE accumulator), base64
  image streaming AND the official pricing table.
- `src/transport.rs` - HTTP/1.1, TLS via rustls, chunked bodies, cancellation.
- `src/session.rs` - append-only `events.jsonl`, replay, result store FIFO; one
  writer per directory via `flock` on `.lock`.
- `src/channels.rs` - chat platforms behind one `Channel` trait: Telegram
  (Bot API long poll), Discord (hand-written WebSocket gateway), WhatsApp
  (inbound webhook + Graph API). Registry: `NAMES` + one `open()` arm.
- `src/tui.rs` - ANSI TUI and the slash-command dispatcher; the bot loop reuses
  the same `parse_command`/`execute_command`.

## Testing quirks

- Tests run in parallel: global state (terminal termios, signal pipe) needs a
  test mutex - there is one for the pty tests.
- Temp dirs go under `std::env::temp_dir()` with a per-test tag and PID.
- Network tests are loopback fixtures (`TcpListener` + a fake HTTP/WS/Gateway
  server), never the real API. Live checks (`clarkode ask`, `clarkode models`)
  are optional and need `DEEPSEEK_API_KEY`.
- Other providers: `--base-url http://host:port/v1 --model <name>` (plain HTTP
  is supported; a `/v1` suffix is not doubled).
- Deterministic fuzzing uses `core::test_rand` (xorshift), 5k iterations.

## Agent-behavior gotchas

- `transport::write_head` takes the FULL Authorization value (`"Bearer ..."`,
  `"Bot ..."`), not the raw key.
- Request bytes are canonical: `request_len()` and `write_request()` must agree
  (a test asserts it), and stored `wire` bytes are never re-serialized.
- History is append-only between documented boundaries (reasoning drop at the
  next user turn, `/compact`, `/undo`); an e2e test asserts that the reasoning
  drop is the only mutation, for cache-prefix reasons.
- `SYSTEM_PROMPT` lists tools by hand; a drift test requires every name in
  `tools::TOOLS_JSON` to appear there.
- Bot allowlists (`TELEGRAM_ALLOWED_USERS`, ...) are the security boundary: an
  allowed user gets the same `bash` access as the owner. No allow-all default.
