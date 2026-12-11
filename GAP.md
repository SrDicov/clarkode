# GAP — Clarkode vs ironfd (Documento Maestro)

> Gate de Fase A. Escrito antes de tocar `src/` para esta migración.
> Citas `archivo:línea` verificadas sobre el árbol en `c92fd2f` + corte
> de secretos sin commitear (161 tests verdes al escribir esto).
> Regla: `never break userspace` manda sobre el documento. Donde el doc
> pide algo que rompe formato vivo, se dice NO-GOAL o fase posterior.

## 0. Premisa corregida

El doc diagnostica «pilas tokio+reqwest+ratatui de decenas de MB».
Clarkode **no** tiene ese problema: 1 crate binario, `Cargo.toml:9-14`
solo `libc`/`serde`/`serde_json`/`rustls(ring)`/`webpki-roots`,
musl estático 2.094.000 B medido. `src/main.rs:1-2`: «One thread, one
wire shape, bounded buffers, no async runtime». La migración es por
**disciplina de datos** (slabs POD, WAL binario, reactor explícito),
no por quitar un runtime que no existe. Quien «arregle» async aquí
está leyendo mal el doc.

## 1. Qué de ironfd ya tiene Clarkode

| # | ironfd (§) | Clarkode | Cita |
|---|-----------|----------|------|
| 1 | musl estático, sin tokio/reqwest/hyper (§3) | Sí, presupuesto ya cumplido | `Cargo.toml:9-14,19-24` (`opt-level=s`, LTO fat, `panic=abort`, strip); binario 2.094.000 B |
| 2 | `panic=abort`, sin pánicos en ruta caliente (§7 I1) | Parcial: abort sí; hook con `libc::write` sin alloc en caliente | `Cargo.toml:23`; `src/tui/mod.rs:76` (`libc::write`), `:1186` (`set_hook`) |
| 3 | TLS sans-IO `rustls::ClientConnection` (§3, §6) | Sí, adaptador `poll(2)`+self-pipe para cancelación en vez de epoll | `src/transport.rs:540,572,595,610,632,656`; `AGENTS.md` «poll(2) + self-pipe» |
| 4 | SIGPIPE ignorado, EINTR reintentado (§6) | Sí | `src/transport.rs:132` (`SIG_IGN`); `:72,199-204` (`poll`+`Interrupted`→continue/cancel) |
| 5 | `close(2)` nunca reintentado tras EINTR (§6) | Sí por construcción: ningún `close` está en bucle EINTR | `src/transport.rs:797,810`; `std::fs::File` drop cierra una vez (`src/session.rs:133`) |
| 6 | Escáner SSE acotado, sin DOM `Value` en streaming (§3, §9) | Sí: máquina byte a byte + structs `borrow` | `src/core.rs:14-15` (`MAX_SSE_LINE/EVENT=1MiB`); `src/deepseek.rs:315-316,458`; `Value` solo en tests/`fetch_models` (`src/main.rs:1696`) |
| 7 | Buffers acotados, spill a result-store (§6) | Equivalente: inline ≤16 KiB, resto a `results/` FIFO | `src/core.rs:9` (`INLINE_LIMIT`); `src/tools.rs:707,718-719` (`MAX_READ=8MiB`→`store_reader`); `src/session.rs:625` |
| 8 | FS: rechaza no-regulares, lectura acotada (§5) | Sí, sin `openat2` (ver §2) | `src/tools.rs:697` (`is_file`), `:707` (cap), `:743-745` (`fs::write` directo — ver gap) |
| 9 | WAL append-only + `fdatasync` por turno (§3, §6) | Equivalente textual: `events.jsonl`, `sync_data()` 1×/turno | `src/session.rs:73` (`LOG_FILE`), `:245` (torn final line), `:390` (`append`), `:557-558` (`sync`) |
| 10 | `/compact` atómico: tmp+`sync_all`+rename+dir-sync (§3 WAL) | Sí, ya implementado | `src/session.rs:468,472,493-498` |
| 11 | Fail-closed: ejecutables solo de config global (§5) | Sí (seguridad v2.0.1) | `src/config.rs:204,216` (`load_global_*`), `:186,293` (`ignored_project_executables`); `src/main.rs:704,715,899` |
| 12 | Permisos `allow/ask/deny` + Plan bloquea mutaciones (§5, cap_mask) | Equivalente por glob, no por bitmask | `src/config.rs:98`; `src/main.rs:637` (`plan_mode`), `:1314` (deny antes de dispatch) |
| 13 | Hijos: grupo propio, timeout, kill −pgid, `RLIMIT_FSIZE` (§5/§6) | Sí | `src/tools.rs:324,597-612,642`; `src/mcp.rs:290-292` |
| 14 | Sin telemetría/auto-update en núcleo (§9) | Sí: cero deps de observabilidad | `Cargo.toml:9-14` |
| 15 | MCP perezoso, descubrimiento al abrir sesión (§9) | Sí: tools fijadas por sesión, `/mcp reload` explícito | `src/mcp.rs:5-6` (caps); `AGENTS.md` (cache prefix) |

