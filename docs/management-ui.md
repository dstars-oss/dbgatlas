# 本机管理页面

管理页从服务中心库列出已登记项目及调试历史，并按产物引用读取项目文件。存储职责见[工作区模型](workspace-model.md)。

## 访问与配置

运行或更新 DbgAtlas 服务后，打开 **http://localhost:7332/**。RPC/MCP 继续使用 `127.0.0.1:7331`；管理端是同一服务进程中的独立 loopback listener，随服务启动和停止，不启动额外 Web 进程。HTML/CSS/JavaScript 内嵌在可执行文件中，不依赖 Node.js 或 CDN。

开发态：

```powershell
dbgatlas service run --bind 127.0.0.1:7331 --management-bind 127.0.0.1:7332
# 多个独立测试服务可关闭管理 listener，避免固定端口冲突
dbgatlas service run --bind 127.0.0.1:7441 --no-management
```

安装态使用 `%ProgramFiles%\DbgAtlas\etc\runtime.toml`：

```toml
version = 1
[server]
bind = "127.0.0.1:7331"
management_bind = "127.0.0.1:7332"
management_enabled = true
```

旧配置缺失管理字段时使用上述默认值。修改安装态配置后需重启服务。两个端口必须独立，管理端口绑定失败会使服务启动失败，不静默换端口；`management_enabled=false` 可关闭管理端。

## 页面流程

### Windows 远端环境

1. 打开本机管理页的 **远端环境**（`/nodes`），填写远端可达的本机 IP 和端口，例如 `192.168.1.10:7333`。首次生成安装包会启用该地址的 TLS 监听。网络和主机防火墙需允许节点到此地址的 TCP 连接。
2. 页面可直接下载 ZIP，也可将限时 HTTPS 下载链接交给远端操作员。使用远端链接时，通过可信渠道核对页面给出的证书 SHA-256 指纹。链接及包内邀请在 15 分钟内有效，首次注册成功、停止监听或控制服务重启后失效。每台新主机单独生成一份。
3. 在远端解压后以管理员身份运行 `Install.cmd`。Windows 服务 `DbgAtlasNode` 位于 `%ProgramFiles%\DbgAtlasNode`，开机自动启动，以 `LocalService` 身份空闲时约每秒主动轮询一次，执行诊断期间由专用 worker 工作。首次注册后，服务端只保存节点长期凭据的摘要。TLS 私钥在 Windows 使用控制服务账户的 DPAPI 保护。
4. 页面与 MCP `environment.list` 显示环境 ID、主机名、来源 IP、版本、最后心跳时间及在线状态。当前监听实例在最近 30 秒内收到有效心跳才显示在线。故障排查可在远端提升权限执行 `dbgatlas.exe node check`，直接检查安装态凭据及 TLS 连通性。
5. **停止接入监听**会保留已注册环境，再次启用原地址可恢复心跳。**撤销注册**会作废该节点凭据。卸载时从解压目录以管理员身份运行 `Uninstall.cmd`；需要重新注册时使用新安装包。管理页列出节点当前上报的能力。支持 `dump.diagnostics.v1` 的节点可以按下述流程使用。

### 在已注册节点上诊断 Dump

1. 在节点上把 Windows minidump 放进 `%ProgramFiles%\DbgAtlasNode\inputs`。文件名使用英文字母、数字、空格、点、下划线或连字符，扩展名为 `.dmp`。节点使用本机可用的 DbgEng 运行时。操作员也可以在安装目录的 `dbgeng` 子目录配置 x64 调试运行时。
2. 在控制端项目目录运行 `dbgatlas session open --project-root . --environment-id <节点环境ID> --file crash.dmp`。MCP 的 `session.open` 接受同一个 `environment_id`。项目和输出保存在控制端，文件名在节点上解析。未选环境时默认使用本机。
3. 用返回的会话 ID 执行 `dbgatlas session exec <会话ID> "r rip"`。本轮支持 `r`（寄存器）、`r rip`（x64 指令指针）、`k`（栈）、`lm`（模块）和 `~`（线程）。等待到期后用原执行 ID 调用 `execution.get` 和 `execution.read`。每次诊断最多回传 256 KiB UTF-8 输出，超过限制时返回输出缺口。
4. 调用 `session.close` 释放节点 worker。已确认的诊断输出可按原执行 ID 分页读取。空的 inputs 目录会随卸载移除，操作员放入的 Dump 会保留。

