# Current Implementation Baseline

[PLAN.md](../PLAN.md) owns iteration order and acceptance status. The [architecture specification](architecture.md) and [environment/session model](environment-session-model.md) describe the target design. This file records the local implementation baseline; it is not a second roadmap or a claim that planned capabilities are available.

## Implemented local paths

| Area | Current implementation | Owning source |
| --- | --- | --- |
| Entry points | One loopback listener exposes /rpc and /mcp, without authentication; browser Origin checks remain | [rpc_http.rs](../crates/dbgatlas-service/src/service/rpc_http.rs) |
| Management UI | Separate loopback listener (default 7332), read-only workspace/session/operation views and bounded Artifact text reads; embedded assets | [management.rs](../crates/dbgatlas-service/src/service/management.rs), [UI scope](management-ui.md) |
| API inventory | One method registry supplies RPC routes and MCP tools | [method_registry.rs](../crates/dbgatlas-service/src/method_registry.rs) |
| Sessions and executions | Service-owned accepted tasks, finite waits, same-instance deduplication, canonical session.* / execution.* with legacy aliases | [execution.rs](../crates/dbgatlas-service/src/service/execution.rs) |
| Debug execution | Per-session engine owner, separate loopback TCP connections for JSONL v10 commands/events, control, and worker lifetime; peer PID checks at startup, epoch-checked interrupt/cancel, file/launch targets and explicit invasive/noninvasive attach | [worker transport model](worker-model.md), [host_debug.rs](../crates/dbgatlas-service/src/service/host_debug.rs) |
| Linux GDB | A GDB/MI process per session, local launch and explicit invasive attach, native console commands, run epochs and durable output | [Linux GDB backend](gdb-backend.md) |
| Command output | Raw command previews, live/final UTF-8 cursor reads and separate session streams; full files retain session/execution producer attribution | [output_read.rs](../crates/dbgatlas-service/src/service/output_read.rs) |
| ETW | Dedicated recording worker owns NativeEtwController, native session and real-time consumer; service owns admission and final artifact registration | [host_recording.rs](../crates/dbgatlas-service/src/service/host_recording.rs) |
| TTD recording | Dedicated worker runs identity helpers, recorder and stop tools; helper ownership handshake and Job protect process cleanup | [recording_support.rs](../crates/dbgatlas-service/src/service/recording_support.rs) |
| Persistence | Service-owned SQLite catalog and format-2 workspace identity. Session/recording files retain full output. Missing secondary indexes are recreated on catalog open. | [workspace storage](../crates/dbgatlas-workspace/src/history.rs) |
| Generic adapter | Synchronous invocation and artifact registration; not the complete debug backend lifecycle | [adapter](../crates/dbgatlas-adapter/src/lib.rs), [core](../crates/dbgatlas-core/src/lib.rs) |
| Installation | Windows service, isolated runtime payload and service.update workflow | [install configuration](install-configuration.md) |

## Implemented lifecycle boundaries

On Windows, `dbgatlas native kernel-info` reads `vertarget` from the running local kernel and releases the debugger. For two-host KDNET, `session.open` starts a dedicated DbgEng worker on the debugger host. The installed MCP service connected to NT10, interrupted it, read the processor and kernel stack, resumed it and retrieved archived output after closing the session. See the [NT10 validation](iteration-7-kernel-validation.md).

KDNET reports the connection and current target state as unknown after 10 seconds without a fresh target observation. The session retains the last confirmed state and observation time, and its worker can still receive debugger events or an explicit interrupt.

Normal KDNET close requires a recent running observation and worker confirmation that the current run began without enabled breakpoints and the breakpoint revision still matches. If close is refused for enabled breakpoints, interrupt the target, clear them with `bc`, then resume with `g` before closing.

- Active sessions have one dedicated worker instance. No pools, reuse, transparent restart or migration.
- Controller, worker and target environment fields are separate. `local` is the default alias; unknown boot identity stays null and service_instance remains distinct.
- Normal close preserves targets; forced cleanup verifies local process creation evidence on a retained handle. Attached targets are not registered as owned.
- Failed cleanup remains visible and retryable. ETW recovery verifies collection name/path, and CPU reservations are retained until cleanup is confirmed.
- Public execution facts and output availability are separate. Accepted operations are journaled before execution; unknown outcomes are not replayed.
- Internal handles, pipes, locks and native contexts stay out of the public Session model. Existing DebugSessionState fields are compatibility projections, not target execution truth.

## Interaction boundaries

[3C](iteration-3c-validation.md) implements the Session + Execution contract over RPC and ordinary MCP tools. Action waits default to 1000 ms, observations to zero, with a 30000 ms maximum. Expiry and client disconnect do not cancel execution. `execution.get` can wait for finalization; close seals admission and coordinates the existing task, while explicit kill remains separate. Busy sessions reject new commands without queuing them.

`debug.eval` and helper aliases enter the same coordinator. Explicit legacy debug `timeout_ms` is rejected and points to `wait_ms`; no execution-timeout worker kill remains. Cancellation uses PASSIVE and target interruption uses ACTIVE with an observed epoch. Accepted control is distinct from the original result. `operation.stream` delegates to bounded `execution.read` instead of returning an unbounded event array.

Read cursors are resource- and service-instance-bound. Default/max text budgets are 8/64 KiB; at most 64 Artifact references accompany each response. Native output, engine-event JSONL and lifecycle-event JSONL keep separate source labels. Closing retains execution output. Same-workspace file inputs may explicitly reference an Artifact without changing its producer; external inputs and old unowned records remain unowned.

