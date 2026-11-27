# 迭代 10 录制与回放溯源验收

2026-11-27 在 Windows 安装态使用 TTD 录制测试进程，录制返回 `completed` 和 `.run` 产物引用。在同一工作区用该引用打开回放，执行 `r rip` 并读回原始输出。

- 从回放会话的 `history.query(action=provenance, session_id=...)` 查到了原始 TTD 录制会话及其生产执行。用生产会话 ID 可以读回录制的操作历史，按产物 ID 查询也能找回该回放。
- 从来源中的元数据引用读回 `recording.json`，核对了启动目标、参数、采集选项、起止时间、超时和警告字段。回放关闭及安装服务重启后，来源和元数据与重启前一致。
- 回归检查覆盖直接传入内部来源字段的请求，避免打开普通路径时被调用方附加错误的产物关系。
- Windows `cargo test --workspace` 通过 274 项，M3 历史恢复回归通过。MSVC release 经 MCP `service.update(restart=true)` 更新安装服务，四项已安装文件与 release 的 SHA-256 一致，`service.health` 返回 `0.4.0 / ok`。

本轮实机录制走 Windows TTD 路径。来源查询使用工作区登记的产物引用。证据保存在 `temp/iteration-10-ttd/`。使用方式见[从回放查录制](workspace-model.md#从回放查录制)。
