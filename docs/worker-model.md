# 专用工作进程与生命周期

本文定义 DbgAtlas 专用工作进程的执行结构、本机 IPC 与存活监控、进程所有权与清理规则、录制资源回收，以及 Windows 远端节点上的 worker 监管机制。业务资源与状态语义见[环境与会话模型](environment-session-model.md)，原生执行与控制通道见[原生执行与可靠交互](execution-interaction.md)，远端节点部署与操作见[Windows 远端节点](remote-nodes.md)。

## 执行结构

```mermaid
flowchart TB
  CLIENT[CLI / RPC / MCP] --> SERVICE[控制服务：会话、执行协调、准入、产物登记]
  SERVICE --> DEBUG[debug 会话专用 worker]
  SERVICE --> ETW[ETW 会话专用 worker]
  SERVICE --> TTD[TTD 录制会话专用 worker]
  SERVICE --> GDB[Linux GDB 会话子进程]
  DEBUG --> ENGINE[DbgEng / Dump / TTD 回放 / KDNET]
  ETW --> COLLECT[ETW controller、native session、实时消费]
  TTD --> RECORDER[身份 helper / TTD.exe / stop helper]
```

活动会话与主 worker（或 Linux 上的 GDB 子进程）一对一固定绑定。辅助进程（如 TTD recorder、身份 helper、清理 helper）不成为新的主 worker。worker 退出后不得通过透明重启或替换进程延续原会话；重新调试须创建新会话，历史记录继续可查。Windows 侧的 DbgEng、ETW 与 TTD 录制复用同一 `dbgatlas-worker.exe` 二进制与 v10 JSONL 消息协议。

控制服务持有公共会话摘要、并发准入控制、Execution 记账和中心 SQLite 持久化；执行侧负责解析本环境工具路径、持有 native 对象、执行后端动作并产出受控文件与事件。原生句柄、Windows token 和进程管道不进入公共模型。

## 本机 worker 通信与存活监控

在 Windows 上，控制服务（或远端节点服务）为每个 `dbgatlas-worker.exe` 在 `127.0.0.1` 上分配三个临时 TCP 端口，分别用于：

1. **业务通道**：单 writer、单 reader 全双工 JSONL 帧通道，传输命令请求、状态响应和带序号的会话事件。
2. **控制通道**：独立投递带运行代次的 `session.interrupt` 和按 `execution_id` 定位的 `execution.cancel`，不争用业务请求锁，不被大量输出背压阻塞。
3. **存活通道**：由本机 worker watchdog 持续监督心跳与连接健康。

启动参数将端口与服务 PID 传递给 worker；连接建立后双方通过 Windows 已建立 TCP 连接的四元组核对对端 PID，worker 同时核对协议版本（v10），握手完成后释放临时监听 socket。启动参数与握手由同批发布的 `dbgatlas.exe` 与 `dbgatlas-worker.exe` 协同保证。

在 Linux 上，控制服务为每个 GDB 会话直接启动独立 GDB 子进程，通过原生 GDB/MI 异步协议通信；前台中断未回应时可向该子进程发送 `SIGINT`。详见[Linux GDB 后端](gdb-backend.md)。

## 所有权与处置策略

| 对象 | 正常关闭（`session.close`） | 异常清理（`session.kill` / watchdog / 服务退出收尾） |
| --- | --- | --- |
| 专用 worker / GDB 子进程 | 完成 detach 或录制停止、输出收尾后退出并确认进程结束 | 终止已登记的确切进程实例 |
| 会话自启目标（launch） | 保留目标，解除调试控制并释放异常清理归属 | 允许终止已核对确属本会话创建的进程实例 |
| 外部附加目标（attach） | detach 或停止采集，保留目标 | 严禁主动终止 |
| recorder / 身份 helper | 等待完成并回收工具进程 | 终止已确认归属的工具实例 |
| 外部未纳管进程 | 不干预 | 不可误杀 |
| 输出与历史 | 保留完整输出与记录 | 保留已有部分输出，明确标记完整性未知 |

核心安全不变量：

