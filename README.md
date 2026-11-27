# DbgAtlas

DbgAtlas lets AI clients and developers run native DbgEng commands on Windows and GDB commands on Linux through MCP or the CLI. Open a session, run a command, and use its execution ID to check progress or read the output later. Within a project, sessions opened on the same verified target share a searchable history while keeping their own debugger state.

## Architecture

The CLI, MCP clients, and management page connect to `dbgatlas service`. On Windows, each session has a dedicated worker on the debugger host. A registered Windows node connects outbound over TLS and starts the worker on the node, where the target process or dump resides. For two-host kernel debugging, DbgEng runs on the debugger host and connects to the target over KDNET. On Linux, the local service starts one GDB/MI process per session.

The controller indexes sessions, executions, and artifacts in SQLite and stores full output in the project workspace. It acknowledges a remote result after saving the node's receipt and registering it in the catalog.

![DbgAtlas service routes sessions to local Windows workers, registered Windows nodes, or local Linux GDB. SQLite holds history and the project workspace holds output files.](docs/runtime-architecture.png)

[Editable draw.io diagram](docs/runtime-architecture.drawio) · [Architecture specification](docs/architecture.md)

## Validated capabilities

| Debugger environment | What you can do | Validation |
| --- | --- | --- |
| Local Windows | Analyze user-mode dumps, launch or attach to processes, and debug a second Windows host's kernel over KDNET. Capture ETW events, record with TTD, and trace a replay back to its recording. | [User mode](docs/iteration-7-user-mode-validation.md) · [KDNET](docs/iteration-7-kernel-validation.md) · [ETW and TTD](docs/iteration-6-local-validation.md) · [Replay provenance](docs/iteration-10-validation.md) |
| Windows node, default installation | Inspect a minidump with five read-only commands. Use `r` for registers, `r rip` for the x64 instruction pointer, `k` for the stack, `lm` for modules, and `~` for threads. | [Node diagnostics and reconnect](docs/iteration-6-node-validation.md) |
| Windows node with `--native-debug` | Run native DbgEng commands on a dump, or launch or attach to a process on the node. Set breakpoints, step, continue, and interrupt. After a disconnect, check the original execution ID for the result. | [Local and remote user-mode debugging](docs/iteration-7-user-mode-validation.md) |
| Local Linux | Launch or attach to one user-mode process in GDB's all-stop mode. Set breakpoints, continue, interrupt, and inspect the stack and memory. | [CentOS 7.9 x86_64 with GDB 10.2](docs/iteration-9-validation.md) |

## Run a Windows dump session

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

## Debug a live process on a Windows node

For native user-mode debugging, run `.\dbgatlas.exe node install --native-debug` in an elevated PowerShell when installing the extracted node package. Check that `environment.list` reports `debug.user_mode.v1`. On the controller, use the project and node ID from the dump example. Replace `1234` with the node-local PID of a process the node's `LocalService` account can debug.

```powershell
$open = & $dbg session open --project-root $project --environment-id $node --attach 1234 --attach-mode invasive --wait-ms 30000 | ConvertFrom-Json
```

To launch a new process, use `--launch` with the absolute executable path on the node. Symbols also resolve on the debugger host. [Windows node setup](docs/management-ui.md#在已注册节点上调试-windows-用户态)

## Debug a local Linux process

Put a GDB with asynchronous MI support on the Linux service account's `PATH`, then start `dbgatlas service run` on that host. In a second terminal, open a session with a local project directory and executable.

```sh
dbgatlas session open --project-root /path/to/project --launch /path/to/program
```

Use `session get` to check whether the process is running. If it is, use `session interrupt` and confirm it has stopped before reading the stack with `session exec <session-id> 'backtrace'`. [Linux GDB guide](docs/gdb-backend.md)

## Trace a TTD replay back to its recording

On Windows, `recording.ttd` returns a registered artifact for the `.run` file. Use the recording's `project_root` in each MCP call below.

1. Open the replay with `session.open`. Set `target.kind` to `file` and pass the trace's `artifact_ref` from `trace_artifacts` as `target.artifact_ref`.
2. Call `history.query` with `action="provenance"` and the replay's `session_id`. The entry for the trace in `input_artifacts` identifies the recording session and the execution that produced the file.
3. Take the `artifact_id` from the trace's `recording_metadata` list and pass it to `history.query` with `action="output"`. The returned `recording.json` contains the target, capture options, timestamps, and warnings.

The recording history and metadata remain readable after the replay closes and the service restarts. [Workspace model](docs/workspace-model.md#从回放查录制) · [TTD replay validation](docs/iteration-10-validation.md)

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
