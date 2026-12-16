# 工作区模型

DbgAtlas 将调试历史集中保存在服务中心数据库，将产物与分析笔记保存在显式 analysis workspace 中。工具事实与人或模型的解释均通过稳定 ID 关联。

## 中心库与项目文件

安装服务管理 `%ProgramData%\DbgAtlas\data\history.sqlite3`。开发服务默认使用用户数据目录下的 `DbgAtlas/data/history.sqlite3`，可用 `DBGATLAS_HISTORY_DB` 指定独立数据库。并行运行的开发或测试服务应各自指定数据库。SQLite 保存工作区历史与服务登记的远端环境，完整命令文本输出、引擎事件流、Dump、ETL 和 TTD 继续存放在所属项目。备份需要同时保留中心库和项目文件。

| 表 | 内容 |
| --- | --- |
| `workspaces` | 全局 UUID、登记根目录、manifest、注册完成标记和最近活动时间。注册意图先提交，重试可继续发布 manifest。 |
| `sessions` | 调试或录制会话摘要、服务启动实例、环境和目标、打开时确认的目标身份、最后观察及显式输入产物引用。 |
| `executions` | 已受理的动作、不可变输入和上下文、最新状态、输出引用、归档错误和该步骤的命令审计。 |
| `artifacts` | 文件 ID、类型、相对位置、已知生产会话和生产执行。后续回放的输入引用保存在使用方会话。 |
| `history_entries` | 按序保存执行更新、会话状态变化和观察到的关键事件。更新执行摘要和追加历史共用事务。 |
| `remote_environments` | 服务级环境 ID、节点凭据的 SHA-256 摘要、主机名、版本、最近的来源 IP 和心跳时间。实时在线状态由当前接入监听实例观察。 |

首次调试会在 `<project_root>/dbgatlas` 注册格式 2 的工作区，创建的 manifest 与数据库使用同一 UUID；遇到不兼容的旧工作区格式时保留原件并提示使用新目录。项目目录离线后，服务仍可从中心库查询执行记录、历史和来源。读取正文时核对 manifest 身份、登记路径和文件边界。关闭活动会话并移动目录后，执行 `dbgatlas workspace relink <新工作区路径>` 核对 UUID 并更新登记路径。

`dbgatlas workspace list` 和 `history.query` 从服务发现项目。管理页按会话、状态、文本及创建时间分页。历史非终态在缺少现场证据时显示 `unknown`。

### 按目标查找历史

调用 `history.query`，设置 `action: "workspace"`、`project_root` 和 `target_session_id`。当前会话和已归档会话都能作为查询入口。服务在同一工作区内查找以相同目标打开的会话，并分页返回执行记录。可以用 `search` 搜索命令，用 `session_id` 再限定到一个匹配的会话。每条执行保留原会话和执行 ID。要读取归档输出，将记录的 `raw_output` 作为 `history.query(action=output)` 的 `artifact_id`。

索引使用会话打开时确认的目标身份。Windows Dump 和 TTD 回放使用输入文件的 SHA-256，进程使用环境 ID、PID 和创建时间（Linux 进程使用环境 ID、boot ID、PID 和启动 ticks）。这些证据由执行端取得。确认失败时，对应会话仍可按会话 ID 查询。旧记录保留原会话、命令和产物来源，只有带已确认身份的会话才会出现在目标查询中。远端打开回执和目标身份同时登记，提交后才确认收到回执。升级涉及目标身份逻辑的版本时，应先升级控制端服务再升级远端节点，确保控制端能识别节点上报的目标身份字段。

结果包含匹配会话的操作历史。原生命令改变调试对象时，查看执行记录中的现场和输出来判断该次命令作用于哪个对象。当前线程、栈帧和回放位置归各自的调试会话管理。项目目录离线时可检索数据库，返回的输出引用在文件恢复可访问后可读。

### 从回放查录制

TTD 录制返回 `trace_artifacts`。用其中的 `artifact_ref` 作为同一工作区 `session.open` 的 `target.artifact_ref` 打开回放。随后对回放的会话 ID 执行 `history.query(action=provenance, session_id=...)`。服务按已登记的输入引用返回产物、生产会话、生产执行和关联的录制元数据。

用返回的 `recording_metadata[*].artifact_id` 读取 `recording.json`，可查看目标、采集选项、开始和结束时间、超时、失败及警告。用 `producer_session.session_id.id` 查询 `history.query(action=workspace, session_id=...)`，可分页浏览录制会话的执行记录。按 `artifact_id` 查询 provenance 时，会返回所有显式使用该产物的会话。

工作区离线时仍能查到中心库中的生产关系，录制元数据正文随项目文件读取。

### 故障后的查询与归档

服务重新打开格式受支持的中心库时，在同一事务内补建缺失的查询索引。索引定义见 [history_indexes.sql](../crates/dbgatlas-workspace/src/history_indexes.sql)。备份需要同时保留中心库和项目文件。

异常退出后，执行列表和管理页将缺少现场终态的执行显示为 `unknown`。`history.query(action=history)` 保留退出前实际写入的状态更新。若已取得命令结果，后续 transcript 或事件文件写入失败，历史保留命令状态、`output_error` 及已发布的原始输出引用。一次 worker 回复中的产物成组登记；关闭会话时，流文件与会话对它们的引用一起提交。

读取已登记的命令原始输出和已归档的会话流时核对文件长度。文件缺失或长度变化后，管理查询报告具体错误；同一实例的分页读取通过 `gap` 和 `complete` 表达输出缺口。该完整性检查仅核对文件可读性与已登记字节数，可发现文件缺失、截断或长度变化，不检测等长内容替换。

