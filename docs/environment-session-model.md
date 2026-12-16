# 环境与会话模型

本文定义 DbgAtlas 的环境归属、目标绑定、会话资源、状态维度以及 KDNET 内核会话契约。执行与控制接口见[原生执行与可靠交互](execution-interaction.md)，进程所有权与清理见[专用工作进程与生命周期](worker-model.md)，历史持久化见[工作区模型](workspace-model.md)。

## 核心资源：Session 与 Execution

平台以 **Session** 和 **Execution** 作为两个核心业务资源：

- **Session** 是在一个显式 analysis workspace 中、由专用工作进程（或专用后端子进程）承载、能够持续执行动作的一段执行生命周期。环境、目标、后端、执行身份、能力、上下文和处置策略都作为会话的结构化事实保存。
- **Execution** 是一次已接受动作从开始到结果留存的完整执行实例，保存动作种类（`action`）、不可变输入、实际执行上下文、状态、时间和输出引用。

一个活动会话固定绑定一个专用主 worker 实例，一个主 worker 只承载一个会话。活动期间不替换、复用、透明重启或迁移 worker。打开阶段可按候选顺序尝试运行时（例如不同 DbgEng 候选目录），但只有在确认失败副作用已清理且重试安全时才能继续。worker 退出后重新调试必须创建新会话。

`session_id`、worker 身份、worker 进程实例和目标进程实例各自独立标识：

- 客户端 HTTP/MCP 连接不是会话；客户端断开不关闭会话。
- 目标退出不要求 worker 立即退出。
- 多个会话可以打开同一份离线文件（Dump 或 TTD trace），各自的当前线程、栈帧、符号和回放位置完全独立。

## 公共摘要与内部运行对象

`dbgatlas-model::Session` 保存可序列化事实并写入中心 SQLite；服务内部的运行对象（锁、子进程句柄、连接通道、worker supervisor 状态等）与操作系统原生句柄、Windows token 均不进入公共模型。

| 分组 | 字段内容 |
| --- | --- |
| 基本信息 | `session_id`、`debug` / `recording` 类型、`workspace`、时间戳、`service_instance` |
| 环境归属 | `control_environment`、`worker.environment`、在线 `target.environment` |
| Worker | `worker_id`、`process`、`backend`、`execution_identity`、`ownership` |
| 目标 | `revision`、`kind`、`open_request`、`process`、`location`、`created_by_session`、`history_identity` |
| 现场与引擎 | `context`（线程、栈帧或录制状态，未知值为 `null`）、`engine`（状态、`run_epoch`、观察来源与时间）、`active_execution_id`、`last_execution_id` |
| 控制与策略 | `capabilities`、正常/异常处置 `policy` |
| 诊断 | `lifecycle`、`connection`、`target_state`、`cleanup`、`error`、`warnings` |

## 环境与进程实例身份

- 本机默认环境别名为 `local`，无需提前注册。远端 Windows 节点注册后分配稳定 `environment_id`，通过 `environment.list` 发现。
- 环境身份、操作系统启动实例（`system_instance`）和服务运行实例（`service_instance`）分别表达。`local` 别名不构成跨机器或 VM 快照身份。
- 路径携带环境归属，只能由对应执行侧解释。离线输入文件位于后端 worker 所在环境，其原始生成主机仅作来源信息，不代表当前在线目标环境。
- 进程实例由 `environment_id`、PID 和可核对的启动身份组成：
  - Windows 使用进程创建时间（FILETIME 在 JSON 中使用十进制字符串，避免 JavaScript 精度损失），终止前在同一已打开进程句柄上核对创建时间，严禁按裸 PID 终止。
  - Linux 在可确认 ptrace 绑定时使用环境 ID、Linux boot ID、PID 和启动 ticks。

## 目标请求与绑定