[3D](iteration-3d-validation.md) implements stateless HTTP MCP negotiation for 2024-11-05, 2025-03-26 and 2025-06-18. The newest supported version returns structured content once with a compact text summary; legacy versions retain full JSON text. Each request selects its format from the protocol header, defaulting to 2025-03-26 when absent. The iteration 3D default inventory had 25 tools; debug helpers (except read_memory) and operation aliases remain callable but hidden. Canonical CLI session/execution commands reuse the same RPC API, preserve raw commands and report action failures through exit status.

Real Codex app-server MCP calls cover discovery, short/long commands, output reads and interruption. This is client transport validation, not a model conversation or proof of AI scheduling. No Tasks, SSE or progress/resource notifications are advertised. Cancellation notifications are acknowledged without dispatching business cancellation; the server-side wait remains bounded by wait_ms, at most 30000 ms. Explicit execution.cancel remains separate.

Execution get/read and retry keys retain only this service instance's runtime association. `execution.list` reads persisted facts and projects old unfinished records as unknown; this does not restore a debugger after restart. Historical executions and their updates are stored in the controller catalog.

Management and `history.query` discover workspaces from the service catalog. History and provenance remain queryable when project files are offline. Output reads validate the registered identity and file location. Command output and archived session streams are checked against the registered length. Archive failures retain known execution outcomes and references to completed writes. `history.query(action=workspace, target_session_id=...)` pages executions from sessions opened with the same verified dump, trace or process instance in the workspace. `history.query(action=provenance, session_id=...)` resolves explicit playback inputs to the producer session, producer execution and recording metadata. See the [workspace history contract](workspace-model.md#按目标查找历史).

## Validation evidence

Windows nodes can opt in to single-node shell execution and single-file uploads and downloads. `environment.list` includes alias, group, tags and live capabilities. These operations use their own execution IDs, and `execution.get` returns archived command output and transfer digests. See [Windows node operations](management-ui.md#windows-节点操作) and the [NT10 installed validation](iteration-11-validation.md).

`environment.exec_many` dispatches across a fixed set of nodes and records each child execution. Controller loopback TCP listeners can forward through a registered node to its administrator-approved addresses. The CLI and MCP share batch submission and tunnel lifecycle methods. See [batch execution and TCP forwarding](management-ui.md#批量执行) and the [NT10 installed validation](iteration-12-validation.md).

Windows nodes enroll through a single-use installation package issued by the local management page. The installed Windows service connects outbound over TLS. The controller persists registered environments in SQLite and exposes heartbeat status through `environment.list`. A node installed with `--native-debug` advertises `debug.user_mode.v1` and runs the existing user-mode execution coordinator for a provisioned minidump, launch or attach. It accepts cancellation and interruption while work is active and retains receipts until the controller archives them. Default nodes offer the five commands in `dump.diagnostics.v1`. Remote ETW and TTD remain planned. See [node enrollment validation](iteration-6-node-validation.md), [user-mode validation](iteration-7-user-mode-validation.md) and [node setup](management-ui.md#在已注册节点上调试-windows-用户态).

- [Iteration 1 validation](iteration-1-validation.md): local release/install and representative debug/ETW smoke results, with explicit untested paths.
- [HTTP authentication removal](http-auth-removal-validation.md): local entry-point and installed-service checks.

Iteration 2 evidence and explicit untested paths are recorded in [iteration-2-validation.md](iteration-2-validation.md). Historical reports above remain unchanged.

3B validation, release payload checks and the missing installed-service/MCP prerequisite are recorded in [iteration-3b-validation.md](iteration-3b-validation.md).

3C implementation and validation evidence are recorded in [iteration-3c-validation.md](iteration-3c-validation.md); installed-service acceptance remains explicitly separate.

[3D validation](iteration-3d-validation.md) records protocol/CLI tests, real client calls and release regressions. [Installed-service validation](iteration-3-installed-validation.md) closes the installation prerequisite on 2026-11-16: MSVC release, connected MCP update/restart/health, matching payload hashes and eight installed MCP smoke groups passed. [Iteration 3 acceptance](iteration-3-validation.md) separates these checks from the remaining untested scenarios.

[Management MVP validation](management-mvp-validation.md) records 168 relevant tests, release/install checks, connected MCP records, historical file reads and six real headless-browser checks on 2026-11-17. SQLite and large-workspace performance remain outside M1.

[M2 validation](management-m2-validation.md) covers central project discovery, restart, execution history, offline files and recorded artifact reuse.

[M3 validation](management-m3-validation.md) covers process termination during native execution, interrupted output archival, missing and truncated output, recovery of six secondary indexes, and installed MCP, CLI and browser checks.

Windows user crash-dump snapshots omit the optional scope frame index so opening and observing the session do not trigger stack symbol lookup. [Installed regression evidence](management-m3-validation.md) includes same-file timings and a cold symbol-store check.

[Iteration 6 local TCP validation](iteration-6-local-validation.md) records the three established loopback connections, independent cancel/interrupt during live debugging, and installed Dump, ETW and TTD smoke results.

[Iteration 8 validation](iteration-8-validation.md) records matching a reopened dump, rejecting a replaced file, independent TTD positions, live-process matching, and reading archived output after a service restart.

[Iteration 9 validation](iteration-9-validation.md) records the CentOS GDB launch, attach, control, output and restart checks. [Iteration 10 validation](iteration-10-validation.md) records Windows TTD recording, replay and provenance before and after an installed service restart.
