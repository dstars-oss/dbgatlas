# DbgAtlas 架构规格

DbgAtlas 是面向 AI 的原生调试与采集平台，提供统一的原生命令执行、会话管理、状态观察、中断控制以及跨会话历史查询。Windows 覆盖本机用户态调试、Dump/TTD 回放、ETW/TTD 录制、KDNET 内核调试以及 Windows 远端节点；Linux 通过原生 GDB/MI 接入同一套会话与执行契约。

IDA 静态分析由外部工具承担；调试所需的符号、类型、局部反汇编和地址信息在平台范围内。

## 文档分工

- 本文定义总体职责分层、三位置模型与模块边界。
- [环境与会话模型](environment-session-model.md)定义环境、目标绑定、会话状态与 KDNET 语义。
- [原生执行与可靠交互](execution-interaction.md)定义 `session.*` / `execution.*` 契约、有限等待、取消/中断、游标输出读取和 MCP 协议映射。
- [后端执行边界](adapter-model.md)定义后端、native adapter、transport 与 worker 的契约边界。
- [专用工作进程与生命周期](worker-model.md)定义进程所有权、本机 IPC、异常清理与节点 worker 监管。
- [Windows 远端节点](remote-nodes.md)定义节点部署、TLS 接入、远端 Dump/用户态调试、节点命令、文件传输与 TCP 端口转发。
- [Linux GDB 后端](gdb-backend.md)定义 Linux 本机 GDB/MI 后端的使用与控制语义。
- [原生 FFI 边界](native-ffi.md)定义自有 Windows C++ native adapter 的 C ABI 与线程约束。
- [运行时模型](runtime-model.md)、[工作区模型](workspace-model.md)、[录制模型](recording-model.md)、[本机管理页面](management-ui.md)和[安装配置指南](install-configuration.md)分别维护运行时、持久化、采集、管理界面与部署配置；[能力基线与规划](roadmap.md)概述当前能力与后续方向。

## 职责分层

![DbgAtlas 运行时架构](runtime-architecture.png)

[可编辑运行时架构图](runtime-architecture.drawio)

```mermaid
flowchart TB
  CLIENT["AI (MCP) / CLI / 管理页面"] --> SERVICE["服务入口：HTTP RPC / MCP / 管理端路由"]
  SERVICE --> CONTROL["控制层：环境、会话、执行协调与生命周期"]
  CONTROL --> HISTORY["中心 SQLite 与 Analysis Workspace"]
  CONTROL --> CONNECTION["后端连接边界：本机 IPC / Windows 节点 TLS"]
  CONNECTION --> BACKEND["执行侧：原生命令、真实状态与进程管理"]
  BACKEND --> ENGINE["调试引擎 / 采集器 (DbgEng / GDB / ETW / TTD)"]
  ENGINE --> TARGET["本机目标 / 原生远程目标 (KDNET) / Dump / 回放"]
```

- **服务入口**：在同一本机 loopback HTTP listener（默认 `127.0.0.1:7331`）暴露 `/rpc`（JSON-RPC）和 `/mcp`（Streamable HTTP MCP），在独立 loopback listener（默认 `127.0.0.1:7332`）提供本机管理页面。
- **控制层**：负责环境选择、会话建立、执行准入、有限等待、输出归档和生命周期编排。CLI、MCP 和管理页面复用同一平台控制实现。
- **连接边界**：在本机使用专用 worker loopback TCP IPC，在远端 Windows 节点使用独立 TLS 接入；传输断线不直接解释为目标退出。
- **执行侧**：负责所在环境的引擎加载、进程身份核对、原生命令执行、事件消费和真实状态回报。

## 三个位置与远程拓扑

控制端位置、后端进程所在环境、目标所在环境分别表达。本机提供默认环境别名 `local`，但不是所有路径和 PID 的全局解释空间；路径和 PID 始终归属其所在环境。

- **本机后端与本机目标**：控制服务在本机启动专用 worker，直接执行 Windows DbgEng/ETW/TTD 或 Linux GDB/MI。
- **Windows 远端节点**：节点安装 `DbgAtlasNode` 服务后，通过独立 TLS 监听主动连接控制服务并上报心跳与能力。节点在本地启动会话专用 worker，支持受限 Dump 诊断（`dump.diagnostics.v1`）、原生用户态调试（`debug.user_mode.v1`）、非交互命令与批量执行、单文件上传/下载以及管理员授权的 TCP 端口转发。控制服务记录 `control_environment` 与 `backend_environment`，目标、worker PID 和进程创建时间归属节点。详见[Windows 远端节点](remote-nodes.md)与[节点架构图](node-dump-architecture.png)。
- **原生远程目标（如 KDNET）**：调试主机上的专用 DbgEng worker 通过原生 KDNET 协议连接远端目标内核。会话将调试主机标为后端环境，将目标内核标为外部目标。
- **离线 Dump 与 TTD 回放**：在后端环境中打开；产生记录的来源环境仅作为来源信息保存，不代表当前在线目标环境。

