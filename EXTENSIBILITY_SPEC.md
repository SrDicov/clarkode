# Clarkode — Extensibilidad (Paso 0: auditoría desde código)

Fuentes auditadas en `/mnt/disk-c/Proyectos/{deepseek-harness,fx,hermes-agent,FreeHand}`.
Toda cita es `archivo:línea` sobre el código clonado, no README.

## 1. Skills (`SKILL.md`)

| Repo | Evidencia | Mecanismo |
|---|---|---|
| hermes-agent | `skills/AGENTS.md:16-22` frontmatter; `agent/prompt_builder.py:25,156-157,1130,1167-1174,1226` | Índice en system prompt (nombre+descripción ≤60 chars, `SKILL_PROMPT_DESC_LIMIT`), cuerpo completo solo bajo demanda (`skill_view`), sin paginación (`skills/AGENTS.md:60`: "must read a skill fully"). Filtros por plataforma/entorno/apps en el frontmatter. |
| deepseek-harness | `packages/skill/skill/src/index.ts:49,65-66,85-93,717-721,746,773-777` | Skill = objeto con `name`+`description` obligatorios (error tipado si falta/vacía), metadata opaca de frontmatter, `resourceBase`. Descubrimiento por proveedores. |

Costo Clarkode: índice (name+desc, 1 línea/skill) va al `system` fijado al
abrir sesión (prefijo de caché estable); cuerpo completo vía tool `skill`
nueva que lee el fichero. Sin índice en prompt = el modelo no sabe que existe.

## 2. Hooks

| Repo | Evidencia | Mecanismo |
|---|---|---|
| deepseek-harness | `packages/experimental/hook-protocol/src/codec.ts:3-4,10,55,65-67`; `merge.ts:17-21`; `events.ts:99` | Proceso hijo POSIX: `exit 0` pasa, `exit 2` bloquea con `stderr` como razón al modelo, otro exit = error no bloqueante. Fusión: el más restrictivo gana (`deny>ask>allow`). Solo se honra `decision` reconocida para el evento. |
| fx | `src/core/hooks/definitions.zig:5-58,121-173` (`PreToolUse`/`block`/`allow`) | Handler in-process tipado que puede mantener, reescribir args o bloquear. Potente pero exige runtime Zig embebido: no portable a Clarkode sin VM. |
| hermes-agent | `plugins/security-guidance/__init__.py:104,132`; `agent/agent_runtime_helpers.py:1975-1976` (`_dispatch_pre_tool_call_hooks` → `block_message, modified_args`) | `ctx.register_hook("pre_tool_call", fn)` en Python; devuelve bloqueo o args modificados. |

Costo Clarkode: hook = comando shell de config, JSON por stdin, decisión por
exit code. Cero código de plugin en el binario. Única fase: `pre_tool` antes
de dispatch (después de permisos/`plan`). `post_tool` queda fuera hasta que
haya usuario que lo pida (YAGNI).

## 3. Plugins ejecutables

| Repo | Evidencia | Mecanismo |
|---|---|---|
| hermes-agent | `plugins/AGENTS.md:1-14` ("Plugins never touch core", superficie `ctxregister_hook`); `plugins/memory/__init__.py:488` | Plugins Python importados in-process con ABCs por tipo. |
| deepseek-harness | `packages/extensions/cordis-host-runner/src/api-catalog.ts` | Host JS con catálogo de API. |

Costo Clarkode: plugin = ejecutable que responde `--describe` con JSON
`{name, tools:[{name,description,parameters}]}` y recibe
`{"tool":..,"arguments":..}` por stdin, devuelve texto por stdout. Mismo
patrón que `subagent` (`src/tools.rs:530` spawn + `wait_with_timeout` en
`src/tools.rs:111`): reutilizar, no inventar runtime. Sin `dlopen`, sin JS.

## 4. MCP stdio

| Repo | Evidencia | Mecanismo |
|---|---|---|
| FreeHand | `src/freehand/mcp.py:42` (`PROTOCOL="2025-06-18"`), `:57` config `mcp_servers{command,args,env}`, `:70` `class Stdio` (1 JSON/línea), `:217` `initialize`, `:256` `tools/list` paginado | Cliente mínimo stdlib: servidor por llamada o daemon, `url` = streamable HTTP. Sin schemas en contexto hasta pedirlos. |
| fx | `src/acp/mcp_servers.zig:1-120` (`parse` de `mcpServers`, `host` con prepare/reload) | Host MCP completo con recarga y notas `/mcp list`. |
| hermes-agent | `tools/mcp/manager.py:223,545,561` (lazy connect, `register_mcp_servers`, reconciliación con config) | Manager con registro de tools, políticas por servidor (`tools/mcp/policy.py:137`), eventos opt-in. |

Costo Clarkode: el wire guarda `tools_json` canónico que nunca se
re-serializa (`src/deepseek.rs:702-733` `request_len`/`write_request` deben
coincidir; test `request_len_matches_written_bytes`). Tools externas =
fijar el array al abrir sesión (orden determinista por nombre de servidor),
recarga solo explícita con aviso de invalidación de caché. MCP remoto
HTTP/SSE fuera: puente `mcp-remote` del propio MCP hace de cliente.

## 5. Config y permisos (ya en Clarkode, Fase 1)

`src/config.rs:154-165` (`Config{profile,profiles,permissions,goal}`),
`:191-218` fusión global+proyecto. Patron comparado: FreeHand
`mcp_servers` en `~/.freehand/config.json` (`mcp.py:14-19`, repo no puede
añadir servidores) — misma regla: el proyecto puede declarar hooks/skills
locales, pero los servidores MCP solo desde config del usuario/global.
Clarkode ya cumple eso para perfiles; Fase 2/3 lo extiende a `mcpServers`
solo-global.

## Plan por fases (gates: fmt, clippy, test ×2 perfiles, musl medido, PTY, live SubQ)

- **Fase 2** (esta): Skills (índice en system + tool `skill`), Hooks
  `pre_tool` POSIX desde `config.json`, Plugins `--describe`+stdio con tools
  prefijadas a la sesión. Sin dependencias nuevas.
- **Fase 3**: MCP stdio (`initialize`→`tools/list`→`tools/call`, 1 JSON/línea,
  timeout y caps como `bash`), `/mcp list|reload`, auditoría adversarial,
  tag `v2.0.0` solo al cerrar.
