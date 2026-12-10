# Análisis profundo — Clarkode frente a la arquitectura ironfd (Documento Maestro / GAP.md)

> Alcance: árbol de trabajo en `/mnt/disk-c/Proyectos/clarkode` sobre `c92fd2f`
> (v2.0.1) **más el corte sin commitear** (`M Cargo.toml`, `M src/main.rs`,
> `M src/mcp.rs`, `M src/tools.rs`, `?? GAP.md`, `?? src/slab.rs`,
> `?? src/wal.rs`). Todas las citas `archivo:línea` han sido re-verificadas
> con lectura/grep sobre el árbol actual. `cargo test` re-ejecutado por este
> análisis: **174 passed** (y 50 en `--no-default-features`, conteo por
> `--list`). Binario musl presente: 2.016.176 B.
> Este informe no incluye ningún secreto: solo nombres de variables.

---

## 1. Veredicto ejecutivo

[Core Judgment]
✅ **Vale la pena seguir ironfd como disciplina, no como reescritura**: Clarkode
ya es 1 hilo, `poll(2)`, TLS sans-IO y caps duros; lo que falta es cerrar
cutover WAL, un bypass real de Plan y deuda documental.

❌ **No vale la pena migrar a epoll/`IoSlot`/1024 sesiones**: resuelve un
problema (demonio multi-sesión) que el CLI 1-proceso-1-sesión no tiene, y
rompería `transport.rs` sin gate que lo justifique.

**Hallazgo más grave (seguridad, no documental):** el modo Plan **no bloquea
tools mutantes de MCP ni de plugins**.
`plan_denied()` (`src/main.rs:292`) solo compara el nombre contra
`bash|write_file|edit_file|subagent`, y las tools de extensión llegan con
nombres expuestos distintos, cayendo directamente al permiso por defecto
(`ask`, o `allow` con `--yolo`). La garantía documentada en `README.md:140-141`
(«`/plan` sigue bloqueando duro… aunque haya `--yolo`») es **falsa** para todo
`I/O` que entre por MCP/plugins. Es el único agujero que contradice una
promesa explícita al usuario; todo lo demás son gaps de hardening o de
madurez. Detalle en §4, H-1.

Segundo hecho que manda sobre el resto: **el presupuesto de tamaño solo se
cumple en el árbol sin commitear**. `Cargo.toml:20` es `opt-level = "z"` hoy,
pero en `HEAD` (`c92fd2f`) era `"s"` y medía 2.110.384 B (> 2 MiB). Un checkout
limpio de `HEAD` **falla el gate** `< 2 MiB` (`AGENTS.md:18`). GAP.md §0/§1.1
todavía afirma `"s"` y 2.094.000 B, contradiciendo su propia §6 (§5, H-2).

---

## 2. Tabla de cumplimiento ironfd (§1 de GAP.md, citas corregidas)

| # | ironfd | Clarkode hoy | Veredicto | Cita actual |
|---|--------|--------------|-----------|-------------|
| 1 | musl estático, sin tokio/reqwest/hyper | Sí; deps solo `libc/serde/serde_json/rustls(ring)/webpki-roots` (`Cargo.toml:9-13`, todo el release `19-24`) | ✅ con salvedad H-2 (`"z"` sin commitear) | `Cargo.toml:9-24`; binario 2.016.176 B verificado |
| 2 | `panic=abort`, sin alloc en caliente | Sí; hook de pánico con `libc::write` sin locks stdio | ✅ | `Cargo.toml:23`; `src/tui/mod.rs:76`, `:1186` |
| 3 | TLS sans-IO `ClientConnection` | Sí: handshake 594-630, `flush_tls` 630-643; espera con `wait_fd(POLLOUT/POLLIN)` solo ante `WouldBlock` | ✅ (equivalente a reactor para 1 sesión) | `src/transport.rs:540,572,595,610,632,656` ✓ GAP correcto |
| 4 | SIGPIPE ignorado, EINTR reintentado | Sí: `SIG_IGN` en `install`; `poll` EINTR→cancel o `continue` con deadline recomputado | ✅ | `src/transport.rs:132`; `:72,75`, `:199-218` |
| 5 | `close(2)` nunca reintentado tras EINTR | Sí por construcción: únicos `close` directos son de tests (797, 810, 867-868); producción cierra por drop una vez | ✅ | `src/transport.rs:797,810,867-868`; `src/session.rs:133` (`File` en `Session`) |
| 6 | Escáner SSE acotado, sin DOM `Value` en streaming | Sí **en la ruta SSE**: máquina byte a byte + `WireEnvelope<'a>` con `borrow`. Falso «`Value` solo en tests/`fetch_models`» a nivel crate: MCP (`src/mcp.rs:15` y ss.), plugins/`tools_json` (`src/tools.rs:381,431`), config (`src/config.rs:361`) y `parse_models` (`src/main.rs:1748`) usan `Value` en producción | ⚠️ Parcial (alcance mal enunciado) | `src/core.rs:14-15`; `src/deepseek.rs:315-316,458`; contraejemplos: `src/mcp.rs:182`, `src/tools.rs:431`, `src/main.rs:1742-1748` |
| 7 | Buffers acotados, spill a result-store | Sí: inline ≤16 KiB; `read_file` cap 8 MiB → `store_reader` FIFO 64 MiB | ✅ | `src/core.rs:10` (const; el comentario está en :9); `src/tools.rs:707,718-719`; `src/session.rs:625` |
| 8 | FS rechaza no-regulares, lectura acotada | Sí en lectura; **no** en escritura: `write_file` sin cap ni atomicidad, `edit_file` sí (tmp+rename, cap 8 MiB) | ⚠️ Parcial, ver H-5 | `src/tools.rs:697,707,745`; `src/tools.rs:753-755,790-800` |
| 9 | WAL append-only + `fdatasync`/turno | Equivalente textual **vivo**: `events.jsonl`, `sync_data()` 1×/turno (`src/main.rs:1305`, `:249`) | ⚠️ Vivo = JSONL; WAL binario = aditivo sin cutover (§3.2) | `src/session.rs:73,245,390,402-403,557` |
| 10 | `/compact` atómico tmp+sync+rename+dir-sync | Sí, ya implementado | ✅ | `src/session.rs:468,472,493-498` |
| 11 | Ejecutables solo de config global | Sí: hooks/plugins vía `load_global_executables`, MCP vía `load_global_mcp_servers`; proyecto ignorado y contado en `/permissions` | ✅ | `src/config.rs:186,204,216,293`; cableado `src/main.rs:711,722,906` |
| 12 | Permisos `allow/ask/deny` + Plan | Glob por `tool:sujeto*`, deny>allow>ask; Plan = lista de nombres anterior a permisos **pero no cubre MCP/plugins** | ❌ Parcial grave (H-1) | `src/config.rs:50-62,98`; `src/main.rs:292,644,854,1321,1353` |
| 13 | Hijos: grupo propio, timeout, kill −pgid, `RLIMIT_FSIZE` | Sí en bash/plugins/hooks/subagente/MCP: `setpgid`+kill grupo+`RLIMIT_FSIZE` 64 MiB; gracia SIGTERM→SIGKILL 200 ms | ✅ | `src/tools.rs:289,324,597-612,642-645`; `src/mcp.rs:96-102,290-292` |
| 14 | Sin telemetría/auto-update | Sí: cero deps de observabilidad en `Cargo.toml:9-13` | ✅ | `Cargo.toml:9-24` |
| 15 | MCP perezoso, tools fijadas al abrir sesión | Sí: caps 8 servers/16 tools/1 MiB línea/120 s; descubrimiento en `Agent::new_cfg`, `/mcp reload` explícito invalida caché | ✅ | `src/mcp.rs:5-6`; `src/main.rs:722,1239` |

