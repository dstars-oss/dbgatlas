# Windows 内核调试验收记录

## 双机 KDNET 会话

安装态 MCP 通过 `session.open` 打开 `kind: kdnet` 的目标。`environment_id` 取 `local`，表示在调试主机上启动专用 DbgEng worker。调试主机需允许目标机访问配置的 UDP 端口。请求中的 `port` 使用这个端口，`key_file` 指定调试主机上仅授权账户和 worker 运行账户可读的密钥文件绝对路径。工作区保存文件路径和端口。[微软 KDNET 配置说明](https://learn.microsoft.com/en-us/windows-hardware/drivers/debugger/setting-up-a-network-debugging-connection)

连接完成以 DbgEng 收到目标的初始事件为准。`wait_ms` 控制调用等待，`startup_timeout_ms` 控制初始事件等待，默认 60 秒。若 DbgEng 未响应退出等待请求，服务结束 worker，并把内核状态记录为 `unknown`。[DbgEng 事件等待接口](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/dbgeng/nf-dbgeng-idebugcontrol-waitforevent)

2026-11-27，调试主机通过 UDP 50000 连接 NT10。NT10 的 Windows OS build 为 19045。下列操作均通过安装态 MCP，在会话 `session-e8d4ca21-460f-4127-9c97-dff2c93bff0d` 内完成。

| 验收项 | 实机结果 |
| --- | --- |
| 连接与目标 | `session.open` 返回 `active / connected`。`vertarget` 返回 `Windows 10 Kernel Version 19041 MP (2 procs) Free x64`。目标登记为外部内核，worker 运行在调试主机。 |
| 暂停 | 初始停止后执行 `g`。DbgEng 又报告一次初始断点，再次 `g` 后 NT10 恢复 SSH 响应。`session.interrupt` 命中运行批次 5，`session.get` 确认目标为 `stopped`，归档事件记录同一批次的 `0x80000003`。此时 NT10 未返回 SSH 握手标识。 |
| 处理器与调用栈 | `!irql` 返回处理器 `0x0`、IRQL `2 (DISPATCH_LEVEL)`。`k` 返回 4 帧，栈顶为 `nt!DbgBreakPointWithStatus`，其余帧保留地址。 |
| 恢复与关闭 | `g` 后，DbgEng 报告 `running`，NT10 恢复 SSH 响应并上报新心跳。`session.close` 返回 `success`，会话为 `closed / disconnected`，关闭后再次收到 SSH 响应和新心跳。暂停状态下的关闭请求按预期被拒绝，会话仍可执行 `g`。 |
| 关闭后读回 | `execution.list` 返回 11 条记录，其中 10 条成功、1 条为预期拒绝。`execution.get` 可定位 `vertarget`、`.lastevent`、`!irql` 和 `k`。`execution.read` 以 80 字节为页完整读回，逐字节与实时输出一致。`session.read` 可读回原生输出与停止事件。 |

首次实测中，NT10 已恢复运行，但 DbgEng 未响应 `DEBUG_INTERRUPT_EXIT`，关闭请求一直等待。修正后，正常关闭要求 DbgEng 已观察到目标运行，且该运行批次没有待确认的中断。关闭会结束调试主机上的专用 worker。最后一次观测与 worker 退出之间仍可能遇到目标自发停止，因此实机验收在关闭前后均核对 NT10 的 SSH 响应和心跳。本轮未验证持久断点清理或活动 KDNET 链路异常中断。[微软 KD 关闭说明](https://learn.microsoft.com/en-us/windows-hardware/drivers/debugger/ending-a-debugging-session-in-kd)

实机验收使用当时包含本机内核探针的工作区版本。该版本的 `cargo test --workspace` 通过 268 项，并使用 MSVC 构建 release，通过 MCP 更新并重启控制端服务，`service.health` 返回 `0.4.0 / ok`，安装目录四个文件的 SHA-256 与 release 一致。验收后已移除临时防火墙规则和密钥文件。实机证据和工程日志保存在 `temp/iteration-7-kdnet-validation/`。见[迭代计划](../PLAN.md)。
