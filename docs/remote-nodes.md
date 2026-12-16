# Windows 远端节点

DbgAtlas 支持通过独立 TLS 监听端口接入已注册的 Windows 远端节点（`DbgAtlasNode` 服务），在不开放本机 `/rpc` 与 `/mcp` 监听的前提下，从控制端对远端节点执行 Dump 诊断、用户态调试、受控命令执行、文件传输和 TCP 端口转发。节点注册界面位于[本机管理页面](management-ui.md)的 `/nodes` 视图，历史与回执归档见[工作区模型](workspace-model.md)。

![Windows 节点架构](node-dump-architecture.png)

[可编辑架构图](node-dump-architecture.drawio)

## 节点注册与管理

1. 打开本机管理页的 **远端环境**（`/nodes`），填写远端可达的控制端 IP 和端口（例如 `192.0.2.10:7333`）。首次生成安装包会启用该地址的 TLS 监听；网络与主机防火墙需允许节点到此地址的 TCP 连接。
2. 页面可直接下载安装包 ZIP，也可将限时 HTTPS 下载链接交给远端操作员。使用远端链接时，应通过可信渠道核对页面给出的证书 SHA-256 指纹。链接与包内邀请在 15 分钟内有效，首次注册成功、停止监听或控制服务重启后失效；每台新主机需单独生成一份安装包。
3. 在远端主机解压后以管理员身份运行 `Install.cmd`。Windows 服务 `DbgAtlasNode` 安装于 `%ProgramFiles%\DbgAtlasNode`，开机自动启动，以 `LocalService` 身份在空闲时约每秒主动轮询一次控制端，执行诊断或调试期间由专用 worker 工作。首次注册后，服务端仅保存节点长期凭据的摘要；控制端 TLS 私钥在 Windows 上受控制服务账户的 DPAPI 保护。
4. 管理页与 MCP `environment.list` 显示环境 ID、主机名、来源 IP、版本、最后心跳时间、上报能力及在线状态。当前监听实例在最近 30 秒内收到有效心跳时显示在线。排查连通性可在远端提升权限执行 `dbgatlas.exe node check`，检查安装态凭据与 TLS 连通性。
5. **停止接入监听**会保留已注册环境，再次启用原地址即可恢复心跳；**撤销注册**会作废该节点凭据。卸载时从解压目录以管理员身份运行 `Uninstall.cmd`；需要重新注册时需生成新安装包。

## 在已注册节点上诊断 Dump

支持 `dump.diagnostics.v1` 能力的节点可按以下流程进行受限 Dump 诊断：

1. 在节点上将 Windows minidump 放入 `%ProgramFiles%\DbgAtlasNode\inputs`。文件名仅允许英文字母、数字、空格、点、下划线或连字符，扩展名为 `.dmp`。节点默认使用本机可用的 DbgEng 运行时；操作员也可在安装目录的 `dbgeng` 子目录放置 x64 调试运行时。
2. 在控制端项目目录运行 `dbgatlas session open --project-root . --environment-id <节点环境ID> --file crash.dmp`（MCP `session.open` 接受相同的 `environment_id`）。工作区与输出保存在控制端，文件名在节点侧解析；未指定环境时默认使用本机。
3. 使用返回的会话 ID 执行 `dbgatlas session exec <会话ID> "r rip"`。受限诊断模式支持 `r`（寄存器）、`r rip`（x64 指令指针）、`k`（栈）、`lm`（模块）和 `~`（线程）。等待到期后可凭原执行 ID 调用 `execution.get` 和 `execution.read`。单次诊断最多回传 256 KiB UTF-8 输出，超出上限时返回输出缺口。
4. 调用 `session.close` 释放节点 worker。已确认的诊断输出与回执保留在控制端工作区，可按原执行 ID 分页读取。卸载节点时仅移除空的 `inputs` 目录，操作员放入的 Dump 文件会保留。

## 在已注册节点上调试 Windows 用户态

1. 安装节点时，在解压目录以管理员身份运行 `dbgatlas.exe node install --native-debug`。上线后，管理页显示“支持用户态调试”，`environment.list` 返回 `debug.user_mode.v1`。启用后，配对控制端可在节点上运行 DbgEng 原生命令并控制用户态进程。
2. 打开会话时传入节点的 `environment_id`：离线 Dump 使用 `inputs` 下的文件名，实时附加使用节点侧 PID，启动进程使用节点侧的绝对可执行文件路径。需要断点、单步或中断时，附加模式选择 `invasive`。
3. 启用 `--native-debug` 的节点服务仍以 `LocalService` 账户运行。调试器访问目标进程、本地路径与符号文件均受该服务账户权限约束；在未向 `LocalService` 授予目标进程调试 ACL 的情况下，附加到外部用户进程会返回 `0x80070005`（拒绝访问）。
4. 使用 `session.exec` 执行原生命令，用 `session.get` 观察目标状态；运行中的目标用 `session.interrupt` 请求暂停，正在执行的命令用 `execution.cancel` 请求取消。等待到期或断线恢复后，可凭原执行 ID 查询结果。单次执行最多回传 256 KiB UTF-8 输出。
5. 使用 `session.close` 正常分离目标并关闭会话。已确认的执行结果与输出保留在控制端工作区。