**Corte de secretos (sin commitear en el árbol):** `scrub_env`/`is_secret_env`
en `src/tools.rs:31-45`, `no_new_privs` fail-closed en `:49-56`, aplicado en
`run_bounded` (`:310,327`), bash (`:633,645`), subagente (`:997,1000,1023`) y
MCP (`src/mcp.rs:90,102`); `Agent.api_key_env` en `src/main.rs:640`
(resolución `:688-694`, asignación `:786`, paso al ctx `:1365`). El único test
es de **predicado** (`src/slab.rs:295`, mal ubicado pero existente): ningún
test verifica el entorno real de un hijo ni `PR_SET_NO_NEW_PRIVS`. Ver H-3.

---

## 3. Análisis por eje

### 3.1 Modelo de datos POD/slabs (`src/slab.rs`, Fase A)

**Lo que hay:** `SessionSlot` 128 B `repr(C, align(64))` (campos :39-64,
offsets pineados por test `:218`), `FdEntry` 8 B (`:115-120`),
`SessionSlab` con free-list intrusiva reusando `io_slab_idx` (`:140-210`),
`#![deny(unsafe_code)]` (`:5`). Declarado en raíz pero **muerto a propósito**:
`src/main.rs:19-20` (`#[allow(dead_code)] mod slab`), con `// ponytail:` en
`src/slab.rs:2` («verified model only; the live store stays `Session`»).

**Lo que está bien:**
- Layout exacto y verificado por `offset_of!` para los 23 campos; dos cache
  lines limpias con frontera en el byte 64.
- `FdEntry` 8 B × 8192 = 64 KiB exacto (test `:250-251`).
- 0 `unsafe` real (garantizado por compilación, no por inspección).

**Defectos reales (el modelo «verificado» no lo está del todo):**
1. **`validate()` acepta un slot libre.** La guarda es
   `live_gen[idx] == generation && slots[idx].io_slab_idx == INVALID_IDX`
   (`src/slab.rs:200-205`). Tras `free()` (`:188-197`), `live_gen` se pone al
   valor *ya incrementado*, y si la free-list estaba vacía
   (`free_head == INVALID_IDX`, slab lleno), el slot liberado queda con
   `io_slab_idx == INVALID_IDX`. Resultado: `validate(freed_idx, new_gen)`
   devuelve `true` para un slot **libre**. El test `:260-276` solo prueba el
   token viejo tras free; nunca valida el token nuevo sobre el slot libre.
2. **Doble `free()` corrupto.** `free()` no comprueba si el slot ya está en la
   free-list: liberarlo dos veces lo encadena dos veces y `alloc()` entrega
   el **mismo slot dos veces**. Sin bitmap de ocupados ni guarda.
3. **`live_gen` duplica `slot.generation`** (`:144` vs `:43`, sincronizados a
   mano en `:182,193`): estado redundante que solo puede divergir. Es
   síntoma de (1): falta el bit «vivo» y se emula con dos campos.
4. **Campos especulativos sin consumidor:** `cgroup_fd`, `spill_memfd`,
   `tool_pidfd` (`:45,49,55`), `cap_mask` (`:60`) y `ProviderKind::Anthropic/
   OpenAiResponses` (`:29-31`) no existen en ningún otro archivo (grep limpio
   fuera de `slab.rs`). Clarkode es OpenAI-chat-only; son el «demonio» del
   doc filtrándose en un tipo que debería ser mínimo.
5. `alloc()` no resetea campos del slot anterior salvo `state`/`io_slab_idx`
   (`:178-183`): si alguna vez se cablea, hereda fds/tokens del ocupante
   previo. Hoy es código muerto, así que el riesgo es futuro, no actual.

**Juicio:** Fase A está **verde como especificación ejecutable** (layout+ABA
básico), **no como almacén**. Migrar `Session` vivo a `SessionSlot` es
imposible sin romper `events.jsonl`: `Session` (`src/session.rs:133-146`)
posee `File`, `Vec<StoredMessage>` y `PathBuf`. Correcto el NO-GO de GAP §2
A4. Antes de cualquier cableado: fix de (1)(2) con 2 tests, y borrar los
campos especulativos o justificarlos con un consumidor real. Coste: bajo
(solo `slab.rs`).

