# Clarkode

Harness de agentes mínimo para DeepSeek V4, escrito en Rust. Un hilo, una forma
de wire, sin runtime async, sin dependencias fuera de TLS.

## Instalación

```sh
curl -fsSL https://raw.githubusercontent.com/SrDicov/clarkode/master/install.sh | sh
```

Instala el binario musl estático en `~/.local/bin` (x86_64 o aarch64).
Solo Linux: macOS y Windows no están soportados.
`CLARKODE_INSTALL_DIR` cambia el destino; `./install.sh --binary <ruta>` instala
un binario local. Sin red, compila desde el código:

## Build

```sh
cargo build --release                        # con red (feature tls, por defecto)
cargo build --release --no-default-features   # local-only: tools por stdin/stdout
cargo build --release --target x86_64-unknown-linux-musl   # binario estático
```

Perfil release: `opt-level="s"`, `lto="fat"`, `codegen-units=1`,
`panic="abort"`, `strip="symbols"`.

## Uso

```sh
export DEEPSEEK_API_KEY=...
clarkode ask "explica este repositorio"      # un turno con tools
clarkode tui                                # TUI de pantalla completa (una hebra, ANSI)
clarkode                                    # TUI en un terminal; con pipe, un turno
clarkode doctor                             # valida clave, modelo, URL y conectividad
clarkode models                             # GET /v1/models del endpoint configurado
clarkode local                              # sin red: JSONL {"tool":..,"args":..}
clarkode ask --model pro --effort high --image foto.png "mira esto"
clarkode ask --profile subq --yolo "corre tests"   # perfil de config.json, sin confirmar tools
clarkode tui --session trabajo --system-file persona.md
```

Variables de entorno:

| Variable | Efecto |
|---|---|
| `DEEPSEEK_API_KEY` | Obligatoria para red. |
| `DEEPSEEK_BASE_URL` | Default `https://api.deepseek.com`. Solo `https://`. |
| `DEEPSEEK_MODEL` | Default `deepseek-flash`. |
| `CLARKODE_SESSION` | Directorio de sesión; precedencia sobre `--session`. |
| `CLARKODE_CONFIG` | Ruta de `config.json` (sola, sin fusión). |
| `CLARKODE_PROFILE` | Perfil activo si no hay `--profile`. |

Cualquier endpoint OpenAI-compatible sirve, con `http://` o `https://`:
`ask`, `tui`, `doctor` y `models` aceptan `--base-url <url>` y `--model <nombre>`;
`DEEPSEEK_BASE_URL`/`DEEPSEEK_MODEL` hacen lo mismo desde el entorno. La
validación estricta de modelos (nombres retirados, visión) y la tabla de precios
solo aplican a `https://api.deepseek.com`.

Ejemplo con un proveedor local de la red (clave en `DEEPSEEK_API_KEY`):

```sh
export DEEPSEEK_API_KEY=...
clarkode models --base-url http://127.0.0.1:8090/v1
clarkode ask --base-url http://127.0.0.1:8090/v1 --model mi-modelo --effort max "hola"
```

`--session <nombre>` usa `.clarkode/sessions/<nombre>/` (nombre `[A-Za-z0-9._-]`).
Una sesión admite un solo escritor (`flock` sobre `.lock`).

Configuración (`config.json`): se leen `~/.config/clarkode/config.json` y
`.clarkode/config.json` (el de proyecto manda campo a campo); con
`CLARKODE_CONFIG` se lee solo ese fichero. Sin clave en disco: cada perfil
nombra la variable (`api_key_env`, default `DEEPSEEK_API_KEY`).

```json
{
  "profile": "subq",
  "profiles": {
    "subq": {
      "base_url": "http://127.0.0.1:8090/v1",
      "api_key_env": "DEEPSEEK_API_KEY",
      "default_model": "mi-modelo",
      "supports_reasoning_effort": false
    }
  },
  "permissions": {
    "allow": ["read_file", "list_dir", "grep", "skill"],
    "ask": ["bash", "write_file", "edit_file", "subagent"],
    "deny": ["bash:rm *"]
  },
  "hooks": {"pre_tool": ["cat >/dev/null; exit 0"]},
  "plugins": [{"command": "./mi-plugin.sh", "args": []}]
}
```

`--profile <nombre>` fuerza un perfil en `ask`/`tui`/`doctor`/`models`/`bot`;
precedencia de URL/modelo: flag explícita > perfil > `DEEPSEEK_BASE_URL`/
`DEEPSEEK_MODEL` > defaults. `supports_reasoning_effort: false` omite el campo
`reasoning_effort` (hay proveedores que rechazan `"none"`).

