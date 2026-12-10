# BENCH — Clarkode ironfd (fases A–C, evidencia medida)

> Fecha: 2026-12-10 · Hardware: x86_64 GNU/Linux 7.3.7 (`uname -a` local) ·
> Binario: `target/x86_64-unknown-linux-musl/release/clarkode` ·
> Proveedor real: proxy SubQ `http://107.173.248.231:8090/v1`, modelo
> `muse-ember-1.1-free`, perfil `subq` (`supports_reasoning_effort=false`).
> Sin claves en este archivo. TTFT = primer byte stdout/stderr del hijo,
> medido con `select()`+`time.time()` en Python (no `--version`).

## Binario y suite

| Medición | Valor |
|---|---|
| musl x86_64 | **2.016.176 B = 1,9228 MiB** ≤ 2 MiB (`opt-level="z"`, `panic="abort"`, strip) |
| `cargo test` (default) | 175 passed |
| `cargo test --no-default-features` | 51 passed |
| `cargo fmt --check` + clippy `-D warnings` (×2 perfiles) | limpios |
| `slab::` | 6 passed (layout 128 B/align 64, FdEntry 8 B, ABA, H-6 validate/doble-free) |
| `wal::` | 7 passed (header 32 B, CRC32C, crash, EIO fail-stop, migrate) |
| SSE loopback ×100 | `e2e_sse_loopback_100_turns_no_panic` passed |

## Gate B — 10 invocaciones reales (proxy SubQ)

Sesión aislada `gateb-real-1` (`ask --profile subq --model muse-ember-1.1-free`):

| Turno | Tipo | rc | TTFT ms | Total ms | maxrss KiB | Resultado |
|---|---|---|---|---|---|---|
| t1 | texto | 0 | 10010 | 18177 | 12480 | `UNO` (timeout+retry 1 s, luego ok) |
| t2 | texto | 0 | 1495 | 1556 | 12608 | `DOS` |
| t3 | texto | 0 | 6203 | 6289 | 12608 | `TRES` |
| t4 | effort high* | 0 | 4489 | 4522 | 12608 | `CUATRO` |
| t5 | effort high* | 0 | 1638 | 1689 | 12608 | `CINCO` |
| t6 | effort high* | 0 | 2145 | 2200 | 12608 | `SEIS` |
| t7 | tool bash `ls .` (`--yolo`) | 0 | 1990 | 14434 | 12608 | listado correcto, exit 0 |
| t8 | tool bash `pwd` (`--yolo`) | 0 | 1060 | 2334 | 12608 | `/mnt/disk-c/Proyectos/clarkode` |
| t9 | modelo inválido | 1 | 149 | 149 | 12608 | HTTP 404 tipado `model_not_found` |
| t10 | modelo inválido | 1 | 140 | 140 | 12608 | HTTP 404 tipado `model_not_found` |

\* El perfil `subq` declara `supports_reasoning_effort=false`: el flag
`--effort high` se acepta en CLI pero no se envía al proxy (evidencia:
`src/config.rs:22`, `src/main.rs` `supports_effort`). No se afirma
reasoning real del upstream.

## Replay tras reapertura + migrate WAL (misma sesión)

| Medición | Valor |
|---|---|
| Reapertura (`ask` sobre `gateb-real-1`) | rc=0, stdout `REPLAY_OK`, TTFT **1170 ms**, total 1289 ms |
| VmHWM hijo (`RUSAGE_CHILDREN.ru_maxrss`) | **17092 KiB** (acumulado del proceso padre Python; incluye invocaciones previas) |
| JSONL antes | 32 líneas, 4188 B, sha256 `3be06e57…` |
| JSONL después | 35 líneas, **4499 B**, sha256 `4e6d9b089cc7ff513ca6e8acc273fa789345bb87048ba2726e89248bce2e2a32` |
| Delta | +3 líneas, prefijo anterior preservado byte a byte (`prefix_preserved=True`) |
| WAL migrado | **35 registros, último LSN 35, 5584 B**, sha256 `da77aa996ad58cbcd93d00da7c2b52c2903004d0b78e71adb9909eaebb639492` |
| Equivalencia | `wal_payloads == jsonl_lines` en orden = **true** (35 == 35) |
| `events.jsonl` tras migrate | intacto (mismo sha256) |

## NO-GO explícito: cutover WAL

El WAL binario es **aditivo** esta release (`src/wal.rs`): `session::Session`
sigue viviendo en `events.jsonl`. No hay cutover porque faltan, medidos en
`ANALYSIS_IRONFD.md` §6: portar reducciones `usage/compact/undo/clear` a
registros, kinds reales por evento, `session_id` real, streaming en
`migrate`, lock en `WalWriter::open` y replay dual historial+usage.
Criterio de rendición vigente: sin eso no se taggea como WAL-vivo; un
release con `events.jsonl` + GAP/BENCH honestos vale más que un WAL a medias.

## Reproducción

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo clippy --all-targets --no-default-features -- -D warnings
cargo test slab:: wal::     # (un filtro por invocación en cargo test)
cargo test --no-default-features
cargo build --release --target x86_64-unknown-linux-musl
clarkode migrate --from-jsonl --session <ruta-sesion>
```
