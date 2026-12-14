# Release notes

Versión actual del producto: **v2.0.2** (`Cargo.toml`). El bloque `v0.4.x`
de abajo es la migración histórica ironfd (slab/WAL/reactor) y no es el
release del producto; v0.4.0 es un tag intermedio.

# Clarkode v2.0.2

- `install.sh` + `clarkode setup`: instalación en un comando y config global de
  primer arranque (nunca guarda la clave).
- `doctor`: sale con código distinto de 0 si falta la API key y valida la clave
  contra `/models` (401/403 es fatal).
- Sandbox: permite los caches estándar de `$HOME` (`~/.cargo`, `~/.cache`,
  `~/.npm`; `~/.rustup` solo lectura). `~/.config` sigue denegado.
- aarch64: compila y arranca (`SYS_kexec_file_load` era x86_64-only).
- `--yolo` salta confirmaciones (`ask`), nunca una regla `deny`.
- CLI y TUI con mensajes unificados en inglés.
- CI de release: tests, builds musl x86_64/aarch64, `SHA256SUMS` y publicación
  del release al empujar un tag `v*`.
- Tests de propiedades con tear sobre el contrato del WAL y test de modelo de
  la CLI de sesiones.

# Histórico: migración ironfd (v0.4.1)

Notas ampliadas con el comando exacto por gate. v0.4.0 queda fijado en
932704e (no se mueve); v0.4.1 documenta la evidencia completa sobre a1d49c3.

## Verificado
- A slab (d044e11): cargo test slab:: -> 6 passed (size_of==128, align==64, offsets, FdEntry 8 B, guarda ABA).
- B WAL (40c5ba1, d0b87e1): cargo test wal:: -> 7 passed; clarkode migrate --from-jsonl --session <dir> -> idempotente, events.jsonl intacto.
- B-Real WAL vivo (90934ea): 10 turnos con el binario 9d81faa; reapertura -> 24 msgs / seq 25 / usage 85655-845 == acumulado del CLI, sha256 del WAL estable; original gateb-real-1 -> 28 msgs / seq 29 / usage 102084-1143 sin mutar.
- C (5b5f6b1): cargo test e2e_sse_loopback_100_turns_no_panic -> ok; 100 SSE reales contra el proxy -> 100/100; strace -f -e trace=close,read,write,poll -c -> close 8, columna errors vacia (0 EINTR); SIGINT -> rc 130 "clarkode: cancelled" y retry OK.
- D (ddd8587, 2dcd061, a1d49c3): cargo test --no-default-features -- sandbox -> 6 passed (c1_timeout_kills_process_tree ok; c2_grandchild_does_not_survive ok con ps -o pid= --ppid <shell> vacio).
- Fuzz (70e64d1): cargo test --release -- --ignored fuzz_sse_split_1m -> 1 passed (1.52 s); fuzz_wal_decode_1m -> 1 passed (0.12 s); 0 panicos.
- Clippy: cargo clippy --all-targets -- -D warnings -> limpio; cargo clippy --all-targets --no-default-features -- -D warnings -> limpio.
- Musl: cargo build --release --target x86_64-unknown-linux-musl; stat -c%s -> 2024368 B = 1.9306 MiB (+0.00%).
- Bench: scripts/bench.sh --seed 42 -> cold start mediana 1 ms / P99 1 ms, TTFT 1312 ms, VmHWM 1624 KiB, WAL append puro 7556->8709 B.
- Tests finales: cargo test -> 182 passed (2 ignored = fuzz 1M); cargo test --no-default-features -> 58 passed (1 ignored).

## Limitaciones verificadas
- Miri BLOCKED-BY-ENV: MIRIFLAGS='-Zmiri-disable-isolation' RUST_MIN_STACK=8388608 cargo +nightly miri test --jobs 1 --no-default-features -- slab:: -> SIGKILL (signal 9), stderr vacio; repetido con -Zmiri-preemption-rate=0 -> igual. GAP.md seccion 8.
- Loom NO-GO de diseno: slab single-thread; la guarda ABA se prueba de forma determinista.
- cgroup.kill: find /sys/fs/cgroup -maxdepth 4 -name cgroup.kill -writable -> 0 rutas, exit 0 (uid 1000 sin delegacion); el test (c) se cubre con killpg(SIGTERM) -> 200 ms -> SIGKILL.
- TLS real contra DeepSeek: no medido; el proxy SubQ es HTTP plano (hallazgo, no fallo). Metodo: SSE x100 con --base-url HTTPS real y rustls activo.
- v0.4.0 (932704e) es un tag intermedio sin las notas completas; el release es v0.4.1 (a38d55b). No usar v0.4.0 como release.
- Sandbox (Fase D): deniega escrituras fuera del workdir salvo caches estándar ($HOME/.cargo, $HOME/.cache, $HOME/.npm escribibles; $HOME/.rustup solo lectura). Otras rutas de $HOME fallan con EACCES. No existe --allow-home; workaround: ejecutar con HOME dentro del workdir.

---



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
