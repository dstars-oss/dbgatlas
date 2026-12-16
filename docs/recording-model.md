# 录制模型

DbgAtlas 的录制能力负责采集、过滤和归档低层运行时事件材料。录制以 Windows ETW API 为主线，TTD 录制同样归入统一的 `recording` 命名空间，而不是暴露平行概念。

录制是独立产品能力，不依赖 debug session。调试和外部分析工作流可以引用录制产物，但录制生命周期本身不要求已有调试会话。

ETW 和 TTD 录制均在各自的会话专用 worker 中执行；进程模型与清理契约见[进程与生命周期](worker-model.md)。

## 设计目标

- 使用 Windows ETW API 采集开发调试所需的低层事件。
- 以 process tree 为主过滤维度，减少无关系统噪声和 trace 体积。
- 同时保留过滤后的 ETL、录制元数据（`recording.json`）和结构化事件 JSONL。
- 让人或 agent 可以通过 `artifact_id`、`operation_id` 和 `recording_id` 引用事件材料。

## 非目标

- 不以 WPR/WPAExport 作为主采集链路；WPAExport 仅作为诊断、比对或备选方向。
- 不定义高层 Case、Evidence 或 Timeline 结论 schema。
- 不生成全局 `timeline.jsonl`；按时间排序的视图由读取方根据分类事件文件中的时间戳合并。
- 不向工具事实层写入归因、根因、风险判断或其他分析结论。

## 生命周期与入口

公开能力命名空间为 `recording.*`，JSON-RPC 与 MCP 暴露一致的接口与参数 schema，并返回相同的录制、操作和产物引用：

- `recording.start`：启动一次 ETW 录制，返回 `recording_id`、`operation_id` 和初始产物引用。
- `recording.stop`：停止录制，flush 过滤后的 ETL 和事件文件，并登记最终产物元数据。
- `recording.status`：查询录制状态、target、开始时间、已登记产物和最近操作。
- `recording.cancel`：经正常停止流程结束并归档当前 ETW 录制，将状态记为 `canceled`。
- `recording.kill`：通过独立控制通路强制清理专用 worker 及确认归属的资源，录制记为 `killed`、操作记为 `failed`；保留部分输出和完整性未知标记，不伪造正常 stop 的 CPU 汇总或完整 ETL。
- `recording.ttd`：使用 `TTD.exe` 执行一次 launch / attach / monitor 录制，返回 `recording_id`、`operation_id`、状态和产物引用；该入口是一次性同步操作，不复用 ETW 的 `recording.start/status/stop` 生命周期。

对应 CLI 入口：

```powershell
dbgatlas recording start --project-root <path> --launch <exe> [-- <args>]
dbgatlas recording start --project-root <path> --attach <pid>
dbgatlas recording start --project-root <path> --attach <pid> --preset cpu --cpu-interval-us 1000 --cpu-max-trace-size-mb 512
dbgatlas recording status <recording-id>
dbgatlas recording stop <recording-id>
dbgatlas recording cancel <recording-id>
dbgatlas recording kill <recording-id>
dbgatlas recording ttd --project-root <path> --launch <exe> [--start-directory <dir>] --timeout-ms <ms> [-- <args>]
dbgatlas recording ttd --project-root <path> --attach <pid> --timeout-ms <ms>
dbgatlas recording ttd --project-root <path> --attach <pid> --timeout-ms <ms> --worker-identity active_interactive_user
dbgatlas recording ttd --project-root <path> --monitor <program> --timeout-ms <ms>
```

`launch` 和 `attach` 都以 process tree 为过滤核心。`attach` 不回填历史事件，只记录 `recording.start` 之后观察到的事件；`cpu` preset 会在启动 consumer 前用 Toolhelp 预填当时已有的子进程、线程和模块表，作为后续样本过滤和 `module+RVA` 解析上下文。

## 采集机制与内置预设

录制采用 C++ ETW adapter + Rust safe wrapper 的分层边界：

- C++ adapter 负责 ETW session、provider enable、实时事件消费、基础预处理、过滤和输出 flush。
- Rust wrapper 与 service 负责参数校验、状态管理、产物登记以及 service/CLI/MCP 入口。
- `ServiceHost` 管理 `RemoteRecording` 和统一并发额度；`RecordingExecutor` 在专用 worker 中持有 `EtwController`、native 会话和 `TtdRecorderRunner`。TTD 通过受登记的身份 helper 启动 recorder/stop 工具。
- 新录制的 `session_id` 与 `recording_id` 一致。控制端完成最终产物登记，正常停止保留目标；异常清理以执行侧实例所有权为依据。

provider 配置使用内置 presets，无需手写 provider GUID、keyword 和 level：

- `process`
- `thread`
- `image`
- `file`
- `registry`
- `network`
- `cpu`（opt-in，不进入默认 presets）

