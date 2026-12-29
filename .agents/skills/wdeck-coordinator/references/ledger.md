# 共享账本

交互与执行角色的绑定、需求领取、变更回执和空闲交接见[需求队列](queue.md)。`roles` 由绑定及空闲操作维护，`product` 仅交互主会话可写。下文描述执行任务。

在 ComputeServer 的 wDeck Git 工作树中运行。使用 Python 3 标准库。PowerShell 示例中先设：

```powershell
$ledger = Join-Path (git rev-parse --show-toplevel) '.agents/skills/wdeck-coordinator/scripts/ledger.py'
git rev-parse --path-format=absolute --git-common-dir
python -IB $ledger list | ConvertFrom-Json
```

关联 worktree 共用 Git 公共目录的 `wdeck-coordination.sqlite3`。旧分支若无脚本，使用同一主仓库已验证版本的脚本绝对路径，工作目录仍在该仓库。WSL 导出副本、独立 clone、另一台主机不另建账本，回到指定协调主机。首次确认无旧账本和未知写入者后才运行 `init`，不自动覆盖。运行命令后检查退出码和返回 JSON，非零时停止相应动作。

## 一次任务

示例各行按实际执行进度单独运行。ID 用全新 UUID，跨重试保持一致，owner 用本次主会话的实际 ID。每次写后使用返回的新 rev。资源名取 `begin -h` 的枚举，Odin 3 固定为 `odin3`，Pocket DS 为 `pocket-ds`，同一设备的不同 SSH 别名映射到同一名称。相同写入范围使用同一资源名。不能确定物理设备或范围时先查清。

```powershell
python -IB $ledger begin JOB OWNER '需求、授权、基线、验收、工作树' '派工 OP1、对象和停止点' input protocol
python -IB $ledger get JOB
python -IB $ledger ack JOB OWNER REV 'OP1 对应会话及已接单证据'
python -IB $ledger note JOB OWNER REV '阶段、执行者、检查结果、下一步'
python -IB $ledger prepare JOB OWNER REV 'OP2 请求修复，基线和验收'
python -IB $ledger ack JOB OWNER REV 'OP2 已确认的结果及依据'
python -IB $ledger close JOB OWNER REV done '最终提交、验收和遗留项'
```

- `begin` 原子占用全部资源并记录首个待核动作，成功后才能执行。操作标识 OP 每次用新 UUID 写进意图和任务单。已存在的任务用 `get` 对账。后续动作须先 `prepare`。每次外部操作前重新核实 owner、rev、意图、权限和实际占用。脚本不会调用代理、Git 写入、SSH 或安装器。
- `pending` 代表动作可能未发出、已在途或已生效，`previous_receipt` 只对应上一动作。只有确认本次操作实际结果才 `ack` 进入 `ready`，包括有证据的失败或未执行。接单回执仅说明派工成功。资源持续持有，直至确认执行者停止、没有在途动作并 `close`。放弃任务用 `cancelled` 替换 `done`，同样需要证据。未知结果保持 pending。用 `note` 覆盖进度，不清除意图。
- `adopt JOB OLD_OWNER REV NEW_OWNER '原负责人停止及现场核对证据'` 仅在确认旧协调者停止并清点执行者后使用。保留未决动作和资源。旧 rev 的写入失败时重新读取，不得换成最新 rev 直接重放。锁只能约束使用同一账本的参与者，不能终止外部进程。
- `main` 控制主线集成与推送，`release` 控制共享发布产物。每台设备单独建任务，`close` 会将最终摘要原子写到 `device.odin3` 等保留槽。关闭前先读旧槽，摘要必须含已核实运行版、候选、结果、前版及回退依据。设备状态未知时不要关闭。跨阶段按独立任务交接，避免持有 A 等待 B 的循环。
- `read NAME` 读取摘要，`pin NAME REV '摘要'` 条件替换。缺失时 REV 用 `new`。可写槽为 `handoff`、`decisions` 和非设备资源对应的 `session.input` 等。会话索引存 host、thread、职责、worktree、最后验证的 SHA 和可复用状态，使用后刷新。设备槽由关闭任务更新。并发冲突时合并现场事实。
- `list` 返回一页在途任务、所有占用、超过 30 分钟未更新的任务和槽名。历史用 `list --history`。按 `--page 0` 起每页 16 条，接手时按 `has_more` 读完在途页，并按 `held` 核对遗漏。分页期间有变动时按任务 ID 再核验。旧版本、忙锁、损坏或丢失按[恢复规则](recovery.md)处理。
- 复用 `session.input` 等执行者时，同时申领同名模块资源（如 `input`）。一个执行者只用一个主索引，跨模块使用时保持原索引并补齐其他资源，防止重复派工。

## 容量与清理

计划、意图、回执、进度等每字段最多 1536 UTF-8 字节，固定摘要槽最多 4096 字节。仅存结论与定位信息，禁止写凭据、用户私密内容、原始输出或截图。每次常规写入同一事务中回收超过 30 天或超出最新 256 条的终态任务，每次最多 32 条。过期 30 天且对应资源空闲的专项索引一并回收。固定槽和在途任务不自动删除。每个在途任务至少独占一个枚举资源，资源用尽时先核对积压。

`gc` 只预览，`gc --apply` 执行一批。存量积压时可重复直到预览为空。SQLite 保留空页供复用，不承诺立即缩小文件。任务清理后不再有永久去重记录，禁止复用 ID 或据此推断从未执行。迁移前保留必要结论。不会删除 Codex 会话、Git 分支、worktree、日志、安装包、备份或用户文件。大文件路径只做清单，按所有权和保留要求另行处理。