### 在已注册节点上调试 Windows 用户态

1. 新装节点时，在解压目录以管理员身份运行 `dbgatlas.exe node install --native-debug`。上线后，管理页显示“支持用户态调试”，`environment.list` 返回 `debug.user_mode.v1`。启用后，配对的控制端可以在节点上以 `LocalService` 权限运行 DbgEng 原生命令并控制进程。
2. 打开会话时传入节点的 `environment_id`。离线 Dump 使用 inputs 下的文件名，实时附加使用节点 PID，启动进程使用节点上的绝对可执行文件路径。需要断点、单步或中断时，附加模式选 `invasive`。调试器访问目标和符号文件受节点服务账户权限约束。
3. 用 `session.exec` 执行命令，用 `session.get` 查看现场。运行中的目标用 `session.interrupt` 暂停，正在执行的命令用 `execution.cancel` 请求取消。等待到期或连接恢复后，按原执行 ID 查询结果。每次执行最多回传 256 KiB UTF-8 输出。
4. 用 `session.close` 正常分离。已确认的执行结果及输出保留在控制端工作区。

### Windows 节点操作

在已注册的 Windows 节点上，管理员运行以下命令启用操作并重启节点服务。别名、分组和标签均可省略。控制端保存节点上报的元数据，离线后仍可搜索。

```powershell
& "$env:ProgramFiles\DbgAtlasNode\dbgatlas.exe" node enable-environment --alias nt10 --group labs --tag windows
Restart-Service DbgAtlasNode
```

- `environment.list` 接受 `search`、`group`、`tags` 和 `online`。命令和传输使用列表返回的 `environment_id`。节点一次受理一个操作。
- `environment.exec` 接受控制端 `project_root`、`environment_id`、`command`、可选的 `shell`、`cwd` 和 `timeout_ms`。默认用 Windows PowerShell，也支持 `cmd`。默认工作目录为节点的 `inputs`，默认命令超时为 60 秒。命令超时时结束该命令的进程树。stdout 和 stderr 各保留 24 KiB 原始输入字节，解码为 UTF-8 文本，超出上限时保留截断标记。
- `environment.upload` 接受控制端绝对文件路径 `local_path` 和节点相对路径 `remote_path`，按需创建节点侧父目录。`environment.download` 接受节点 `remote_path` 和控制端目标 `local_path`，也可用 `as_artifact: true` 保存到工作区。节点路径以 `%ProgramFiles%\DbgAtlasNode\inputs` 为根，单文件上限 256 MiB。传输按 SHA-256 核对，目标已有文件时返回失败。
- 提交后保存返回的 `execution_id`，用 `execution.get` 查退出码、输出或传输摘要。指定 `wait_ms` 可在本次调用中等待结果。等待到期后操作继续。在节点和控制服务均存活的情况下，节点断线重连后补交结果。控制端在归档后确认接收，同一 ID 只派发一次。派发后若丢失结果，且原实例或核对期限内无法确认，状态为 `unknown`。已归档的结果可在控制服务重启后读回。

节点命令以 `LocalService` 运行。控制端文件使用控制服务账户权限读写，现有 loopback 入口信任本机调用者。管理员可运行 `node disable-environment` 并重启节点服务，撤销该节点的操作能力。已传输的文件继续留在节点输入目录和控制端。

#### 批量执行

