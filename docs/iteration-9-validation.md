# 迭代 9 Linux GDB 验收

2026-11-27 在 CentOS 7.9 x86_64 测试机 `10.0.9.199` 验收。内核为 `3.10.0-1160.118.1.el7.x86_64`，glibc 为 `2.17`。用 Rust `1.100.0` 构建 `dbgatlas-cli` release。调试器为 Red Hat Developer Toolset 的 GDB `10.2-6.el7`。验证使用独立目录中的工具链、项目和 SQLite 数据库。测试服务仅监听 Linux 回环地址。

| 场景 | 实测结果 |
| --- | --- |
| 启动和原生参数 | `session.open` 启动 GCC 编译的测试程序。含空格、`$` 和 `&` 的参数按单个字符串进入测试程序。 |
| 断点、栈和内存 | `break tick` 和 `continue` 产生 `breakpoint-hit`。用 `backtrace` 读到 `tick` 和 `main`，用 `x/wx &marker` 读到目标内存。 |
| 运行和中断 | 旧运行代次的中断请求被拒绝。新的中断取得 `signal-received` 与 `SIGINT`。运行中不会准入新的普通命令。GDB 10.2 执行前台 `continue` 时可阻塞 MI，复验使用核对过运行代次的 SIGINT 路径。 |
| 附加和清理 | 实测显式 invasive attach。正常关闭分离并保留启动或附加的目标。强制关闭终止该会话启动的测试进程，外部附加的测试进程继续存活。添加后移除空 inferior 不影响关闭。 |
| 输出和历史 | 执行中可读取部分原始输出，实测 `shell echo` 文本也可读。重启 Linux 服务后，按原会话查回 `backtrace` 执行并读回与实时结果一致的输出。 |

首期验收范围为本机 Linux 用户态、单个活动 inferior 和 all-stop 模式。操作方法见 [Linux GDB 后端](gdb-backend.md)。运行与停止通知遵循 [GDB/MI 异步记录](https://sourceware.org/gdb/current/onlinedocs/gdb.html/GDB_002fMI-Async-Records.html)。

Linux 的两项 GDB/MI 解析测试通过。CentOS 上的验证进程和独立目录已清理。本地验证证据位于 `temp/iteration-9-linux/`，含实机 MCP 结果、release 构建日志和经 SHA-256 核对的 Linux 二进制。
