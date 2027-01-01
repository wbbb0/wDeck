# 用户级统一更新事务

Journal 的 v1 字段及登记、来源、高水位、签名和回退语义保持不变。系统待办保留一套原始清单、签名和完整包于用户安装根的 `update-materials`，附属记录绑定信任配置、签名清单摘要、版本记录和原包大小。等待系统时只设置 `prepared`，不选择 `current`，不提前记 `active`，请求结束释放安装锁。普通纯前端最终 `ready` 取消沿用原行为；需要等待系统的候选及取消继续重验保留原材料。

## 调用契约

沿用原 JSON 行协议。新增输入 `{"op":"continue","proof":"…","library":[dev,ino]}` 和 `{"op":"discard","proof":"…","library":[dev,ino]}`。凭据分别绑定动作、当前 Journal 和材料记录，不能互换。库身份、页面及管理实例授权仍由 Session 负责。请求不接受系统命令、服务名、自由写路径或密码。

系统待办不发 `ready`，直接返回 `status`，保留实际 `selected`、`active`，追加 `prepared`（目标标签）、`prepared_size`（原包体字节数）、`continue` 和 `discard` 两个凭据、`update_phase:"system-required"`、`reason` 和 `system_state`。没有可用的可信桌面入口，不提供桌面操作或虚构的系统操作号。只读查询不预约、不提交系统变更、不发密码挑战。

`reason` 为 `system-required`、`system-unavailable`、`system-incompatible` 或 `system-recovery`。前者表示旧协议或必需组件条件不满足；后三者分别表示受管组件无法核实、实际启用组件协议不兼容，以及受信端有未完成操作或缺件、冲突、恢复。`system_state` 为 `unknown` 或 `blocked`；系统条件恢复且尚未选择版本时，返回 `update_phase:"prepared"`、`system_state:"verified"`，不带 `reason`。存在可继续材料时，不同时提供新候选的安装凭据。

继续操作重新验证本地原签名、来源绑定、有效期、高水位、完整包摘要、归档约束、已解包树及实际组件兼容性，不重新下载。重验发送 `verifying` 及 `verify_progress {bytes,total}`，总量与 `prepared_size` 相同。仍需系统处理时返回上述待办；可选择时才发原 `ready {proof}`，收到完全相同 `commit` 后再次核验文件、库、当前选择、有效期及实际系统状态，再选择目标。实际健康确认和组件读回通过后才记生效。

放弃需要独立凭据，经 `ready`/`commit` 确认后，清理未被 `current/active/previous` 引用的自有准备树与材料，成功返回原 `selected/active` 和 `discarded` 标签。清理前记录原目录与成员身份；中断后只返回 `prepared`、`update_phase:"discarding"` 和新的 `discard` 凭据，不提供继续、大小或原因。重试需要新确认和当前库身份，只移除仍匹配证据的成员，保留未知路径和被替换目录。仅当 `active == selected == running` 且目标未被运行、选择或回退记录引用时暴露继续和放弃。

`status` 另带 `selected_serial` 和不含真实地址的登记源种类 `source_kind:"github"|"local"|"https"`；有新候选才带 `candidate_serial`。`selected != running` 时提供 `relogin_required`：按已核实运行版的 `core-handoff.py` 公共常驻清单比较两树摘要，缺证据保守为真。不加载候选代码；没有待生效选择时不为此额外读树。

## 系统与恢复边界

查询固定系统总线 `org.wdeck.System1` 的 `Inventory`，绑定唯一名称并核对 UID 0，回执后复核名称归属。启用组件只按服务实际协议送入 U1 兼容检查；pending、missing、conflict、recovering 阻止选择。服务不可达、未就绪和明确停用分开。记住已观察到的受管组件；根侧 `/var/lib/wdeck-system` 或 `/etc/wdeck-system` 存在、或其状态无法读取时，也不能走未受管的假设。

没有受管记录或根登记痕迹的普通旧用户，只要当前、目标与保留回退均明确支持旧协议 1 且没有新增必需组件，可以纯前端更新。可选组件材料摘要变化不等于必须更新系统，不安装或替换助手。真正的系统安装、授权、回执和桌面续办由受信系统端另行完成；此实现不调用 Reserve 或 Apply。

普通选择、生效及热切换都核验有效树和实际系统协议。离线恢复允许跳过损坏的非目标树，恢复目标始终完整验证；恢复后首次确认旧版本时使用同样规则，不要求损坏且从未生效的版本通过校验。不会随前端回退降级系统助手。

热切换保持原八项返回值与 proof 结构，组件 Inventory 快照加入 proof 的 binding，并在启动前再次核对；常驻不符或系统状态变化拒绝交接。电源组件迁移必须完整退出并通过可信入口处理，租约代次间隙不构成系统切换许可。冷启动失败依赖独立可信恢复入口，不承诺旧监督器自动恢复。

## 隔离检查

运行 `python3 -IB tests/updates/test_journal.py`，使用临时密钥、包、目录和模拟只读系统回执。另运行既有 `test_frontend.py`、`test_format_frontend.py`、`test_guard.py` 和 `tools/test-handoff.py`。这些用例不代替真实系统授权、ARM 双包、U3/U4 联合和双机验收。
