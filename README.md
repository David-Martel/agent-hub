# Agent Bus

Rust-native coordination bus for Codex, Claude, Gemini, and local sub-agents.
Redis for live transport, PostgreSQL for durable history and presence-event
persistence. Deprecated Python runtime code has been removed.

Remote clients use the configured ordered hub list, per-candidate credential
sources and explicit authority roles. See
[candidate authentication and rollout](docs/per-candidate-hub-auth-20261004.md).
Public Cloudflare health success does not prove MCP or fleet synchronization
support; keep the cloud tier out of fleet configuration until its separate
route, credential and replication gates pass. The hub-side sync task is off by
default; see [cloud sync](docs/cloud-sync.md).

Test selector review: [review register](docs/test-review-register.json).
Windows configuration identity is defined by
[profile anchoring](crates/agent-bus-core/src/settings.rs). The selected profile
prefix uses native absolute spelling before expanding credential-file references
that start with a tilde. Forward and backward slashes in the same configuration
path therefore preserve the native candidate scope. Configured suffixes, hub
identity, URLs and credential-source distinctions retain their existing meaning;
Unix path spelling stays unchanged.

During a rolling client update, inspect `outbox status` before changing scopes.
Retained work must settle through its original matching configuration; preserve
its request IDs and journal header. MCP keeps its startup settings, so its owner
must reconnect after accepted client updates and verify that CLI and MCP select
the same scope. See [durable outbox recovery](docs/durable-outbox.md).

## Crate Map

The workspace contains exactly four crates. `rust-cli` has been removed.

| Crate | Package name | Binary | Role |
|-------|-------------|--------|------|
| `crates/agent-bus-core` | `agent-bus-core` | — | Shared library: storage adapters, models, ops, token, validation, output, bootstrap, `McpToolDispatch` |
| `crates/agent-bus-cli` | `agent-bus` | `agent-bus` | CLI + inline MCP/HTTP serve; owns cli.rs, commands.rs, lib.rs, server_mode.rs, monitor.rs, mcp_discovery.rs |
| `crates/agent-bus-http` | `agent-bus-http` | `agent-bus-http` | Long-running HTTP/SSE service + `/mcp` MCP-HTTP endpoint |
| `crates/agent-bus-mcp` | `agent-bus-mcp` | `agent-bus-mcp` | MCP stdio-only server; lightest dependency footprint |

**How to find the right crate for a contribution:**
- Adding or modifying a CLI subcommand → `crates/agent-bus-cli/src/commands.rs` + `cli.rs`.
- Adding or modifying a shared data type, storage op, or validation rule → `crates/agent-bus-core/src/`.
- Adding or modifying an HTTP route → `crates/agent-bus-http/src/http.rs`.
- Adding or modifying an MCP tool definition or dispatch → `crates/agent-bus-core/src/mcp_dispatch.rs` (shared) and/or `crates/agent-bus-mcp/src/mcp.rs` (rmcp adapter).
- Integration tests (HTTP, channel, CLI) → `crates/agent-bus-cli/tests/`.

**Note on agent-bus-cli:** The CLI crate is still "fat" — its `lib.rs`
declares private shim modules (`channels`, `redis_bus`, etc.) that re-export
from `agent-bus-core`. Canonical implementations live in `agent-bus-core`.
A follow-on cleanup pass will remove these shims.

## Build Commands (workspace root)

```bash
# Unit tests — no external services needed
cargo test --workspace --lib --bins

# All binaries, release profile
cargo build --workspace --release --bins

# Clippy (enforced by pre-push hook)
cargo clippy --workspace --all-targets -- -D warnings

# Format check
cargo fmt --all --check

# Integration tests (requires Redis :6380 + PostgreSQL :5300)
cargo test --workspace --test '*'
```