- **禁止静默降级**：正常关闭失败绝不静默降级为终止目标进程；服务正常退出时在限定收尾期限后才可转入异常清理。`failed` 会话仍可能持有未释放资源，必须允许继续清理。
- **句柄与创建时间核对**：本机 `owned-processes.json` 与 helper 子清单分别登记自建工具及目标进程的 PID 与 Windows FILETIME 创建时间。终止前必须在同一已打开句柄上再次核对创建时间，PID 被系统复用时绝不误杀新进程；正常释放的目标从清单移除；无法确认身份时保留清理未完成的诊断。
- **Launch 原子提交与回滚**：DbgEng `launch` 在目标所有权登记成功后才调用 `da_dbgeng_session_commit_launch` 提交；未提交的 native launch 析构自动回滚。若启动过程被中断且无法确认目标身份，写入 `unconfirmed-launch.json` 保留不确定性，不报告清理完成，也不盲目重试。
- **Invasive Attach 异常退出保护**：DbgEng 侵入式附加（`invasive`）必须先完成初始 `WaitForEvent` 建立目标上下文，再调用 `AddProcessOptions(DEBUG_PROCESS_DETACH_ON_EXIT)`（在初始事件前调用会返回 `E_UNEXPECTED`）。该设置确保即便 worker 异常崩溃或被强制终止，外部被附加进程也会自动 detach 而非随调试器退出。
- **TTD Helper 内核归属**：TTD 身份 helper 在控制方登记自身后才允许启动 `TTD.exe`；recorder 以挂起状态创建、登记后再恢复。helper 的独立 Job 对象在创建子进程前建立内核归属：异常退出时自动清理自建子进程，正常完成前解除 kill-on-close 约束以保留自启目标。目标归属必须同时具备父进程实例与创建时间证据，不能仅凭 PID 日志推断。

## 创建与关闭生命周期

- **创建**：参数校验与并发准入 → 会话与打开 Execution 落盘 → 启动候选 worker → 采样实际执行上下文 → 初始化引擎/打开目标并核对身份 → 确认绑定 → 发布为 `active`。候选失败时必须记录失败原因并完成清理；一旦绑定成功，活动期间不再更换 worker。
- **关闭**：转入 `closing` 并停止接收新普通操作 → 协调当前执行（DbgEng 运行时由所有者线程通过 `EXIT` 唤醒事件等待；`E_PENDING` 后不查询线程/栈帧，不将引擎 BREAK 误作目标停止）→ detach 或停止录制 → 输出归档并释放目标归属 → 等待 worker 退出并确认 → 更新关闭 Execution 与公共摘要。忙时普通关闭可返回明确 busy，重复关闭返回同一关闭操作。
- **断连处理**：客户端 HTTP/MCP 断开不影响会话；本机业务连接失效触发关闭流程，存活通道断开或心跳超时触发 watchdog 异常清理；两类事件分别更新会话与活动执行状态，无法核实结果的活动执行记为 `unknown`。

## 录制资源与并发额度

- **ETW 录制**：`EtwController`、native ETW 会话、实时消费与输出均位于专用 worker 内。ETW 会话名由 `recording_id` 唯一派生，启动前写入 `recovery.json`。worker 异常退出后，执行侧清理 helper 核对会话名与预期 trace 路径，停止遗留采集；全局 CPU ProfileTime interval 仅在当前值仍等于本会话写入值时才恢复。helper 不恢复原会话，也不保证崩溃后产物完整。
- **TTD 录制**：专用 worker 管理 `TTD.exe`、身份 helper、超时停止命令和产物归档。recorder 进程退出不等于主 worker 完成归档；强制结束时明确标记 `output_complete = false`，不伪造完整 trace。TTD 回放作为 debug 会话由 DbgEng worker 打开。
- **全局并发额度**：CPU sampling 与 TTD 的并发额度由控制服务统一管控，防止多 worker 绕过；清理未确认完成前不提前释放额度。

## 远端 Windows 节点的 Worker 监管

远端 Windows 节点复用与本机相同的 worker 隔离模型，并增加跨主机交付保障（配置与操作见[Windows 远端节点](remote-nodes.md)）：

- 节点 `DbgAtlasNode` 服务使用 `ProcessWorkerSupervisor` 在节点本地为每个远端 Dump 或用户态调试会话启动独占的 `dbgatlas-worker.exe`，节点与子进程间仍使用本机 v10 worker 协议通信。
- 节点沿用控制端分配的 `session_id` 与 `execution_id`，受理命令后继续轮询控制端，使 `execution.cancel` 和 `session.interrupt` 可在长命令完成前送达节点。
- 执行回执携带独立的字节长度与 SHA-256 摘要，节点保留回执直至控制端将其原子写入工作区并登记到中心库后确认收取；暂时写入失败时节点保留回执并继续处理其他请求。
- 正常关闭会话时节点回收对应 worker。若节点连续失去控制服务超过 180 秒或凭据被撤销，节点主动清理持有的 worker。节点或控制服务更换运行实例后，已交付但无法确认结果的执行记为 `unknown`，重新调试须新建会话。
