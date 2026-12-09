# Release notes

## v1.0.2

Segunda pasada de auditoría adversarial: solo calidad y seguridad, sin features nuevas ni dependencias.

- `bash`: `RLIMIT_FSIZE` de 64 MiB en `pre_exec` (una bomba de disco no llena el VPS) y `killpg` final para nietos en segundo plano.
- `read_file`: siempre acotado con `Read::take`; ya no confía en `metadata().len()` (funciona con `/proc`, ficheros que crecen) y rechaza `/dev/zero`, FIFOs y directorios.
- `edit_file`: conserva permisos (`+x`) y usa un temporal único por PID.
- SSE: descarta BOM UTF-8 inicial.
- `local`: tope de 1 MiB por línea con resync a la siguiente.
- Fuzz determinista (PRNG fijo, 5.000 iteraciones): SSE, teclas, HTTP head/chunked, líneas del log y wrapping de la TUI.
- HTTP: extensión de chunk, EOF a mitad de chunk, overflow de tamaño, `Retry-After` capado a 60 s.
- Tests nuevos: socketpair real para `POLLHUP` y `WouldBlock`→`POLLOUT`, hook de pánico sobre pty real, frontera de turno, imagen de 0 B y 6 KiB+1, `/undo` hasta vaciar, recuperación tras el techo de 16 MiB, JSONL hostil en modo local.
- Verificado en el VPS (Alpine, 93 MiB visibles): turno live con tool, Max RSS 1.636 KiB, 0 fallos de página mayores.

Cortes que siguen: aarch64 no verificado (target no instalado), MCP echo fuera, TUI interactiva por SSH pendiente. Ver README.

## v1.0.1

Patch sobre `v1.0.0` (tag recreado antes de publicarse para que `--version` diga 1.0.1) (que queda intacto). Sin features de producto ni dependencias nuevas.

- Test determinista de retry HTTP: fixture TCP que responde `429` + `Retry-After` y luego `200` SSE; verifica dos conexiones y que el turno termina bien.
- `/compact`: el test de reescritura atómica ahora también verifica el replay exacto tras la compactación.
- `README`: sección "Fuera de v1.0.0" con los cortes declarados y su coste.
- `// ponytail:` de `session.rs` con ruta de upgrade concreta.
- Smoke live ejecutado contra `api.deepseek.com` con retry real por timeout de conexión: `doctor`, `ask`, tool `bash` y `effort=high`. VmHWM del turno live: 1.516 KiB.
- Multimodal verificado live: PNG 512×512 bicolor respondido correctamente ("mitad izquierda roja y mitad derecha azul") con streaming base64.

## v1.0.0

Primera release estable. `x86_64-unknown-linux-musl`, binario estático.

Incluye: `ask` con tools, TUI de una hebra con 8 comandos de sesión, REPL, modo local-only, `doctor`, sesiones con lock de escritor único, `/compact` con reescritura atómica del log, `/undo`, `/clear`, `--session`, `--system-file` y `AGENTS.md`.

Cortes declarados (ver README, "Fuera de v1.0.0"): aarch64 no verificado, multimodal sin prueba live, MCP echo fuera, cancelación sin fixture determinista (probada en pty), medición en VPS pendiente y smoke live no ejecutado en CI.

Métricas medidas en x86_64 musl release: binario 1.696.592 B (1,618 MiB), cold start 1 ms, VmHWM ~1,1-1,2 MB en idle y 1,5-2,0 MB en turnos con TLS + tools.

Verificación: 59 tests default, 21 local-only, clippy limpio en ambos feature sets y pty 8/8.
