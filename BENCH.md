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

## Gate B — 10 turnos reales exitosos sin pérdida (proxy SubQ)

Conteo de cierre: t1–t8 + t9′/t10′ = **10 exitosos**; t9/t10 inválidos quedan como evidencia de error tipado, no cuentan como éxito. Más reapertura `REPLAY_OK`.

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
| t9 | modelo inválido (error tipado) | 1 | 149 | 149 | 12608 | HTTP 404 tipado `model_not_found` |
| t10 | modelo inválido (error tipado) | 1 | 140 | 140 | 12608 | HTTP 404 tipado `model_not_found` |
| t9' | texto (reposición exitosa) | 0 | 1034 | 1094 | 17092* | `NUEVE_OK` |
| t10' | texto (reposición exitosa) | 0 | 1809 | 1878 | 17092* | `DIEZ_OK` |

\* `maxrss` de t9′/t10′ es `RUSAGE_CHILDREN` acumulado del padre Python.

\*\* El perfil `subq` declara `supports_reasoning_effort=false`: el flag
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

## Cierre Gate B — 2 turnos extra + replay/WAL final

| Medición | Valor |
|---|---|
| t9′ `NUEVE_OK` | rc=0, TTFT 1034 ms, total 1094 ms |
| t10′ `DIEZ_OK` | rc=0, TTFT 1809 ms, total 1878 ms |
| JSONL antes de t9′/t10′ | 35 líneas, 4499 B, sha256 `4e6d9b089cc7ff513ca6e8acc273fa789345bb87048ba2726e89248bce2e2a32` |
| JSONL después | 41 líneas, **5116 B**, sha256 `e700078d91701c24ba5d660b468c2eb0937e6d67f1f683a23d67d9951a47be46` |
| Delta | +6 líneas (3/turno), prefijo preservado (`prefix_preserved=True`) |
| WAL re-migrado | **41 registros, último LSN 41, 6387 B**, sha256 `c2c0a5c48ad79533fa81351ff904aea39a0c76927c7d482e6d083f784a1e34ba` |
| Equivalencia | `wal_payloads == jsonl_lines` = **true** (41 == 41) |

Nota de procedimiento: un primer intento extra con clave truncada devolvió
401 y dejó una línea de usuario colgante; se restauró el JSONL a las 35
líneas verificando el sha256 conocido antes de re-ejecutar con éxito.

## Cutover WAL vivo (post Gate B aditivo)

`session::Session` vive en `events.wal` vía `WalWriter`: replay dual al
abrir (WAL con registros ⇒ store vivo; solo `events.jsonl` ⇒ replay legacy
e **importación única** de sus líneas al WAL, JSONL congelado después),
`append`/`record_usage`/`undo_last_turn`/`compact`/`clear` portados
(payloads = líneas JSONL exactas; `clear` archiva `.wal` y archiva el
JSONL residual para que no resucite; `prune_archives` poda `.wal`+`.jsonl`).

Verificación sobre **copias** de `gateb-real-1` (JSONL 41 líneas sha256
`e700078d…`, WAL 41 registros/6387 B sha256 `c2c0a5c4…`):

| Copia abierta con store nuevo | Resultado |
|---|---|
| Solo `events.jsonl` (sin WAL) | importa al abrir: 28 msgs, seq 29, usage in=102084 out=1143; WAL resultante **byte-idéntico** al existente (6387 B, `c2c0a5c4…`), JSONL intacto |
| Ambos archivos | idéntico: 28 msgs, seq 29, mismo usage; hashes sin cambio |
| Solo `events.wal` (sin JSONL) | idéntico: 28 msgs, seq 29, mismo usage |

Suite post-cutover: 176 passed (+52 `--no-default-features`), fmt/clippy
limpios en ambos perfiles, musl **2.020.272 B = 1,9267 MiB**. Los 10 turnos
reales del Gate B fueron con WAL aditivo; el cutover se verificó por
replay/hash sobre copias, no con turnos nuevos contra el proxy. Sin tag
nuevo hasta cerrar el release.


## Gate B-Real: 10 turnos nuevos sobre el WAL VIVO (9d81faa)

Endpoint disponible: proxy SubQ del VPS (http://107.173.248.231:8090/v1,
HTTP plano, perfil subq, modelo muse-ember-1.1-free); no hay endpoint
TLS ni clave de api.deepseek.com en esta maquina. supports_reasoning_effort=false:
--effort high se acepta en CLI pero no se envia al upstream (*).
Hardware: Intel Core i5-7500 @ 3.40GHz; fecha 2026-12-11 (UTC).