Skills: se descubren `SKILL.md` en `.clarkode/skills/`, `.agents/skills/`,
`.claude/skills/` y `~/.config/clarkode/skills/` al abrir sesión. El índice
(nombre + descripción del frontmatter, 1 línea/skill) va al system prompt
fijado; la tool `skill` carga el cuerpo completo bajo demanda. Sin skills no
cambia nada. Cap: 32 skills en el índice, 256 KiB de cuerpo
(`// ponytail:` en `src/tools.rs`).

Plugins ejecutables: cada entrada de `plugins` se ejecuta una vez con
`--describe` al abrir sesión y debe imprimir
`{"tools":[{"name":"...","description":"...","parameters":{...}}]}`. Sus
tools se añaden a `tools_json` en orden de descubrimiento (sin plugins, los
bytes canónicos son los de siempre) y se invocan por stdin con
`{"tool":"...","arguments":{...}}`; stdout es el resultado. Un plugin roto
se cuenta como omitido (`/permissions` lo muestra), nunca es fatal. Nombres
que colisionan con built-ins se descartan. Cap: 16 tools/plugin, 120 s por
llamada. Sin `dlopen` ni runtime embebido: proceso hijo como `subagent`.

MCP stdio: servidores declarados en `mcpServers` **solo** en la config
global (`~/.config/clarkode/config.json`); el fichero de proyecto no puede
registrar servidores (se ignora siempre). Al abrir sesión se lanzan como
procesos hijo persistentes y se fijan sus tools en `tools_json` (orden:
built-ins, MCP, plugins). `/mcp list` muestra estado y tools; `/mcp reload`
reconecta y reconstruye `tools_json` (invalida la caché del servidor en el
próximo turno). Un servidor roto cuenta como omitido, nunca fatal.
`CLARKODE_CONFIG` cuenta como config del usuario si está definido.

```json
{
  "mcpServers": {
    "demo": {"command": "./mi-servidor-mcp", "args": [], "env": {"K": "V"}}
  }
}
```

Seguridad de ejecutables: `hooks`, `plugins` y `mcpServers` solo se leen
de la config global (`~/.config/clarkode/config.json`, o `CLARKODE_CONFIG`).
Los declarados en `.clarkode/config.json` de un proyecto se ignoran siempre
— clonar un repo no debe ejecutar su código al hacer `cd` — y `/permissions`
cuenta cuántos fueron ignorados.

Hooks `pre_tool`: cada comando de `hooks.pre_tool` recibe
`{"event":"pre_tool","tool":"...","arguments":{...}}` por stdin antes de
permisos. `exit 0` permite, `exit 2` bloquea (su salida va al modelo como
razón), cualquier otro exit se ignora. En `/plan` el bloqueo duro manda
antes que el hook.

Permisos por tool (`allow`/`ask`/`deny`, globs `tool:sujeto*`): en la TUI,
`ask` confirma inline `[y/n/a]` (`a` = siempre en esta sesión); en CLI y bots
`ask` es fail-closed salvo `--yolo`. `--yolo` salta `ask`, nunca `deny`: una
regla `deny` explícita del usuario gana siempre. Sin config, lectura
(`read_file`, `list_dir`, `grep`) es allow y el resto ask. `/plan` sigue
bloqueando duro `bash`/`write_file`/`edit_file`/`subagent` aunque haya
`--yolo`.

El system prompt es el de Clarkode más `AGENTS.md` del directorio actual si
existe. `--system-file <ruta>` reemplaza esa lectura: nunca se cargan ambos.

## Comandos de la TUI

`/help`, `/model <flash|pro>`, `/effort <none|low|high|max>`, `/status`,
`/plan [on|off|toggle]`, `/session [list|<nombre>|new <nombre>|rm <nombre>]`,
`/rename [<viejo>] <nuevo>` (con un solo argumento renombra la sesión actual), `/models` (lista del endpoint con contexto, salida,
modalidades y flags; `*` marca el modelo actual), `/img <ruta>` (preview PNG en
half-blocks o tarjeta), `/init`, `/learn <texto>`, `/goal [texto|off]`,
`/permissions`, `/undo`, `/compact`, `/clear`, `/exit`.

Teclear `/` abre un popup filtrable de comandos: Tab completa, ↑/↓ eligen,
Esc limpia. El editor acepta paste multilínea (DEC 2004 con watchdog; un paste
grande entra como un token atómico `[pasted N lines]`), crece de 1 a 6 filas y
`Ctrl-J`/`Alt+Enter` insertan salto de línea. Con ratón (SGR 1000/1006): rueda
desplaza el transcript, clic pliega/despliega bloques de tool y `[copy]` copia
bloques de código por OSC 52; Shift+arrastrar conserva la selección nativa.

