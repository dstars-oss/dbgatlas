# 能力基线与后续规划

[架构规格](architecture.md)及其关联专题文档定义 DbgAtlas 的系统设计、资源模型与接口契约。本文汇总当前已实现的能力基线、对应代码模块及后续规划方向。

## 当前能力基线

| 领域 | 当前实现 | 主要代码位置 |
| --- | --- | --- |
| 服务入口 | 单一 loopback listener 暴露 `/rpc` 与 `/mcp`，免认证并保留浏览器 `Origin` 校验 | [rpc_http.rs](../crates/dbgatlas-service/src/service/rpc_http.rs) |
| 管理页面 | 独立 loopback listener（默认 `127.0.0.1:7332`），提供只读工作区/会话/执行/产物浏览与受控文本读取，前端资源内嵌 | [management.rs](../crates/dbgatlas-service/src/service/management.rs)、[管理页面](management-ui.md) |
| API 注册表 | 统一方法注册表同时驱动 JSON-RPC 路由与 MCP 工具 | [method_registry.rs](../crates/dbgatlas-service/src/method_registry.rs) |
| 会话与执行协调 | 服务持有已受理执行、有限等待、同实例请求键去重、`session.*` / `execution.*` 主接口与兼容别名 | [execution.rs](../crates/dbgatlas-service/src/service/execution.rs)、[执行与交互契约](execution-interaction.md) |
| Windows 调试执行 | 每会话专用 DbgEng worker，采用独立 loopback TCP 连接承载 v10 JSONL 命令/事件、控制通道与存活监控；支持文件、启动、显式 `invasive`/`noninvasive` 附加与双机 KDNET | [host_debug.rs](../crates/dbgatlas-service/src/service/host_debug.rs)、[工作进程模型](worker-model.md) |
| 远端 Windows 节点 | 管理页签发一次性安装包，节点通过出向 TLS 注册并上报心跳；支持只读 Dump 诊断、`--native-debug` 用户态调试、单机/批量命令、文件传输与回环 TCP 转发 | [远端节点](remote-nodes.md) |
| Linux GDB 后端 | 每会话独立 GDB/MI 子进程，支持本机启动与显式侵入式附加、原生控制台命令、运行代次中断与持久化输出 | [Linux GDB 后端](gdb-backend.md) |
| 命令输出与游标 | 原始输出预览、实时/归档连续 UTF-8 游标读取与独立会话流；产物保留来源会话与执行归属 | [output_read.rs](../crates/dbgatlas-service/src/service/output_read.rs) |
| ETW 录制 | 专用录制 worker 持有 `NativeEtwController`、原生会话与实时消费者；服务负责准入与最终产物登记 | [host_recording.rs](../crates/dbgatlas-service/src/service/host_recording.rs)、[录制模型](recording-model.md) |
| TTD 录制与回放 | 专用 worker 管理身份 helper、recorder、停止工具与归档；helper 握手与 Job 保护清理；回放可溯源至原始录制与元数据 | [recording_support.rs](../crates/dbgatlas-service/src/service/recording_support.rs)、[录制模型](recording-model.md) |
| 持久化与历史 | 服务级中心 SQLite 目录与 format-2 工作区目录；按稳定目标身份支持跨会话历史查询；打开目录时可自动重建缺失的二级索引 | [history.rs](../crates/dbgatlas-workspace/src/history.rs)、[工作区模型](workspace-model.md) |
| 通用适配层 | 同步调用与产物登记基础契约 | [adapter](../crates/dbgatlas-adapter/src/lib.rs)、[core](../crates/dbgatlas-core/src/lib.rs)、[适配模型](adapter-model.md) |
| 安装与更新 | Windows MSI / SCM 服务、隔离运行时 payload 与 `service.update` 在线更新 | [安装配置指南](install-configuration.md) |

### 本机 Windows 调试与录制