### 3.2 WAL binario (`src/wal.rs`) vs `events.jsonl` vivo (Fase B)

**Lo que hay:** header 32 B (`:33-42`, offsets verificados `:412`), CRC32C
tabla software 1 KiB con vector conocido `0xE3069283` (`:44-77,428`),
`pwritev`+`fdatasync` group-commit con writer envenenado fail-stop
(`:241-355`), replay con truncado de cola rota (`:145-192`), migracion
`migrate --from-jsonl` atómica tmp+rename+dir-sync (`:362-393`) cableada en
CLI (`src/main.rs:134,1679-1720`, con chequeo `lock_is_held`). Todo aditivo:
`// ponytail:` en `src/wal.rs:3`; el almacén vivo sigue siendo JSONL.

**Lo que está bien:**
- CRC cubre header `[0..28]` con el campo CRC a cero + payload (`:115-125`):
  1 bit en header o payload invalida (tests `:426`).
- `fdatasync` con reintento EINTR correcto (`:194-205`); rollback a
  `committed_len` + veneno (`:336-344`) cubierto por test EIO inyectado
  (`:542`).
- Crash a mitad de registro ⇒ recupera último LSN completo y el reopen
  trunca la cola (`:257-277`, test `:476`). Esto es **mejor** que JSONL ante
  corrupción media: JSONL devuelve `Err` duro en `replay`
  (`src/session.rs:254`) y tumba la sesión entera; el WAL abre hasta el
  primer registro malo.
- `migrate` no toca el JSONL y es idempotente (test `:563`).

**Lo que falta / riesgos (por qué NO es cutover-ready):**
1. **Semántica de replay no portada.** `migrate` vuelca cada línea JSONL como
   `KIND_MSG` opaco con `session_id = 0` (`src/wal.rs:383-384`, `// ponytail:`
   en `:360`). Pero las líneas `usage`/`compact`/`undo` no son mensajes: en
   `session::replay` (`src/session.rs:248-251`) filtran/retienen el historial
   y `replay_usage` (`:51`) suma costes. «Replay WAL» hoy ≠ «historial»:
   quien haga cutover debe reimplementar esas tres reducciones sobre
   registros, con sus tests. GAP §2 B2 lo subestima («reescribe
   append/replay/compact»): también `undo_last_turn`, `clear`,
   `record_usage`, `session_info` y `replay_usage`.
2. **`migrate_dir` lee el fichero entero a RAM** (`std::fs::read`,
   `:364`), sin streaming ni cap previo: un `events.jsonl` de cientos de MiB
   (posible con años de sesiones) OOM-ea en migración, justo donde
   `session::replay` sí streamea con `BufReader` (`src/session.rs:236`).
   Además una línea >16 MiB hace fallar `append_batch` a mitad de migración
   dejando `events.wal.tmp` huérfano (el destino queda intacto; solo basura).
3. **`append_batch` materializa el blob entero en un `Vec`** (`:301-329`):
   el «group commit» duplica memoria del lote. Y `pwritev_all` usa **una**
   iovec en bucle (`:207-239`): es `pwrite` con offset recomputado, no
   `pwritev` real. Funcionalmente correcto; el nombre promete más de lo que
   hace. Si se quiere el beneficio, hacen falta iovecs por registro sin
   copiar payloads.
4. **Truncado de recuperación sin sync.** `WalWriter::open` hace `set_len`
   sin `fdatasync` ni dir-sync (`:266-268`). Seguro en la práctica (el
   siguiente `replay` vuelve a truncar), pero tras un corte de luz la cola
   rota puede «resucitar» y ser re-descartada: correcto pero no durable en el
   sentido estricto que el doc vende.
5. **Caps semánticamente flojos:** `payload_len > MAX_HISTORY_BYTES` (16 MiB,
   `:170,304`) reutiliza el cap de *historial total* como cap *por registro*.
   Acota, pero acopla dos constantes que deben evolucionar por separado.
6. **El writer no toma el `flock` de sesión.** Solo `migrate_cmd` lo chequea
   (`src/main.rs:1708` aprox.). El día del cutover, `WalWriter::open` sin lock
   = dos escritores = LSNs duplicados. Hoy inocuo porque nadie escribe WAL
   en producción.
7. **Pendiente honesto de GAP §6:** el gate «10 turnos reales sin pérdida»
   sigue ⛔ bloqueado por falta de credencial. Sin ese soak, el cutover es
   una apuesta, no una migración.

**JSONL vivo, en justicia:** `append` escribe 2 `write_all` sin sync
(`src/session.rs:402-403`) pero el sync por turno (`:557`, llamado desde
`src/main.rs:1305`) + descarte de línea final sin `\n` (`:245`) dan la
garantía real que importa a un CLI: pierdes como mucho el turno en curso.
`compact` es el único camino con `sync_all`+rename+dir-sync. El WAL, cuando
llegue, debe igualar eso **y** las reducciones de (1); no es un refactor de
una tarde.

### 3.3 Reactor: `poll(2)`/TLS sans-IO frente a epoll/`IoSlot` (Fase C)

Decisión de GAP §7 («documentar y saltar») **correcta y bien medida**:
- `wait_fd` (`src/transport.rs:162`) es `poll` nivel-disparado con deadline:
  EINTR sin cancelación recomputa el resto y continúa (`:202-209`);
  cancelación por self-pipe o por EINTR con flag (`:210-218`); timeout →
  `TimedOut` (`:212-214`). No hay edge que «desarmar»: `EPOLLOUT` desarmado
  al vaciar ≡ salir de `flush_tls` cuando `wants_write()` es falso
  (`:630-643`). La equivalencia de GAP §7 es exacta.
