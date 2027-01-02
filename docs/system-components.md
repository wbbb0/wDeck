# 受信系统组件更新

[系统组件管理服务](../platform/armada/system/) 由管理员独立审核和安装，按需启动。只接受一个固定组件组的操作。用户包、在线检查、普通启动和纯前端迁移都不建立系统信任或更改策略。没有受信服务时可继续使用原有助手和纯用户态功能。不能把服务缺失、超时或未知回执解释为组件已停用。

## 初始信任

首装和安装端自身更新须由可信本地管理员工具完成。以下是安装布局与审核条件，本目录不含自动安装、提权或启用策略的脚本。

- 系统服务由系统总线按需以 root:root 启动，使用独立受信目录 `/var/usrlocal/libexec/wdeck-system`，命令为 `/usr/bin/python3 -IBS /var/usrlocal/libexec/wdeck-system/system-service`。固定环境，禁止继承用户的 Python 配置、总线地址或可写导入目录。服务空闲 30 秒自行退出。保留主机挂载命名空间，以便核实电源恢复。仅适用于已核实的 Armada ARM64、支持的设备树及 SELinux 未启用环境。
- 目录内单独核实 `system-service`、`endpoint.py`、`components.py`、`material.py`、`armada_adapter.py`，以及同批受信 `tools/{install-armada.py,wdeck-update.py,install-update-helper.py}`、`platform/armada/{handheld.py,update-helper}` 的副本。启用电源还需要 `power_adapter.py` 和同批 `platform/armada/power/lease` 的独立副本 `power-lease`。这些文件均置于同一目录。普通包不能更新该目录。目录、祖先、代码和发行版的 PyGObject 仅允许 root 写，禁止未审查文件或导入缓存。
- 系统总线仅允许 root 持有 `org.wdeck.System1`，仅向目标本机用户开放下列固定接口。独立核对[管理员动作模板](../platform/armada/system/org.wdeck.system.policy.in)，活动本机用户要求一次管理员验证，不保留跨目标授权。保留消息尾缀。安装端和动作模板均不属于常规更新目标，不扩展现有 `wdeck-update` 的免交互权限。
- `/etc/wdeck-system/trust.json` 为 root:root 0600。沿用发行工具的 `source`、`channel`、`target`、`key` 四字段，分别固定到该项目 GitHub Releases API、`stable`、`armada-aarch64` 和独立核实过的 Ed25519 公钥 DER 十六进制。另有必填对象 `legacy`，通常为空。接管已安装的服务时只登记管理员从受信旧材料独立重建的对应组件摘要，按 `install-armada.py` 的 `component_digest` 和包内文件模式计算。禁止从待接管的现场文件自动登记。旧组缺件、不匹配或非本项目文件均保留现场。
- 管理员预建固定目标父目录和仅 root 可写的祖先。受信记录目录为 `/var/lib/wdeck-system`，root:root 0700。仅全新安装可用 `components.initial(material, handheld.detect().compatible)` 建立 `state.json`，用受信 `save` 原子持久化为 0600。已有正式发行记录时，先独立验证并带入相应 `high` 和 `seen`，不得因迁移回到较低序号。记录缺失、换机、信任不符或无法解析时拒绝服务，切勿重新初始化来修复。
- 管理员还需核实固定单元、服务激活配置、系统总线访问范围、登录归属与回退介质。未在实际设备建立或确认这些条件时，不提供可用的桌面续办承诺。可信桌面入口需重新读取原始材料、展示实际变更并重新预约。

## 调用契约

系统总线名称和接口为 `org.wdeck.System1`，对象路径为 `/org/wdeck/System1`。客户端需固定服务唯一名并核实 UID 为 0。系统端用真实发送连接取得 UID、PID 和进程出生时刻。仅允许指定本机用户及当前已解锁的活动 seat0 登录。通常按 logind 的进程会话核对，Gamescope 的用户服务和核心作用域另按 UID、活动桌面和实际 cgroup 核对。授权主体是本次发起 Apply 的连接，重连不能继承旧挑战。

| 方法 | 输入 | 输出 | 用途 |
| --- | --- | --- | --- |
| Inventory | 无 | `ay` | 读取 UTF-8 JSON，不能触发授权 |
| Reserve | `s as ah` | `ay ay` | 一项动作、仅一个组件标识、固定材料描述符，返回操作号 16 字节和目标摘要 32 字节 |
| Apply | `ay ay` | `ay ay y` | 同一登录内明确确认后调用一次。验证、提交和生效由受信端执行 |
| Cancel | `ay ay` | `ay ay y` | 仅在提交前撤销。若已提交，返回实际状态 |
| Status | `ay ay` | `ay ay y` | 核对相同操作号、摘要及原用户，断线后只查不重发 |
| Acquire、Release | `u t` | `y` | 电源租约专用，传监督进程 PID 和出生时刻。0 未核实，1 成功，2 安全未开始 |

