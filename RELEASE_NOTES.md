# Clarkode v0.4.0

Tag sobre la migración ironfd por fases. El paquete sigue en 2.0.1: los tags
v2.0.x existentes no se mueven; v0.4.0 es el contrato de este goal.

## Verificado
- Gate B-Real (90934ea): 10 turnos nuevos sobre el WAL vivo (proxy SubQ,
  HTTP plano, muse-ember-1.1-free): 3 texto, 3 effort high, 2 tool bash,
  2 errores tipados 404 model_not_found y retry sin pérdida. WAL 35
  registros, LSN final 35, 5315 B, sha256 ada09aae...; replay 24 msgs /
  seq 25 / usage 85655-845 idéntico al acumulado del CLI y hash estable.
  El original gateb-real-1 reabre 28 msgs / seq 29 / usage 102084-1143 sin
  mutar.
- Fase C (5b5f6b1): SSE real x100 = 100/100; strace 12 close, 0 EINTR;
  SIGINT tipado con retry; parcial en WAL como KIND_AUDIT inerte.
- Fase D (ddd8587, 2dcd061): Landlock ABI v4 + seccomp-BPF (25 reglas) en
  los 4 pre_exec; fail-closed _exit(126); tests: write fuera de workdir
  denegado, /etc/shadow por symlink denegado, fallo forzado 126, environ
  del hijo sin DEEPSEEK, y árbol de procesos muerto por killpg.
- Fuzz 1M (70e64d1): fuzz_sse_split_1m y fuzz_wal_decode_1m, 0 pánicos.
- Bench reproducible (a800d13): scripts/bench.sh --seed 42: cold start
  mediana 1 ms (P99 1 ms), TTFT primer byte 1312 ms, VmHWM 1624 KiB,
  WAL append puro 7556->8709 B.
- Gates finales: fmt OK; clippy -D warnings en ambos perfiles; cargo test
  182 passed (2 ignored = fuzz 1M) y 58 passed --no-default-features; musl
  2024368 B = 1.9306 MiB (+0.00% sobre la línea base).

## Limitaciones verificadas
- Miri: BLOCKED-BY-ENV. Dos intentos con MIRIFLAGS='-Zmiri-disable-isolation'
  (y -Zmiri-preemption-rate=0), --jobs 1: SIGKILL (signal 9), stderr vacío.
  GAP.md sección 8.
- cgroup.kill: sin delegación para uid 1000 (0 rutas escribibles). El test
  (c) se cubre con el fallback real killpg(SIGTERM) -> 200 ms -> SIGKILL,
  verificado (el nieto no sobrevive).
- TLS real contra DeepSeek: no medido; el endpoint disponible es HTTP
  plano. El path TLS/rustls está cubierto por el test loopback.
- Loom: NO-GO de diseño (slab single-thread; ABA probado determinista).

## UNMEASURED (método de medición)
- Miri sobre los bloques unsafe: cargo +nightly miri test --jobs 1
  --no-default-features -- slab:: en un entorno donde el proceso no muera
  por SIGKILL.
- TLS real: repetir SSE x100 con --base-url HTTPS real y rustls activo.
- cgroup.kill: repetir el test (c) con delegación de cgroup
  (systemd-run --scope).
- Fases E (swarm) y F (mips/ppc): en GAP.md como fases futuras.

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
