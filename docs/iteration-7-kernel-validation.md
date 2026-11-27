# Windows 内核调试验收记录

2026-11-27 在 Windows 10 测试机 NT10 上验证了 DbgAtlas 的本机内核读取。测试期间操作系统持续运行。

| 检查 | 实机结果 |
| --- | --- |
| 目标环境 | Windows 报告 OS build 19045。当前启动项为 `debug Yes`，调试传输配置为 `NET`。 |
| 独立对照 | 在 NT10 上运行 Windows SDK 的 `kd.exe -kl`，执行 `vertarget` 后退出，返回码为 0。 |
| DbgAtlas 默认运行时 | 在 NT10 上运行 `dbgatlas --json native kernel-info`，返回码为 0，结果的 `target` 为 `local_kernel`。 |
| 指定运行时 | 通过 `--dbgeng-dir` 指定 Windows SDK 的 x64 调试器目录，返回码为 0。上述三次的内核版本行均为 `Windows 10 Kernel Version 19041 MP (2 procs) Free x64`。 |
| 工程回归 | CLI、DbgEng safe wrapper 及 sys binding 共 25 项测试通过。新增用例核对 C ABI 拒绝空值和相对运行时目录。 |
| 安装与产物 | 使用 MSVC 构建 release，通过 MCP 更新并重启控制端服务。`service.health` 返回 `0.4.0 / ok`，安装目录四个文件的 SHA-256 与 release 一致。NT10 上临时验证的 CLI 和两份 adapter DLL 也与同一 release 的 SHA-256 一致，验证后已清理。 |

