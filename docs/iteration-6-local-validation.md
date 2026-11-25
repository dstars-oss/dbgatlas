# 迭代 6 本机 worker TCP 验收

## 存活连接迁移复验（2026-11-25）

命令、控制和存活监控均使用独立的 loopback TCP 连接。已移除本机 worker 命名管道实现、启动参数及对应参数测试。连接双方核对 Windows TCP 连接表四元组对应的对端 PID。worker 校验服务发出的协议版本。

- `cargo test --workspace` 通过 255 项。MSVC release 构建及已连接 MCP `service.update(restart=true)` 通过，四个安装文件与 release 的 SHA-256 一致。
- 安装态使用 `active_interactive_user` 启动自建目标，Windows 连接表确认服务和同一 worker 间存在三条 loopback TCP 连接。原生命令、输出分页、独立取消和中断、断点及正常关闭通过。另用默认 LocalSystem worker 核对同一合成 Dump 的 `r rip`，完成 ETW 启停和 TTD 录制回放。
- 在独立开发态服务执行长命令时终止服务，按 PID 和创建时间预先持有的进程句柄确认 worker 和自启目标均退出。新旧实现的单次对照均约 5 秒。M3 历史及归档故障回归通过。

证据目录为 `temp/iteration6-pipe-cleanup-20261125/`，包括 `workspace-final.log`、`release-final.log`、`installed-hashes.json`、`loopback-sockets.json`、`watchdog-final.log`、`watchdog-baseline.log` 和 `history-recovery.log`。

## 首次迁移验收（2026-11-25）

2026-11-25，Windows x64。控制服务与专用 worker 的命令/响应/事件和中断/取消分别走独立的 IPv4 loopback TCP 连接。Windows 存活管道用于启动时核对对端进程、交付一次性握手凭据和运行期间的进程监管。调试和录制继续使用现有 MCP、RPC 与 CLI 接口。远端节点接入、跨主机断线核对和产物传输进入迭代 6 的下一阶段。

### 工程验证

- `cargo fmt --all -- --check`、`cargo test --workspace` 通过，共 257 项测试。传输检查覆盖错误通道凭据被拒绝、超长或截断的 JSONL 帧被拒绝，以及迟到响应、异步事件和连接断开的独立处理。
- 使用 VS 2026 自带的 CMake、MSVC toolchain 执行 `script/build-release-install.ps1 -BuildOnly`，四个 release payload 文件完整。通过已连接的 MCP `service.update(restart=true)` 更新后服务实例已变更，四个安装文件的 SHA-256 均与 release 一致。
- 用已知合成 Dump 运行 `script/test-history-recovery.py --dump .\temp\history-recovery-4029d2f6cd6b\fixture.dmp`。独立服务异常退出、执行状态 `unknown`、归档中断、输出缺失和索引重建场景通过。

### 安装态验证

| 场景 | 实测结果 |
| --- | --- |
| 动态调试与传输 | 使用 `active_interactive_user` 启动自建 fixture。系统连接表确认安装服务与同一 worker 之间有两条 `127.0.0.1` TCP 连接。执行原生命令、流式与分页读取、断线后按请求 ID 复核、继续到断点均通过。执行中取消和目标运行时中断分别通过，正常关闭后目标仍存活，原输出仍可读。 |
| 用户态 Dump | 通过 Codex 已连接的 MCP，用默认 LocalSystem worker 打开与 M3 相同的合成 Dump，`r rip` 返回 `00007ffdae0f64a4`，关闭后仍能读回完整结果。执行 ID 为 `op-bc63e3fc-733f-451b-ab04-db6ab6d3bf6d`。 |
| ETW | 使用 `process`、`thread`、`file` 预设启动、查询并停止录制，状态为 `stopped`，已登记并落盘 `.etl`。录制 ID 为 `recording-e4897c7c-8da0-4ca6-98f9-f8d04047a505`。 |
| TTD | 通过 MCP 录制自启动目标，状态为 `completed` 并生成 `.run`。用安装版 CLI 打开该产物、执行 `r rip`、读取输出并关闭。录制 ID 为 `recording-b95bec8a-f819-4912-96de-1b7c59f2faca`。 |

验收结束后，安装服务返回 `0.4.0 / ok`，活动会话、会话 worker 及测试目标均为零。

本地证据位于 `temp/iteration6-local-tcp-20261125/`，包括 `workspace-final.log`、`release-final.log`、`installed-hashes.json`、`loopback-sockets.json`、`summary.json`、`history-recovery.log` 和 `installed-ttd-replay.json`。对应设计见[工作进程模型](worker-model.md)，后续范围见[迭代计划](../PLAN.md)。