- TLS sans-IO de verdad: `rustls::ClientConnection` (`:540,572`), socket no
  bloqueante (`:565-567`), `wants_read/wants_write` gobernando en
  handshake (`:594-630`), `Read` (`:647`) y `Write` (`:673`). El
  «reactor» ahí es el propio estado de rustls; `poll` es el despertador.
- SIGINT sin `SA_RESTART` (`:126`) para que `poll`/`read` devuelvan EINTR y
  la TUI reaccione; SIGPIPE ignorado (`:132`).
- Gate C medido: `e2e_sse_loopback_100_turns_no_panic` (`src/main.rs:2641`)
  — 100 `exchange` SSE sobre loopback sin pánicos ni `Retry` enmascarado.
  Matiz: es HTTP plano de loopback, **no** ejercita la ruta TLS.

Residuos menores (no justifican epoll):
- `PENDING_INPUT` (`src/transport.rs:22-25`): lo tecleado durante un turno se
  acumula en un `Vec` sin cap explícito hasta `take_input()`. Un paste
  gigante durante un turno largo crece sin cota declarada. Acotar a, p. ej.,
  64 KiB descartando el exceso: 3 líneas. (El paste de la TUI tiene watchdog
  propio, pero esta vía es la del socket.)
- WhatsApp usa `TcpListener` std bloqueante (`src/channels.rs:819`) pese a
  que `README.md:231` dice «servidor mínimo con `poll(2)`»: imprecisión
  documental en proceso dedicado de 1 canal; inocua operativamente.
- `confirm_answer` hace `poll` de 10 ms en bucle (`src/transport.rs:72`):
  busy-poll suave para `[y/n/a]`; aceptable en TUI interactiva, pero es un
  CPU-wake cada 10 ms mientras espera. Cosmético.

**Juicio:** Fase C cerrada como NO-GOAL permanente salvo que aparezca un
requisito real de multi-sesión por proceso. Migrar a epoll sin ese requisito
sería el teatro que GAP §7 prohíbe. Lo único ejecutable aquí es el cap de
`PENDING_INPUT` y corregir la frase de `README.md`.

### 3.4 Seguridad: `scrub_env`, `no_new_privs`, Plan, global-only

**Lo sólido:**
- Global-only real y testeado: `load_global_executables` (`src/config.rs:204`)
  y `load_global_mcp_servers` (`:216`) leen solo config de usuario;
  `ignored_project_executables` (`:186,293`) se cuenta y se muestra
  (`src/main.rs:906`). Clonar un repo y hacer `cd` no ejecuta nada. ✅
- Hijos confinados: `setpgid(0,0)` + kill de grupo −pgid con ESRCH tolerado,
  `RLIMIT_FSIZE` 64 MiB (`src/tools.rs:289,332,651,1028`), timeouts con
  SIGTERM→SIGKILL a 200 ms (`:594-612`). `no_new_privs` **fail-closed**:
  si `prctl(PR_SET_NO_NEW_PRIVS)` falla, el spawn aborta (`src/tools.rs:49-56`;
  duplicado inline en MCP `src/mcp.rs:102-105` en vez de reutilizar la fn —
  `pub(crate)` y listo, es deuda menor de duplicación).
- Deny gana a allow/ask (`src/config.rs:50`), ask es fail-closed sin TUI ni
  `--yolo` (`src/main.rs:870-877`), hooks `pre_tool` corren tras el bloqueo
  duro de Plan pero antes que permisos (`src/main.rs:1321-1357`).
- Bots: allowlist obligatoria (`Allowed::parse` `src/channels.rs:95`);
  `*` es opt-in explícito tipeado, sin default permisivo. Un usuario
  permitido = dueño (documentado en `AGENTS.md:71-72`).

**H-1 · Plan no cubre MCP/plugins (GRAVE).**
`src/main.rs:292-294`:
```rust
fn plan_denied(name: &str) -> bool {
    matches!(name, "bash" | "write_file" | "edit_file" | "subagent")
}
```
El chequeo está **antes** de MCP/permisos (`src/main.rs:1321`), bien intencionado,
pero compara el nombre *expuesto*: una tool MCP mutante (`fs__write_file`) o de
plugin no matchea, sigue a `pre_tool_blocked`, luego al match MCP
(`src/main.rs:1335-1352`) **sin pasar por `permission_denied` siquiera**, y con
`--yolo` tampoco habría quien la frene. En Plan+`--yolo` el modelo puede mutar
vía cualquier server MCP/plugin. Contradice `README.md:140-141`.
Fix mínimo: en la rama MCP/plugin, si `plan_mode`, denegar salvo lista blanca de
lectura (o denegar toda tool de extensión en Plan: más seguro y más simple;
las de extensión no tienen lectura «segura» demostrable). + test en
`plan_mode_denies_only_mutations` (`src/main.rs:2234`) con tool MCP mutante.
Coste: ~15 líneas. **Es el paso nº1 de la recomendación.**

**H-3 · `scrub_env` es heurística por substring, con huecos conocidos.**
`is_secret_env` (`src/tools.rs:31-34`) filtra si el nombre en mayúsculas
contiene `KEY|SECRET|TOKEN|PASSWORD`. Falla abierto ante `*_PASSWD`, `*CRED*`,
`*_AUTH` sin TOKEN, `DATABASE_URL` con password embebido, `*_DSN`, certificados
`*_CERT/*_PEM` si llevaran material sensible. Falla cerrado (bien) ante
falsos positivos tipo `MONKEY` (contiene `KEY`) — scrub inocuo.
Hueco de diseño a documentar, no a «arreglar» con más substrings: MCP re-añade
tras el scrub el `env` explícito de su config global **incluidos secretos**
(`src/mcp.rs:90-92`) — correcto por frontera de confianza (la config global es
del usuario), pero significa que un `{"env":{"X":"..."}}` global puede entregar
cualquier secreto a un binario de terceros. Y el subagente re-añade la clave del
perfil (`src/tools.rs:1000`), necesario y acotado a 1 variable.
Test actual: solo el predicado por nombre (`src/slab.rs:295-313`, además
ubicado en el módulo equivocado: debería vivir en `tools::tests`). Falta el
test que importa: spawn real de `bash` con env centinela y assert de ausencia
(la infraestructura de tests de tools ya spawnea shells; coste bajo).