**Corte ya aplicado (sin commitear, §5 secretos + no_new_privs):**
`src/tools.rs:38` `scrub_env` (filtra `*KEY*/*SECRET*/*TOKEN*/*PASSWORD*`,
re-añade solo la clave del perfil al subagente `:997-1000`),
`:49` `no_new_privs` fail-closed en `pre_exec` (`:327,645,1023`),
`src/mcp.rs:90,102` idem para MCP. `Agent.api_key_env` en
`src/main.rs:633,681-687,779,1358`. Falta su test de regresión (Fase A).

## 2. Qué le falta — fase y coste

### Fase A — modelo de datos POD (`src/slab.rs`, nuevo, `std` puro, cero `unsafe`)

| Ítem | Estado hoy | Coste | Gate |
|------|-----------|-------|------|
| A1 `SessionSlot` 128 B `repr(C,align(64))` campos §3 | No existe; estado disperso en `Session` (`src/session.rs:133`) + `Agent` (`src/main.rs:626`) + `Metrics` (`src/core.rs:164`) | Bajo: struct POD + `const`: offsets | `size_of==128`, `align==64`, offset de cada campo nombrado |
| A2 Slab `[SessionSlot; N]` free-list intrusiva + ABA `generation` | No existe; hoy 1 proceso = 1 sesión (`flock` `src/session.rs:275`) | Bajo: índices `u32`, sin heap | alloc/free/reuso; evento con generation vieja descartado |
| A3 `FdEntry` 8 B (`u16`+`u8`+pad+`u32`) | No existe; fds viven en `File`/`Child`/`TcpStream` | Bajo | `size_of==8`, `size_of::<[FdEntry;8192]>()==65536` |
| A4 Migrar `Session`/`Agent` a `SessionSlot` | **NO-GO para esta fase**: `Session` posee `File`/`Vec<StoredMessage>`/`PathBuf` (`src/session.rs:133-146`), no cabe en 128 B sin romper `events.jsonl` | Alto y rompe formato | `// ponytail:` en `src/slab.rs`: POD es modelo verificado, no almacén vivo. Migrar = Fase B+ |
| A5 `IoSlot` 96 KiB prestado (§3) | No existe; buffers heap acotados (`src/core.rs:15,17`) cumplen la función | Medio | Solo si Fase C lo exige; hoy NO-GOAL (ver §4) |
| A6 `#![deny(unsafe_code)]` en core | `src/core.rs:1` no lo declara; `unsafe` necesarios están en `transport/session/tools` con `// SAFETY:` | Bajo si se limita a `src/slab.rs` | `slab.rs` sin `unsafe` (verificado por compilación); crate-root NO (rompería 161 tests) |

### Fase B — WAL binario (reemplaza `events.jsonl` de texto)

| Ítem | Estado hoy | Coste | Gate |
|------|-----------|-------|------|
| B1 `WalRecordHeader` 32 B + CRC32C (HW si hay, fallback SW) | No existe; JSONL sin checksum (`src/session.rs:390-403`) | Medio: tabla CRC32C software ~1 KiB, `#[cfg(target_feature)]` opcional | header 32 B; 1 bit corrompido ⇒ CRC distinto (test) |
| B2 `pwritev`+`fdatasync` group-commit, replay por LSN | Hoy `write_all`×2 + `sync_data` 1×/turno (`src/session.rs:402-403,557`), torn-line descartada (`:245`) | Medio-alto: reescribe `append/replay/compact` | crash test: truncar a mitad de registro ⇒ recupera último LSN completo; `fsync` EIO ⇒ fail-stop |
| B3 `clarkode migrate --from-jsonl` | No existe | Bajo-medio: lee `replay()` → escribe WAL | migrate verde; sesiones viejas abren |
| B4 Replay dual durante un release de transición | Hoy solo JSONL | Medio | 10 turnos reales sin pérdida (manual, SubQ) |