调用 `environment.exec_many` 时必须给出选择条件。先按 `environment_ids` 和 `aliases` 取并集，再按 `group` 和全部指定的 `tags` 筛选。仅提供分组或标签时，在已登记的节点中筛选。提交时固定目标清单，重复命中同一环境只执行一次。别名有歧义时使用 `environment_id`。

每批最多 64 个环境，`max_parallel` 默认为 4，上限为 16。`timeout_ms` 是每台节点上的命令超时，`wait_ms` 控制本次调用等待多久。用 `execution.get` 查父执行的逐台状态，再按已登记的子执行 ID 查退出码和输出。离线、繁忙或未启用命令能力的目标分别报告失败，其他目标继续执行。控制端重启后可查已登记的记录，尚未派发的目标在父执行中显示 `not_started`。

#### TCP 端口转发

由节点管理员登记允许的目标地址并重启节点服务。以下示例允许该节点上监听于 `127.0.0.1:8080` 的服务。

```powershell
& "$env:ProgramFiles\DbgAtlasNode\dbgatlas.exe" node configure-tunnels --target 127.0.0.1:8080
Restart-Service DbgAtlasNode
```

- `environment.tunnel.start` 接受 `environment_id`、目标 `remote_address` 和可选的 `local_port`。控制端在 `127.0.0.1` 监听，省略 `local_port` 时由系统选端口。使用返回的 `local_address` 访问目标服务。每个本地 TCP 连接由节点连接到获准的目标 IP 和端口。
- `environment.tunnel.list` 查看现有转发、连接数和目标连接失败数。`environment.tunnel.stop` 接受 `tunnel_id`，也可以传 `all: true` 停止全部转发。
- 节点或控制端重启、撤销节点注册、关闭接入监听，或转发轮询连续失联超过 12 秒时，关闭对应转发。需要重新使用时创建新转发。节点管理员可用 `node configure-tunnels --disable` 清除允许的目标并重启节点。

### 工作区与调试记录

1. 从已登记项目下拉框选择项目，或输入标准项目根目录。页面默认打开最近活动项目，并支持通过 URL 直接定位。
2. 按会话、状态、命令、ID、摘要或创建时间范围筛选，默认每页 40 条。时间采用本地输入，查询使用毫秒时间戳和左闭右开区间。
3. 打开操作详情，查看输入、上下文和执行历史。选择产物可查看生产者和引用会话。文本输出按最多 64 KiB 分段读取。
4. 调试或采集后点击刷新。页面不自动发送调试命令或取消操作。

原始输出按文本显示。项目离线或文件缺失时仍可查询执行结果与归档错误，读取正文会报告具体错误。缺少现场证据的非终态记录显示 unknown。

## 服务边界

- `POST /api/query` 与 MCP `history.query` 共用只读查询，支持 overview、workspace、history、provenance、output 和 facts。历史按 sequence 续读，每页最多 100 条。
- 查询可传 project_root 或已登记 workspace_root，output 仅接受已登记 Artifact ID，通过 Workspace 的受控路径与文件句柄检查读取，不接受任意文件路径。
- 管理端不转发通用 `/rpc` 或 `/mcp`。请求检查精确本机 Host、同源 Origin 和 Fetch Metadata；API 要求 JSON Content-Type，不开放 CORS。页面使用 CSP、禁止嵌入且通过 textContent 展示记录。
- 与原服务一样信任本机调用者，无用户认证；loopback 和浏览器请求校验不构成本机用户隔离。
- 会话和时间筛选在 SQLite 内完成，分页后读取本页引用的产物元数据。当前服务掌握的运行态和归档错误优先显示。

## 故障记录

异常退出后，可按 `unknown` 筛选缺少终态的操作，在详情中查看最后一次已登记的更新。命令结果已知而归档中断时，详情保留执行状态、归档错误和可读的产物。原始输出丢失或长度变化时，预览显示读取错误，产物来源仍可查询。

验收记录：[M1 管理页](management-mvp-validation.md)、[M2 中心库](management-m2-validation.md)、[M3 故障恢复](management-m3-validation.md)。
