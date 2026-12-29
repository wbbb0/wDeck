# 需求队列与会话交接

在同一协调主机的 wDeck Git 工作树运行[账本命令](ledger.md)。下例以 PowerShell 的 `$ledger` 表示 `.agents/skills/wdeck-coordinator/scripts/ledger.py`。检查退出码与 JSON。脚本不发送消息、不启动会话、不部署。队列和执行任务共用 SQLite，需求不占执行资源，也不取代 `begin/prepare/ack/close`。

## 角色与恢复

先运行 `python -IB $ledger roles`，以 `$env:CODEX_THREAD_ID` 对照 product 和 executor，并核实宿主、项目和会话状态。ID 仅用于防止误操作，不是安全凭据。绑定保存在本机，不提交仓库。普通会话不冒用其他 ID。

首次明确要求建立两个角色时，先核实原负责人、在途任务和实际会话。用 `python -IB $ledger bind new PRODUCT_ID EXECUTOR_ID` 原子增加需求表及绑定，保留原任务和摘要。无绑定不自动初始化。轮换时确认旧角色已停止相应写入，核实在途工作和权限，用 `roles` 最新的 rev 替换 new。新执行者继承未结需求，逐项核对原执行任务，按[恢复规则](recovery.md)另行接手，不能重派。新交互会话读 `read product`，执行会话读 `read handoff` 和 `read decisions`。旧分支使用主仓库最新版脚本。

绑定后仅现任或接任执行者可以按授权重新绑定，交互角色不能自行换绑。只更换交互会话时保留执行者的空闲状态。执行摘要、专项索引和显式清理限绑定的执行者写入。独立会话仍可按授权使用自己的执行任务，写入者须与 owner 一致，接管时为新 owner。缺失会话身份时先核实宿主环境，勿伪造 ID。

## 读写与回执

```powershell
python -IB $ledger queue
python -IB $ledger queue --history
python -IB $ledger request ID
python -IB $ledger read product
```

每页 16 项，按 has_more 递增 `--page`，变动时按 ID 再查。待回执变更排前，其余优先级 5 到 1，同级按入队顺序。ID 用全新 UUID，重试保持不变。每次写用上次返回的 rev。失败或响应丢失先读回，核对内容、状态、版本和实际副作用，不换 ID 重发。入队和更新都不会触发执行账本的清理。

交互主会话命令示例，每行按场景单独使用。

```powershell
python -IB $ledger submit ID '目标、非目标、验收、依赖、授权限制和依据' --priority 3
python -IB $ledger priority ID REV 5
python -IB $ledger withdraw ID REV '用户撤回，尚未领取'
python -IB $ledger change ID REV '用户要求暂停部署，保留已完成测试'
python -IB $ledger pin product REV '方向、决定、未决项和需求 ID'
```

只有 queued 可调优先级或撤回。替换未领取需求先确认撤回成功，再提交新 ID 并注明关联。已领取的补充、答复、暂停或取消用 change 追加，不改原文或执行状态。已交付后的新要求另建关联需求。旧任务没有需求 ID 时，重要变更注明原 job 和操作标识，提醒执行者核对原任务，勿重复实施。

执行主会话按进展使用以下命令。

```powershell
python -IB $ledger report ID REV claimed '已领取，核对依赖'
python -IB $ledger report ID REV running '执行任务 ID、候选与测试进度'
python -IB $ledger report ID REV blocked '暂停已确认，已完成的动作和待决定事项' --ack '现行完整范围，保留所有限制'
python -IB $ledger report ID REV running '用户已答复，继续原任务' --ack '答复后的完整范围'
python -IB $ledger report ID REV done '提交、远端、设备、验收及未测项'
python -IB $ledger park
```

queued 先领取为 claimed，再进入 running 或 blocked。可重复更新进度。只有 running 可完成；已领取的需求确认安全停止后可报 cancelled。存在 changes 时先核实全部变更，再用同一次 report 的 `--ack` 给出现行完整 scope，在 receipt 写明处理结果和依据，未决则 blocked。原始 original 始终保留。最新回执覆盖旧回执，保留关联 job 和证据定位。需求终态不释放任何执行资源。

## 通知与空闲

- 普通入队或变更后读取返回的 wake 和实际执行会话状态。执行中且 wake 为假只排队。空闲、已 park 准备退出或异常结束时，获用户明确授权后向已核实的执行会话发送一次简短唤醒，指明需求 ID 并要求查队列。多单合并提醒，已送达或在处理时不重复发送。未确认收到时先查会话和回执。无发信授权或工具时保留需求，明确告知尚未唤醒。
- 暂停、取消、收窄授权或影响当前交付正确性的变更立即按授权通知执行会话，即使写队列失败也要传达限制。核对实际停止点，不能把发出消息当作已停止。普通进度从账本读取，无需打断。脚本无法中断正在执行的外部命令。
- 执行会话每次 report 自动退出空闲状态。结束前 park 和入队在同一数据库串行。若有未处理工作，park 会拒绝，回查继续；若先 park，后续提交会返回 wake。仅剩没有待回执变更的 blocked 项时允许结束。异常退出后靠实际会话状态和下次对账恢复，不保证自动重启。

最多 64 个在途需求，满时先核实积压，不能自动丢弃。范围及待回执变更各 4096 UTF-8 字节，单次变更与回执各 1536 字节。需求写入时分批回收超过 30 天或最新 256 条之外的终态，每次至多 32 条。清理后不保证历史去重。只存简要结论，不写凭据、私密原文或大段日志。
