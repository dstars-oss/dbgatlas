# Linux GDB 后端

Linux 上的 `dbgatlas service run` 默认选择 `gdb`。将支持 MI 异步执行的 GDB 放在服务账户的 `PATH` 中。控制入口仍是同一个 loopback listener 上的 `/mcp` 和 `/rpc`。CLI 和 MCP 使用同一套会话、执行和历史接口。

```sh
cargo build --release -p dbgatlas-cli
./target/release/dbgatlas service run
```

在另一个终端打开目标。启动会话的工作目录由 `--project-root` 指定。路径和 PID 属于运行服务的 Linux 环境。

```sh
dbgatlas session open --project-root /path/to/project --launch /path/to/program
dbgatlas session open --project-root /path/to/project --attach 1234 --attach-mode invasive
dbgatlas session interrupt <session-id>
dbgatlas session exec <session-id> 'break main'
dbgatlas session exec <session-id> 'continue'
dbgatlas session get <session-id>
dbgatlas session exec <session-id> 'backtrace'
```

启动会话可能已在运行。查询会话状态，待确认停止后再设置断点、读栈或读内存。MCP 的附加请求需要显式设置 `target.mode: "invasive"`。启动参数使用字符串数组，允许空格和 shell 元字符，参数本身须为单行。服务账户需要具备所选 PID 的调试权限。

每个会话管理一个 GDB 子进程。原生命令通过 GDB console 执行，运行、停止、信号和退出来自 MI 记录。目标身份在能确认 ptrace 绑定时使用环境 ID、Linux boot ID、PID 和启动 ticks。恢复运行时递增运行代次，旧代次的中断请求会被拒绝。GDB 正在等待前台命令时，服务在 MI 中断未回应后可向该调试器子进程发送 SIGINT。中断请求的接受状态和后续停止事件分别报告。

正常关闭先分离目标，再关闭 GDB。强制关闭时，GDB 只终止由该会话启动且身份仍可核对的目标。外部附加进程继续由原有方管理。清理结果无法确认时，会话会记录原因。当前支持范围：本机 Linux 用户态、单个活动 inferior 和 all-stop 模式。原生命令输出、引擎事件和归档引用保留在同一工作区。

Linux 后端直接运行在 Linux 服务所在机器。Windows 侧已有的节点部署与远端协议继续承载 Windows 调试。跨平台工具使用统一的 Session 和 Execution 契约。
