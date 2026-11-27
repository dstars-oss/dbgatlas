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