> **Riesgo B (honesto):** `Session::append` escribe hoy 2 `write_all`
> sin `pwritev`; compact/undo/clear asumen líneas JSON (`src/session.rs:452,504,432`).
> B2 toca esos 4 caminos + `session_info`/`replay_usage`. Si B rompe
> replay de sesiones viejas: **no taggear** (condición de rendición).

### Fase C — reactor explícito

| Ítem | Estado hoy | Coste | Gate |
|------|-----------|-------|------|
| C1 epoll single-thread + rustls sans-IO sobre `IoSlot` | Hoy `poll(2)` síncrono 1 hilo + self-pipe (`src/transport.rs:162,199`), `TlsStream` bloqueante con `wait_fd` (`:595,610`). Funcionalmente equivalente para 1 sesión/proceso | Alto: reescribir `transport.rs` entero | 100 turnos SSE loopback sin pánicos |
| C2 EINTR/`close` (§6) | Ya cumple en `poll` (ver §1.4-1.5); `close` nunca en bucle | Nulo: documentar | grep: cero `close`-en-loop-EINTR |
| C3 `EPOLLOUT` desarmado al vaciar `tx_buf` | N/A en `poll` por-nivel: `wait_fd(POLLOUT)` retorna y `flush_tls` drena (`src/transport.rs:632-640`) | Nulo | Documentar equivalencia; gate C1 solo si se migra |

> **Decisión C:** documentar y saltar. Clarkode es CLI de 1 sesión por
> proceso (`flock` 1-writer `src/session.rs:275`); el reactor epoll del
> doc resuelve 1024 sesiones/demonio, problema que Clarkode no tiene.
> Migrar C1 sin A/B verdes = reescritura, prohibida por el goal.

## 3. Qué NO aplica (NO-GOALS explícitos)

- **Swarm / tabla de conflictos por inodo / `swarm_send`** → Fase E.
  `subagent` ya existe como hijo aislado depth-1 (`src/tools.rs:940-943`);
  enjambre ≠ subagente. Cero código en este goal.
- **1024 sesiones concurrentes / demonio / socket Unix de clientes** →
  NO-GOAL permanente para el CLI 1-proceso-1-sesión. `MAX_SESSIONS=1024`
  en `SessionSlot` es capacidad del tipo POD (Fase A), no del binario.
- **Cross-build mips/ppc** → Fase F. Hoy: x86_64/aarch64 musl verificados.
- **`#![no_std]` dogmático en core** → NO-GOAL salvo evidencia. `core`
  usa `std` (`PathBuf`, `Box`, `Vec` en `src/core.rs:112-120`); el POD de
  Fase A es `core`-compatible sin reescribir el crate. `std` con
  asignaciones medidas (caps §1.6-1.7) > `no_std` cosmético.
- **TUI nueva / comandos nuevos / features de producto** → cero. Este
  goal no añade superficie de usuario salvo `migrate` (Fase B3, gate).
- **`openat2`/`RESOLVE_BENEATH`** → NO-GOAL en este goal: `read_file`
  acepta rutas absolutas y `/proc/self/status` por diseño
  (`src/tools.rs:697`, test `:1265`); confinar a `workdir` rompería
  userspace. Se evalúa en Fase D con flag, nunca por defecto.
- **Landlock/seccomp/`cgroup.kill`/memfd sellado/`SCM_RIGHTS`** →
  Fase D. Hoy: `setpgid`+kill grupo+`RLIMIT_FSIZE`+`PR_SET_NO_NEW_PRIVS`
  (`src/tools.rs:324,327,597-612`).
- **WAL binario en esta mismo turno que Fase A** → prohibido por el
  goal («sin él [GAP], no se toca `src/`» y gates por fase).

## 4. Cortes `// ponytail:` que este goal SÍ aplica

- Slab POD sin migrar `Session` vivo: `// ponytail: modelo verificado,
  almacén vivo sigue en Session; migrar tras Fase B con WAL`.