`cpu_sampling` 只能与 `cpu` preset 同时使用。`interval_us` 默认 `1000`（范围 `125..=1_000_000`）；`max_trace_size_mb` 默认 `512`（范围 `64..=4096`）。CPU 录制使用 system logger 的 `SampledProfile`、process/thread/image 和 Profile StackWalk；服务内同时只允许一个活动 CPU 录制。普通开发态进程权限不足时启动直接失败，不自动提权。

## 产物布局

所有录制产物统一存放于 `artifacts/recordings/<recording_id>/`：

```text
artifacts/
  recordings/
    <recording_id>/
      recording.json
      trace.etl
      # CPU ETL 过滤失败时改名为 trace.unfiltered.etl
      events/
        process.jsonl
        thread.jsonl
        image.jsonl
        file.jsonl
        registry.jsonl
        network.jsonl
        cpu.jsonl
      cpu/
        hotspots.json
        stacks.folded
      traces/
        sample.run
        sample.idx
      recorder.stdout.txt
      recorder.stderr.txt
      recorder-stop.stdout.txt
      recorder-stop.stderr.txt
```

`recording.json` 记录低层可审计元数据，包括：

- `recording_id`
- `target`：launch executable/args、attach pid，或 monitor program/cmd_line_filter
- `mode`：`launch` 或 `attach`
- `root_pid`
- `process_tree_filter`
- `presets`
- `started_at` / `stopped_at`
- `adapter` 与 runtime 摘要
- `operation_id` 与主要 artifact refs

`trace.etl` 是过滤后的 ETL 产物。CPU preset 使用受 `max_trace_size_mb` 上限约束的 circular ETL；过滤失败时保留为 `trace.unfiltered.etl`，并在 `recording.json.trace.target_filtered=false` 及 warnings 中明确标记，不声称为目标专属 trace。

`events/*.jsonl` 是按 category 拆分的低层事件流。每行是一条规范化事件，同时保留 ETW provenance 与 raw payload，便于后续审计和重新解释。

CPU 的实时 `events/cpu.jsonl` 是完整目标样本的权威数据，stop 后仅在实时 consumer 失败时才从 ETL 离线回退，避免重复追加。`cpu/hotspots.json` 保存确定性排序的 top 100 frame/stack、样本占比、估算 CPU time 及进程/线程分布；`cpu/stacks.folded` 保存全部唯一 root-to-leaf 栈，可直接用于 FlameGraph。`recording.stop/status` 的 `cpu_summary` 仅内联 top 20；running 状态为 `null`。