| # | Turno | rc | TTFT (ms) | total (ms) | Resultado |
|---|-------|----|-----------|------------|-----------|
| t1 | texto | 0 | 2790 | 2836 | UNO_OK |
| t2 | texto | 0 | 1133 | 1178 | DOS_OK |
| t3 | texto | 0 | 2055 | 2101 | TRES_OK |
| t4 | effort high* | 0 | 2088 | 2133 | CUATRO_OK |
| t5 | effort high* | 0 | 1066 | 1112 | CINCO_OK |
| t6 | effort high* | 0 | 1111 | 1156 | SEIS_OK |
| t7 | tool bash ls src (--yolo) | 0 | 1544 | 4067 | tool ok exit 0, SIETE_OK |
| t8 | tool bash ls .clarkode (--yolo) | 0 | 1722 | 2746 | tool ok exit 0, OCHO_OK |
| t9 | modelo invalido | 1 | 196 | 196 | HTTP 404 tipado model_not_found |
| t10 | modelo invalido | 1 | 194 | 194 | HTTP 404 tipado model_not_found |
| retry | tras los errores | 0 | 1320 | 1376 | RETRY_OK (sin perdida) |

- VmHWM pico hijos (RUSAGE_CHILDREN.ru_maxrss, acumulado del padre
  Python, no USS por proceso): **12480 KiB**.
- WAL vivo gateb-live-1: **35 registros, LSN final 35, 5315 B**, sha256
  ada09aae03e53c3314b095f36ffe226e656e42099939563bc3700f4d2e43cb98.
- Reapertura (replay de events.wal): **24 msgs, seq 25, usage in=85655
  out=845, hit=76936 miss=1117**; identico al acumulado que el propio CLI
  reporto en el ultimo turno (in=85655 out=845) y al sha256 pre/post
  open (sin mutacion).
- Original gateb-real-1 (no copia) abierto por el binario nuevo:
  **28 msgs, seq 29, usage 102084/1143** (hit 93040, miss 1444); sha256
  events.wal c2c0a5c4... (6387 B) y events.jsonl e700078d...
  identicos antes y despues.
- Observacion: un turno fallido deja la linea de usuario en el WAL (seq 21,
  22) sin respuesta; el retry posterior conserva el historial y termina
  RETRY_OK. No hay perdida de turnos previos.


## Fase C: SSE real, strace y SIGINT (sobre 9d81faa)

- SSE x100 real contra el proxy SubQ (HTTP plano, 100 sesiones efimeras):
  **ok=100 fail=0** en 191 s. TLS real NO-GO: el unico endpoint no habla
  TLS; el path TLS/rustls sigue cubierto por el test loopback.
- strace de un turno real (-f, close/read/write/poll): **12 close(), 0
  reintentados con EINTR**, 0 EINTR en el turno; poll por nivel visible
  (POLLOUT solo mientras hay escritura pendiente). El manejo de EINTR en
  read/write/poll esta en transporte y documentado en GAP.md seccion 7.
- SIGINT a mitad de stream: rc=130, error tipado 'clarkode: cancelled',
  la linea de usuario queda en el WAL y el turno siguiente
  (RETRY_SIGINT_OK) reabre con historial intacto: turno no perdido.
- Parcial en WAL: implementado como registro KIND_AUDIT inerte
  (audit_partial; el replay lo ignora, test audit_partial_is_inert_on_replay).
  No observable en vivo con este proxy: bufferiza la respuesta completa
  (TTFT ~= total; no hay deltas que preservar antes del SIGINT).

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


## Bench generado (scripts/bench.sh, seed=42)

| Medición | Valor |
|---|---|
| Fecha (UTC) | 2026-12-11T01:32:56Z |
| CPU | Intel(R) Core(TM) i5-7500 CPU @ 3.40GHz |
| Binario | clarkode |
| Cold start --version x100 | mediana 1 ms, P99 1 ms |
| Tamaño stripped | 2024368 B |
| TTFT primer byte (mediana 10): 1312 ms | |
| VmHWM pico hijo: 1624 KiB (muestreo /proc/<pid>/status) | |
| WAL append puro: prefijo intacto (4a48a23dae0c0421..., 7556 B); final f172befcfe0ba41c... 8709 B | |
