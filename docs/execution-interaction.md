# 原生执行与可靠交互

本文定义 DbgAtlas 面向 AI、CLI 与 RPC 的原生调试执行契约，包括 `Session + Execution` 语义、有限等待、协作取消、目标中断、有界输出读取、DbgEng 线程与事件模型以及 MCP Streamable HTTP 协议适配。会话与环境模型见[环境与会话模型](environment-session-model.md)，进程所有权见[专用工作进程与生命周期](worker-model.md)，历史与产物归属见[工作区模型](workspace-model.md)。

## 1. 设计原则

1. **执行寿命与 HTTP 请求解耦**：调试命令和目标运行由服务端持有，不绑定单次 HTTP 请求寿命；命令完成、目标运行和调用等待到期分别表达。
2. **原生命令优先**：`session.exec` 直接执行后端原生命令，`session.*` 管理现场与控制，`execution.*` 追踪执行与输出；不将全部调试器命令重新包装成私有 JSON DSL。
3. **无静默破坏性降级**：调用 `wait_ms` 到期只结束本次观察等待，绝不隐式取消执行、终止 worker 或杀掉目标。

## 2. 执行契约

### 2.1 Session、Execution 与 Artifact 关系

- **Session** 是持续的后端执行现场，保存目标、当前上下文、能力和生命周期。
- **Execution** 是一次已接受动作的完整执行实例，动作种类用 `action` 表达（如 `session.exec`），输入命令用 `input.command` 表达。
- Session 与 Execution 为一对多关系，每个 Execution 固定关联来源 `session_id`。`session.open/exec/interrupt/close/kill` 等改变状态的动作产生 Execution；`execution.cancel` 产生独立控制 Execution 并通过 `related_execution_id` 关联被取消者。查询状态、列举与分页读取输出不生成新的 Execution。
- 同一命令执行两次产生不同 `execution_id`。Execution 的查询、输出和历史引用不依赖来源会话仍然活动。
- **Artifact** 是 Session/Execution 引用的受控文件或输入材料，不作为第三个业务控制中心。其来源（`producer_session_id` / `producer_execution_id`）、外部输入与跨会话共享规则见[工作区模型](workspace-model.md)。

```text
Session
  ├─ Executions
  │    └─ 输出与 Artifact 引用
  ├─ 会话事件与无明确执行归属的异步输出
  └─ 输入 Artifact 引用
```

后端能力决定可用动作；不支持的操作明确报错（例如不将 ETW 录制伪装成 `session.exec` 命令解释器）。

### 2.2 三个独立事实

- **Execution 状态（`execution.status`）**：`pending` / `running` / `success` / `failed` / `canceled` / `unknown`。只依据执行侧确认更新；`unknown` 不自动重放。
- **引擎执行（`session.engine.state`）**：`idle` / `executing` / `waiting_for_event` / `unavailable`，附 `run_epoch`、`observed_at` 和来源；会话顶层 `active_execution_id` / `last_execution_id` 引用执行实例。该维度同样适用于离线 TTD 回放。
- **目标状态（`target_state`）**：在线目标为 `unknown` / `running` / `stopped` / `partially_stopped` / `exited`，文件目标保留 `offline`。回放位置、停止原因与引擎可访问性独立表达，缺失字段为 `null`。

引擎命令返回与目标停止不是同一事件：短查询结束可以是 `success + stopped`；继续命令（如 `g` / `continue`）返回后可以是 `success + running`，随后的断点、异常或退出通过会话事件记录；若后端命令本身尚未返回，原 Execution 保持 `running`。平台不通过检查命令文本（如 `g`、`p`）推断状态。

`success` 表示后端执行调用已完成且未报告执行层失败，不保证原生输出中没有命令级错误，也不代表分析目的已达成。平台保留原生返回码与完整输出，不靠正则匹配文本判定“命令成功”。

### 2.3 等待、取消与中断