环境是执行与目标定位上下文，不等同于虚拟化管理，也不要求目标客体安装 Agent。

## 面向 AI 的操作面

原生命令执行（`session.exec`）是主要调试入口，配合少量会话、状态、控制与历史接口（`session.open/get/list/interrupt/read/close/kill/help`、`execution.get/list/cancel/read`、`history.query`、`environment.*`、`recording.*`）。平台不将 WinDbg 或 GDB 的全部命令重新包装成私有 JSON 工具，也不靠解析命令文本猜测执行后的目标状态。

平台统一执行外层信封：`execution_id`、会话与目标上下文、状态、有界预览和完整输出引用；原生输出文本和平台扩展字段完整保留。`execution.cancel` 请求协作取消指定执行，`session.interrupt` 请求中断当前目标或引擎运行，两者语义独立、不可互换。

## 会话、历史与存储

平台采用 **Session + Execution** 模型：

- **Session** 保存持续的执行现场（环境、后端、目标、上下文、能力与生命周期），在工作区内固定绑定一个专用工作进程。不同会话可同时引用同一份离线文件，但各自的线程、栈帧、符号与回放位置完全独立。
- **Execution** 保存一次已接受动作从开始到结果留存的事实；动作种类由 `action` 表达。Execution 的查询与输出引用不依赖来源会话仍然活动。
- **Artifact** 是 Session/Execution 引用的受控材料，由 analysis workspace 保管，记录来源（`producer_session_id` / `producer_execution_id`）及后续会话的显式输入引用。高层假设、结论和报告写入 `analysis/` Markdown，不伪装为工具事实层。

结构化索引集中保存在服务管理的中心 SQLite 数据库中，完整输出、事件流、Dump、ETL 和 TTD 文件保存在显式 analysis workspace（`<project_root>/dbgatlas`），两者通过稳定 ID 关联。详见[工作区模型](workspace-model.md)。

## 代码模块归属

| 模块 | 职责 |
| --- | --- |
| `dbgatlas-service` | HTTP `/rpc`、`/mcp`、管理页面、节点 TLS 接入、会话/执行协调器、worker 监管与中心历史查询 |
| `dbgatlas-cli` | 命令行客户端与服务/节点生命周期入口，复用平台接口 |
| `dbgatlas-model` | 公共 `Session`、执行详情、环境/进程身份、状态与产物引用模型 |
| `dbgatlas-debug` | 调试目标、会话请求与能力模型 |
| `dbgatlas-recording` | ETW 与 TTD 录制配置、事件与产物模型 |
| `dbgatlas-worker-protocol` | 控制服务与本机专用 worker 间的 v10 JSONL 消息协议 |
| `dbgatlas-runtime` | 安装布局、本机配置、工具发现（DbgEng/TTD）与执行身份策略 |
| `dbgatlas-workspace` | 中心 SQLite 历史库、analysis workspace 读写、受控路径与完整性校验 |
| `dbgatlas-core` / `dbgatlas-adapter` | 通用短调用抽象与基础适配器契约 |
| `dbgatlas-dbgeng` / `dbgatlas-dbgeng-sys`、`dbgatlas-etw` / `dbgatlas-etw-sys` | Windows native adapter 的局部 FFI 绑定与 Rust safe wrapper |
| `native/` | 自有 C++20 native adapter（DbgEng、ETW）与 C ABI 头文件 |

## 访问与安全边界

- `/rpc` 和 `/mcp` 仅绑定 loopback（默认 `127.0.0.1:7331`），无认证，信任本机调用者并校验浏览器 `Origin`。
- 管理页面使用独立 loopback listener（默认 `127.0.0.1:7332`），校验本机 `Host`、同源 `Origin` 与 Fetch Metadata，不转发通用 `/rpc` 或 `/mcp`。详见[本机管理页面](management-ui.md)。
- Windows 远端节点使用管理员显式配置的独立地址和 TLS 监听接入，安装包固定服务端证书指纹，节点注册后使用独立长期凭据（服务端仅存 SHA-256 摘要）。详见[Windows 远端节点](remote-nodes.md)。