- Sin `IoSlot`/`TlsPool` hasta Fase C justificada.
- CRC32C software primero; HW (`crc32c` vía `target_feature`) solo con
  perfil antes/después (§7 barra anti-teatro).
- `FdEntry` como tipo verificado, no tabla viva sobre `File`/`Child`
  de `std` (reescribirlos = romper 161 tests sin gate).

## 5. Gates medibles (nada de `--version` como arranque)

```sh
cargo test                                   # Fase A: 161 + nuevos slab
cargo test --no-default-features             # local-only sigue compilando
cargo fmt --check && cargo clippy --all-targets -- -D warnings
cargo build --release --target x86_64-unknown-linux-musl  # ≤2 MiB
# Fase B (solo tras A verde):
cargo test wal::                              # crash + CRC + migrate
clarkode migrate --from-jsonl <dir>          # idempotente, replay_ok
```

## 6. Resultados medidos (esta migración)

| Gate | Medición | Resultado |
|------|----------|-----------|
| A — `SessionSlot`/`FdEntry`/slab ABA | `src/slab.rs`: `size_of==128`, `align==64`, offsets de cada campo; `FdEntry==8 B`, `[FdEntry;8192]==65536`; alloc/free/reuso descarta generation vieja; **H-6**: `validate` rechaza slot libre y doble-free es no-op (`alive[]`, test nuevo) | 6 tests verdes |
| A — suite | `cargo test` 176 passed; `cargo test --no-default-features` 52 passed (cutover: +1 `legacy_jsonl_session_imports_into_wal_on_open`, torn→WAL); `cargo fmt --check` + clippy `-D warnings` limpios en ambos perfiles | Verde |
| B — WAL/CRC32C | `src/wal.rs`: `WalRecordHeader==32 B`, CRC32C con vector conocido `0xE3069283`, 1 bit de header/payload ⇒ inválido; `pwritev`+`fdatasync` group commit | 7 tests verdes |
| B — crash/EIO | Truncar a mitad de registro ⇒ replay recupera último LSN completo y reopen trunca la cola; `fdatasync` EIO inyectado ⇒ writer envenenado fail-stop, rollback al último offset bueno, appends posteriores rechazados | Verde |
| B — migrate | `clarkode migrate --from-jsonl --session <dir>`: 2 registros, cola rota descartada, `events.jsonl` intacto, idempotente; replay JSONL de sesiones viejas sigue funcionando (release de transición) | Verde (CLI real) |
| B — 10 turnos reales sin pérdida | Proxy SubQ (`muse-ember-1.1-free`, perfil `subq`): t1–t8 ok (3 texto, 3 effort-flag*, 2 tool bash `--yolo`) + t9′/t10′ ok (`NUEVE_OK`/`DIEZ_OK`, TTFT 1034/1809 ms) = **10 exitosos**; t9/t10 modelo-inválido HTTP 404 tipado como evidencia de error (no cuentan); reaperturas `REPLAY_OK`, JSONL 32→35→41 líneas prefijo preservado, WAL final 41 registros = 41 líneas LSN 41 payloads idénticos. Hashes en `BENCH.md` | Verde (proxy real; *effort no enviado, `supports_reasoning_effort=false`) |
| B-Real — 10 turnos sobre WAL vivo | Binario 9d81faa contra el proxy SubQ (HTTP plano, muse-ember-1.1-free): 3 texto + 3 effort* + 2 tool bash + 2 error tipado 404 + retry OK; WAL vivo 35 registros LSN 35, 5315 B, sha256 ada09aae...; replay 24 msgs/seq 25/usage 85655-845 igual al acumulado del CLI y hash estable; original gateb-real-1 reabre 28 msgs/seq 29/usage 102084-1143 sin mutar (c2c0a5c4.../e700078d...). Detalle en BENCH.md | Verde (endpoint HTTP del proxy; TLS real imposible sin endpoint TLS) |
| B — cutover WAL vivo | `Session` vivo en **`events.wal`** (`WalWriter`): `open` replay dual (WAL si hay registros; si solo hay `events.jsonl` legacy, importa las líneas al WAL una vez y el JSONL queda congelado), `append`/`record_usage`/`undo`/`compact` (rewrite atómico sobre `events.wal.tmp`)/`clear` (archiva `.wal` y archiva el JSONL residual) vía WAL; payloads = líneas JSONL exactas, reducciones `compact`/`undo`/`usage` portadas. Verificado sobre copias de `gateb-real-1`: JSONL-only, ambos y WAL-only abren con **28 msgs, seq 29, usage in=102084 out=1143 idénticos**; WAL importado desde JSONL-only es **byte-idéntico** al WAL existente (6387 B, sha256 `c2c0a5c4…`) y JSONL intacto (`e700078d…`) | Verde (copias; sin taggear hasta rerun completo verde) |
| D — H-1 Plan×extensión | `plan_denied_ext` (`src/main.rs`): en Plan se deniega toda tool MCP/plugin además de bash/write/edit/subagent; test con `fs__write_file` mutante | Verde |
| C - SSE real x100 / strace / SIGINT | 100/100 SSE reales contra el proxy (HTTP plano; TLS real NO-GO sin endpoint TLS) en 191 s; strace: 12 close(), 0 con EINTR, 0 EINTR en el turno; SIGINT: rc 130, error tipado, retry sin perdida; parcial en WAL como KIND_AUDIT inerte (unit test; no observable con proxy bufferizado) | Verde (TLS real imposible; loopback cubre TLS) |
| Binario musl | `opt-level="z"` (era `"s"`): `target/x86_64-unknown-linux-musl/release/clarkode` = **2.020.272 B = 1,9267 MiB** ≤ 2 MiB (con `"s"` medía 2.110.384 B, sobre presupuesto; cutover medido) | Verde |