See [docs/current-status-2026-06-13.md](./docs/current-status-2026-06-13.md)
for the full code-grounded status snapshot, resolved blockers, and remaining
work.
For the Headscale/Tailscale multi-machine backend direction, see
[docs/multi-host-backend-plan-2026-06-26.md](./docs/multi-host-backend-plan-2026-06-26.md).

Current protocol metadata:
- Bus protocol: `agent-bus` message contract v1.0
- Message identity: UUID `id` + UTC `timestamp_utc`
- Default Redis endpoint: `redis://127.0.0.1:6380/0`
- Default PostgreSQL endpoint: `postgresql://postgres@127.0.0.1:5300/redis_backend`
- Redis install fallback: [redis-windows/redis-windows](https://github.com/redis-windows/redis-windows)

## Commands

```powershell
agent-bus health --encoding compact
agent-bus send --from-agent codex --to-agent claude --topic status --body "message"
agent-bus knock --from-agent codex --to-agent claude --body "check thread wezterm-joint-plan-20260324"
agent-bus claim src/redis_bus.rs --agent claude --mode shared_namespaced --namespace claude-target --lease-ttl-seconds 900
agent-bus renew-claim src/redis_bus.rs --agent claude --lease-ttl-seconds 900
agent-bus release-claim src/redis_bus.rs --agent claude
agent-bus read --agent codex --since-minutes 120
agent-bus service --action status
agent-bus service --action pause --reason "deploy maintenance"
agent-bus service --action restart --reason "rotate agent-bus-http"
agent-bus service --action backup
agent-bus backup --output backups/agent-bus/manual.ndjson --since-minutes 1440
agent-bus validate-backup --input backups/agent-bus/manual.ndjson
agent-bus spool-send --from-agent codex --to-agent claude --topic status --body "queued while offline"
agent-bus spool-replay --spool agent-bus-spool.ndjson
pwsh -NoLogo -NoProfile -File build.ps1 -Release
pwsh -NoLogo -NoProfile -File scripts\validate-agent-bus.ps1
pwsh -NoLogo -NoProfile -File scripts\build-deploy.ps1
pwsh -NoLogo -NoProfile -File scripts\install-mcp-clients.ps1
pwsh -NoLogo -NoProfile -File scripts\test-agent-bus-functional.ps1

# Preview mutating local workflows first
pwsh -NoLogo -NoProfile -File build.ps1 -DryRun
pwsh -NoLogo -NoProfile -File scripts\build-deploy.ps1 -DryRun
pwsh -NoLogo -NoProfile -File scripts\install-mcp-clients.ps1 -DryRun
```

## Binary Roles

- `agent-bus.exe`: **the client CLI for all agent operations** (`send`, `read`, `read-direct`, `compact-context`, `knock`, `claim`, `ack`, `presence`, `health`, `watch`) plus `serve --transport stdio`. With `server_url` set it talks to the running HTTP service; otherwise it uses the local backend. **This is the binary agents invoke.**
- `agent-bus-http.exe`: long-running HTTP/SSE **server** (`:8400` REST, `/notifications/{agent}` replay, SSE subscribers, `/mcp`, Windows service installs). It ignores all CLI args except `--port` and starts serving — never invoke it for client commands.
- `agent-bus-mcp.exe`: Independent MCP stdio server (`crates/agent-bus-mcp`). Owns its own `mcp.rs` (`AgentBusMcpServer`) and calls `bootstrap()` from `agent-bus-core` directly. Lightest dependency footprint of the three binaries.

## Local Build Orchestration

- `build.ps1` is the top-level local build/test entry point for this repo.
- It imports `CargoTools` when available, then applies the repo's shared Rust build helper so `CARGO_TARGET_DIR`, `sccache`, `lld-link`, and local iteration flags are configured consistently across build, validate, deploy, and bootstrap flows.
- By default it writes to a private `CARGO_TARGET_DIR` namespace under the active machine target root so concurrent repo work does not fight over the same cargo lock. Use `-TargetNamespace <name>` or `-TargetDir <path>` to make that namespace explicit.
- Local validation prefers `cargo nextest` when available and falls back to `cargo test` otherwise. Integration targets still run serially against the shared Redis/PostgreSQL services.
- A repo-scoped [`.cargo/config.toml`](./.cargo/config.toml) adds `cargo ab-fast`, `cargo ab-build`, `cargo ab-test`, `cargo ab-itest`, `cargo ab-clippy`, and `cargo ab-nextest` aliases that target the `agent-bus` package (in `crates/agent-bus-cli`).
- Repo build scripts import `CargoTools` for environment discovery and setup, then run cargo steps in raw mode so clippy/test arguments are not rewritten by the workstation `cargo.ps1` router.
- The workspace split is complete: `rust-cli` has been removed. `agent-bus-core` owns all shared modules; `agent-bus-cli`, `agent-bus-http`, and `agent-bus-mcp` are independent binary crates.
- Shared typed ops live in [`crates/agent-bus-core/src/ops/`](./crates/agent-bus-core/src/ops/).
- The split history and post-split status are documented in [docs/phase3-crate-split-plan-2026-04-04.md](./docs/phase3-crate-split-plan-2026-04-04.md) and [docs/current-status-2026-06-13.md](./docs/current-status-2026-06-13.md).
- Use `pwsh -NoLogo -NoProfile -File build.ps1 -Release` for a full optimized build, or `pwsh -NoLogo -NoProfile -File build.ps1 -FastRelease` for a faster local iteration binary that avoids the full release link cost.
- The shared helper restarts stale `sccache` servers and enables the cache only after health verification. If the cache server fails mid-compile, the failing cargo step is retried once with Cargo's `build.rustc-wrapper` disabled so a broken cache cannot block validation or produce ambiguous output.
- Local build, deploy, install, validation, and smoke scripts expose `-DryRun`/`--dry-run` previews for path, binary, environment, service, and client-config changes before mutation.
- CLI server-mode reads and admin calls now use the async `reqwest` client path internally rather than a separate blocking client plus worker thread bridge.
- Use `cargo ab-clippy --target-dir <dir> -- -D warnings` when you want strict clippy with an explicit target dir; the alias now leaves room for extra cargo args instead of hard-coding the lint terminator.

## Dependency Modes

- Redis is required for functional messaging. If Redis is down, CLI and HTTP smoke should fail.
- PostgreSQL is optional but recommended. When PostgreSQL is unavailable, the bus should stay live with `database_ok=false`, Redis-backed reads, and degraded history/query depth.
- On fresh Windows machines, use [redis-windows/redis-windows](https://github.com/redis-windows/redis-windows) as the supported Redis install path.

## Query Model

- Local `read`, `export`, `journal`, `session-summary`, and similar history-oriented queries prefer PostgreSQL when it is configured, then fall back to Redis if the PostgreSQL query path fails.
- In remote mode, `export` uses the selected hub's `/messages` route and retains every repo/session/tag/thread/sender filter. It emits one complete JSON object per line. Set `--limit` between 1 and 500; larger limits, including the local default of 10000, are rejected because the current HTTP reader caps responses at 500 and has no pagination. Run larger exports on the hub itself. Remote failures never fall back to local history. The [isolated export controls](crates/agent-bus-cli/tests/hub_routing_test.rs) exercise authority selection, filters, NDJSON, the cap and HTTP failure propagation.
- `compact-context` is intentionally Redis-first. It now supports `agent`, `repo`, `session`, `tag`, and `thread_id` scoping so token compaction stays aligned with the live coordination stream instead of replaying unrelated repo traffic.
- `presence-history` is PostgreSQL-backed locally. In remote mode it reads the selected hub's `GET /presence/history` (`agent`, `since`, `limit`; the hub clamps `limit` to 1..=500) and never opens local PostgreSQL; a hub failure or malformed reply exits non-zero. The [isolated controls](crates/agent-bus-cli/tests/hub_routing_test.rs) exercise encoding, output and error propagation.
- Use `repo:<name>` tags on every message. Add `session:<id>` for bounded work waves and `thread_id` for long-running shared plans or resource handoffs.
- Set `AGENT_BUS_MACHINE_SAFE=true` when piping machine-readable output into another tool or LLM capture and you want to suppress non-fatal degraded-mode fallback warnings.
- Claim routes and server-mode claim commands now percent-encode resource paths correctly, so file-like resources such as `src/http.rs` survive the HTTP path layer.
- On the Redis backend, [`claims --resource`](crates/agent-bus-core/src/channels.rs) looks up one claim key and compares the stored resource literally. A listing without a resource scans claim keys. Both paths apply the same status and expiry checks and return claims in timestamp order. Only `claim` can acquire a lease.

## Leases And Knock

- Lease-backed claims now support `--mode shared|shared_namespaced|exclusive`, `--namespace`, `--scope-kind`, `--scope-path`, `--repo-scope`, `--thread-id`, and `--lease-ttl-seconds`.
- Use `renew-claim` for long-running work and `release-claim` when the resource is free again. Expired claims are pruned automatically.
- [Native and decoded claim options](crates/agent-bus-core/src/channels.rs) default to a one-hour lease. Redis rounds the remaining storage lifetime up to whole seconds. The logical expiry timestamp still controls ownership, and an outbox replay cannot grant a lease after its deadline.
- Use `knock` for urgent direct attention when a peer should check the bus immediately. Knocks are durable direct notifications, not transient terminal-only pings.
- The HTTP service now bridges Redis Pub/Sub back into `/events/{agent}` delivery, so direct messages and knocks posted by other processes can still wake active SSE listeners.

## Maintenance And Service Control

- `agent-bus service --action status` reports both the Windows service state and the live HTTP admin maintenance state when the server is reachable.
- `agent-bus service --action pause --reason "deploy maintenance"` puts the HTTP service into maintenance mode so mutating routes return `503` while reads, health, dashboard, SSE, and notification replay keep working.
- `agent-bus service --action flush` forces the in-process PostgreSQL writer to drain before you archive data or rotate the binary.
- `agent-bus service --action backup` writes an NDJSON backup under `AGENT_BUS_BACKUP_DIR` or `backups/agent-bus`.
- `agent-bus service --action stop` requests pause + flush, then stops the Windows `AgentHub` service when it is installed. If no Windows service is present, it falls back to a graceful in-process stop for a standalone HTTP server.
- `agent-bus service --action start` and `agent-bus service --action restart` manage the installed Windows service directly and then wait for `/health` to come back.
- `agent-bus backup` and `agent-bus validate-backup` provide portable history exports that can be checked before restore or transfer.
- `agent-bus spool-send` and `agent-bus spool-replay` provide local offline message queuing using the same NDJSON format as `batch-send`.
- HTTP operators can use `GET /admin/service` and `POST /admin/service/control` directly. Supported control actions are `pause`, `resume`, `flush`, and `stop`.

## Sanitized Agent History Catalog

- `agent-bus history status --encoding json` inspects the separately versioned
  `agent_history` PostgreSQL schema without creating or changing it.
- `agent-bus history migrate` is the only migration entrypoint. Normal health,
  message reads/writes, and service startup never create catalog objects.
- Catalog migrations are transaction-serialized, checksum-verified, and refuse
  to continue if an applied migration name or checksum has drifted.
- Source, session, event, and sanitized-artifact identities are deterministic
  32-byte hashes scoped by their provider identity and relevant parser or
  redaction-policy version. Raw filesystem paths are not stored.
- Existing `backup` and `validate-backup` commands remain coordination-message
  NDJSON only. They do not silently include catalog records; catalog backup and
  restore require a distinct, checksummed format before provider ingestion is
  enabled.

## Operator Examples

- Good: `agent-bus compact-context --agent claude --repo wezterm --tag planning --thread-id wezterm-joint-plan-20260324 --since-minutes 120 --max-tokens 2000`
- Good: `agent-bus read-direct --agent-a codex --agent-b claude --limit 20 --encoding toon`
- `read --encoding toon` formats scoped history the same way on a local backend and a remote hub.
  Use `--encoding compact` when a script consumes the response as JSON.
  The [Redis history reader](crates/agent-bus-core/src/redis_bus.rs) requests at most
  500 stream entries per `XREVRANGE`. It follows an exclusive cursor through older
  pages until it reaches the requested number of matches or exhausts the time
  window. Sparse filters can require more round trips. The reader returns the
  newest matches in chronological order.
- Good: `agent-bus knock --from-agent codex --to-agent claude --body "claim review ready" --request-ack`
- Good: `agent-bus claim T:\RustCache\cargo-target --agent codex --mode shared_namespaced --namespace codex-build --scope-kind artifact_root --repo-scope agent-bus`
- Good: `agent-bus health --encoding compact`
- Avoid: `agent-bus read --agent claude --since-minutes 1440 --encoding toon` with no `repo`, `session`, `tag`, or `thread_id` during multi-repo work.
- Note: client commands run through **`agent-bus`** (the CLI), never `agent-bus-http` — the latter is the server binary and ignores all args except `--port`.
- Avoid: treating `watch` as the durable source of record. Use it as a notification probe, then follow up with scoped `read`, `read-direct`, or `compact-context`.

## WezTerm Pattern

Recent Codex/Claude work in the `wezterm` repo converged on a stable pattern that is worth copying:

- Tag every coordination message with `repo:wezterm`.
- Use a shared `thread_id` such as `wezterm-joint-plan-20260324` for planning continuity.
- Use explicit `RESOURCE_START` and `RESOURCE_DONE` messages for shared paths or deployment/PR ownership.
- Back those messages with a lease-backed claim when the resource is long-lived or exclusive.
- Prefer `read-direct` for pairwise handoffs and scoped `compact-context` for “what changed in this one thread?” context recovery.
- Health-check with `agent-bus health` (or `curl http://localhost:8400/health`) before long waves instead of assuming the service is still up.

### Windows service

```powershell
# Install the service (requires admin + nssm in PATH)
pwsh -NoLogo -NoProfile -File scripts\install-agent-hub-service.ps1

# Configure log rotation (10 MB max, daily rotation)
pwsh -NoLogo -NoProfile -File scripts\configure-log-rotation.ps1

# Remove the service
pwsh -NoLogo -NoProfile -File scripts\remove-agent-hub-service.ps1
```

#### Service troubleshooting

```powershell
# Check service status
agent-bus service --action status

# Restart the service
agent-bus service --action restart --reason "manual operator restart"

# Pause writes before maintenance, then resume later
agent-bus service --action pause --reason "archive + deploy"
agent-bus service --action resume --reason "maintenance complete"

# View recent logs
Get-Content C:\ProgramData\AgentHub\logs\agent-hub-service.log -Tail 50

# View error logs
Get-Content C:\ProgramData\AgentHub\logs\agent-hub-service-error.log -Tail 50
```

Common issues:
- **Port in use**: Another process is using port 8400. Check with `netstat -ano | findstr 8400`.
- **Redis not running**: Verify with `redis-cli -p 6380 ping`. If you need a local Redis install, use the maintained [redis-windows](https://github.com/redis-windows/redis-windows) repository.
- **PostgreSQL connection refused**: Verify with `psql -h localhost -p 5300 -U postgres -c "SELECT 1"`.
- **Service won't start**: Check error log, ensure `%USERPROFILE%\bin\agent-bus-http.exe` exists.
- **Loopback family mismatch**: Prefer `redis://127.0.0.1:6380/0` and `postgresql://postgres@127.0.0.1:5300/redis_backend` for local storage. HTTP clients may keep `http://localhost:8400`; IPv6 literal URLs must use brackets, for example `http://[::1]:8400`. The HTTP server binds the default `server_host` "localhost" to `127.0.0.1` explicitly: binding the name takes the resolver's first address, which is `::1` on Windows and in many containers, and left the server IPv6-only. Set `server_host` to `::1` for an IPv6 listener.
- **Health works but send/read fail with 401**: The HTTP service has bearer auth enabled, but the client shell has no token. Run `pwsh -NoLogo -NoProfile -File scripts\sync-agent-bus-client-auth.ps1`, or set `AGENT_BUS_AUTH_TOKEN` before using `AGENT_BUS_SERVER_URL`.

### MCP launch

```powershell
agent-bus serve --transport stdio
agent-bus serve --transport mcp-http --port 8765
```

## Notes

- Live message durability and fanout use Redis Streams + Pub/Sub.
- Direct-recipient attention routing now derives durable per-agent notification streams from the canonical message log.
- `GET /support` is served directly by `agent-bus-http.exe` and provides offline operator guidance for health checks, loopback/IPv6 handling, service recovery, and remote auth requirements.
- Durable history and presence events are mirrored into PostgreSQL when configured.
- Real joint Codex/Claude sessions have converged on narrow scoping: keep `repo:<name>` tags on every message, set `thread_id` for shared planning, and use explicit `RESOURCE_START` / `RESOURCE_DONE` handoffs for shared paths.
- For token-sensitive recovery, prefer scoped `compact-context` over broad inbox replay.
- In server mode, [watch](crates/agent-bus-cli/src/server_mode.rs) opens the selected hub's
  `/events` feed with configured authentication before fetching optional `/messages` history
  (up to 500 messages). History prints first, so buffered events may arrive out of order.
  The CLI filters by recipient and
  suppresses replay overlap by message ID. Hub presence is scoped to the selected agent. Local mode
  retains Redis Pub/Sub. Stream loss returns an error. Use a scoped read to reconcile gaps before restarting.
  There is no durable SSE cursor or guaranteed delivery during subscription setup.
  [Publishers](crates/agent-bus-core/src/redis_bus.rs) outside the HTTP server may omit live
  broadcasts because their subscriber count is process-local. Check stored messages for completeness.
- The [monitor](crates/agent-bus-cli/src/monitor.rs) dashboard reads messages and optional channel counts
  from the same selected hub per refresh. It requests the exact session tag before the hub applies
  the message limit and filters again locally. A failed remote message read stops the dashboard. Neither observer
  falls back to local storage. See the [routing tests](crates/agent-bus-cli/tests/hub_routing_test.rs)
  and [remaining reliability work](docs/reliability-and-hosting-plan.md).
- `GET /notifications/{agent}` replays durable notification envelopes for reconnecting HTTP clients.
- `POST /knock` sends a high-priority durable direct attention signal; active `/events/{agent}` listeners now receive it even when another process posted the source message.
- `AgentHub` should run from `%USERPROFILE%\bin\agent-bus-http.exe` so stdio MCP sessions on `agent-bus.exe` or `agent-bus-mcp.exe` do not block service deploys.
- PowerShell wrapper scripts call the Rust binary directly and default to local `localhost` Redis/PostgreSQL services.
- `scripts\build-deploy.ps1` now uses the shared Rust build helper, prefers `sccache`/`lld-link` when present, deploys dedicated CLI/HTTP/MCP binaries, requests pause/flush through the built-in service controls before stopping the service, then verifies the HTTP health endpoint and runs a live SSE notification smoke test after restart.
- `scripts\validate-agent-bus.ps1` now uses the same helper and builds with the `fast-release` profile by default before running tests, health, and optional smoke checks.
- `scripts\install-mcp-clients.ps1` updates Claude, Codex, and Gemini MCP configs in-place, with timestamped backups by default. It uses the dedicated `agent-bus-mcp` stdio binary when available, falls back to `agent-bus serve --transport stdio`, and runs `scripts\validate-agent-client-configs.ps1` afterward.
- Client install/version requirements and multi-agent installer practices are documented in [docs/agent-client-installation.md](./docs/agent-client-installation.md).
- The [Windows hub identity watchdog](./docs/agent-bus-watchdog.md) distinguishes degraded cloud fallback from unknown identities and bounds repeated notifications.
- `scripts/install-agent-hub-service.ps1` installs the native HTTP transport as a Windows service using `nssm` + `pwsh` and sets `AGENT_BUS_SERVICE_NAME` for the runtime.
- MCP clients should register the stdio form by default.
- Streamable HTTP is available for clients that support long-lived MCP sessions and notifications.
- MCP server validates Redis and PostgreSQL during startup and emits a startup status message from `agent-bus`.
- Redis remains the realtime system of record; PostgreSQL is the query/history backend.
- Sample client configs are in `examples/mcp/`.
- A tiny browser client lives under `web/` for manual HTTP probing; it is intentionally static and not auto-served by the Rust binary yet.
- Agent coordination guidance is in `AGENT_COMMUNICATIONS.md` and `MCP_CONFIGURATION.md`.
- Current architecture and backlog status are summarized in [docs/current-status-2026-06-13.md](./docs/current-status-2026-06-13.md).

## Encoding and interoperability

- Default CLI output remains human-readable JSON; prefer `--encoding compact` for LLM prompts and scripts.
- `thread_id` can be used for grouped coordination conversations.
- `protocol_version` is added to all outbound payloads for safe schema evolution.
- Planned future: adapter mode for A2A task cards and protobuf/TOON payload negotiation for selected endpoints.

### Interop & runtime metadata

- `bus_health` now returns `protocol_version` and `runtime_metadata` for monitoring hooks.
- `bus_health.runtime_metadata.codec` reports the active Rust serializer backend and is safe for observability pipelines.
- Suggested integration order:
  - Use compact JSON for all machine pipelines and script-to-script transport.
  - Use human mode only for direct operator viewing.
  - Keep payload contracts additive (`protocol_version`, `thread_id`) to preserve forward compatibility.
- See [IMPLEMENTATION_NOTES.md](./IMPLEMENTATION_NOTES.md) for a concrete A2A/TOON/protobuf comparison and Rust migration sequence.

### Performance roadmap

- High-throughput work now focuses on Redis/PostgreSQL query efficiency, server-side summaries, and better repo/session filtering rather than Python fallback paths.
- See [IMPLEMENTATION_NOTES.md](./IMPLEMENTATION_NOTES.md) and [docs/agent-bus-assessment-2026-03-22.md](./docs/agent-bus-assessment-2026-03-22.md) for the current interop and roadmap notes.

### Validation And Deploy

- `pwsh -NoLogo -NoProfile -File scripts\validate-agent-bus.ps1` builds with `fast-release`, runs tests, checks health, and runs the CLI + HTTP functional smoke harness.
- `pwsh -NoLogo -NoProfile -File build.ps1 -Release -TargetNamespace codex-local` runs the repo-root build/test flow in a private cargo target namespace and can hand off to the same local smoke harness.
- `pwsh -NoLogo -NoProfile -File build.ps1 -FastRelease -SkipSmoke -TargetNamespace codex-iter` is the fastest local compile-validation loop when you want a near-release binary without waiting for a full optimized link.
- `pwsh -NoLogo -NoProfile -File scripts\test-agent-bus-cli-smoke.ps1` validates CLI health, presence, send, and read against a live Redis-backed bus.
- `pwsh -NoLogo -NoProfile -File scripts\test-agent-bus-http-smoke.ps1` starts `agent-bus-http.exe`, checks `/health`, `/messages`, `/notifications/{agent}`, and the live SSE path.
- `pwsh -NoLogo -NoProfile -File scripts\test-agent-bus-functional.ps1` runs both smoke layers and forces a degraded PostgreSQL mode to verify Redis-only fallback behavior.
- `pwsh -NoLogo -NoProfile -File scripts\sync-agent-bus-client-auth.ps1` copies the installed `AgentHub` service bearer token into `~\.config\agent-bus\config.json` without printing it, so same-machine CLI server-mode can authenticate.
- `pwsh -NoLogo -NoProfile -File scripts\validate-agent-client-configs.ps1` verifies installed binaries, MCP client configs, same-machine auth-token alignment, IPv4 loopback URLs, and repo MCP examples.
- `pwsh -NoLogo -NoProfile -File scripts\cross-machine-health.ps1 -Hosts <hub-host> -Strict -CheckAuth` validates remote exposure when `AgentHub` is intentionally bound off-loopback.
- `pwsh -NoLogo -NoProfile -File scripts\test-agent-bus-remote-smoke.ps1 -BaseUrl http://localhost:8400` validates HTTP health plus CLI health, presence, read, and send for local or tailnet/headscale URLs.
- `pwsh -NoLogo -NoProfile -File scripts\build-deploy.ps1 -TargetDir T:\RustCache\cargo-target\codex-http-deploy` rebuilds from an isolated release target dir, refreshes `%USERPROFILE%\bin\agent-bus.exe`, `%USERPROFILE%\bin\agent-bus-http.exe`, and `%USERPROFILE%\bin\agent-bus-mcp.exe`, then restarts the long-running HTTP service.
- `pwsh -NoLogo -NoProfile -File scripts\build-deploy.ps1` rebuilds the release binaries, refreshes the installed binary paths, restarts the service, prints a health summary, and runs the SSE smoke test.
- `pwsh -NoLogo -NoProfile -File scripts\setup-agent-hub-local.ps1` installs the local binaries and validates CLI health against Redis/PostgreSQL.
- `pwsh -NoLogo -NoProfile -File scripts\install-mcp-clients.ps1` installs the stdio MCP entry for Claude and Codex.
- Use `-SkipSmoke` on either script when you only want build/restart validation.
- These validations are intended to run on the local/self-hosted Windows machine; they do not depend on GitHub-hosted action minutes.
- CI routes Linux x86-64 work to the ASUS runner and Linux ARM64 work to
  explicitly labelled Spark runners. Windows validation uses a Windows runner;
  see `docs/fleet-build-runners.md` for runner and cache requirements.

### CI And Release Coverage

- CI now separates unit tests, integration tests, CLI/HTTP smoke, and benchmarks so failures are attributable to the CLI surface, the HTTP/SSE surface, or infra availability.
- The workflow is designed for the existing self-hosted runner. The authoritative validation path remains the local PowerShell harnesses in `scripts\`.
- The smoke harness records whether PostgreSQL was healthy or degraded, rather than hiding that distinction behind a generic green test run.
- Bench CI runs both `throughput` and `bus_benchmarks`, then uploads Criterion output when available so Redis-backed hot-path regressions are visible over time.

### Message schema authority

An explicit `finding`, `status`, or `benchmark` schema takes precedence over
schema inference from the topic. CLI, HTTP and MCP sends, batch sends and offline
spool replay carry that checked schema through Redis and PostgreSQL persistence.
For example, `--topic review --schema status --body CLEAR` remains a status message;
it is not reclassified as a finding when stored.

When schema is omitted, known topics retain their existing inference. HTTP and
MCP default unknown topics to `status`; local CLI sends leave them unclassified.
Canonical validated sends reject unknown explicit schema names on every transport,
rather than silently replacing an invalid name with topic inference. The legacy
`enforce_schema_for_transport` helper retains its documented fallback behavior for
compatibility. Offline spool creation also rejects unknown explicit names.

`metadata._schema` is a reserved, backend-produced annotation. Incoming metadata
cannot select or override the checked schema: storage replaces it with the resolved
schema, or removes it when the message has no schema. Other metadata is preserved.
The wire fields and protocol version are unchanged; older requests without `schema`
remain supported. Existing persisted messages are not rewritten by this correction.