**H-4 · Webhook WhatsApp sin verificación de firma (condicional).**
`WhatsApp::handle` (`src/channels.rs:845-895`) verifica `hub.verify_token`
solo en el GET de suscripción; el POST acepta el body, filtra por
`allowed.permits(from)` y responde 200 (`:884-890`). **No hay chequeo de
`X-Hub-Signature-256` (HMAC)**: cualquiera que alcance el puerto puede forjar
un POST con un `from` permitido. Mitigación actual: bind por defecto
`127.0.0.1:8080` (`:820`) + recomendación de proxy TLS inverso
(`README.md:233`). Riesgo real solo si se expone el bind; pero la frontera
documentada («detrás de un proxy») delega la autenticidad a un componente que
no se verifica desde Clarkode. Si alguna vez se bindea fuera de loopback,
HMAC o no arrancar: flag de Fase D.

**H-5 · `write_file` sin cap, sin atomicidad, sigue symlinks.**
`src/tools.rs:745`: `std::fs::write(&a.path, a.content.as_bytes())?`.
- Sin cap: `edit_file` limita el fichero existente a 8 MiB (`:753,774`) pero
  `write_file` acepta `content` de cualquier tamaño que quepa en el turno
  (el JSON de args ya está en RAM, así que el blast es disco, no RAM).
- No atómico: un crash a mitad deja el destino truncado/corrupto; `edit_file`
  en cambio usa tmp+rename preservando permisos (`:790-800`). Inconsistencia.
- Sigue symlinks y rutas absolutas por diseño (GAP §3 lo declara: confinar
  rompería userspace; `openat2`/`RESOLVE_BENEATH` es NO-GOAL de este goal).
  Aceptable como decisión, pero entonces el cap+atómico deberían igualar a
  `edit_file` (mismo helper de escritura segura). Coste: bajo, reusa patrón
  existente.
- `read_file` en cambio sí está bien: regular-file check (`:697`), cap 8 MiB
  con `take()` consciente de `/proc` len=0 (`:707-720`).

**Permisos (cap_mask):** ironfd pide bitmask en `SessionSlot.cap_mask`; hoy es
equivalente por glob en `Permissions::decision` (`src/config.rs:50-62`) con
default «lectura allow, resto ask» (`:98`). El glob es más expresivo para
`bash:rm *`; el bitmask no aporta nada a 1 sesión/proceso. Correcto no
migrar; `cap_mask` del slab es especulativo (§3.1.4).

### 3.5 Tamaño musl y perfil release

- Medido: `target/x86_64-unknown-linux-musl/release/clarkode` =
  **2.016.176 B (1,9228 MiB)**, ELF static-pie stripped. Cumple `< 2 MiB`
  (`AGENTS.md:18`) **solo con el cambio sin commitear** `s→z`.
- `opt-level="z"` (size) frente a `"s"`: gana ~94 KiB pero puede costar
  velocidad en SSE/JSON. Nadie ha hecho el perfil antes/después que GAP §4
  exige para CRC HW (y vale igual aquí). Gate: medir 100 turnos loopback o un
  benchmark de parseo SSE con `s` y `z`; si `z` cuesta >10 %, decidir con
  datos si el presupuesto manda (hoy manda: es gate de commit).
- Documentación podrida (3 sitios): `README.md:14` y `:320` dicen `"s"` /
  2.094.000 B; `AGENTS.md:28` dice `"s"`; GAP §0/§1.1 repiten lo obsoleto
  contradiciendo su §6. Corregir las tres al commitear `Cargo.toml`.
- Sin target aarch64 verificado (`README.md:309` honesto; existen
  `scripts/zigcc-aarch64.{sh,py}` sin verificar en este análisis).
  Cross-build = Fase F, no bloquea nada.

### 3.6 Tests y fuzz

- **174 tests** (`cargo test`, re-ejecutado: ok en 1,66 s) + **50**
  `--no-default-features`. Desglose por módulo: `session` 21, `tui/mod` 26,
  `deepseek` 27, `wal` 7, `slab` 5, `tools` 14, `transport` 9, `channels` 14,
  `core` 3, `config` 5, `mcp` 3, TUI resto 25. Los 13 nuevos de la migración
  (5 slab + 7 wal + 1 e2e-100) explican 161→174: consistente con GAP §6.
- Fuzz determinista in-process (`core::test_rand` xorshift,
  `src/core.rs:257`): hay `fuzz_*_never_panics` en `session` (log lines),
  `transport` (HTTP), `deepseek` (SSE), `tui/{media,input,markdown,mod}`.
  No es `cargo-fuzz` ni libFuzzer: sin corpus, sin coverage, semillas fijas.
  Para parsers de bytes hostiles es el 80 % del valor con 0 deps (coherente
  con las constraints). **Sin fuzz:** `wal::replay_wal` (solo tests dirigidos
  de corrupción), `mcp` JSON-RPC, `config::load`, parsers de canales
  (tienen fixtures buenos de loopback, pero no fuzz).
- Huecos de test que importan: (a) entorno real de hijos tras `scrub_env`
  (H-3); (b) Plan ante tool MCP mutante (H-1, hoy fallaría); (c) `validate`
  de slab sobre slot libre y doble-free (§3.1.1-2); (d) `PONG`... pty sigue
  siendo gate manual python (`AGENTS.md:17`), no `cargo test`. Aceptado y
  documentado; no tocar.
- e2e 100 turnos (`src/main.rs:2641`) es loopback HTTP plano: excelente
  regresión de no-pánico, insuficiente como gate TLS/real-API (GAP §6 lo
  presenta como «gate C»; vale como equivalencia de reactor, no como soak).

### 3.7 Deuda `// ponytail:` (inventario real)