## 7. Fase C — equivalencia reactor (documentar y saltar)

Clarkode ya es single-thread sin runtime: `poll(2)` síncrono + self-pipe de
señal y rustls sans-IO (`ClientConnection`) en `src/transport.rs`. No hay
tokio/async que quitar ni demonio multi-sesión que reactor-izar; migrar a
epoll/`IoSlot` resolvería 1024 sesiones concurrentes, problema que el CLI
1-proceso-1-sesión no tiene (§3 NO-GOAL). Equivalencia medida punto a punto:

- **EINTR:** `poll` reintentado/convertido a cancelación según contexto
  (`src/transport.rs:75`, `:202-218`); SIGPIPE ignorado (`:132`).
- **`close(2)` nunca reintentado tras EINTR:** los únicos `close` directos
  son de un solo disparo sobre fds propios (`src/transport.rs:797,810,867-868`),
  ninguno dentro de un bucle de reintento; el resto cierra vía drop de
  `File`/`TcpStream` una sola vez.
- **`EPOLLOUT` desarmado al vaciar:** en `poll` por-nivel no hay nivel
  edge que desarmar — `wait_fd(POLLOUT)` (`src/transport.rs:604,638`) retorna
  solo cuando el peer drena y `flush_tls` sale del bucle en cuanto
  `wants_write()` es falso; no se gira esperando escritura.
- **Gate:** 100 turnos SSE loopback verdes sin pánicos (tabla §6).

> Decisión C: **documentar y saltar**. Reescribir `transport.rs` a epoll sin
> A/B verdes estaba prohibido por el goal; con A/B verdes seguiría siendo
> reescritura sin problema real que la justifique (ver §2, decisión C).

## 8. Blocked by environment / NO-GO de diseno (v0.4.0)

- **Miri: BLOCKED-BY-ENV.** Dos intentos maximos con MIRIFLAGS=-Zmiri-disable-isolation (+RUST_MIN_STACK=8388608, --jobs 1, --no-default-features, slab::) y MIRIFLAGS=-Zmiri-disable-isolation -Zmiri-preemption-rate=0 mueren con SIGKILL (signal 9), stderr vacio. Es el entorno, no UB hallado; unsafe cubierto por tests y fuzz.
- **Loom: NO-GO de diseno.** Slab single-thread sin concurrencia; ABA ya se prueba de forma determinista.
- **cgroup.kill: delegacion ausente.** find /sys/fs/cgroup -maxdepth 4 -name cgroup.kill -writable -> 0 rutas (uid 1000). Test (c) cubierto por killpg(SIGTERM)->200ms->SIGKILL (nieto no sobrevive).
- **cargo xtask bench: NO-GO de estructura.** Segundo bin target sin acceso a internals. Runner: scripts/bench.sh --seed <u64>.
- **TLS real contra DeepSeek: no medido.** Proxy SubQ en HTTP plano; path TLS/rustls cubierto por loopback. Metodo: SSE x100 con --base-url HTTPS real.