该命令在执行它的机器上检查内核，需要能够打开本地内核调试器的账户和 Windows 调试运行时。DbgAtlas 核对 DbgEng 返回的 `DEBUG_CLASS_KERNEL` 和 `DEBUG_KERNEL_LOCAL` 后才执行 `vertarget`。本次通过 SSH 启动 CLI，内核查询由 NT10 上的 DbgEng 完成。参见[微软本地内核调试说明](https://learn.microsoft.com/en-us/windows-hardware/drivers/debugger/performing-local-kernel-debugging)。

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

`cargo test --workspace` 通过 268 项。使用 MSVC 构建 release，通过 MCP 更新并重启控制端服务，`service.health` 返回 `0.4.0 / ok`，安装目录四个文件的 SHA-256 与 release 一致。验收后已移除临时防火墙规则和密钥文件。实机证据和工程日志保存在 `temp/iteration-7-kdnet-validation/`。见[迭代计划](../PLAN.md)。

## 异常断线复验

2026-11-27，经宿主机 UAC 确认后建立临时 UDP 50000 入站规则。只放行 NT10 的 SSH 地址 `10.0.9.99` 时，安装态 MCP 等待 DbgEng 初始事件超时。核对 VMware DHCP 租约后，规则加入同一 NT10 网卡的租约地址 `10.0.9.135`。再次打开会话时成功收到初始事件，并用 `vertarget` 确认目标。

| 故障场景 | 实机结果 |
| --- | --- |
| 阻断 KDNET 入站 UDP 30 秒 | 只切换该 worker 的临时规则，NT10 的 SSH 仍可用。7 次 MCP 采样均显示 `connected / running`，目标状态的 `observed_at` 和运行代次均沿用故障前的值。 |
| 恢复 UDP | 同一会话的 `session.interrupt` 命中原运行代次，收到新的停止事件 `0x80000003`。`vertarget` 返回内核版本，执行 `g` 后 NT10 恢复运行。 |
| VMware 挂起约 20 秒 | VMware 将 NT10 移出运行列表，SSH 端口无法连接。10 次 MCP 采样仍显示 `connected / running`，`observed_at` 未更新。恢复虚拟机后，SSH 和节点心跳恢复。 |
| 关闭和清理 | `session.close` 返回 `success`，清理状态为完成。关闭后按执行 ID 读回 `vertarget` 的完整输出。宿主机已删除两次测试使用的临时防火墙规则，并确认规则和临时密钥文件已清除。 |

KDNET 恢复验证通过，断线状态识别未通过。在两个故障观察窗口内，MCP 都继续返回故障前的连接和目标状态。会话记录见 `temp/i7-windbg-history-20261127/evidence-90c3aed4.json`，VMware 与 SSH 端口的独立观测见同目录的 `kdnet-vmware-observer.json`。

## 观测过期修复

KDNET 目标观测过期后，当前连接与目标状态改为 `unknown`，并保留 `last_known` 和 `observed_at`。最近 10 秒内的目标事件用于确认链路。DbgEng 报告的继续状态可更新目标状态，仍沿用最近一次目标事件的有效期。新停止事件按原生回调时间登记，引擎等待超时产生的状态变化不刷新观测。宿主机上的 worker 和显式中断入口继续可用。

MSVC release 已构建并通过 MCP 更新安装态服务。安装目录四个程序文件的 SHA-256 与 release 一致，`service.health` 返回 `0.4.0 / ok`，DbgEng adapter ABI 为 `0.9.0`。`cargo test --workspace` 通过 270 项。

2026-11-27，使用安装态 MCP 在 NT10 上复验以下两种场景。每种场景均在原会话内解除故障并确认恢复。

| 故障场景 | 修复后实测 |
| --- | --- |
| 阻断 KDNET 入站 UDP 30 秒 | NT10 的 SSH 保持可用。观测过期后，`session.get` 和 `session.list` 均返回 `unknown / unknown`，保留 `last_known: running`、原 `observed_at` 和运行代次。放行 UDP 后，显式中断收到新的停止事件，`vertarget` 读取成功。 |
| VMware 挂起 20 秒 | NT10 从 VMware 运行列表消失，SSH 端口无法连接。观测过期后，连接和当前目标状态均为 `unknown`，保留挂起前的 `running` 和 `observed_at`。恢复虚拟机后，SSH 恢复，显式中断确认新的 `stopped`。`vertarget` 读取成功，执行 `g` 并关闭会话后仍能完整读回输出。 |

对照试验确认，健康但没有新目标事件的会话也会过期。已暂停目标过期后保留 `last_known: stopped` 和原 `observed_at`。本地 `.echo` 和过期后的 `g` 均未刷新观测，后续显式中断收到目标停止事件后才更新。复验结束后，NT10 恢复运行并上报心跳，临时防火墙规则和密钥文件均已删除。UDP 和挂起两项会话证据分别保存在 `temp/i7-windbg-history-20261127/evidence-6cc402ca.json` 和 `temp/i7-windbg-history-20261127/evidence-66fe892c.json`。

## 带断点的普通关闭

2026-11-27，在 NT10 用来宾探针触发 `nt!NtQueryInstallUILanguage` 上的软件断点。旧版本的 `session.close` 在保留启用断点时返回成功。关闭后，同一个探针再次调用该函数时未能完成，重新连接调试器并继续目标后才返回。证据见 `temp/i7-windbg-history-20261127/evidence-d35b0c31.json`。

修复后，普通关闭要求最近确认的运行观测仍然有效。worker 在进入事件等待前检查断点，经独立控制通道核对本轮继续事件与断点变更。NT10 上的专项复验覆盖了以下行为。

- 会话收到断点命中事件，继续运行后探针返回。断点仍启用时，`session.close` 返回拒绝，会话保持 `active`。
- 观测超过 10 秒后，连接和当前状态均为 `unknown`，普通关闭仍被拒绝。显式中断收到新的停止事件。
- 执行 `bc 7` 后，`bl` 已无该断点。执行 `g` 后普通关闭成功。此后独立触发同一个探针即返回成功，重新连接检查时也未见该断点。

最终 MSVC release 的 worker 协议为 v10，DbgEng adapter ABI 为 `0.10.0`。通过 MCP 更新和重启安装态服务，四个程序文件的 SHA-256 与 release 一致，`service.health` 返回 `0.4.0 / ok`，`cargo test --workspace` 通过 270 项。断点专项证据见 `temp/i7-windbg-history-20261127/evidence-b1bc9107.json`。[微软 KD 关闭说明](https://learn.microsoft.com/en-us/windows-hardware/drivers/debugger/ending-a-debugging-session-in-kd)

最终安装态再次通过 UDP 阻断 30 秒和 VMware 挂起 20 秒复验。两种场景均保留过期前的状态和时间，故障解除后均在原会话内恢复控制。关闭后按执行 ID 读回完整的 `vertarget` 输出。已核对临时防火墙规则和密钥文件都已删除。证据见 `temp/i7-windbg-history-20261127/evidence-6ca1a2c1.json`。