22 marcas en `src/` (conteo:): `main.rs` (4: depth env, cache-prefix, migrate
1-dir, 1-Agent/chat), `slab.rs` (3), `wal.rs` (3), `tools.rs` (8), `session.rs`
(1), `deepseek.rs` (1), `mcp.rs` (2). Las declaradas por este goal
(slab no migrado, sin `IoSlot`, CRC SW, `FdEntry` tipado sin tabla viva) son
honestas y están en GAP §4. Las de producto preexistentes (caps de skills,
grep sin result-store, gracia SIGKILL 200 ms, festivos chinos sin modelar)
siguen siendo límites correctos con upgrade path escrito. Deuda a añadir:
`src/wal.rs:360` session_id 0 (ya marcada), `src/main.rs` migrate 1-dir
(marcada). **Ninguna deuda oculta nueva**: todo límite conocido tiene su
`// ponytail:` o su fila en GAP §3. Bien.

### 3.8 Riesgos de romper userspace

| Riesgo | Prob. | Impacto | Mitigación |
|--------|-------|---------|------------|
| Cutover WAL pierde historial (semántica compact/undo/usage no portada, §3.2.1) | Alta si se hace sin soak | Pérdida de sesiones | Dual-replay un release + gate 10 turnos reales; rollback = volver a JSONL (sigue intacto) |
| JSONL corrupto a mitad tumba sesión hoy (`session.rs:254` Err duro) | Media | Sesión irrecuperable | `migrate` ya rescata líneas válidas; `replay_usage` tolera — asimetría a documentar |
| `opt-level="z"` degrada throughput SSE | Baja-media | Lentitud perceptible | Perfil `s` vs `z` antes de taggear (§3.5) |
| Cablear slab sin fixes §3.1.1-2 | Media (si se hace) | Slots aliasados, tokens falsos | Fixes + tests previos; hoy código muerto = riesgo 0 |
| Epoll/`IoSlot` rewrite | — | Rompe transporte probado | NO-GOAL (§3.3) |

---

## 4. Hallazgos priorizados

| ID | Sev. | Hallazgo | Evidencia | Fix |
|----|------|----------|-----------|-----|
| H-1 | 🔴 Alta | Plan no bloquea MCP/plugin mutantes (ni con `--yolo`) | `src/main.rs:292,1321,1335`; `README.md:140` | Denegar extensión en Plan (o whitelist lectura) + test |
| H-2 | 🟠 Media | Gate `<2 MiB` rojo en `HEAD`: `"z"` sin commitear; docs GAP/README/AGENTS dicen `"s"`/2.094.000 | `Cargo.toml:20` (diff), `GAP.md:14,24` vs `:145`, `README.md:14,320`, `AGENTS.md:28` | Commitear `Cargo.toml` + corregir 3 docs + perfil `s/z` |
| H-3 | 🟠 Media | `scrub_env` substring deja fuera `PASSWD/CRED/AUTH/DATABASE_URL/DSN`; test solo de predicado, mal ubicado | `src/tools.rs:31-45`; test en `src/slab.rs:295` | Test de spawn real movido a `tools::tests`; ampliar lista con criterio documentado; MCP env explícito = frontera documentada |
| H-4 | 🟠 Media* | Webhook WhatsApp POST sin HMAC `X-Hub-Signature-256` | `src/channels.rs:845-895` (solo GET verifica token) | Verificar firma o forzar bind loopback; *grave solo si se expone |
| H-5 | 🟡 Baja-media | `write_file`: sin cap, no atómico, sigue symlinks (vs `edit_file` seguro) | `src/tools.rs:745` vs `:790-800` | Reusar escritura tmp+rename de `edit_file` + cap 8 MiB |
| H-6 | 🟡 Baja | Slab: `validate` acepta slot libre; doble-free aliasa; `live_gen` redundante; campos especulativos | `src/slab.rs:144,188-210,45-60` | Bitmap/guardia + 2 tests; borrar campos sin consumidor |
| H-7 | 🟡 Baja | WAL: `migrate` lee fichero entero sin cap; semántica compact/undo/usage no portada; `session_id 0` | `src/wal.rs:362-393,360` | Streaming + reducciones antes de cutover (§6) |
| H-8 | 🟡 Baja | `PENDING_INPUT` sin cota; `README.md:231` WhatsApp «poll(2)» inexacto | `src/transport.rs:22-25`, `src/channels.rs:819` | Cap 64 KiB descartando; corregir frase |
| H-9 | ⚪ Doc | Citas GAP §1/§2 desfasadas por el corte sin commitear (tabla §5) | ver §5 | Actualizar GAP al commitear el corte |

---

## 5. Correcciones a las citas de GAP.md (§1/§2/§6/§7) — verificado hoy

