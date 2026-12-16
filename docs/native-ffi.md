# 原生 FFI 边界

本文定义 DbgAtlas 自有 Windows C++ native adapter（DbgEng 与 ETW）的本机 C ABI 规范、导出边界和线程模型。每个 native adapter 维护独立的 C 头文件与对应 Rust `*-sys` crate，不通过中心化 FFI protocol 层定义边界。非自有或跨平台后端（如 Linux GDB/MI）通过原生协议或子进程接入，不要求封装为 C++ DLL。后端整体架构见[后端执行边界](adapter-model.md)。

## C ABI 通用规则

- **语言与导出**：C++ 源码使用 C++20，Windows 构建使用 MSVC 工具链；DLL 仅导出 `extern "C"` 函数。
- **类型隔离**：不跨 ABI 暴露 C++ class、`std::string`、`std::vector`、C++ 异常、template 或 COM 接口指针；对外结构全部使用固定宽度整数类型并携带 `struct_size` 与 `flags`。
- **错误与异常**：函数返回 `int32_t` adapter 专属状态码；native 内部 C++ 异常必须在边界捕获并转换为状态码，Rust panic 严禁跨入 C callback 或 FFI 边界。错误消息通过 adapter 专属 `last_error` 函数获取（支持传空缓冲区查询所需长度）。
- **字符串与路径**：字符串边界统一使用 UTF-8；Rust safe wrapper 拒绝无法表示为 UTF-8 的路径。
- **View + Owner 内存模型**：谁分配谁释放。C++ 分配的内存视图通过 `owner` 指针交付给 Rust 只读使用，使用完毕后调用对应 release 函数释放；大体积输出直接写入受控文件，不跨 FFI 大块返回。

## DbgEng Adapter（ABI `0.11.0`）

头文件位于 `native/include/dbgatlas_dbgeng.h`，由 `dbgatlas-dbgeng-sys` 绑定、`dbgatlas-dbgeng` 提供安全封装。

### 核心句柄与视图结构

- `DA_DbgEngSessionHandle`：不透明会话句柄，封装 DbgEng COM 客户端、回调与会话状态，**仅限所有者线程调用**。
- `DA_DbgEngControlHandle`：不透明跨线程控制句柄，由 `da_dbgeng_session_enable_interaction` 在打开会话后一次性创建，**允许跨线程传递**用于投递中断与读取缓存事件。
- `DA_DbgEngTextView`：UTF-8 文本或原始字节视图（`data`/`len`/`owner`），使用后调用 `da_dbgeng_release_view(owner)` 释放；`da_dbgeng_session_read_virtual` 同样复用该视图类型。
- `DA_DbgEngArtifactResult`：`*_to_file` 写盘执行结果，返回有限长度的 `preview`、`full_byte_len`、`inline_byte_limit` 与 `truncated`。
- `DA_DbgEngEvent` / `DA_DbgEngEvents`：缓存的引擎事件数组（breakpoint、exception、exit、engine、input、gap）与异步输出字节数及错误码。
- `DA_DbgEngState`：目标状态（`unknown`/`running`/`stopped`/`no debuggee`）、系统 PID、调试器线程索引和栈帧索引。

### 导出函数分组

- **版本、运行时与诊断**：
  - `da_dbgeng_abi_version`、`da_dbgeng_last_error`、`da_dbgeng_release_view`
  - `da_dbgeng_load_runtime(dbgeng_dir_utf8)`：按自动发现候选目录加载 `dbgeng.dll`（同一进程内加载成功后不切换版本）
  - `da_dbgeng_local_kernel_info(dbgeng_dir_utf8, out)`：使用绝对运行时目录读取本机活动内核的 `vertarget` 信息
- **会话打开与生命周期（所有者线程）**：
  - `da_dbgeng_session_open_file(path_utf8, out_handle)`
  - `da_dbgeng_session_open_input_handle(path_utf8, input_file, out_handle)`：向 `OpenDumpFileWide` 显式传入只读文件句柄打开 TTD 等离线输入（适配器持有独立副本）
  - `da_dbgeng_session_attach_process(pid, out_handle)` / `da_dbgeng_session_attach_process_mode(pid, invasive, out_handle)`（`0` 为 non-invasive，`1` 为 invasive）
  - `da_dbgeng_session_launch_process(command_line_utf8, out_handle)` / `da_dbgeng_session_commit_launch(handle)`
  - `da_dbgeng_session_open_kdnet(port, key, attach_timeout_ms, out_handle)`：等待远端内核初始事件并核对内核目标类型，超时由独立线程唤醒退出等待
  - `da_dbgeng_session_detach(handle)` / `da_dbgeng_session_close(handle)`
- **目标身份核对（所有者线程）**：
  - `da_dbgeng_session_matches_input_file(handle, input_file, matches)`：通过 `GetDumpFileWide` 获取引擎文件句柄并与 worker 只读句柄核对文件 ID
  - `da_dbgeng_session_process_instance(handle, pid, creation_time)`：从当前进程句柄读取在线用户态目标的 PID 与创建时间
  - 参考：[GetDumpFileWide](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/dbgeng/nf-dbgeng-idebugclient5-getdumpfilewide) · [OpenDumpFileWide](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/dbgeng/nf-dbgeng-idebugclient4-opendumpfilewide) · [GetCurrentProcessHandle](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/dbgeng/nf-dbgeng-idebugsystemobjects-getcurrentprocesshandle)