`/plan` es un modo de sesión de solo lectura: `bash`, `write_file`,
`edit_file` y `subagent` se rechazan en el dispatcher; `read_file`,
`list_dir` y `grep` siguen disponibles. No persiste: si el proceso muere,
el modo muere con él.

`/init` crea `.clarkode/config.json` y `AGENTS.md` si faltan (nunca
sobrescribe). `/learn <texto>` añade una viñeta a `AGENTS.md`. `/goal`
muestra el objetivo; `/goal <texto>` lo guarda en el config (aplica a
sesiones nuevas, sin tocar el prefijo `system` en caliente) y `/goal off`
lo borra. `/permissions` muestra perfil y reglas vigentes.

Teclas: Enter envía, Ctrl-C cancela el turno, PgUp/PgDn scroll, ↑/↓ historial,
Ctrl-U/W borra, Ctrl-D sale. Ctrl-Z está deshabilitado dentro de la TUI.

`/compact` reescribe `events.jsonl` atómicamente con los mensajes vivos.
`/undo` revierte el último turno y lo marca en el log.
`/clear` archiva el log (se conservan los 10 últimos) y abre sesión nueva.

## Bots (control desde chat)

```sh
clarkode bot              # canal por defecto: telegram
clarkode bot discord      # lista explícita (CLARKODE_CHANNELS=telegram,discord)
clarkode bot telegram --profile subq --yolo   # perfil/permisos como ask
```

Cada chat tiene su propio agente y su propia sesión persistente
(`.clarkode/sessions/bot-<chat>/`), así dos usuarios nunca se mezclan el
historial. Los errores de poll/send se registran pero no tumban el bot;
las respuestas largas se trocean según el límite de cada plataforma
(Telegram 4096, Discord 2000, WhatsApp 4096). Cada mensaje de un usuario
permitido se ejecuta como un turno del agente y la respuesta se envía de
vuelta al chat. Un mensaje que empieza por `/` se despacha
con el mismo parser que la TUI (`/help`, `/models`, `/plan`, `/session`,
`/status`, `/clear`, `/exit`, `/init`, `/learn`, `/goal`, `/permissions`...); `/exit` detiene el bot. Variables de Telegram:

| Variable | Efecto |
|---|---|
| `TELEGRAM_BOT_TOKEN` | Obligatoria (BotFather). |
| `TELEGRAM_ALLOWED_USERS` | Obligatoria: ids de usuario separados por coma, o `*`. Sin ella el bot no arranca. |
| `TELEGRAM_API_BASE` | Default `https://api.telegram.org` (tests o proxy). |
| `TELEGRAM_POLL_TIMEOUT_S` | Ventana de long polling, default 25. |

Variables de Discord:

| Variable | Efecto |
|---|---|
| `DISCORD_BOT_TOKEN` | Obligatoria (Developer Portal). |
| `DISCORD_ALLOWED_USERS` | Obligatoria: ids de usuario separados por coma, o `*`. |
| `DISCORD_API_BASE` | Default `https://discord.com` (REST). |
| `DISCORD_GATEWAY_URL` | Default `wss://gateway.discord.gg/?v=10&encoding=json`. |

Discord usa el gateway WebSocket oficial (implementado a mano sobre el
transporte, sin dependencias) para recibir y la REST para enviar con
`Authorization: Bot <token>`. `MESSAGE_CONTENT` es un intent privilegiado: hay
que activarlo en el Developer Portal o los mensajes de guild llegan vacíos.

Variables de WhatsApp Cloud:

| Variable | Efecto |
|---|---|
| `WHATSAPP_ACCESS_TOKEN` | Obligatoria (Meta). |
| `WHATSAPP_VERIFY_TOKEN` | Obligatoria: el secreto que configuras en el webhook de Meta. |
| `WHATSAPP_PHONE_ID` | Obligatoria: id del número emisor. |
| `WHATSAPP_ALLOWED_USERS` | Obligatoria: números separados por coma, o `*`. |
| `WHATSAPP_BIND` | Default `127.0.0.1:8080` para el webhook entrante. |
| `WHATSAPP_WEBHOOK_PATH` | Default `/webhook`. |
| `WHATSAPP_API_BASE` | Default `https://graph.facebook.com` (Graph API). |