| 动作 | 作用对象 | 结束条件 | 禁止隐含的行为 |
| --- | --- | --- | --- |
| `wait_ms` 到期 | 本次调用的观察等待 | 返回当前状态与 `execution_id` | 不取消执行、不杀 worker、不终止目标 |
| `execution.cancel` | 指定未完成的 Execution | 后端接收取消意图，原 Execution 继续独立核对 | 不把 ack 直接写成原 Execution `canceled`，不影响后续执行 |
| `session.interrupt` | 当前会话的目标或引擎运行 | 返回控制结果与最近观察；停止需另行确认 | 不关闭会话，不宣称目标已 `stopped` |
| `session.close` | 会话 | 协调当前执行、detach、输出收尾并确认 worker 退出 | 不因等待超时升级为强制杀进程 |
| `session.kill` | 专用 worker 及确认归属资源 | 强制清理并输出独立 `cleanup` 报告 | 不终止外部附加目标，不把未知操作写成成功 |

对已完成操作调用 `execution.cancel` 返回 `already_finished` 与现有结果，不修改原记录。`running` 操作仅在后端确认实际被取消时才变为 `canceled`；若命令先于取消完成则保持 `success`；执行侧失联且无法确认时转为 `unknown`。对不响应协作中断的扩展命令，调用方仍可显式调用 `session.kill`。

客户端断开仅丢失本次 HTTP 响应，不销毁业务会话。协议取消与业务取消严格分层：无状态 MCP 适配器收到 `notifications/cancelled` 返回 HTTP `202`，不通过跨客户端可能重复的 JSON-RPC id 取消业务执行；只有显式 `execution.cancel` 才进入业务协作取消路径。

`startup_timeout_ms`、正常关闭收尾期限与 TTD 录制时长各自保持独立语义，不与观察参数 `wait_ms` 混用。

### 2.4 准入、竞争与断线核对

- 每个会话最多一个活动普通操作，忙时明确返回 busy 拒绝（RPC `-32017`），不提供用户命令队列。状态查询、`session.interrupt`、`execution.cancel` 和 `session.kill` 不争用普通执行锁。
- 引擎处于 `waiting_for_event` 时，新的普通 `session.exec` 被明确拒绝（`target_running`）；调用方应先观察事件或发出 `session.interrupt`，确认停止后再查栈或读内存，不靠命令白名单放行插队。
- 所有动作先持久化登记再派发；执行上下文由引擎线程在真正开始执行时采样，不将排队前缓存当成实际现场。
- 执行任务由服务持有，HTTP 等待结束不释放会话占用；正常完成、取消、强制关闭与 worker 断线通过同一终结入口仲裁，已确认结果不被滞后 EOF 覆盖，关闭后滞后事件不将会话重置为 `active`。
- 执行结果确认与输出归档分离：输出写入或登记失败记录在 `output_error`，不覆盖已知执行状态。
- `session.exec` 支持可选 `client_request_id`（须同时传 `expected_service_instance`，取自会话打开响应），作用域为 `service_instance + session_id`。同键同输入返回原 Execution，同键异输入拒绝；重试时可调整 `wait_ms`。仅承诺当前服务运行期内去重，服务实例变化必须显式报告，绝不在新实例静默重执行。响应丢失时可通过同键或会话的 `active_execution_id` / `last_execution_id` 找回。

## 3. 业务接口契约

以下接口统一暴露在 `/rpc`、`/mcp` 与 CLI（CLI 使用空格分隔子命令，如 `dbgatlas session exec` / `dbgatlas execution read`）：