## 目录结构与职责

```text
analysis-workspace/
  dbgatlas-workspace.json
  artifacts/
    sessions/
    recordings/
  analysis/
  inputs/                 # 可选
```

- `artifacts/`：DbgAtlas 管理的工具产物、原始输出和事件流；不能整体视作可重建索引。
- `analysis/`：人或模型写作的 Markdown 笔记、假设、结论和报告。
- `inputs/`：人工放入的初始输入材料，可选创建。

## 产物布局

按会话和录制划分产物目录：

- `artifacts/sessions/<session_id>/`：调试会话的命令原始输出、引擎事件流、transcript 与远端回执。
- `artifacts/recordings/<recording_id>/`：统一录制命名空间，承载 ETW 与 TTD 录制的元数据、trace 与分类事件文件；详细布局见[录制模型](recording-model.md)。

workspace API 只接受位于 `artifacts/` 下的相对路径，拒绝绝对路径和 `..` 穿越。dump、trace、transcript、memory output 都按敏感 artifact 处理。

## 清单文件

`dbgatlas-workspace.json` 记录：

- `schema_version`
- `workspace_id`
- `created_at`
- `tool.name`
- `tool.version`

当前不定义高层 Case/Evidence/Timeline schema；service 和 workspace 代码中的 JSON/JSONL 结构服务于当前已实现能力，避免把高层解释层伪装成工具事实层。

运行时配置不属于 manifest。调试/录制工具发现、symbol path、proxy、recording presets 和 worker process policy 由 `dbgatlas-runtime` 管理，见[运行时模型](runtime-model.md)。

## AI 与客户端查询入口

AI agent 和客户端应优先通过稳定查询接口读取项目事实，而不是猜测工作区内部文件路径。服务在内部自动解析 `<project_root>/dbgatlas`，调用以下接口时统一传入项目根目录（例如 `C:\Analysis\case-01`），不要传入 `dbgatlas` 子目录或 `artifacts/` 内部路径。MCP 客户端接入配置见[安装配置指南](install-configuration.md)。

CLI 可直接查询显式工作区或已登记项目列表：

```powershell
dbgatlas workspace list
dbgatlas --json workspace facts <project_root>\dbgatlas
```

RPC 和 MCP 提供的主要查询与读取方法：

| 方法 | 用途 | 关键参数 |
| --- | --- | --- |
| `history.query` | 统一只读历史与目录查询，支持 `overview`、`workspace`（含 `target_session_id` 按目标检索）、`history`、`provenance`、`output` 和 `facts` | `action`、`project_root`、`session_id`、`target_session_id`、`artifact_id` |
| `execution.list` | 分页列出项目下已记录的执行（含已关闭会话；历史未终态记为 `unknown`） | `project_root`、`session_id`、`status`、`cursor`、`limit` |
| `execution.get` | 查询单次执行的状态、输入上下文、归档错误与产物引用，支持增量等待 | `execution_id`、`after_seq`、`wait_ms` |
| `execution.read` | 分段读取单次执行的文本输出与产物引用，运行中与会话关闭后均可用 | `execution_id`、`cursor`、`max_bytes` |
| `session.read` | 分段读取会话级异步输出与事件 JSONL（不重复单条命令输出） | `session_id`、`cursor`、`max_bytes` |

如需按项目直接列出原始产物或命令审计，也可调用 `artifact.list` 和 `audit.list_commands`（传入 `{ "project_root": "<project_root>" }`）；旧接口 `operation.list` 仅保留作兼容入口。

调试与执行工作流返回稳定的引用字段：

- `execution_id`：本次执行的稳定引用。
- `status`：`pending`、`running`、`success`、`failed`、`canceled` 或 `unknown`。
- `session_id`：所属调试或录制会话的稳定引用。
- `artifact_refs` / `raw_output`：本次执行产生或登记的产物及原始输出引用。

原生文本命令可返回有界 inline preview（最多 64 KiB），并通过 `execution.read` 或已登记的 `artifact_id` 分段读取完整归档内容；完整结果在 worker 回复前原子落盘，小结果同样保留完整产物。

录制工作流返回 `recording_id`、`operation_id` 和 `artifact_refs`。agent 不应猜测 `events/` 内部文件名来判断录制是否完成，而应通过返回的引用和 `history.query(action=provenance)` 定位 `recording.json`、`trace.etl`、TTD trace 与分类事件产物。

报告和分析笔记应在 `analysis/` 下用 Markdown 引用这些稳定 ID（例如 `execution_id=...`、`artifact_id=...`、`session_id=...`、`recording_id=...`）。解释、假设和结论只写入 Markdown，结构化调试事实由服务记录。

## 运行现场与历史

服务在派发操作前登记输入和执行上下文，后续更新保留同一执行 ID、原始输入和按序历史。归档失败单独记录在 `output_error` 中。服务重启后的现场控制需要打开新会话；查看历史记录、分页读取输出和追溯来源均通过中心库及登记的文件引用完成。

项目中的 `owned-processes.json`、`owned-helper-*.json`、`recovery.json` 及未确认 launch 标记为执行侧清理证据。高频调试事件及原始输出保留在会话目录。远端 Dump 回执写入 `artifacts/sessions/<session-id>/node-receipts/<execution-id>.json`，并按 `node.dump_receipt` 在中心库登记摘要、会话和执行 ID。控制服务重启后，`execution.get` 和 `execution.read` 仍可凭执行 ID 查回已确认的诊断结果。