WhatsApp Cloud recibe por webhook HTTP (servidor mínimo con `poll(2)`: GET de
verificación con `hub.challenge` y POST de mensajes) y responde por la Graph API
oficial. Meta exige HTTPS público: pon el `WHATSAPP_BIND` detrás de un proxy
inverso con TLS y registra esa URL en el panel de Meta.

**El allowlist es la frontera de seguridad**: un usuario permitido tiene el
mismo acceso que el dueño del proceso, `bash` incluido. El modelo y el endpoint
se configuran con las mismas variables que `ask` (`DEEPSEEK_*`).

`src/channels.rs` tiene un trait `Channel` (poll/send), un adaptador por
plataforma y un registro (`NAMES` + un `match` en `open()`). Añadir otra
plataforma es un módulo nuevo y una entrada en el registro; el bucle de
`main.rs` no cambia.

Cortes declarados: adjuntos (voz, imágenes) en cualquier plataforma: solo
texto. Los tres adaptadores existen (telegram, discord, whatsapp); un canal
nuevo es un módulo más una entrada en `NAMES`/`open()`.

## Arquitectura

- `src/core.rs` - `StoredMessage`, `AssistantWire`, `ToolCall`, `ToolOutput`, política de retry pura.
- `src/deepseek.rs` - wire OpenAI-compatible, SSE acotado, acumuladores, base64 streaming.
- `src/transport.rs` - HTTP/1.1 síncrono, chunked, TLS, `poll(2)` + self-pipe de SIGINT.
- `src/session.rs` - `events.jsonl` append-only, replay tolerante a torn write, result store FIFO.
- `src/tools.rs` - dispatch estático: `bash`, `read_file`, `list_dir`, `grep`, `write_file`, `edit_file`, `skill`, `subagent` (hijo `clarkode ask` aislado, profundidad 1) y tools de plugin.
- `src/channels.rs` - bots de chat: trait `Channel`, adaptador de Telegram (Bot API oficial) y registro de plataformas.
- `src/tui/` - TUI mínima sobre libc + ANSI (sin ratatui/crossterm):
  `mod.rs` (estado, comandos, bucle), `render.rs` (regiones, frame, footer,
  hit-testing de ratón), `input.rs` (teclas, paste, ratón SGR), `markdown.rs`
  (renderizador puro + lexer por perfiles), `media.rs` (PNG acotado y
  half-blocks), `theme.rs` (paleta única).

## Costuras de extensión

Cada módulo tiene un contrato; se extiende implementándolo, no añadiendo capas.

| Módulo | Contrato | Para extenderlo |
|---|---|---|
| `core` | Tipos puros y política sin I/O: `StoredMessage`, `AssistantWire`, `ToolCall`, `Usage`, `retry_decision`, `turn_boundary`. | Un tipo nuevo entra aquí si lo comparten agente, sesión y tests. Nunca abre sockets ni ficheros. |
| `deepseek` | Wire OpenAI-compatible: `request_len` + `write_request` (la misma fuente decide longitud y bytes), `SseReader`, `TurnAccumulator`, `Effort`. | Otro proveedor = módulo hermano que implemente esas tres piezas; `transport` y `session` no cambian. `validate_model` es el único punto que conoce modelos. |
| `transport` | Sockets y TLS: `TlsStream::connect`, `write_head`, `read_head`/`Body`, `wait_fd`, `install` (self-pipe de SIGINT), `cancelled`. | Un transporte nuevo (otra TLS, otro framing) implementa `Read + Write` y reusa `wait_fd`; la cancelación es global al proceso. |
| `config` | `config.json`: perfiles de proveedor + permisos `allow/ask/deny` por glob; `/init`, `/learn`, `/goal`. | Perfil nuevo = entrada en `profiles`; permiso nuevo = regla `tool:sujeto*` en `permissions`. |
| `tools` | `dispatch(&mut Session, name, args) -> ToolRun` y `TOOLS_JSON`. | Tool nueva = una rama en `dispatch`, una entrada en `TOOLS_JSON` y su mención en el system prompt (un test lo vigila). |
| `session` | Log append-only con replay: `append`, `compact(keep_seq)`, `undo_last_turn`, `clear`, `store_reader`, `preview`. Un escritor por directorio (`.lock`). | Cualquier estado persistente nuevo va al log o a un fichero del directorio de sesión, nunca a variable global. |
| `tui` | Frontend ANSI: `AgentEvent` (agente → UI) y el trait `CommandHost` (comandos → host). | Un frontend nuevo implementa `CommandHost` y consume `AgentEvent`; los comandos se testean sin terminal. |

## Límites conocidos

