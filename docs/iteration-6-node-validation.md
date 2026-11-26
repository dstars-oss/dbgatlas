# Windows 节点部署和注册验收

2026-11-26，控制端为已安装的 DbgAtlas 服务。测试节点为另一台 Windows 10 专业版主机。控制端在选定网卡的 TCP 7333 上提供 TLS 接入，RPC、MCP 和管理页面使用各自原有的 loopback 地址。

| 场景 | 验证方法与结果 |
| --- | --- |
| 下载与安装 | 本机管理页签发独立安装包。节点通过 HTTPS 下载，使用从本机取得的证书验证服务端；两端 ZIP 的 SHA-256 相同。解压安装后，SCM 显示 `DbgAtlasNode` 为 Running、Auto、LocalService。实机测试借用已有 SSH 登录启动安装程序，产品安装与心跳均无 SSH 或 VMware 依赖。 |
| 注册与状态 | 安装态 MCP `environment.list` 和管理页显示同一环境 ID、主机名及远端来源 IP。停止客户端后在线状态过期，启动后以原身份上报新的心跳。最终关闭用于启动安装的 SSH 连接后，控制服务继续观察到同一环境的心跳时间递增。 |
| 控制服务重启 | 通过已连接的 MCP `service.update(restart=true)` 更新并重启控制服务，核对 `service.health`、环境 ID 及新心跳时间。 |
| 撤销 | 通过管理页面撤销测试节点后，环境列表随即移除记录，远端 `node check` 使用原有安装凭据收到拒绝。 |
| 卸载和重新接入 | 首次卸载出现 Windows 错误 5，现场可见 SCM 条目已删除、六个安装文件仍在。修正卸载顺序并加入短时文件占用重试后，用新包清理该残留。再次安装、从运行状态卸载、生成独立安装包重新注册均成功，最终只保留新节点。 |

专项回归覆盖一次性邀请、过期、同一身份换密钥、服务重启后尚未收到心跳、撤销后重试、端口暂时被占用、卸载时文件被占用，以及远端环境选择器在本机 worker 创建前被拒绝。`cargo test --workspace` 通过 260 项。MSVC release 构建完成，四个安装态程序文件与 release 的 SHA-256 一致。

本机证据位于 `temp/node-enrollment-validation/`。其中 `workspace-final.log` 和 `release-final.log` 为工程验证，`payload.json` 记录安装文件比对；`offline.json`、`node-restart.json`、`controller-restart.json` 和 `revoked.json` 记录状态变化，`nodes-online.png` 为浏览器实测页面，`final-enrollment.json` 记录最终接入环境。

注册阶段只停启服务，未重启整台 Windows 主机。

## Windows Dump 会话验收

控制端和 Windows 10 节点 NT10 使用相同的 MSVC release。通过管理页安装包更新已配对的节点，保留原环境 ID。两端输入为相同的 13,664 字节 minidump，SHA-256 为 `90013ce700d6a43c1c2bb70257950ee3159f47cb9e408a2c40eaa3b26653fc1f`。安装态 MCP 对两端依次执行 `r rip`、`r`、`k`、`lm`、`~`，由 `execution.read` 取回原始文本。

| 场景 | 实机结果 |
| --- | --- |
| 会话和进程归属 | 控制端记录后端为 NT10 的环境 ID。NT10 的操作系统确认 worker PID 8580 的父进程为节点服务 PID 8968。正常关闭后该 worker 退出。 |
| 输出对照 | 两端 `r rip` 都返回 `rip=00007ffdae0f64a4` 和换行，21 字节。两端的 `~` 输出等长。控制端有匹配的 PDB，栈中能看到 `ntdll!NtReadFile`；NT10 的输出为 `ntdll+0x1664a4`，并报告部分模块缺少符号。 |
| 执行后切断连接 | 暂时阻止这一个测试会话写入回执。在 NT10 确认 worker 已写出本次输出、中心执行尚未结束后，关闭节点 TLS 监听，MCP 观察到会话断线。恢复工作区和同地址监听后，原执行 ID `op-952e327a-bd8e-4eee-bb79-68e5f85d404a` 成功；worker PID、原始文件写入时间和 SHA-256 均保持一致。 |
| 关闭后与重启后读取 | 正常关闭会话后仍可分页读回。通过已连接的 MCP 更新并重启控制服务，`service.health` 正常。原执行 ID 的 `execution.get` 返回 `historical=true` 和 `success`，`execution.read` 以 8 字节预算读完后与断线前的内容一致。 |
| 节点重启 | 打开另一个 Dump 会话后重启节点，旧会话变为 `failed/disconnected`。随后可关闭这条记录，保留旧 worker 清理尚未核实的信息。 |

回归用例注入回执目录不可写、ACK 丢失、节点更换实例，以及回执已登记但终态尚未写入的故障。工作区中的验收数据位于 `temp/dump-session-acceptance/run-759943b72e7d/`，`evidence.json` 记录两个会话、每条命令的执行 ID、长度及摘要，`controller-restart.json` 记录控制服务重启后的读取。最终 `cargo test --workspace` 通过 266 项，四件套 MSVC release 与控制端安装目录逐文件 SHA-256 一致。此轮实机验证覆盖离线 minidump，远端 live attach、launch、ETW 和 TTD 仍待实现。