## 节点命令执行与文件传输

在已注册的 Windows 节点上，管理员运行以下命令启用通用环境操作并重启节点服务。别名、分组和标签均可省略；控制端会持久化节点上报的元数据，节点离线后仍可按元数据检索。

```powershell
& "$env:ProgramFiles\DbgAtlasNode\dbgatlas.exe" node enable-environment --alias node-01 --group labs --tag windows
Restart-Service DbgAtlasNode
```

- `environment.list` 支持按 `search`、`group`、`tags` 和 `online` 筛选，命令与文件传输使用列表返回的 `environment_id`。每个节点同一时间受理一个环境操作。
- `environment.exec` 接受控制端 `project_root`、`environment_id`、`command` 以及可选的 `shell`、`cwd` 和 `timeout_ms`。默认使用 Windows PowerShell，也支持 `cmd`；默认工作目录为节点 `inputs`，默认命令超时为 60 秒，超时时终止该命令的进程树。`stdout` 和 `stderr` 各保留最多 24 KiB 原始字节并解码为 UTF-8 文本，超出上限时保留截断标记。
- `environment.upload` 接受控制端绝对文件路径 `local_path` 与节点相对路径 `remote_path`（按需创建节点侧父目录）；`environment.download` 接受节点 `remote_path` 与控制端 `local_path`，或设置 `as_artifact: true` 直接登记为工作区产物。节点侧路径均以 `%ProgramFiles%\DbgAtlasNode\inputs` 为根，单文件上限 256 MiB，按 SHA-256 校验，目标已有文件时返回失败。
- 提交后保存返回的 `execution_id`，通过 `execution.get` 查询退出码、输出或传输摘要；可指定 `wait_ms` 在本次调用中等待结果，等待到期后操作继续执行。在节点和控制服务均存活的情况下，节点断线重连后会补交结果。控制端在归档后确认接收，同一执行 ID 只派发一次；派发后若丢失结果且无法确认，状态记为 `unknown`。已归档结果在控制服务重启后仍可读回。

节点命令以 `LocalService` 运行，控制端文件读写使用控制服务账户权限。管理员可运行 `node disable-environment` 并重启 `DbgAtlasNode` 撤销该节点的操作能力；已传输文件保留在节点 `inputs` 目录与控制端。

### 批量执行

调用 `environment.exec_many` 时必须指定选择条件：先按 `environment_ids` 和 `aliases` 取并集，再按 `group` 和全部指定 `tags` 过滤；仅提供分组或标签时在全部已登记节点中筛选。提交时固定目标清单，重复命中同一环境只执行一次；别名存在歧义时应使用 `environment_id`。

每批最多 64 个环境，`max_parallel` 默认为 4、上限为 16。`timeout_ms` 控制单节点命令超时，`wait_ms` 控制本次调用的观察等待时间。通过 `execution.get` 查看父执行的逐台状态，并按子执行 ID 查询各节点的退出码与输出。离线、繁忙或未启用命令能力的节点单独报告失败，不影响其他节点继续执行；控制端重启后可查询已登记记录，尚未派发的目标在父执行中显示 `not_started`。

### TCP 端口转发

由节点管理员登记允许访问的目标地址并重启节点服务。以下示例允许节点将流量转发至该节点本机的 `127.0.0.1:8080`：

```powershell
& "$env:ProgramFiles\DbgAtlasNode\dbgatlas.exe" node configure-tunnels --target 127.0.0.1:8080
Restart-Service DbgAtlasNode
```

- `environment.tunnel.start` 接受 `environment_id`、目标 `remote_address` 和可选的 `local_port`。控制端在 `127.0.0.1` 上监听（省略 `local_port` 时由系统分配端口），客户端访问返回的 `local_address`，每个本地 TCP 连接由节点连向获准的目标 IP 和端口。
- `environment.tunnel.list` 查看现有转发、活跃连接数和目标连接失败数；`environment.tunnel.stop` 接受 `tunnel_id`，或传 `all: true` 停止全部转发。
- 节点或控制端重启、撤销节点注册、关闭接入监听，或转发轮询连续失联超过 12 秒时，对应转发自动关闭，需重新创建。节点管理员可执行 `node configure-tunnels --disable` 并重启服务以清除允许的目标列表。

## 升级注意事项

当升级涉及目标身份或远端协议字段变化时，应先升级控制端服务再升级远端节点，确保控制端能够完整识别节点上报的目标身份与诊断回执。