`install`、`update` 和 `repair` 按顺序传 `release.json`、`release.sig`、完整包三个只读常规文件描述符，索引为 0、1、2。用本机可信存储的暂存文件，调用方自行保留一套原始材料。系统端不接收路径、URL、命令、任意服务名或脚本。以有界分块读取，不改变调用方偏移。核对文件变化和空间后，在私有暂存中复用发行清单验签、整包摘要和受限解包校验。仅将固定组件组留作本次预约。签名元数据、目标、平台、协议、机型、通道、有效期和最高序号都要符合。已见同序号只接受同清单。系统侧验收预约时推进最高序号，用户取消不会降低它。

`disable` 和 `restore` 不携带文件，仍须本人明确确认。前者只移除已完整核实的项目组，后者只还原本机上一次已核实的组或未安装状态。修复仅允许使用完全匹配的材料补齐已登记的缺件。更新不覆盖外部改动。组件标识只有 `armada-update` 和 `power`。

Inventory 的 `version` 为 1，`components` 对两个固定标识分别返回 `status`、`version`、`digest`、`protocol` 和布尔 `rollback`。仅 `enabled` 返回已核实的组件摘要作为版本及摘要、协议 1。其余版本、摘要和协议为 null。状态分为整组在位 `enabled`、未安装 `absent`、适配器不可用 `unavailable`、登记后缺件 `missing`、冲突 `conflict`、提交待对账 `recovering`。只将已核实的启用项交给 `component_compatibility`，未知和冲突不能当成空组。在位状态不代表运行中的服务已健康。顶层 `pending` 通常为 null，未结提交返回 `operation` 和 `target` 小写十六进制及 `component`。

预约最长 300 秒。原连接保活到提交。只对 Apply 做一次 `org.wdeck.system.apply` 授权，挑战限 180 秒。拒绝、取消、失联、休眠及过期均不能复用。电源适配若要求桌面则在挑战前返回 7。完整约定见 [Auth](../apps/auth/README.md)。回执始终带原操作号和摘要。状态字节依次为 0 未知、1 验证中、2 已接受、3 已完成、4 拒绝、5 已取消、6 失败、7 需要可信桌面。仅 3 表示完成。服务重启会撤销尚未提交的预约，保留最近 32 个结果。服务端不保存密码或系统挑战令牌。

## 提交与恢复

1. 同时最多一个准备或授权任务。会话侧等待验证时释放用户安装锁。系统端持有独立记录锁，准备和验证不持有电源生效锁。归还原租约时仍核实原进程、UID 和出生时刻，允许已经失去活动身份的原持有者归还。厂商任务忙时结束本次尝试，待任务完成后重新确认。
2. 受信端在适配器互斥范围内再次核对旧文件、所有者、组、权限、服务状态、身份和时限。先原子持久化包含操作、原组、实际存在的成员、目标组和服务快照的提交意图，再改动固定目标。到此取消只返回实际进度。单文件同目录原子替换并同步目录，组内按依赖顺序写入，停用时反序。电源升级先放入能核验整组依赖的风扇启动器，回退旧版时最后才换回旧启动器。跨目录依靠排他锁和恢复记录保证一致性。
3. Armada 系统更新服务、固定单元和规则整组核对，单元和规则必须与管理员审核副本完全一致。沿用厂商更新互斥和在途任务检查，禁止移除后重装来更新。电源组按独立适配器检查完整重登边界、租约与恢复状态。生效后必须先由适配器核实服务，再回读文件并记录完成。
4. 失败或中断后仅在每项仍与原值或目标值相符时按快照恢复，重启服务会重新对账。恢复确认后记录原操作失败。无法核实时保留意图和原材料，停止后续变更，交由管理员核查。显式恢复上一组仍需一次独立授权。每组最多保留上一份回退材料，受保护记录上限 10 MiB。

## 隔离回归

在 Linux 普通用户的专属临时副本运行。需要系统 Python、OpenSSL、PyGObject 和 dbus-daemon。

```sh
/usr/bin/python3 -IB tests/updates/test_components.py
/usr/bin/python3 -IB tests/updates/test_components_bus.py
```

样本使用合成签名、模拟设备和服务。总线测试只连接临时私有总线，验证真实 Unix 文件描述符和消息往返。授权结果由替身提供。仍需独立验证真实管理员审批、登录归属、目标路径、厂商任务互斥、服务重载、物理断电、系统恢复介质及双机操作。
