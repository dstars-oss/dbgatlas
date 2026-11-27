# Native FFI

本文描述自有 Windows native adapter 的本机 FFI 边界，不是所有后端的统一架构。每个 native adapter 维护自己的 C header 和对应 Rust `*-sys` crate，不通过中心化 FFI protocol 层定义边界。后端执行和传输规格见 [后端执行边界](adapter-model.md)。

DbgEng adapter 使用 `native/include/dbgatlas_dbgeng.h` 作为 adapter-specific C ABI，并由 `dbgatlas-dbgeng-sys` crate 局部绑定。早期 `native/include/dbgatlas_native.h` 只保留为 bootstrap 历史文件，不再作为 DbgEng DLL 的当前导出边界。

## C ABI 规则

- C++ 使用 C++20。
- DLL 只导出 C ABI 函数。
- 不跨 ABI 暴露 C++ class、`std::string`、`std::vector`、exception、template、COM 对象。
- 对外结构使用固定宽度整数类型。
- 所有复杂函数返回 `int32_t` 状态码。
- native 内部异常必须被捕获并转换为状态码。
- 字符串边界使用 UTF-8；Rust safe wrapper 必须拒绝无法表示为 UTF-8 的路径。
- C++ 分配的 view 由 adapter-specific release 函数释放，例如 `da_dbgeng_release_view`。

## View + Owner

DbgEng `DA_DbgEngTextView` 形态：

```c
typedef struct DA_DbgEngTextView {
    uint32_t struct_size;
    uint32_t flags;
    const char* data;
    size_t len;
    void* owner;
} DA_DbgEngTextView;
```

Rust 侧只读 `data/len`，使用后调用 `da_dbgeng_release_view(owner)`。后续数组、string table、stack/module list 沿用同一释放原则。

## DbgEng Session Handle

DbgEng adapter 对 Rust 只暴露 opaque handle：

```c
typedef struct DA_DbgEngSessionHandle DA_DbgEngSessionHandle;
```

最小 session ABI 包括：

- `da_dbgeng_load_runtime(dbgeng_dir_utf8)`
- `da_dbgeng_local_kernel_info(dbgeng_dir_utf8, out_text)`（ABI 0.8.0）：传入运行时绝对目录，读取正在运行的本机内核版本。返回文本使用 `da_dbgeng_release_view` 释放。
- `da_dbgeng_session_open_kdnet(port, key, attach_timeout_ms, out_handle)`：在调试主机上打开 KDNET 会话，等待远端内核的初始事件并核对目标类型。连接超时由独立线程请求退出事件等待。
- `da_dbgeng_session_activity_observed_stop(handle, epoch, observed_at_ms)`（ABI 0.9.0）读取本轮活动中 DbgEng 确认目标停止的时间。引擎内部等待超时不会被记录为目标停止。
- `da_dbgeng_session_has_enabled_breakpoints(handle, enabled, revision)`（ABI 0.10.0）：在引擎线程进入事件等待前查询启用的断点，并记录断点变更序号。
- `da_dbgeng_control_kdnet_close_ready(handle, epoch, breakpoint_revision, ready)`（ABI 0.10.0）：在控制线程核对本轮运行和断点变更，只读取原生回调记录。
- `da_dbgeng_session_open_file(path_utf8, out_handle)`
- `da_dbgeng_session_open_input_handle(path_utf8, input_file, out_handle)`
- `da_dbgeng_session_matches_input_file(handle, input_file, matches)`
- `da_dbgeng_session_process_instance(handle, pid, creation_time)`
- `da_dbgeng_session_attach_process(pid, out_handle)`
- `da_dbgeng_session_execute(handle, command_utf8, out_text)`
- `da_dbgeng_session_execute_to_file(handle, command_utf8, output_path_utf8, inline_byte_limit, out_artifact)`
- `da_dbgeng_session_add_symbols(handle, symbol_path_utf8, reload, out_text)`
- `da_dbgeng_session_add_symbols_to_file(handle, symbol_path_utf8, reload, output_path_utf8, inline_byte_limit, out_artifact)`
- `da_dbgeng_session_read_virtual(handle, address, length, out_bytes)`
- `da_dbgeng_session_close(handle)`

当前实现按自动 resolver 给出的 Store WinDbg、SDK 和 System32 候选目录加载 `dbgeng.dll`，通过 `DebugCreate` 建立 session。Rust worker 在 `LoadLibrary` 失败时尝试下一个候选，成功后在同一进程内使用该版本。默认的文件路径入口是 `da_dbgeng_session_open_file`。raw command 通过 `IDebugControl::Execute` 执行，并用 output callbacks 捕获输出。安装态 worker 使用 `*_to_file` ABI 将完整文本写入 `.part` 文件，跨 FFI 返回有限的预览、完整 UTF-8 字节数和截断状态。`add_symbols` 追加当前 session 的 symbol path，可选执行 `.reload`。`read_virtual` 用 `IDebugDataSpaces::ReadVirtual` 返回二进制 view。非侵入 attach 支持正常分离并保留目标进程。

ABI 0.11.0 增加了三项身份核对接口。Dump 用 `GetDumpFileWide` 取引擎报告的文件句柄，再与 worker 的只读句柄核对文件 ID。TTD 回放可向 `OpenDumpFileWide` 显式传入文件句柄，适配器负责它持有的副本。在线用户态会话从引擎当前进程句柄读取 PID 和创建时间。worker 只在取得可核对的证据时登记身份。[Dump 句柄](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/dbgeng/nf-dbgeng-idebugclient5-getdumpfilewide) · [按句柄打开](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/dbgeng/nf-dbgeng-idebugclient4-opendumpfilewide) · [当前进程句柄](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/dbgeng/nf-dbgeng-idebugsystemobjects-getcurrentprocesshandle)

`DA_DbgEngTextView` 也用于 read memory 的 byte view；Rust safe wrapper 按 `data/len` 复制为 `Vec<u8>` 后调用 `da_dbgeng_release_view(owner)`。

## 错误处理

- adapter-specific OK 状态表示成功，例如 `DA_DBGENG_OK`。
- 参数错误返回 adapter-specific invalid argument 状态，例如 `DA_DBGENG_ERR_INVALID_ARGUMENT`。
- 错误消息通过 adapter-specific `last_error` 获取，例如 `da_dbgeng_last_error`。
- `last_error` 支持先传空 buffer 获取 required length。

## 线程模型

DbgEng session、callback、event polling、COM 初始化和线程归属必须封装在 C++ DLL 内部，Rust 只看到 session handle 或 safe wrapper。

真实 DbgEng session 由 per-session worker 持有。worker 主循环串行处理同一 session 的 start/eval/add_symbols/read_memory/close 请求，避免跨线程直接操作同一 DbgEng client。

DbgEng、ETW 及未来确有需要的自有 native adapter 分别维护 header 和绑定，不把多个 native adapter 过早聚合到一个 DLL ABI。不提前要求新建 DIA adapter；GDB、官方工具或其他后端可通过协议或进程接入，无须统一为 C++ DLL。禁止中心化 FFI 类型不等于禁止明确的后端消息契约；既有 worker protocol 与 native ABI 是不同边界。

ETW adapter ABI `0.3` 增加带 `struct_size` 的 `DA_EtwSessionOptions`、CPU sampling status 和 stop quality result；原 `da_etw_session_start_file_trace` / `da_etw_session_stop` 入口继续保留。CPU session 的全局 ProfileTime interval 必须由 native handle 持有 previous/applied 状态，并在 stop、启动回滚和 handle drop 路径按“当前值仍等于 applied”条件恢复。
