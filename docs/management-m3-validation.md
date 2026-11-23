# M3 故障与安装态验收

2026-11-23，Windows x64，代码基线为 `e241101` 加本轮工作树改动。迭代 4、5 的 M3 验收通过。

## 故障场景

| 场景 | 操作与观察结果 |
| --- | --- |
| 执行中服务异常退出 | 对合成 Dump 执行带延时的原生命令。观察到 DbgEng 已进入 `executing` 且中心库查询为 `running` 后，强制终止独立服务进程。重新打开同一库后，能按原执行 ID 和命令查回唯一的 `unknown` 记录。服务实例变化，活动会话为零，原始历史没有新增执行或重放记录。 |
| 归档中断 | 在独立测试项目中让 `transcript.log` 的追加打开失败。命令已执行成功，`output_error` 指向失败文件，`output_complete=false`。已发布的 raw 文件可按原引用读取，生产执行 ID、命令结果和归档错误在重启后均可查询。 |
| 输出丢失与截短 | 截短已登记 raw 文件，`execution.read` 返回 `gap=true`、`complete=false`，历史输出查询报告长度差异。移走完整文件并留下同名 `.part` 后，完成态读取报告缺口。管理页读取缺失文件报告具体错误。安装态把完整文件原位恢复后可按原引用读取。 |
| 派生索引重建 | 在已退出的独立服务测试库中删除全部六个显式二级索引。用同一 release 启动新服务，六份索引定义恢复，与故障前一致。五张业务表按 rowid 顺序计算的逐表内容摘要不变，SQLite 完整性检查返回 `ok`。按执行和状态筛选、原始历史、产物来源及原始输出的查询均通过。服务测试另验证含实际引用记录的使用方列表在重建前后一致。 |

独立进程实验可从仓库根目录运行：

```powershell
.\script\build-release-install.ps1 -BuildOnly
python .\script\test-history-recovery.py
```

脚本生成自己的合成 Dump、工作区、数据库和 loopback 服务。故障注入仅作用于本次创建的文件和子进程。本次记录在 `temp/history-recovery-0d2b99628264/result.json`，执行中退出的记录为 `op-8d2d7aa6-abd0-4d1a-b974-44e10cf90348`。

## 安装态回归

- MSVC release 经维护脚本构建。通过 Codex 已连接的 MCP 调用 `service.update(restart=true)`，更新源为仓库的 `target/release`。安装目录中两个 EXE 和两个 DLL 的 SHA-256 与构建产物逐一相符。
- 安装服务启动短生命周期的 cmd.exe，执行两条不同的 `.echo`。一条在 raw 发布后阻断 transcript 归档，另一条归档成功后临时移走 raw。MCP、安装版 CLI 和 Chrome 管理页均能定位原操作。浏览器显示了归档错误、可读的已发布输出及其生产者，也显示了另一条记录的文件读取错误。已恢复测试文件。
- 另一次安装态合成 Dump 打开长时间停在 opening，正常关闭请求等待该操作。通过 MCP 再次更新并重启后，原打开和关闭操作在历史中均显示 `unknown`，浏览器可展开退出前的状态更新。该次验收时未定位原因，后续使用原件完成了下文的专项复验。安装态命令与输出验证使用上面的 cmd.exe 会话；执行中硬退出使用独立服务。
- 最终健康检查为 `0.4.0 / ok`，服务实例已变更，活动会话数与系统中剩余的 dbgatlas-worker.exe 数均为零。安装态证据位于 `temp/m3-validation/` 的 `installed-mcp.json`、`cli-hashes.json` 和 `browser-summary.json`。浏览器三项检查通过，未观察到 JavaScript 异常。

## 工程验证与范围

服务及工作区库测试 158 项通过，随后 `cargo test --workspace` 全部 255 项通过。覆盖同批产物登记失败时回滚、旧快照拒绝发布新引用、批量命令传播归档错误、关闭后流文件缺失与截短，以及索引重建后的产物使用方查询。相关日志为 `temp/m3-validation/narrow-final.log` 和 `workspace-final.log`。

故障实验使用进程终止、文件操作和独立库的索引移除。物理断电、磁盘满、SQLite 业务表损坏恢复和大型工作区性能未在本轮实测。文件长度检查无法识别等长内容替换。

## 安装态用户 Dump 打开延迟复验（2026-11-23）

原件为 `temp/history-recovery-4029d2f6cd6b/fixture.dmp`，13,664 字节，修复前后 SHA-256 均为 `90013CE700D6A43C1C2BB70257950EE3159F47CB9E408A2C40EAA3B26653FC1F`。测量使用 Windows 安装服务和默认 LocalSystem worker。在同一项目打开原路径，每次新建会话，按中心库受理时间至首次成功更新的时间差统计。

| 版本 | 打开耗时 | 结果 |
| --- | --- | --- |
| 修复前 | 287.402 秒 | worker 约 0.6 秒即写入 ready 事件，服务等待携带状态快照的启动回复；最终打开成功。 |
| 修复后 | 0.330、0.190、0.184 秒 | 三次均进入 active，目标状态为 offline；线程索引为 0，可选栈帧索引为空。`r rip` 均返回 `00007ffdae0f64a4`，三次均正常关闭。 |

**原因。** 独立探针使用安装 payload 中的同一版 DbgEng、同一 Dump 和受控的本机 HTTP 符号服务器。一次测量中，`OpenDumpFileWide` 和首次 `WaitForEvent` 分别耗时 17 和 25 毫秒，执行状态及线程查询均已返回。令符号服务器暂缓应答，探针停在 `IDebugSymbols3::GetCurrentScopeFrameIndex`；恢复应答后观察到 `ntdll.pdb` 和 `kernelbase.pdb` 请求。worker 在回包前同步取这项可选信息，把符号查找耗时计入了 opening。

**修复与回归。** 被动快照按当前 DbgEng 目标类型识别 Windows 用户态小型和标准 Dump，跳过可能触发符号加载的栈帧查询。安装态 `.sympath` 仍显示原有的 `srv*D:\Symbols*https://msdl.microsoft.com/download/symbols`。冷缓存、同一原件的回归探针在打开及 `.echo` 时未产生 PDB 请求，显式执行 `.reload /f ntdll.dll` 后捕获到 ntdll PDB 请求。真实进程启动和 TTD 回放另在独立服务中验证了打开、寄存器读取与关闭，本次 TTD 的 DbgEng qualifier 为 2，原件 Dump 的 qualifier 为 1024。

MSVC release 通过已连接 MCP 执行 `service.update(restart=true)` 更新，安装的四个文件与 release 哈希一致；`cargo test --workspace` 共 255 项通过。逐调用记录、前后操作历史、安装哈希在 `temp/dump-opening-1795407382065/`；可在仓库根目录执行以下命令复验符号请求及 M3 故障场景：

```powershell
python .\script\test-history-recovery.py --dump .\temp\history-recovery-4029d2f6cd6b\fixture.dmp
```
