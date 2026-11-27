# 专用工作进程与生命周期

本文定义迭代 2 的进程契约；业务资源见[会话与操作模型](environment-session-model.md)，当前验收见[迭代 2 验证记录](iteration-2-validation.md)。

## 执行结构

```mermaid
flowchart TB
  CLIENT[CLI / RPC / MCP] --> SERVICE[控制服务：会话、操作、准入、最终产物登记]
  SERVICE --> DEBUG[debug 会话专用 worker]
  SERVICE --> ETW[ETW 会话专用 worker]
  SERVICE --> TTD[TTD 录制会话专用 worker]
  DEBUG --> ENGINE[DbgEng / Dump / TTD 回放]
  ETW --> COLLECT[ETW controller、native session、实时消费]
  TTD --> RECORDER[身份 helper / recorder / stop helper]
```

活动会话与主 worker 一对一固定绑定。辅助进程不成为新的主 worker。一个 worker 退出后不能通过替换进程延续原会话；历史仍可查询。DbgEng、ETW 和 TTD 录制复用同一 worker 二进制和 v9 JSONL 消息。

控制服务保存公共会话摘要和本机运行注册表，负责并发准入、操作记录与工作区最终产物登记。执行侧解析工具路径、持有 native 对象、执行后端动作并返回受控输出声明。公共模型不保存句柄、token 或管道。

## 本机通信

控制服务为每个 worker 在 `127.0.0.1` 上分配三个 TCP 临时端口，分别用于命令/响应/事件、中断/取消和存活监控，并以启动参数将端口和服务 PID 交给 worker。双方根据 Windows 已建立 TCP 连接的两端地址与端口核对对端 PID，worker 同时核对服务发送的协议版本。连接建立后释放各监听 socket。

存活连接由本机 worker watchdog 监督。启动参数和握手由同批发布的 `dbgatlas.exe` 与 `dbgatlas-worker.exe` 共同提供。远端节点接入时，由执行节点在本机监管 worker 和持有执行结果，控制端与节点之间的断线、重连和结果核对使用独立的远端连接。

在远端用户态会话中，节点沿用控制端分配的会话和执行 ID。节点受理命令后继续轮询，取消和目标中断可在命令完成前到达。控制端把回执保存到工作区再确认收取。暂时写不进去时，节点保留该回执，同时处理其他请求。节点实例更换后，已交付且没有确认结果的执行记为 `unknown`，由客户端按原 ID 查询。

## 所有权和处置

| 对象 | 正常关闭 | 异常清理 |
| --- | --- | --- |
| 专用 worker | 完成 detach/录制停止及输出后退出，并确认进程结束 | 结束已登记的确切进程实例 |
| 自启目标 | 保留目标，解除控制并释放异常清理归属 | 允许终止已确认属于本会话创建的实例 |
| 附加目标 | detach 或停止采集，保留目标 | 不主动终止 |
| recorder / helper | 等待完成，回收工具进程 | 结束已确认归属的工具实例 |
| 既有调试器 | 本轮没有接入能力 | 不受管资源不可误杀 |
| 输出与历史 | 保留 | 保留部分输出，明确完整性未知 |

正常关闭失败不能静默降级为终止目标。调用方可以显式强制结束；服务正常退出在限定关闭期限后可以转入异常清理。failed 会话仍可能持有资源，必须允许继续清理。

本机 owned-processes.json 与 helper 子清单分别登记工具/目标进程及创建时间。终止时在同一个已打开句柄上核对创建时间，PID 被复用时不能终止替代实例。正常释放的目标从清单移除。无法确认身份时保留清理未完成的诊断。

DbgEng launch 在所有权登记成功后才提交；未提交的 native launch 析构执行回滚。若启动被中断且无法确认目标身份，unconfirmed-launch.json 保留不确定性，不能报告清理完成或盲目重试。

TTD helper 在控制方登记自身后才允许启动 recorder；recorder 暂停创建、登记后再恢复。helper 的独立 Job 在创建子进程之前建立内核归属，异常退出清理其自建子进程，正常完成先解除 kill-on-close 约束，保留自启目标。PID 日志本身不能证明目标归属；目标登记还需父实例和创建时间证据。

## 创建与关闭

创建：校验/准入 → 会话和打开操作落盘 → 启动候选 worker → 记录实际执行上下文 → 初始化后端/打开目标 → 确认绑定 → 发布活动会话。候选失败需记录原因和清理结果；成功绑定后不再更换。

关闭：停止接受普通操作 → 协调当前执行 → detach 或录制停止 → 整理输出、释放目标归属 → 退出 worker 并确认 → 更新关闭操作和公共摘要。忙时普通关闭可返回明确 busy；服务退出在限定时间内协调并按策略收尾。

客户端 HTTP/MCP 断开不销毁会话。服务与 worker 的命令连接失效会进入关闭流程。存活 TCP 连接断开或心跳超时触发 watchdog 异常清理。两类内部事件分别更新会话和执行状态。

## 录制资源

ETW 的 controller、native 会话、实时消费和采集产物生成均在专用 worker。采集名称由录制 ID 唯一派生，启动前登记 recovery.json。worker 退出后，执行侧清理 helper 核对名称和输出位置，停止本会话遗留采集；CPU profile interval 仅在仍匹配本会话修改值时恢复。helper 不恢复原会话，也不保证崩溃后的产物完整。

TTD worker 管理 recorder、身份辅助进程、时长停止命令和产物整理。recorder 退出不等于主 worker 已完成归档。强制结束时不得报告完整 trace。TTD 回放仍作为 debug 会话由 DbgEng worker 打开。

CPU sampling 和 TTD 的并发额度由控制服务统一管理，不能因多个 worker 绕过。资源清理未确认时保留额度；ETW 身份保持原服务执行身份语义，TTD 保留现有 recorder 身份选项。

## 交互与后续范围

普通操作使用每会话请求锁并在忙时拒绝，不增加命令队列。状态摘要和强制结束独立于此锁。DbgEng Execute/WaitForEvent 固定在所有者线程。独立控制连接投递带运行代次的中断和按执行 ID 定位的取消，关闭沿用所有者线程的 EXIT 唤醒。控制请求不获取业务请求锁，也不自动升级为 kill。服务负责任务生命周期和有限等待。

目标运行时所有者持续 WaitForEvent(INFINITE)。关闭用 EXIT 唤醒；E_PENDING 后不查询线程/栈帧，也不将引擎 BREAK 当成目标停止，随后 detach。异步输出写 session-output.log，缓存事件有界并记录 gap，事件与 HRESULT 分别留在 engine-events.jsonl / engine-results.jsonl；3C 的 execution.read / session.read 已提供有界公共游标读取。

客户端 `wait_ms` 到期后可继续查询原执行。执行结果无法核实的失联场景记为 `unknown`。Windows Node 使用 `ProcessWorkerSupervisor` 拉起每个 Dump 会话独占的 `dbgatlas-worker.exe`。节点与该子进程仍通过本机 worker 协议通信。控制端与节点通过已配对的 TLS 连接交换打开、诊断和关闭请求。回执包含会话 ID 和执行 ID，节点保留回执直至控制端将其原子写入工作区并登记到中心库。结果输出有独立的字节长度和 SHA-256。

正常关闭会话由节点回收 worker。节点进程或控制服务更换实例后，旧会话保留历史和进程归属，重新调试需要新建会话。节点连续失去控制服务 180 秒或凭据被拒绝时清理持有的 worker。控制端对逾期未投递的操作报告失败，已投递但结果无法核对的操作报告 `unknown`。