- **命令执行、符号与内存（所有者线程）**：
  - `da_dbgeng_session_execute` / `da_dbgeng_session_execute_to_file`（写入 `.part` 文件并返回预览与完整长度）
  - `da_dbgeng_session_add_symbols` / `da_dbgeng_session_add_symbols_to_file`
  - `da_dbgeng_session_read_virtual`
  - `da_dbgeng_session_state`
- **异步交互、事件等待与跨线程控制**：
  - `da_dbgeng_session_enable_interaction(handle, output_path_utf8, out_control)`（所有者线程配置一次，返回控制句柄）
  - `da_dbgeng_session_begin_activity` / `da_dbgeng_session_end_activity` / `da_dbgeng_session_wait_event`（始终无限等待 `INFINITE`，绝不传入 API `wait_ms`）
  - `da_dbgeng_session_activity_observed_stop`（读取当前活动代次确认的目标停止时间戳，忽略引擎内部等待超时）
  - `da_dbgeng_session_has_enabled_breakpoints`（进入事件等待前检查启用断点与变更序号）
  - `da_dbgeng_control_interrupt(control, expected_epoch, kind, native_hresult)`（跨线程投递 `0=ACTIVE`、`1=PASSIVE`、`2=EXIT`，严格校验活动代次，不重用代次）
  - `da_dbgeng_control_read_events(control, out)`（跨线程排空缓存事件与异步输出长度，不调用 COM 引擎，单消费者）
  - `da_dbgeng_control_kdnet_close_ready(control, epoch, breakpoint_revision, ready)`（跨线程只读核对缓存回调中的当前运行代次与断点变更，不调用 COM）
  - `da_dbgeng_control_release(control)`

### 状态码

| 状态码 | 含义 |
| --- | --- |
| `DA_DBGENG_OK` (`0`) | 成功 |
| `DA_DBGENG_ERR_INVALID_ARGUMENT` (`1`) | 参数非法 |
| `DA_DBGENG_ERR_BUFFER_TOO_SMALL` (`2`) | 缓冲区不足（如 `last_error` 查询长度） |
| `DA_DBGENG_ERR_STALE_ACTIVITY` (`3`) | 控制请求的活动代次已过期 |
| `DA_DBGENG_ERR_BUSY` (`4`) | 会话正忙 |
| `DA_DBGENG_ERR_INTERNAL` (`500`) | 内部或引擎错误 |
| `DA_DBGENG_ERR_OUTPUT_AFTER_SUCCESS` (`501`) | 命令已成功但后续输出写盘失败 |
| `DA_DBGENG_ERR_OUTPUT_AFTER_FAILURE` (`502`) | 命令失败且后续输出写盘也失败 |

## ETW Adapter（ABI `0.3`）

头文件位于 `native/include/dbgatlas_etw.h`，由 `dbgatlas-etw-sys` 绑定、`dbgatlas-etw` 提供安全封装。

- **版本、能力与诊断**：`da_etw_abi_version`、`da_etw_adapter_info`、`da_etw_last_error`、`da_etw_profile_interval`。
- **会话采集与停止**：
  - `da_etw_session_start_file_trace` / `da_etw_session_start_file_trace_ex`（接收 `DA_EtwSessionOptions` 配置 CPU 采样间隔与最大 trace 体积）
  - `da_etw_session_start_realtime_consumer`（按进程树过滤并实时写出分类 JSONL）
  - `da_etw_session_stack_trace_status` / `da_etw_session_cpu_sampling_status`
  - `da_etw_session_stop` / `da_etw_session_stop_ex`（返回 `DA_EtwSessionStopResult` 丢事件、缓冲区与 interval 恢复质量统计）
- **离线过滤、提取与遗留恢复**：`da_etw_extract_file_events`、`da_etw_filter_trace_file`、`da_etw_recover_session`、`da_etw_write_minimal_file_trace`。
- **全局 ProfileTime 间隔保护**：CPU 采样会话在 native 句柄内持有 `previous` / `applied` interval；在正常停止、启动回滚、句柄析构及 `da_etw_recover_session` 路径上，仅当系统当前 interval 仍等于本会话写入的 `applied` 值时才恢复 `previous`，避免覆盖外部 profiler 的修改。

## 线程模型

- DbgEng COM 初始化、会话回调、事件等待和引擎调用完全封装在 C++ DLL 内部，严格绑定每会话专用 worker 的**单一所有者线程**。Rust 侧不得将 `DA_DbgEngSessionHandle` 任意跨线程共享。
- 跨线程控制仅通过独立的 `DA_DbgEngControlHandle` 进行：控制线程通过短临界区校验活动代次和关闭状态后投递 `SetInterrupt`，锁绝不跨越 `Execute` 或 `WaitForEvent`；事件排空与 KDNET 关闭核对仅读取受保护的缓存状态，不在控制线程调用 COM 接口。
- ETW 实时消费线程与会话句柄生命周期由 `dbgatlas_etw.dll` 内部管理，每个录制会话隔离在独立的专用 worker 进程中。