| GAP afirma | Hoy en el árbol | Estado |
|------------|-----------------|--------|
| `Cargo.toml:19-24` `opt-level=s`; 2.094.000 B (§0, §1.1) | `Cargo.toml:20` = `"z"`; 2.016.176 B (su §6) | ❌ Obsoleto (se contradice a sí mismo) |
| `src/main.rs:1696` `Value` en `fetch_models` (§1.6) | `:1696` = string de `migrate_cmd`; `parse_models` usa `Value` en `:1748` (`num` `:1742`) | ❌ Línea falsa |
| «`Value` solo en tests/`fetch_models`» (§1.6) | Producción: `src/mcp.rs:15,140-182,455`, `src/tools.rs:381,431,447`, `src/config.rs:361` | ❌ Alcance falso (cierto solo en ruta SSE) |
| `src/tools.rs:743-745` `fs::write` (§1.8) | `fs::write` en `:745` (`:743` = `}`) | ⚠️ Off-by-2 |
| `src/core.rs:9` `INLINE_LIMIT` (§1.7) | Comentario `:9`, const `:10` | ⚠️ Off-by-1 |
| `src/main.rs:704,715,899` global-only (§1.11) | `:711` `load_global_executables`, `:722` MCP, `:906` contador en `/permissions` (`:704` = `validate_model`, `:899` = formato de reporte) | ❌ Desplazado |
| `Agent.api_key_env` `src/main.rs:633,681-687,779,1358` | campo `:640`, resolución `:688-694`, construcción `:786`, ctx `:1365` | ❌ Desplazado ~+7 |
| `src/main.rs:637` `plan_mode`, `:1314` deny (§1.12) | campo `:644`; chequeo Plan `:1321`; `permission_denied` fn `:854`, llamada `:1353` | ❌ Desplazado |
| `src/main.rs:626` `Agent` (§2 A1) | `struct Agent` en `:633` (`:626` = campo de `Retry`) | ❌ Línea falsa |
| `src/main.rs:1-2` premisa (§0) | `:1-2` doc `//!` correcto | ✅ |
| `src/tui/mod.rs:76,1186` (§1.2); transport `540,572,595,610,632,656,797,810` (§1.3/§1.5); `132,72,199` (§1.4); `core.rs:14-15,164`; `deepseek.rs:315-316,458`; `tools.rs:697,707,718-719,38,49,327,645,1023,997,324,597-612,642`; `session.rs:73,133,245,390,402,557,625,468,472,493,275`; `config.rs:98,186,204,216,293`; `mcp.rs:5,90,102,290` | Todos verificados línea a línea hoy | ✅ Correctos |
| GAP §6: 174 tests / 50 sin-tls / 5 slab / 7 wal / binario 2.016.176 B | Re-medido: 174 ok, 50 por `--list`, conteos idénticos, binario idéntico | ✅ Vigente |
| GAP §7: EINTR `transport.rs:75,202-218`; close `:797,810,867-868`; `wait_fd(POLLOUT)` `:604,638`; gate e2e `main.rs:2641` | Verificados exactos (`:604` handshake, `:638` flush, `:75` confirm EINTR) | ✅ Correcto |

Nota: `AGENTS.md:45-46` dice `src/tui.rs`; en realidad es `src/tui/mod.rs`
(+ `input/render/markdown/media/theme`). Doc menor a corregir con H-2.

---

## 6. Veredicto por fase (coste y gate medible)

### Fase A — POD/slabs: ✅ HECHA como modelo, ❌ NO migrar todavía
- Hecho: `SessionSlot` 128 B, `FdEntry` 8 B, slab ABA básico, 5 tests verdes.
- Falta antes de cablear: fixes H-6 (`validate`/doble-free) + borrar campos
  especulativos. **Gate:** tests nuevos de slot-libre y doble-free en rojo→verde;
  `cargo test slab::` verde; 0 líneas de `slab` referenciadas desde almacén vivo.
- Coste: bajo (1 fichero). Migrar `Session` vivo: NO-GO hasta Fase B verde.

### Fase B — WAL binario: ⚠️ PARCIAL (aditivo), cutover NO-GO
- Hecho: header/CRC/replay/group-commit/fail-stop/`migrate`, 7 tests verdes,
  CLI real probada (GAP §6, re-verificable: `clarkode migrate --from-jsonl`).
- Falta: (1) portar reducciones `usage/compact/undo` a registros; (2) kind
  por evento (`TOOL_INTENT/RESULT` definidos `:25-26` pero inutilizados en
  producción); (3) `session_id` real ≠ 0; (4) streaming en `migrate`;
  (5) lock en `WalWriter::open`; (6) soak con credencial real.
- **Gate de cutover (medible):** `cargo test wal:: session::` verde +
  replay dual (JSONL y WAL producen historial+usage idénticos) sobre las
  sesiones de test + **10 turnos reales sin pérdida** con clave del usuario
  (hoy bloqueado, GAP §6 honesto) + rollback probado (borrar `.wal` ⇒ JSONL
  sigue abriendo). Sin las 4, no taggear: esa es la condición de rendición
  de GAP §2 y sigue vigente.
- Coste: medio-alto (toca `append/replay/compact/undo/clear/record_usage/
  session_info` = 7 funciones, `src/session.rs:390-560`).

### Fase C — reactor epoll/`IoSlot`: ✅ CERRADA por equivalencia (NO-GOAL)
- Hecho: equivalencia punto a punto verificada (§3.3); gate 100 turnos
  loopback verde (`src/main.rs:2641`).
- Único resto ejecutable: cap `PENDING_INPUT` (H-8). **Gate:** test de cap +
  suite verde; epoll solo se abre si existe requisito multi-sesión escrito.
- Coste de hacerlo «bien» (epoll completo): alto, reescribe `transport.rs`
  (900 líneas). No pagar sin requisito.

### Fase D — hardening: ❌ SIN EMPEZAR (máximo valor/coste)
Contenido por orden de retorno, todo pequeño:
1. **H-1 Plan×extensión** (~15 líneas + test). 🔴
2. **H-5 `write_file` seguro** (reusa patrón `edit_file`, ~20 líneas + test). 🟡
3. **H-3 test spawn `scrub_env`** + lista ampliada documentada (~30 líneas). 🟠
4. **H-4 firma HMAC WhatsApp** o bind-loopback forzado (~40 líneas + test). 🟠
5. `openat2`/`RESOLVE_BENEATH` **con flag opt-in, nunca por defecto** (rompe
   rutas absolutas/`/proc` por diseño, GAP §3) — solo si aparece requisito.
6. Landlock/seccomp/cgroup: sin consumidor hoy; `cgroup_fd` ni existe fuera
   del slab especulativo. NO-GOAL hasta tener amenaza que lo exija.
- **Gate D:** tests de regresión de (1)(2)(3) verdes + `cargo test` completo;
  (4) gate = POST forjado rechazado en fixture loopback.

### Fase E — swarm/enjambre: ❌ NO-GOAL (correcto)
`subagent` depth-1 aislado ya existe (`src/tools.rs:976-979`, env en
`src/main.rs:661-666`). Enjambre ≠ subagente. Coste de hacerlo: alto, sin
usuario que lo pida. Cero código.

