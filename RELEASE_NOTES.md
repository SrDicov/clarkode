# Clarkode v2.0.1

Minimal coding-agent harness: one static musl binary, no runtime, no token
framework. Tools, skills, POSIX hooks, executable plugins, MCP stdio,
chat bots (Telegram/Discord/WhatsApp) and a full TUI in ~2 MiB.

## Security fix (v2.0.0 -> v2.0.1)

`hooks.pre_tool`, `plugins` and `mcpServers` are now read **only** from the
global/user config (`~/.config/clarkode/config.json` or `CLARKODE_CONFIG`).
Executables declared in a project's `.clarkode/config.json` are ignored —
cloning a repo no longer runs its code on `cd`. `/permissions` reports how
many project executables were ignored.

## Binaries

- `clarkode-x86_64-musl` — x86_64 static musl
- `clarkode-aarch64-musl` — ARM64 static musl (verified under qemu-aarch64)

Checksums in `SHA256SUMS`. Build aarch64 reproducibly with the `zig cc`
wrapper in `scripts/` (see `scripts/zigcc-aarch64.sh`).

## Providers

Any OpenAI-compatible endpoint (`--base-url`/`--model`, profiles in
`config.json`). DeepSeek is the default profile.
