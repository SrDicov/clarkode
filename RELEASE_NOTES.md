# Release notes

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