### Fase F — cross-build: ⚠️ PARCIAL
x86_64 musl verificado; aarch64 con scripts zig en `scripts/` sin verificar
(`README.md:309`). **Gate:** binario aarch64 que pase `cargo test` en
destino o qemu. Coste: bajo-medio, no bloquea releases x86_64.

---

## 7. Recomendación priorizada (paso a paso ejecutable)

1. **Commitear el corte actual** (`Cargo.toml:20` `"z"`, `scrub_env`,
   `no_new_privs`, `slab.rs`, `wal.rs`, `migrate`, GAP) tras los 4 gates de
   `AGENTS.md` (`fmt`, `clippy -D warnings` ×2 perfiles, `test` ×2, build
   musl ≤2 MiB). Corregir en el mismo commit: `README.md:14,320`,
   `AGENTS.md:28,45`, y las citas §5 de GAP. Sin esto, el gate de tamaño es
   teatro en checkout limpio (H-2).
2. **Perfil `s` vs `z`** (30 min): mismo benchmark loopback-SSE con ambas,
   anotar en GAP §6. Si `z` pierde >10 %, decisión explícita: presupuesto
   manda y se queda `z` con el coste escrito.
3. **H-1 Plan×extensión** + test (rojo primero con tool MCP mutante en Plan).
4. **H-6 fixes de slab** (`validate`/doble-free + 2 tests) y poda de campos
   especulativos; mover test `secret_env` de `slab.rs` a `tools::tests`
   engrosado a spawn real (H-3).
5. **H-5 `write_file` seguro** reusando tmp+rename de `edit_file` (+cap).
6. **H-8 cap `PENDING_INPUT`** + corrección `README.md:231`.
7. **H-4 firma WhatsApp** (o guard de bind loopback con error claro).
8. **Fase B camino a cutover, en orden:** reducciones WAL (test dual-replay)
   → streaming migrate → lock en writer → kinds reales/`session_id` →
   soak 10 turnos con clave del usuario → **recién entonces** cutover con
   rollback = JSONL intacto.
9. Recién con B cortado: evaluar migrar campos de `Session` a `SessionSlot`
   por dentro del WAL (nunca antes, nunca sin §8).

---

## 8. Qué NO hacer

- ❌ **No epoll, no `IoSlot`, no `TlsPool`, no demonio 1024 sesiones.** Sin
  requisito multi-sesión escrito, es reescritura de `transport.rs` (900
  líneas probadas) para ganar nada medible. (§3.3, Fase C cerrada.)
- ❌ **No cutover WAL sin dual-replay + soak con credencial.** El `migrate`
  aditivo ya rescatable es el seguro; saltar el gate B es apostar sesiones.
- ❌ **No añadir dependencias** (tokio/reqwest/clap/regex/log…): violan
  `AGENTS.md:22-24` y el presupuesto de 2 MiB. Todo lo pendiente cabe en
  `libc`+`std`.
- ❌ **No `openat2`/confinar a workdir por defecto**: rompe el contrato vivo
  (rutas absolutas, `/proc/self/status` en tests). Solo flag opt-in en Fase D.
- ❌ **No landlock/seccomp/cgroup/memfd/SCM_RIGHTS** sin amenaza concreta:
  hoy no hay consumidor ni en `tools` ni en `transport`; sería superficie sin
  gate.
- ❌ **No `#[deny(unsafe_code)]` a nivel crate-root**: rompería `transport`
  (18 `unsafe`, tous con `// SAFETY:`), `tui` (24) y los 174 tests. Acotado a
  `slab.rs` (y futuros módulos puros) es correcto.
- ❌ **No dogma `#![no_std]` en `core`**: `core` usa `std` deliberadamente
  (`PathBuf/Box/Vec`, `src/core.rs:98-145`); el POD de Fase A ya es
  `core`-compatible sin reescribir el crate.
- ❌ **No «arreglar» `scrub_env` con blocklist infinita ni permitir
  `allow-all` en bots**: la heurística por substring + default-deny es el
  trade correcto; el fix es el test de spawn y, si acaso, allowlist por
  prefijos documentada. Y sin `*_ALLOWED_USERS` el bot **no arranca**:
  mantenerlo así.
- ❌ **No tocar el perfil release a la ligera ni subir `opt-level` a `3`**:
  el presupuesto < 2 MiB es gate de commit; cualquier cambio de perfil exige
  medición `s/z/3` como la del paso 2.
- ❌ **No features de producto disfrazadas de migración** (TUI nueva, swarm,
  cross-build mips/ppc): GAP §3 las declara NO-GOAL/Fase E-F; cero código
  hasta que haya usuario.

---

## 9. Apéndice — evidencia de verificación (esta sesión)

- `cargo test` → 174 passed, 0 failed. `--list`: 174 con tls, 50 sin-tls.
  `cargo fmt --check` → limpio (exit 0).
- `file` sobre el binario: ELF x86-64 static-pie, stripped, 2.016.176 B.
- `git status`: solo el corte descrito en el encabezado (`Cargo.toml`,
  `main.rs`, `mcp.rs`, `tools.rs` modificados; `GAP.md`, `slab.rs`, `wal.rs`
  nuevos; `calculadora/` ajeno, intacto). Este análisis no ha modificado
  ningún fuente.
- Greps de ausencia (0 hits fuera de `slab.rs`): `openat2`, `landlock`,
  `seccomp`, `memfd` (uso), `pidfd` (uso), `SCM_RIGHTS`, `epoll`, `IoSlot`,
  `TlsPool` — confirman Fases C/D/E/F sin empezar y §8.
- Conteo `// ponytail:`: 22 en `src/` (§3.7). Tests por módulo: §3.6.
- Cada cita del cuadro §2 y de la tabla §5 fue leída en su línea actual;
  las marcadas ❌ son líneas cuyo contenido hoy es otro (transcripción en §5).