- **用户态调试与 Dump**：支持用户态 Dump 分析、进程启动以及显式 `invasive`/`noninvasive` 附加。Windows 用户态小型和标准 Dump 的被动状态快照跳过可选栈帧索引查询，避免在打开或观测会话时触发隐式栈符号加载。
- **内核调试**：
  - `dbgatlas native kernel-info` 可在允许本机内核调试的账户下验证本机内核目标类型并执行 `vertarget`，支持通过 `--dbgeng-dir` 指定运行时目录。
  - 双机 KDNET 通过 `session.open`（`target.kind: "kdnet"`）在调试主机启动专用 DbgEng worker。KDNET 仅将最近 10 秒的目标观测作为当前状态，过期后显示 `unknown` 并保留 `last_known` 与 `observed_at`；普通关闭要求运行观测仍有效且当前运行未保留启用断点，否则需先中断、`bc` 清除断点并 `g` 恢复后再关闭。详见[环境与会话模型](environment-session-model.md)。
- **录制与回放溯源**：支持 ETW 实时事件采集、CPU sampling 与 TTD 录制；在工作区通过已登记的 `.run` 产物引用打开回放后，可通过 `history.query(action="provenance")` 查回录制会话、生产执行及 `recording.json` 采集元数据。详见[工作区模型](workspace-model.md#从回放查录制)。

### 远端 Windows 节点

- 节点通过本地管理页生成的一次性安装包部署，以 Windows 服务主动建立出向 TLS 连接到控制端；控制端将已注册环境持久化到中心 SQLite，并通过 `environment.list` 暴露别名、分组、标签、能力清单与心跳状态。
- 默认安装节点提供 `dump.diagnostics.v1` 五项只读 Dump 诊断；使用 `--native-debug` 安装的节点额外声明 `debug.user_mode.v1`，支持远端 Dump 原生命令、进程启动与附加、断点、单步、继续、中断及取消。
- 管理员显式启用节点操作后，支持单机命令执行（`environment.exec`）、带 SHA-256 校验的单文件上传/下载（`environment.upload` / `environment.download`）、固定目标清单并发批量执行（`environment.exec_many`）以及控制端回环 TCP 转发（`environment.tunnel.*`）。连接中断期间节点保留执行回执，重连后按原执行 ID 核对结果。详见[远端节点](remote-nodes.md)。

### 本机 Linux 调试

- 在 Linux 主机运行 `dbgatlas service run` 即可通过与 Windows 相同的 `session.*` / `execution.*` 与 MCP/CLI 入口驱动本机 GDB/MI 后端。
- 当前支持单活动 inferior、all-stop 模式、进程启动与显式侵入式附加、断点、继续、按运行代次校验的中断、栈与内存检查及服务重启后的输出读回。详见[Linux GDB 后端](gdb-backend.md)。

### 交互、生命周期与持久化边界

- **专用 worker 与进程所有权**：活动会话绑定单一专用 worker，不池化、不复用、不迁移。正常关闭保留外部与默认目标；强制清理仅在保留句柄核对本机进程创建证据后处理平台自启进程。失败的清理保持可见且可重试。
- **有限等待与状态分离**：动作默认等待 1000 ms、观测默认 0 ms、上限 30000 ms；等待到期或客户端断开不取消业务执行。忙会话直接拒绝新普通命令而不排队。取消走协作通道、目标中断走带运行代次的独立控制通道，控制受理结果与原执行终态分离。
- **无状态 HTTP MCP**：支持 `2024-11-05`、`2025-03-26` 与 `2025-06-18` 协议协商；`2025-06-18` 返回 `structuredContent` 与精简导航摘要，旧版本保留完整 JSON 文本。不声明 Tasks、SSE 或服务端推送通知；取消通知不触发业务取消。
- **中心目录与工作区文件**：中心 SQLite 保存已登记工作区、会话、执行、产物及目标身份索引，完整命令输出与事件流保留在项目工作区文件。项目目录临时离线时历史元数据与溯源仍可查询；服务重启不恢复活动调试现场，历史未完成执行投影为 `unknown`。

## 后续规划方向

以下方向尚未纳入当前实现，按实际需求独立评估和推进：

- **远端节点录制与采集**：将 ETW 与 TTD 录制能力扩展到已注册远端节点。
- **虚拟化管理**：分阶段独立设计，先覆盖 VM 发现与启停，再处理快照恢复以及旧会话、执行和状态观测的失效语义。
- **更多平台与调试后端**：按需评估 Linux 内核调试、LLDB、跟踪与性能工具（如 perf、ftrace、eBPF、drgn）及跨平台录制回放，不为凑齐平台矩阵提前实现。
- **管理页面与 AI 协作增强**：将管理页面的交互式控制、人工/AI 接管、自动摘要与历史缓存复用分别立项推进。