TTD 录制同样位于 `artifacts/recordings/<recording_id>/`。`recording.json` 的 `adapter.kind` 为 `ttd`，`traces/*.run` / `traces/*.idx` 登记为 `recording.ttd.trace` / `recording.ttd.index`，recorder stdout/stderr 登记为 `recording.recorder_output`，事件审计写入 `events.jsonl`。`recording.ttd` 结果直接返回 `primary_trace_path`、`trace_paths`、`trace_index_paths` 以及 `.run` 对应的 `trace_artifacts`，后续可通过 `session.open` 传入 `{ "kind": "file", "artifact_ref": { "id": "<artifact-id>" } }`（同一工作区，保留录制来源关联）或 `{ "kind": "file", "path": "<trace.run>" }` 打开回放。回放与录制的来源追溯见[工作区模型](workspace-model.md#从回放查录制)。

TTD launch target 支持 `{ "kind": "launch", "executable": <path>, "start_directory": <dir>, "args": [...] }` 指定目标启动工作目录（CLI 对应 `--start-directory <dir>`）。该目录仅影响目标进程启动目录，不改变 TTD trace 输出路径，trace 仍写入当前录制产物下的 `traces/`。

TTD attach target 使用 `{ "kind": "attach", "pid": <pid> }`（CLI 对应 `--attach <pid>`）。安装态服务默认在服务进程身份下启动 `TTD.exe`；当目标进程位于当前交互用户会话且 `LocalSystem` 无法完成用户级 attach 时，可传 `worker_identity: "active_interactive_user"` 或 CLI `--worker-identity active_interactive_user`，使 recorder 和 timeout stop 命令均在当前交互用户身份下执行。`recording.json` 与结果会记录实际请求的 `worker_identity`。

`timeout_ms` 到达时，DbgAtlas 先执行 `TTD.exe -stop <target>`，再等待 recorder 进程退出和落盘；仅当 recorder 在 stop 后仍不退出时才兜底终止 recorder 进程，此时操作记为失败并标记 `output_complete=false`，同时保留可用部分产物。

若 native ETW session 启动或停止失败，`trace.etl` 可退化为文本 fallback 产物以保留失败原因和审计线索。此时 `recording.json` 显式记录 `trace.valid_etl=false` 和 `trace.fallback_reason`，读取方不得将其视作可由 ETW/WPA/DbgEng 打开的有效 ETL。真实 ETL 产物记录 `trace.valid_etl=true`。

## 事件数据结构

录制定义低层 ETW-derived event schema，不定义高层 Timeline/Evidence schema。每类事件包含稳定规范字段并保留原始 ETW 信息。

规范字段至少包括 timestamp、category、event_type、pid、tid、process identity、image identity、operation ref 和 artifact ref。category-specific 字段只记录 ETW 或 adapter 能机械提取的低层事实。

所有 category 事件共享 envelope：

```json
{
  "schema_version": 1,
  "recording_id": "recording-...",
  "timestamp": { "unix_millis": 1781548800000 },
  "category": "process",
  "event_type": "start",
  "pid": 1234,
  "tid": 5678,
  "process": {
    "pid": 1234,
    "parent_pid": 1000,
    "image_path": "C:\\\\Windows\\\\System32\\\\notepad.exe",
    "command_line": "notepad.exe"
  },
  "stack": {
    "frames": [
      "notepad.exe+0x1234",
      "kernel32.dll+0x1d2f0",
      "0x00007ff812345678"
    ]
  },
  "operation_id": "op-...",
  "artifact_id": "artifact-...",
  "etw": {
    "provider": "...",
    "event_id": 1,
    "version": 0,
    "opcode": "start",
    "keywords": ["..."],
    "raw": {}
  }
}
```

各分类事件规范字段：

- `process.jsonl`：process start/stop、pid、parent pid、image path、command line、exit code。
- `thread.jsonl`：thread start/stop、pid、tid、start address、exit status。
- `image.jsonl`：module/image load/unload、base address、size、image path、checksum、timestamp。
- `file.jsonl`：file create/open/read/write/close/delete/rename、path、operation、status、byte count。
- `registry.jsonl`：key/value create/open/query/set/delete、key path、value name、value type、status。
- `network.jsonl`：connect/accept/send/receive/close、protocol、local/remote endpoint、status、byte count。
- `cpu.jsonl`：SampledProfile 的 pid/tid、processor、IP、applied interval、地址、`module+RVA` 与 leaf-to-root StackWalk；未匹配 StackWalk 时保留 sampled IP 的 leaf-only 样本并计入质量告警。

FileIo 事件使用 best-effort completion 合并。read/write/create 等 begin-side 事件如果带有 `IrpPtr`，adapter 暂存该事件，直到匹配的 `OpEnd` 到达后将 `nt_status`、`extra_info` 和 `completion_*` 字段合并到同一行；未匹配的 `OpEnd` 不作为独立低层事实输出，而是在 `recording.json.event_extraction` 的 counters/warnings 中说明。文件路径优先来自事件直接 path 字段；若缺失，通过 `FileObject` / `FileKey` 路径缓存恢复并在 `file.path_source` 中标明来源；无法恢复时保留原始指针字段，不推断路径。

ETW 录制默认尽力为写入 `events/*.jsonl` 的事件补充调用堆栈。`stack.frames` 为字符串数组，按常见调用栈顺序排列（当前执行点/叶子帧在前，调用者在后）。frame 格式优先使用 `module_name+0xoffset`；模块归属仅来自 ETW image load/unload 事件维护的进程内模块表，不读取 PDB、不调用 DIA/DbgHelp、不解析函数名；无法归属模块时保留原始指令地址字符串。adapter 可同时使用 event extended data 和独立 StackWalk event，按 timestamp、pid、thread 做 best-effort 关联；未匹配或因 bounded cache 丢弃的 StackWalk 仅记入 `recording.json.event_extraction` counters/warnings。若系统、provider 或事件本身不提供 stack 数据，则省略 `stack` 字段，并在 `recording.json` 的 `stack_trace` / `event_extraction` 元数据中记录降级说明。

`recording.json.event_extraction` 记录 adapter 从过滤后 ETL 抽取 JSONL 的质量摘要，包括写出事件数、文件数、跳过数、stack frame resolved/unresolved 计数、FileIo path resolved/unresolved 计数、OpEnd 匹配/未匹配计数、未完成 IO、IRP 复用和 dropped StackWalk。它是审计和降级说明，不替代 `events/*.jsonl` 中的事实行。

`recording.json.cpu_sampling` 记录 requested/applied/previous interval、条件恢复结果、ETL 上限、样本/StackWalk 配对计数、buffer/event loss 以及过滤和降级 warnings。DbgAtlas 仅在停止时观察到当前 interval 仍等于自身 applied 值时才恢复 previous 值，避免覆盖外部 profiler 的后续修改。

字段缺失时应显式省略或使用 `null`，不得用推断值伪装为 ETW 事实。解释、假设和结论写入 `analysis/` 下的 Markdown。

事件行中的 `timestamp` 使用 DbgAtlas 统一的 `Timestamp` JSON 结构。`artifact_id` 可以为 `null`；事件文件与 `artifact_id` 的权威关联来自服务中心数据库（`artifacts` 表）中登记的元数据，而非事件行自我声明。
