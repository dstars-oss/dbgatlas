# 迭代 8 跨会话历史验收

2026-11-27 在 Windows x64 完成开发态和本机安装态验收。通过 MCP 调用 `history.query(action=workspace, target_session_id=...)` 查询同一工作区内以相同目标打开的会话。用 `history.query(action=output)` 读取原始输出。

| 场景 | 实测结果 |
| --- | --- |
| Dump 重开 | 关闭第一份 Dump 后打开另一条路径下的相同副本。两次登记的 SHA-256 与独立计算一致。从新会话按命令筛选，找到原会话的执行 ID，读回相同的原始输出。 |
| 同路径替换 | 关闭会话后，在原路径放入另一份有效 Dump。新会话登记不同的 SHA-256，目标查询只返回替换后的会话。 |
| TTD 并行回放 | 两个会话打开同一份 40 MiB 的 `.run`，分别执行 `!tt 0` 与 `!tt 100`。随后读回各会话的位置，分别为 `B:0` 和 `FB4:D64`。两个会话的目标身份相同，历史查询返回两者的记录。 |
| 在线进程 | 对同一测试进程先后进行两次非侵入附加。两次使用相同的环境、PID 和进程创建时间，关闭前一次会话后仍可查回它的历史。 |
| 服务重启 | 在独立开发态服务重启后，使用已归档的会话 ID 查询 Dump 历史，按原输出引用读回的文本与重启前一致。 |

- `cargo test --workspace` 通过 272 项，新增回归覆盖跨工作区隔离、历史分页、旧会话、替换文件和原输出读取，以及远端打开回执登记后在执行尚未收尾时查回身份。
- 用 MSVC 构建 release，并通过 MCP `service.update(restart=true)` 更新本机安装服务。服务实例已变更，`service.health` 返回 `0.4.0 / ok`。安装目录四个程序文件的 SHA-256 与 release 一致。DbgEng adapter ABI 为 `0.11.0`。
- 使用同一份 release 通过 M3 故障回归，覆盖服务异常退出、归档中断、输出缺失以及七个查询索引重建。

取不到可靠目标证据的会话和迭代 8 前的记录仍可按原会话 ID 查询。远端节点需要使用带身份采集的版本才会提供新证据，升级时先更新控制端。远端回执走过契约回归，本轮实机验收覆盖本机，NT10 节点尚待用新版复验。

本地证据保存在 `temp/iteration-8-target-history/`，包括 `workspace-tests-final.log`、`release.log`、`installed-hashes.json` 和两次 MCP 验收的 `evidence.json`。使用方式见[工作区模型](workspace-model.md#按目标查找历史)。