| 接口 | 参数与行为要点 |
| --- | --- |
| `session.open` | `project_root`、`backend`、`target`（launch/attach/file/artifact_ref/kdnet）、可选 `environment_id`、`worker_identity`、`startup_timeout_ms`、`wait_ms`；返回 `service_instance`、Session、打开 Execution 与 `capabilities` |
| `session.exec` | `session_id`、`command`、`wait_ms`、可选 `client_request_id` + `expected_service_instance`；单次原生调用，不按换行或分号拆分命令 |
| `session.get` | `session_id`、可选 `after_seq` + `wait_ms`；无游标立即返回，带游标等待下一次状态变化或终态，不强制同步刷新引擎 |
| `session.list` | `kind`（`debug` / `recording` / `all`）、`include_terminal`；用于发现与重连核对，不回传大输出 |
| `session.interrupt` | `session_id`、可选 `expected_run_epoch`、`wait_ms`；返回控制 Execution、状态（`accepted`/`unsupported`/`stale`/`already_stopped`）及最近观察 |
| `session.read` | `session_id`、`cursor`、`max_bytes`；分片读取会话级事件与无明确执行归属的异步输出，不重复展开各 Execution 全文 |
| `session.close` | `session_id`、`wait_ms`；封住新普通操作，协调执行、detach/停止录制与输出收尾；等待到期返回 `closing` 与关闭 Execution |
| `session.kill` | `session_id`；显式强制清理 worker 与已确认归属资源，会话记为 `failed`，`cleanup` 独立呈现 |
| `session.help` | `topic` 与 `session_id` / `backend`（二选一）；按需返回能力说明、等待/读取用法与少量后端原生命令指引 |
| `execution.get` | `execution_id`、可选 `after_seq` + `wait_ms`；不带 `after_seq` 时 `wait_ms>0` 等待收尾，带 `after_seq` 时等待更新或收尾；不默认重复整个输出 |
| `execution.list` | `project_root`、可选 `session_id`/`status`、`cursor`、`limit`；分页列举已登记执行（含已关闭会话记录） |
| `execution.cancel` | `execution_id`、`wait_ms`；协作取消，分别返回 `control_execution` 与被取消的 `execution` |
| `execution.read` | `execution_id`、`cursor`、`max_bytes`；分片读取指定执行的原生文本、事件与 Artifact 引用 |

默认等待预算：动作类接口（`open`/`exec`/`interrupt`/`cancel`/`close`/`kill`）默认 `wait_ms = 1000`，观察类接口（`session.get`/`execution.get`）默认 `0`，上限 `30000`。`wait_ms = 0` 表示不等待执行完成，但仍完成参数校验与接受记账。处于 `opening` 状态的会话仅允许观察和关闭协调，拒绝普通 `session.exec`。

### 有界输出读取与游标语义

`execution.read` 与 `session.read` 共享有界读取模型，返回 `items`、`next_cursor`、`has_more`、`complete` 和 `gap`：

- 文本预算默认 `8 KiB`、上限 `64 KiB`、下限 `4` 字节；另最多返回 `64` 个 Artifact 引用（引用不占文本预算）。UTF-8 保证不在码点中间截断。
- `cursor` 是服务端生成、绑定读取类型与 `execution_id` / `session_id` 的不透明令牌，不可混用；重复读取同一范围得到相同内容。`cursor = null` 表示从头读取（包含动作响应中 `preview` 已展示的部分）。
- 事件以来源 JSONL 文本片段形式按页返回；完整二进制产物（如 `debug.read_memory`）继续以 Artifact 引用返回，不内联塞入 JSON。
- 执行仍在运行、或执行已结束但输出归档尚未收尾时 `complete = false`，不用空页冒充 EOF。文本先写入受控 spool，引擎事件持久化至 `engine-events.jsonl`，生命周期事件写入 `session-events.jsonl`，完成时原子归档且游标不因 `.part` 重命名失效。出现 I/O 错误时显式设置 `output_error`、`gap` 和 `complete = false`。
- 接口不接受任意本机路径，仅读取服务登记的受控文件并校验工作区边界与 Windows junction/reparse 路径。

### 典型异步调用示例

继续运行目标并等待后续断点或状态变化是两次独立调用：

```json
{"method":"session.exec","params":{"session_id":"session-1","command":"g","wait_ms":1000,"client_request_id":"resume-1","expected_service_instance":"service-1"}}
```

