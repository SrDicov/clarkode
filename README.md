# Clarkode

Harness de agentes mínimo para DeepSeek V4. Un hilo, una forma de wire, sin runtime async.

## Build y uso

```sh
cargo build --release                       # con red (feature tls, por defecto)
cargo build --release --no-default-features # local-only: tools por stdin/stdout

export DEEPSEEK_API_KEY=...
clarkode ask "explica este repositorio"      # un turno con tools
clarkode tui                                # TUI de pantalla completa (una hebra, ANSI)
clarkode                                    # REPL
clarkode doctor                             # valida clave, modelo, URL y handshake TLS
clarkode local                              # sin red: JSONL {"tool":..,"args":..}
clarkode ask --model pro --effort high --image foto.png "mira esto"
clarkode tui --session trabajo --system-file persona.md
```

`DEEPSEEK_BASE_URL` (default `https://api.deepseek.com`), `DEEPSEEK_MODEL`,
`CLARKODE_SESSION` (default `.clarkode`) son las variables de entorno.
`--session <nombre>` usa `.clarkode/sessions/<nombre>/`; `CLARKODE_SESSION` tiene precedencia.

El system prompt es el de Clarkode más `AGENTS.md` del directorio actual si existe.
`--system-file <ruta>` reemplaza esa lectura: nunca se cargan ambos.

## Comandos de la TUI

`/help`, `/model <flash|pro>`, `/effort <none|low|high|max>`, `/status`,
`/undo`, `/compact`, `/clear`, `/exit`. Teclas: Enter envía, Ctrl-C cancela el
turno, PgUp/PgDn scroll, ↑/↓ historial, Ctrl-U/W borra, Ctrl-D sale.

## Arquitectura

- `src/core.rs` - `StoredMessage`, `AssistantWire`, `ToolCall`, `ToolOutput`, política de retry pura.
- `src/deepseek.rs` - wire OpenAI-compatible, SSE acotado, acumuladores, base64 streaming.
- `src/transport.rs` - HTTP/1.1 síncrono, chunked, TLS, `poll(2)` + self-pipe de SIGINT.
- `src/session.rs` - `events.jsonl` append-only, replay tolerante a torn write, result store FIFO.
- `src/tools.rs` - dispatch estático: `bash`, `read_file`, `write_file`, `edit_file`.
- `src/tui.rs` - TUI mínima sobre libc + ANSI (sin ratatui/crossterm): pantalla
  alternativa, modo raw, viewport con scroll, editor de línea e historial.

## Límites

- 1 MiB por línea/evento SSE, 4 MiB por buffer de turno, 16 MiB de historia en RAM.
- Resultados de tool de hasta 16 KiB inline; el resto a `results/<id>.txt` con preview cabeza+cola.
- La forma de wire es solo OpenAI-compatible chat completions.
