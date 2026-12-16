# 后端执行边界

本文定义 DbgAtlas 的后端执行契约，以及 backend、native adapter、transport 和 worker 之间的边界。会话语义见[环境与会话模型](environment-session-model.md)，进程所有权见[专用工作进程与生命周期](worker-model.md)，原生执行与等待/中断契约见[原生执行与可靠交互](execution-interaction.md)。

## 核心角色区分

- **Backend**：提供可操作的调试或采集上下文（如 Windows DbgEng、Linux GDB、ETW、TTD），负责原生命令执行、事件消费和真实状态回报。
- **Native adapter**：封装特定平台本机能力的自有 C++ DLL 及 Rust safe wrapper（如 `dbgatlas_dbgeng.dll`、`dbgatlas_etw.dll`），属于后端实现细节，而非跨平台统一抽象。
- **Transport**：在控制服务与执行侧之间传递请求、结果、控制信号和事件（如本机 loopback TCP IPC 或远端节点 TLS 连接），不解释调试命令语义。
- **Worker**：隔离并承载单个活动会话的专用进程，与活动会话一对一固定绑定。

后端执行协议、控制端 `/rpc` 与 `/mcp` 协议、以及 native C ABI 是三个独立边界。进程内指针、本机句柄或控制端绝对路径不得直接透传为跨环境参数。

## 后端最小契约

| 职责 | 最小语义 |
| --- | --- |
| 发现与建立 | 环境归属、后端类型与能力声明、打开或接入目标、确认目标身份 |
| 原生执行 | 绑定会话与执行 ID、原样传递原生命令或脚本、采样实际执行上下文 |
| 结果交付 | 执行状态、后端原生错误码、有界输出预览、完整输出与产物引用 |
| 状态与事件 | 引擎活动、连接与目标状态、观察来源与时间；不解析命令文本猜测状态 |
| 独立控制 | 观察查询、协作取消（`execution.cancel`）、目标中断（`session.interrupt`）、正常关闭与强制清理 |
| 输出访问 | 执行侧文件路径与工作区逻辑引用分离；本机受控落盘，远端按回执交付并归档 |

后端能力区分“后端类型支持什么”和“当前会话实际可用什么”（例如非侵入附加只提供观察能力，不支持目标运行控制）；不支持的控制操作必须明确报错。原生命令可能修改目标或调试器状态，不按命令白名单推断只读性或放行插队。

## 当前后端与传输实现

| 后端 | 承载与通信方式 | 适用范围 |
| --- | --- | --- |
| Windows DbgEng | 专用 `dbgatlas-worker.exe` + C++ DbgEng adapter（C ABI `0.11.0`）+ 本机 v10 JSONL TCP IPC | 本机用户态 launch/attach、Dump、TTD 回放、KDNET 内核调试 |
| Windows ETW / TTD | 专用 `dbgatlas-worker.exe` + C++ ETW adapter（C ABI `0.3`）或受控 `TTD.exe` helper + 本机 v10 IPC | 本机 ETW 实时/文件采集（含 CPU 采样）与 TTD 录制 |
| Windows 远端节点 | 节点 `DbgAtlasNode` 服务经独立 TLS 接入控制端，并在节点本地监管专用 `dbgatlas-worker.exe`（v10 IPC） | 远端 Dump 诊断（`dump.diagnostics.v1`）、远端用户态调试（`debug.user_mode.v1`）及节点命令/传输/转发 |
| Linux GDB | 控制服务为每个会话直接管理独立 GDB 子进程，通过原生 GDB/MI 异步协议通信 | 本机 Linux 用户态 launch/attach 调试 |

## 内部短调用抽象的定位

`dbgatlas-adapter`（`AdapterId`、`Capability`、`Invocation`、`InvocationResult`、`Adapter::invoke()`）与 `dbgatlas-core::Core` 仅承载通用短调用与基础登记职责，不覆盖长会话连接、进程所有权和独立中断控制。调试与录制主链路直接由 `dbgatlas-service` 的会话/执行协调器、worker 监管器和具体后端驱动，不强制所有路径经过同步 `Core::invoke()`。

同样，内部 worker 协议 v10（`dbgatlas-worker-protocol`）服务于同一机器内控制端或节点与专用 worker 的通信，包含本地目录参数，不直接复用作跨机器协议；跨机器通信通过独立的节点 TLS 协议与回执机制完成。自有 Windows 能力通过局部 C ABI 与 safe wrapper 隔离 FFI，其他后端按其最合适的原生协议或子进程方式接入，不要求统一封装为 C++ DLL。