```json
{
  "execution":{"execution_id":"execution-1","session_id":"session-1","action":"session.exec","status":"success"},
  "wait_expired":false,
  "session":{"session_id":"session-1","sequence":12,"target_state":{"state":"running"},"engine":{"state":"waiting_for_event","run_epoch":3}},
  "output":{"preview":"","cursor":null,"complete":true},
  "output_error":null
}
```

```json
{"method":"session.get","params":{"session_id":"session-1","after_seq":12,"wait_ms":10000}}
```

上例中 `output.complete = true` 仅说明该命令自身输出结束，随后产生的断点、异常或退出事件通过 `session.get` 感知并从 `session.read` 读取；若 `Execute` 本身尚未返回，则首次响应的 `execution.status` 为 `running`，后续通过 `execution.get` / `execution.read` 跟进。`execution.finalized` 区分任务收尾与后端终态，`output_complete` 还要求无归档错误且非未知结果。

## 4. 执行侧与 DbgEng 交互模型

```mermaid
flowchart LR
    API[RPC / CLI / MCP] --> CONTROL[Execution 登记与每会话准入]
    CONTROL --> RX[worker 请求接收]
    RX --> ENGINE[引擎所有者线程]
    API --> OOB[独立控制通道]
    OOB --> INTERRUPT[native 控制句柄]
    INTERRUPT --> ENGINE
    ENGINE --> EVENTS[事件与输出 spool]
    EVENTS --> DISPATCH[独立发送与接收分发]
    DISPATCH --> STORE[Execution 状态与输出索引]
    STORE --> API
```

### 4.1 DbgEng 线程、事件与中断边界

- **单一所有者线程**：DbgEng 会话的创建、命令执行（`Execute`）、状态采样、`WaitForEvent`、detach 与销毁全部固定在同一所有者线程。只有专用的 `DA_DbgEngControlHandle` 允许跨线程使用（详见[原生 FFI 边界](native-ffi.md)）。
- **持续事件等待**：在线目标运行期间，所有者线程调用 `WaitForEvent(INFINITE)` 持续等待事件，绝不向 `WaitForEvent` 传入有限 API `wait_ms`（短超时轮询会导致用户态 DbgEng 暂停目标，且内核态明确要求 `INFINITE`）。`EXIT` 唤醒产生的引擎 BREAK 不等同于目标已停止，须结合事件与处置意图核对。Dump 会话不做无意义的事件自旋；TTD 回放虽为 `offline` 目标，仍消费引擎执行变化。
- **跨线程中断与取消仲裁**：
  - `session.interrupt` 通过 `SetInterrupt(DEBUG_INTERRUPT_ACTIVE)` 请求停止目标；`execution.cancel` 对活动命令发送 `DEBUG_INTERRUPT_PASSIVE`；`DEBUG_INTERRUPT_EXIT` 仅用于内部唤醒事件等待以执行关闭，不等价于目标中断。
  - 控制请求携带 `expected_epoch`（活动代次），C++ 内部用短临界区校验活动代次与关闭状态（锁不跨越 `Execute` 或 `WaitForEvent`），防止滞后取消误伤下一条命令。
  - **取消结算边界**：`PASSIVE` 中断原生命令循环通常使 `Execute` 返回 `0xD000013A`，此时结算为 `canceled`；但部分配合中断的调试器扩展在内部返回 `E_ABORT` 后，外层 `Execute` 仍可能包装并返回 `S_OK`，平台仅在存在可归因中断证据时结算 `canceled`，外层返回 `S_OK` 时如实保留 `success` 与原始输出，不以控制 ack 覆盖成功结果。不响应协作中断的扩展保持运行或由调用方显式 `session.kill`。
  - **TTD 状态提示**：中断 TTD 回放循环后，即使 `Execute` 已返回，DbgEng 的 `GetExecutionStatus` 仍可能短暂报告 `GO`，不能仅凭该返回值误判命令仍未结束。
  - **禁止轮询 `GetInterrupt`**：`GetInterrupt` 会清除用户中断标志，严禁在控制线程通过轮询它观察进度；残留中断标志仅在命令结束后由所有者线程清理。
