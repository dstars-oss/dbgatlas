# 运行时模型

DbgAtlas 区分 analysis workspace 与 runtime install/config：workspace 保存可审计的项目事实与产物，runtime config 保存当前机器上的工具发现、进程身份和监听策略。本文重点说明 Windows 本机运行时布局与配置；环境归属与会话边界见[环境与会话模型](environment-session-model.md)，Linux 本机 GDB 运行方式见[Linux GDB 后端](gdb-backend.md)，Windows 远端节点部署见[Windows 远端节点](remote-nodes.md)。

## 分析工作区边界

analysis workspace 是显式目录（`<project_root>/dbgatlas`），包含 `dbgatlas-workspace.json`、`artifacts/`、`analysis/` 及可选的 `inputs/`，详见[工作区模型](workspace-model.md)。

- `dbgatlas-workspace.json` 只记录 workspace identity、schema version 和创建信息，不记录本机 DbgEng、ETW、proxy 或 service install root。
- 调用方在打开会话或启动录制时传入 `project_root`，服务内部固定使用 `<project_root>/dbgatlas`（可见目录，不使用隐藏 `.dbgatlas`）。

## 运行时配置与安装布局

`dbgatlas-runtime` 定义运行时配置类型、解析入口和校验规则。当前配置项包括：

- `tools.symbol_path`
- `process.child_identity`
- `process.fallback_child_identity`
- `process.elevate_if_admin`
- `proxy`
- `server.bind`（默认 `127.0.0.1:7331`）
- `server.management_bind`（默认 `127.0.0.1:7332`）与 `server.management_enabled`（默认 `true`）；[本机管理页面](management-ui.md)使用独立 loopback listener。

安装态 Windows service 默认使用 `%ProgramFiles%\DbgAtlas` 作为 install root；安装器或提权脚本默认沿用该目录，仅在自定义安装路径时传入 `--install-root`：

```text
%ProgramFiles%\DbgAtlas\
  bin\                  # installed runtime payload
    dbgatlas.exe
    dbgatlas-worker.exe
    dbgatlas_dbgeng.dll
    dbgatlas_etw.dll
    rt\
      windbg\
        amd64\          # copied Store WinDbg runtime: dbgeng + ttd
  etc\
    runtime.toml        # runtime config
  var\
    log\
      service-YYYY-MM-DD.log
```

