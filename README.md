# DbgAtlas

DbgAtlas gives AI clients and developers a Windows debugger they can drive through MCP or the CLI. Open a session, run a command, and use its execution ID to check progress or read the output later. The controller keeps a searchable history across sessions.

## Architecture

Each debug session has a dedicated `dbgatlas-worker.exe` on the machine that hosts the debugger. For a remote minidump, the Windows service `DbgAtlasNode` connects outbound over TLS and starts the same worker on the node. The dump stays on that machine. The controller acknowledges the result after saving the node's receipt in the project workspace and registering it in SQLite.

![Local and remote Windows minidump sessions, with a dedicated worker on each host and results returned to the controller](docs/node-dump-architecture.png)

[Editable draw.io diagram](docs/node-dump-architecture.drawio) · [Architecture specification](docs/architecture.md)

| Capability | Local Windows host | Registered Windows node |
| --- | --- | --- |
| Dump analysis | DbgEng commands on local dump files | Read-only diagnostics on a minidump placed on the node. Supports `r` (registers), `r rip` (x64 instruction pointer), `k` (stack), `lm` (modules), and `~` (threads). |
| Live debugging | Launch or attach to a process, run commands, and interrupt the target | Unavailable |
| Recording and replay | ETW capture, TTD recording, and replay of `.run` files | Unavailable |

Symbol resolution uses the debugger host's runtime and symbols, so the same dump can show function names locally and module offsets on a node. The two-host acceptance run covers all five diagnostics, a disconnect after execution, and reading the result after a controller restart. [Validation record](docs/iteration-6-node-validation.md)

## Run a dump session

### 1. Start the controller

Install the Windows x64 MSI, or build and install from the repository root using PowerShell, Rust stable, CMake, and the MSVC C++ toolchain. The script starts the Windows service.

```powershell
.\script\build-release-install.ps1
```

Check the installed service from PowerShell. The examples below use this executable.

```powershell
$dbg = Join-Path $env:ProgramFiles 'DbgAtlas\bin\dbgatlas.exe'
& $dbg service health
```

### 2. Choose where the dump opens

**Local.** Substitute the path to your dump and a project directory on the controller.

```powershell
$project = 'C:\Analysis\case-01'
$open = & $dbg session open --project-root $project --file 'C:\Dumps\crash.dmp' --wait-ms 30000 | ConvertFrom-Json
```

**Remote.** On the controller, open the [remote environments page](http://127.0.0.1:7332/nodes) and generate a node package for an address the node can reach. On the node, extract it, run `Install.cmd` as administrator, and place `crash.dmp` in `%ProgramFiles%\DbgAtlasNode\inputs\`. Once the page shows the node online with dump diagnostics available, copy its environment ID. Run the following on the controller. The project path belongs to the controller and the filename belongs to the node. [Node setup](docs/management-ui.md)

```powershell
$project = 'C:\Analysis\case-01'
$node = 'node-<id-from-the-management-page>'
$open = & $dbg session open --project-root $project --environment-id $node --file crash.dmp --wait-ms 30000 | ConvertFrom-Json
```

### 3. Execute, read, and close

Both paths return a session ID. Once the session is `active`, run a stack trace. If opening is still in progress, `session get` shows the current state.

```powershell
$session = $open.session_id.id
& $dbg session get $session
$command = & $dbg session exec $session 'k' --wait-ms 1000 | ConvertFrom-Json
$execution = $command.execution_id.id
& $dbg execution get $execution --wait-ms 30000
& $dbg execution read $execution
```

If a wait expires, continue observing the same execution ID. For paged output, pass the returned `next_cursor` to `execution read --cursor` while `has_more` is true. After diagnosis, close the session to release the worker.

```powershell
& $dbg session close $session
```

## Connect an AI client

The controller exposes MCP at `http://127.0.0.1:7331/mcp` and JSON-RPC at `http://127.0.0.1:7331/rpc`. Both endpoints trust loopback callers. Nodes use a separate TLS listener. A Codex client on the controller can connect with the following configuration.

```toml
[mcp_servers.dbgatlas]
url = "http://127.0.0.1:7331/mcp"
```

MCP clients use `session.open`, `session.exec`, `execution.get`, `execution.read`, and `session.close` for the workflow above. The [local management page](http://127.0.0.1:7332/) lets you browse recorded commands and artifacts. [Installation and MCP client configuration](docs/install-configuration.md)

## Development

```powershell
cargo test --workspace
.\script\build-release-install.ps1 -BuildOnly
```

The release payload is written to `target\release\`. An installed controller can load it through `service.update` with `source_dir` set to the absolute payload path and `restart` set to `true`.

- [Execution contract](docs/execution-interaction.md) covers waits, cancellation, target interruption, and output cursors.
- [Workspace model](docs/workspace-model.md) explains the SQLite catalog and the files under `<project_root>/dbgatlas/`. Raw debugger output lives in `artifacts/` and analysis notes live in `analysis/`.
- [Current implementation](docs/roadmap.md) and [development plan](PLAN.md) track available capabilities, validation, and upcoming work.