- **附加模式与交互输入**：`attach` 显式区分 `noninvasive`（默认，仅观察、不挂起）与 `invasive`（取得运行控制）；对需要额外交互输入的命令，通过 input callback 明确报告 `input_required` 诊断，不自动提交空输入。
- **微软参考**：[WaitForEvent](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/dbgeng/nf-dbgeng-idebugcontrol-waitforevent)、[SetInterrupt](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/dbgeng/nf-dbgeng-idebugcontrol-setinterrupt)。

### 4.2 Worker 协议与服务协调

本机控制服务与专用 worker 通过 v10 JSONL 协议通信，业务通道采用单 writer、单 reader 全双工分发（区分 `accepted`/`started`/`completed` 响应与带序号的会话事件），控制通道独立用于 `interrupt`/`cancel`，输出背压不阻塞控制消息。连接布局与存活监控见[专用工作进程与生命周期](worker-model.md)。

## 5. MCP Streamable HTTP 协议适配

`/mcp` 实现无状态 Streamable HTTP：

- `POST /mcp` 返回单个 JSON 响应，不分配 MCP session id；通知及客户端响应返回 `202` 空正文；`GET` / `DELETE` 返回 `405`。
- 支持协议版本 `2024-11-05`、`2025-03-26` 与 `2025-06-18`：`initialize` 对已知版本原样协商，对未知版本回落到 `2025-06-18`。后续请求按各自的 `MCP-Protocol-Version` 请求头独立选择响应形状（不全局覆盖版本）；缺失该头时按规范默认 `2025-03-26`，不支持的版本头返回 `400`。详见[MCP 传输规范](https://modelcontextprotocol.io/specification/2025-06-18/basic/transports)与[生命周期规范](https://modelcontextprotocol.io/specification/2025-06-18/basic/lifecycle)。
- **结果格式**：`2025-06-18` 返回一次完整 `structuredContent` 与精简文本导航摘要，避免重复输出占用模型上下文；`2024-11-05` 与 `2025-03-26` 在 `text` 中返回完整 JSON。动作结果为 `failed` 或 `unknown` 时设置 `isError = true`；成功查询一个失败的 Execution 属于查询成功（`isError = false`）。详见[MCP 工具规范](https://modelcontextprotocol.io/specification/2025-06-18/server/tools)。
- **能力声明**：仅声明普通 `tools` 能力，不声明实验性或扩展性 Tasks、progress、资源订阅或 SSE。客户端通过普通工具调用配合有限 `wait_ms`、`execution.get/read` 和 `session.get/read` 主动完成异步闭环。
- **工具发现面**：MCP 默认发现列表以 `session.*`、`execution.*`、`history.query`、`environment.*`、`recording.*`、`service.*` 及 `debug.read_memory`（二进制内存读取）为主，隐藏其余旧 `debug.*` 与 `operation.*` 别名，保持工具列表紧凑单页。

## 6. 兼容别名边界

为兼容既有调用方，服务在 RPC、MCP（非发现面）与 CLI 中保留旧 `debug.*` 和 `operation.*` 入口作为薄适配层，全部委托至同一会话/执行协调器，不双写业务实体：

- `debug.session.create` / `debug.eval` / `debug.session.close` / `debug.session.kill` 委托至 `session.open` / `session.exec` / `session.close` / `session.kill`；旧的破坏性执行超时参数 `timeout_ms` 被显式拒绝并指引改用 `wait_ms`。
- `debug.eval_steps` 按序执行多步命令，批次及每步均记录为关联 `parent_execution_id` 的 Execution；遇到目标运行、`unknown`、取消或关闭即停止后续步骤并返回未执行索引。`debug.modules` / `threads` / `stack` / `add_symbols` 同样走统一准入与执行链路。
- `operation.get` / `operation.cancel` / `operation.list` / `operation.stream` 委托至 `execution.get` / `execution.cancel` / `execution.list` / `execution.read`（其中 `operation.stream` 采用有界游标读取，不再无界返回全量事件数组）。