SCM 注册的 `DbgAtlas` service 指向 `<install-root>\bin\dbgatlas.exe`，不指向开发构建目录。`dbgatlas service install` 支持 `--payload-mode copy` 和 `--payload-mode use-existing`：前者从 `--payload-dir` 复制 payload 到 `<install-root>\bin`，后者只验证 `<install-root>\bin` 中已有完整 payload 而不覆盖文件。安装时若检测到完整 Store WinDbg runtime，会将其复制到 `bin\rt\windbg\<arch>`，使 TTD recorder/replay 从普通 Win32 路径加载匹配的 `dbgeng` 和 `ttd` 组件；若发现旧 `%ProgramData%\DbgAtlas\etc\` 或旧根目录下的 `runtime.toml`，在 `etc\` 缺失对应文件时会复制迁移。`dbgatlas service uninstall` 默认只移除 SCM 服务项并保留 install root；`--purge` 才删除整个 install root。

安装态 service 通过 JSON-RPC 和 MCP 暴露 `service.update`，接收已构建好的 payload 目录。该方法完成校验后启动独立 updater 进程并异步返回 accepted；updater 先将新 payload 复制到 `bin.next-*`，在停服务前把 Store 或现有 DbgAtlas WinDbg runtime 放入 `bin.next-*\rt\windbg\<arch>`，停止服务后通过 rename 将旧 `bin` 移到 `bin.old-*` 并切换新 `bin`，随后刷新当前版本的 SCM 启动命令（保留服务账户、启动类型和依赖），最后按请求重启服务并 best-effort 清理旧目录。payload 根目录的 `runtime.toml` 或 `etc/runtime.toml` 会在校验通过后覆盖安装态 `etc/runtime.toml`。更新结果写入 service 日志。

`service.update` 排障优先查看 `<install-root>\var\log\service-YYYY-MM-DD.log`：`accepted service.update` 表示请求已通过校验并启动 updater；`starting service apply-update` 表示子进程开始 staged 替换；残留 `bin.next-*` 通常表示替换前中断，残留 `bin.old-*` 表示新 payload 已接管但旧目录被占用或清理失败。日志确认后再调用 `dbgatlas service health --json` 检查重启后的 HTTP/RPC/MCP endpoint。

安装态 service 日志写入 `<install-root>\var\log\service-YYYY-MM-DD.log`，按 UTC 日期滚动，保留当天和前 6 天日志。

开发态 `dbgatlas service run --bind ...` 直接使用当前进程和当前目录，不注册 SCM，也不写入 install root。同一个 HTTP listener 暴露 `/rpc` 和 `/mcp`；二者均无需认证，信任本机调用者，并保留 loopback bind 与浏览器 `Origin` 校验。

## DbgEng、TTD 与本机内核信息

DbgEng / TTD 路径解析不读取 runtime config 或环境变量中的本地安装路径。安装态 debug worker 默认使用 `LocalSystem`，由服务启动参数中的 install root 显式解析 DbgAtlas 受控 runtime，并按本机环境自动发现候选，避免将 Store WinDbg 的版本化 WindowsApps 路径写入 `runtime.toml`。当安装或更新阶段复制了 Store WinDbg runtime 后，运行时会优先使用 `<install-root>\bin\rt\windbg\<arch>`，相关 DbgEng 候选与 TTD recorder 目录同步切换到受控目录。

候选发现顺序：

- DbgEng：DbgAtlas copied WinDbg runtime → Store WinDbg → Windows Kits / WDK Debuggers → System32。
- TTD：按 DbgEng 候选顺序查找 `<dbgeng_dir>\ttd` → Store TimeTravelDebugging。

debug worker 按上述顺序接收 DbgEng 候选目录，在 `LoadLibrary` 失败时尝试下一个候选。打开 `.run` 时，每个候选进入独立 worker 尝试，从而在 Store 版不可用时降级到 SDK 或 System32；`dbgeng.dll` 一旦在某个进程内成功加载，不在同一进程内切换版本。

当 `.run` replay、用户目录 dump 或实时启动需要交互用户权限时，可在 `session.open` 传入 `worker_identity: "active_interactive_user"`；若当前交互用户为 UAC split admin，worker 优先使用 linked elevated token。TTD `.run` replay 在 `session.open` 中支持 `{ "kind": "file", "artifact_ref": { "id": "<artifact-id>" } }`（同一工作区，可保留录制来源关联）或 `{ "kind": "file", "path": "<trace.run>" }`。

`dbgatlas service install` 创建新 `runtime.toml` 时不写入自动发现的 DbgEng / TTD 路径。`service.update` 提供的 payload `runtime.toml` 不得包含已移除的 `tools.dbgeng_dir` / `tools.ttd_dir` 字段；既有配置中的这些旧字段在运行时被忽略。

Windows 本机还提供 CLI 子命令 `dbgatlas native kernel-info [--dbgeng-dir <dir>]`（支持 `--json`），用于读取本机实时内核目标信息。该命令加载指定或自动发现的 `dbgeng.dll`，以 `DEBUG_ATTACH_LOCAL_KERNEL` 附加本机内核，校验 `GetDebuggeeType` 返回 `DEBUG_CLASS_KERNEL` 与 `DEBUG_KERNEL_LOCAL` 后执行 `vertarget`。调用该命令要求当前运行账户具备本机内核调试权限。

## 录制运行时策略

ETW 与 TTD 录制的采集行为、预设与产物结构见[录制模型](recording-model.md)。在运行时边界上：

- 录制配置、provider/preset 与工具路径属于本机运行时策略，不写入 workspace manifest。
- ETW 录制由专用 recording worker 内的 `NativeEtwController` 调用 C++ ETW adapter 执行，保持服务自身执行身份，不支持请求级采集器身份切换。
- `recording.ttd` 的专用 worker 默认沿用服务身份，通过受管 helper 运行 `TTD.exe`；当用户级 attach 到交互会话中的进程时，可传 `worker_identity: "active_interactive_user"` 将 recorder 与 timeout stop 命令切到当前交互用户会话。helper 的 Job 对象在正常完成时解除终止约束，异常时清理自建进程并保留失败退出码。
- 开发态 `service run` 使用当前用户；权限不足时直接返回实际错误或已记录的降级信息，不声称自动提权。

## 校验与安全原则

- 本地服务默认只绑定 loopback；远端 Windows 节点接入由独立的 TLS 监听端口承载，详见[Windows 远端节点](remote-nodes.md)。
- 安装态服务配置默认位于 `<install-root>\etc\`。
- 本机 `/rpc` 和 `/mcp` 不使用认证，校验浏览器类客户端的 `Origin`。安装态服务与默认 debug worker 运行于 `LocalSystem`，本机调用者可访问调试、录制和服务更新能力；loopback 与 `Origin` 校验不提供本机用户隔离。
- 路径、symbol path、proxy value 拒绝控制字符；proxy env 仅允许明确支持的 key。
- 运行时配置可随机器变化；workspace 产物必须保持可审计和可复现。