- Plataforma: solo Linux (musl x86_64/aarch64). macOS y Windows no están
  soportados: el sandbox usa Landlock/seccomp y el aislamiento de hijos se apoya
  en `/proc` y `poll(2)` propios de Linux.

- 1 MiB por línea/evento SSE, 4 MiB por buffer de turno, 16 MiB de historia en RAM.
- Resultados de tool de hasta 16 KiB inline; el resto a `results/<id>.txt` con
  preview cabeza+cola y presupuesto FIFO de 64 MiB.
- La forma de wire es solo OpenAI-compatible chat completions.
- El scroll durante streaming sí funciona (stdin se multiplexa en el mismo
  `poll(2)`), pero solo PgUp/PgDn/rueda/Ctrl-O se aplican en vivo; el resto de
  teclas se encola hasta el final del turno.
- `/session` en la TUI lista y cambia sesiones bajo el mismo `.lock`; no hay
  preview ni borrado desde la TUI.
- Ancho real de glifos en el transcript y el composer; el preview del stream en
  crudo aún cuenta caracteres, así que un emoji ancho puede descuadrar mientras
  llega y se corrige al cerrarse el bloque.
- Kitty keyboard: CSI-u se parsea siempre, pero el modo solo se activa en kitty,
  WezTerm y Ghostty (allowlist); `foot` se queda con Ctrl-J/Alt+Enter.
- Las imágenes se reenvían en base64 en cada request; `events.jsonl` guarda solo ruta y tamaño.
- `reasoning_content` se conserva en el sub-turno de tools y se suelta al
  siguiente turno de usuario: ahorra RAM, pero puede costar cache hit.
- El precio estimado usa la tabla oficial de `deepseek.rs` (USD por 1M tokens,
  cache hit/miss/output, por modelo) con tarifa peak/off-peak según la hora UTC
  (01-04 y 06-10, lunes a viernes). Los festivos chinos no se modelan: en esos
  días se estima precio peak, es decir, se sobreestima.
- La velocidad (t/s) se mide desde el primer delta hasta el final del stream;
  las peticiones que solo emiten tool calls (sin texto) no reportan velocidad.
- Uso y coste acumulados se persisten como líneas `usage` en `events.jsonl`,
  así que sobreviven a reinicios y a `/session`.

## Cortes declarados (histórico v1.0.0)

La versión actual del producto es la de `Cargo.toml` (2.0.1). Esta tabla viene
de v1.0.0 y algunas filas ya están cerradas: MCP stdio existe (ver arriba) y
aarch64 arranca bajo `qemu-aarch64` (no probado en hardware ARM real).

| Corte | Razón | Coste de cerrarlo |
|---|---|---|
| aarch64 en hardware real | Solo verificado bajo qemu; no hay máquina ARM. | Probar el binario musl en un dispositivo ARM. |
| Cancelación con fixture determinista | Verificada en pty (turno cancelado, TUI usable, historial válido), no con servidor de fixtures. | Un fixture más con el caso cancelado. |
| Medición en VPS de 128 MB | Requiere acceso al VPS. | Copiar el binario y `/usr/bin/time -v`. |
| Smoke live en CI | Requiere `DEEPSEEK_API_KEY`; no se commitea una clave. | Variable de entorno en CI. |
| Segundo wire/proveedor real | Se probó la costura (HTTP + SSE genérico + sesión componen para un payload ajeno a DeepSeek), pero `exchange()` aún llama a `deepseek` directamente y no hay usuario que lo pida. | Extraer un trait `Wire` de `exchange()` (~80 líneas) + módulo del proveedor. |
| Dialecto Anthropic `/v1/messages` | Es otro wire completo (bloques, tool_result, eventos); el proveedor de ejemplo también habla OpenAI chat-completions, que es lo que usamos. | Módulo hermano de `deepseek` implementando el mismo contrato. |
| `prompt_cache_key`/retention por proveedor | DeepSeek cachea automáticamente por prefijo; mandar campos extra a ciegas podría romper el otro proveedor. | Enviarlo solo cuando el endpoint lo anuncie, con un test por proveedor. |

## Métricas medidas (x86_64-unknown-linux-musl, release)

Cifras vivas: `BENCH.md`, regenerado por `scripts/bench.sh`. Límite de release:
2 MiB de binario.

- Binario estático stripped: **~1,95 MiB** (2.044.848 B al escribir esto).
- Cold start `--version`: **1 ms** mediana y P99 (100 corridas).
- VmHWM: **1.624 KiB** en el bench; **1.988 KiB** en un turno live con TLS,
  streaming y tool calling.