- **launch**：保存可执行文件与参数，启动成功后填入实际进程实例；发出请求不等于已确认目标身份。
- **attach**：显式区分 `noninvasive`（默认，仅观察、不挂起目标）与 `invasive`（取得运行控制权）；由执行侧核对进程实例，不获得目标所有权。Linux GDB 附加要求显式指定 `mode: "invasive"`。
- **file / artifact_ref**：打开离线 Dump 或 TTD `.run` 文件；支持按环境路径或同一工作区内的 `artifact_ref` 二选一指定。执行端核对调试器实际打开的文件句柄后登记 SHA-256 作为目标历史身份。
- **在线进程历史身份**：Windows 用户态会话从 DbgEng 持有的当前进程句柄读取 PID 与创建时间；无可靠句柄时保留已有观测与会话历史，不伪造身份。
- **TTD monitor**：程序和命令行筛选条件保留为 selector，不伪装成已绑定的具体进程。
- **KDNET 内核调试**：详见下文 [KDNET 内核会话契约](#kdnet-内核会话契约)。
- 后端观察到目标绑定变化时递增 `revision`，不改写历史 Execution 已保存的上下文快照。

## 状态维度

| 维度 | 取值 |
| --- | --- |
| 会话生命周期（`lifecycle`） | `opening` / `active` / `closing` / `closed` / `failed` |
| 后端连接（`connection`） | `connected` / `disconnected` / `unknown` |
| 引擎执行（`session.engine.state`） | `idle` / `executing` / `waiting_for_event` / `unavailable` |
| 在线目标（`target_state`） | `unknown` / `running` / `stopped` / `partially_stopped` / `exited` |
| 离线目标（`target_state`） | `offline`（回放位置独立表达） |
| 执行状态（`execution.status`） | `pending` / `running` / `success` / `failed` / `canceled` / `unknown` |

状态来源于引擎 API、结构化事件或进程监测，附带观察来源和时间戳，不通过解析命令文本猜测。后端失联时当前状态记为 `unknown`，`last_known` 保留上次确认值。`failed` 不代表资源清理已完成，`closed` 不代表目标进程已退出；`cleanup.complete` 与错误列表独立记录。

在 Windows 用户态小型和标准 Dump 中，被动状态快照将可选栈帧索引留空，避免打开会话或读取状态时隐式触发符号与栈加载；需要栈或符号分析时通过 `session.exec` 执行原生命令。DbgEng 返回 `NO_DEBUGGEE` 也可能由 detach 引起，不能直接解释为目标已退出。

## KDNET 内核会话契约

KDNET 内核调试通过本机（调试主机）上的专用 DbgEng worker 连接外部目标内核，会话将调试主机标为 `backend_environment`，将远端内核标为外部目标：

- **打开参数**：调用 `session.open` 时指定 `environment_id: "local"` 与 `target: { "kind": "kdnet", "port": <UDP 端口>, "key_file": "<绝对路径>" }`。`port` 必须大于 0，`key_file` 必须是调试主机上的绝对路径，且仅由授权账户与 worker 运行账户可读。
- **初始化超时**：`startup_timeout_ms` 默认 `60000`（60 秒）。超时由独立线程请求退出事件等待；若 DbgEng 在超时后未响应退出等待，服务终止该候选 worker，并将内核目标状态记为 `unknown`。
- **10 秒观测有效期**：KDNET 会话只将最近 10 秒内确认的目标事件观测用作当前状态。超过 10 秒未收到新目标事件时，`connection` 和 `target_state.state` 显示为 `unknown`，`last_known` 和 `observed_at` 保留最后一次确认的状态与时间。调试主机上的 worker 仍保持等待事件并接受 `session.interrupt`。新的目标事件可恢复确认；worker 心跳、普通文本输出以及状态过期后收到的本地继续命令响应均不刷新该观测。详见[DbgEng 执行模型](https://learn.microsoft.com/en-us/windows-hardware/drivers/debugger/debugging-session-and-execution-model)。
- **断点安全关闭**：KDNET 的正常 `session.close` 要求当前存在有效（未过期）的目标运行观测。worker 在进入事件等待前检查启用中的断点并记录断点变更序号，收到关闭请求后经控制通道核对当前运行代次与断点变更。若存在启用断点，调用方须先用 `session.interrupt` 暂停目标，执行 `bc` 清除断点，再用 `g` 恢复运行后再关闭。检查未通过时拒绝关闭并保留会话，避免在目标带断点或中断状态时直接断开内核调试器。详见[微软 KD 关闭说明](https://learn.microsoft.com/en-us/windows-hardware/drivers/debugger/ending-a-debugging-session-in-kd)。

## 动作记账、并发与持久化

- 每个改变会话或执行状态的动作（打开、原生执行、现场读取、中断、取消、关闭、强制结束）都分配 `execution_id`，先持久化登记再派发。读取已有摘要、轮询状态和分页读取输出默认不生成新的 Execution。
- 同会话普通操作串行，忙时明确返回冲突错误（RPC `-32017`），不提供命令排队系统。摘要查询、中断、取消和强制清理不等待普通请求锁。
- 执行结果与输出可用性分开记录：命令确认完成后若发生输出落盘、产物登记或归档失败，保留已知执行状态并记录 `output_error`，避免诱导调用方重复执行有副作用的命令。
- 会话摘要、Execution、Artifact 索引和按序历史事件写入中心 SQLite 数据库，完整原始输出和会话事件流保存在工作区目录。服务重启不恢复旧 worker，也不将历史活动会话冒充为当前在线会话；重启后可通过中心库与受控文件引用继续查询历史与产物。详见[工作区模型](workspace-model.md)。
- 内部本机 worker 通信采用 v10 JSONL 协议，严格拒绝版本不匹配的 worker。录制会话的 `session_id` 与 `recording_id` 使用同一标识值（保留 `recording_id` 字段兼容）。
