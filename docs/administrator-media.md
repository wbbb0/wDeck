# 管理员介质

[系统组件服务](system-components.md)需要独立的管理员信任。普通前端、签名更新包和桌面安装工具均不能创建或升级管理员入口。没有该入口时，保留已有组件和用户材料，可稍后配置或只安装前端。管理员介质不执行系统镜像更新，不调整 sudo 规则。

## 发行与预置

在受信发行环境审核对应版本源码，特别是 [管理员入口](../platform/armada/admin/)、[系统服务](../platform/armada/system/)、电源租约、更新助手和策略。管理员签名密钥必须与普通发行密钥不同，均不随包分发。用已签名的 ARM64 v2 三件套、已核实的普通发行公钥和独立管理员签名密钥生成专用介质。输出放在发行目录之外。

```sh
/usr/bin/python3 -IB tools/package-admin.py "$assets" --public "$release_public" \
  --expected-tag "$tag" --admin-signing-key "$admin_private" --output "$media"
```

工具验证完整发行包，检查两边共用文件以及更新助手安装器生成的单元和策略摘要。所有管理代码只取自已审源码，另保留签名发行清单及签名。接管已有服务时，可分别加 `--legacy-power` 或 `--legacy-armada-update`，指向管理员独立核实的旧版对应组材料目录。目录内应是该组的全部原始文件，按包内名称平铺。只把核准摘要纳入签名，禁止从待接管的机器反推摘要。未核准、缺件或被改过的旧组均保留现场。完整匹配时将整组作为受保护的当前副本保留，供后续按原权限修复。非受管电源租约仍不能通过 System1 接管或本地补件。升级原登记时沿用其信任与旧组约束。

管理员应从可信独立渠道取得管理员公钥并核对指纹。先把 `wdeck-admin` 和 `wdeck-admin.sig` 放到所有祖先均仅 root 可写的专用目录，核实文件归属、无链接和在用版本。核实发行序号不低于设备已有正式记录，同序号须同清单。仅在管理员明确授权的维护窗口、可信本机 root 环境执行以下步骤。首次预置和更新预置使用同一命令。不得执行用户目录中的脚本或采用介质自带的公钥作为信任依据。

```sh
/usr/bin/openssl pkeyutl -verify -pubin -rawin -inkey "$pinned_admin_public" \
  -in "$media/wdeck-admin" -sigfile "$media/wdeck-admin.sig" &&
/usr/bin/python3 -IBS "$media/wdeck-admin" provision
```

预置原子发布 `/var/usrlocal/libexec/wdeck-admin/{wdeck-admin,admin.json}`，保留服务现状。桌面须核对路径及祖先、root:root、单链接与权限 0755、0644。清单为版本 1，含发行序号 `serial`、发行清单原始字节的 SHA-256 `manifest`、普通发行公钥 DER 的 SHA-256 `key` 及入口文件的 SHA-256 `tool`。预置更新不能换公钥、降序号或改变已见同序号对应的发行清单。存在未结事务时先恢复。

## 桌面授权

可信桌面核实发行材料与本次操作，向用户显示实际变更。仅通过固定的 `/usr/bin/pkexec --disable-internal-agent /var/usrlocal/libexec/wdeck-admin/wdeck-admin` 传入下表动作及核实过的 `manifest`。没有密码输入参数，无用户路径、URL、策略或命令参数。仅接受本地 armada 账户、已解锁的活动 seat0 Plasma Wayland 登录及受支持的设备。拒绝、取消或登录变化后不得自行重试。返回 0 后仍需核实管理服务与组件状态。

| 动作 | 范围 |
| --- | --- |
| `setup` | 首次建立或升级管理端，核实发行签名、有效期、设备、既有组和回退副本，保留回执与最高序号。 |
| `revoke` | 两个组件组均已确认缺席才撤销管理端。受保护的登记与最高序号保留，下次建立继续使用。独立预置入口保留。 |
| `recover` | 用原预置版本撤回未提交的管理员事务。只处理管理员文件，不代替组件事务恢复。 |

服务与入口共用 `/var/lib/wdeck-admin` 目录锁。服务占用时等待正常空闲退出，不停止进程。维护复用厂商更新和电源租约锁，不接管在用租约。未纳入本管理端记录的旧 System1 实例须由原管理员持受信介质核查，不得直接重建记录。组件组仍由用户逐项确认，经 System1 预约和授权，按[电源迁移](power-migration.md)要求完整重登。

固定注册包括 `/etc/systemd/system/wdeck-system.service`、`/etc/dbus-1/system.d/org.wdeck.System1.conf`、`/var/usrlocal/share/dbus-1/system-services/org.wdeck.System1.service`，以及 `/var/usrlocal/share/polkit-1/actions/org.wdeck.system.policy`。若发行版在 `/usr/share/polkit-1/actions/` 预置同名且完全一致的动作，沿用并保留。安装检查真实可激活名称、动作及授权级别和单元来源。搜索路径不受支持或服务状态无法确认时停止。不可通过改写只读系统目录、放开策略、匿名授权补救。

## 失败与恢复

正常撤销管理端时，持锁复查两个组件组均不存在，原子发布 `/var/lib/wdeck-system-retired`。它是 root:root 0644 的单链接常规文件，仅含 ASCII 文本 `wdeck-system-retired-v1 <UID> <board>` 和一个换行符。客户端要核实本机 armada 的十进制 UID、设备树标识与文件归属，并确认事务标记、管理服务目录和两处系统登记目录均已消失。状态未知或目录重新出现时不得采信。重新建立管理端前先撤下标记，中断恢复沿用同一事务。标记只供确认已撤销，不能据此授权安装、更新或接管组件。

- `/var/lib/wdeck-admin-transaction` 存在表示管理端尚待对账。服务在导入模块前检查锁和该标记。事务将原值和目标持久化后才发布。能确认失败时自动还原。若进程中断，重新确认后用 `recover` 恢复。发现不属于原值或目标的文件、身份不符、未决组件操作或遗留 `.wdeck-<操作号>` 时保留现场，按[争用核查](system-components.md#提交与恢复)处理。
- `/var/lib/wdeck-admin/record.json` 和撤销后的 `retired.json` 为受保护的管理员记录。不得删除记录、降低序号或用旧备份覆盖新记录。`.intent` 是发布事务标记前的暂存，`.done` 是标记移出后的清理现场。若残留，管理员需在独占维护期间核对标记、登记和正式文件，独立保存异常材料后再移出已核实的残留。
- 使用普通 Linux 账户执行 `/usr/bin/python3 -IB tests/updates/test_admin.py`。测试用合成包、两把临时密钥、非特权隔离目录、私有 D-Bus、模拟授权和服务，不验证真实设备上的系统授权、搜索路径、重载、实体断电或生效状态。
