# Armada 系统更新助手

wDeck 读取本机版本、频道、待重启状态和检查新版本时，无需安装此助手。下载并安装、切换频道和回退需要助手，由管理员另行安装。普通 ARM64 包及其安装器不会写入系统服务或 polkit 规则。这套接口仅供 wDeck 的 Armada 更新使用，不改变 Steam 客户端、原版游戏模式或桌面工具的网络配置。

## 无线驱动和系统组件

在「系统 → 更新」选择「检查更新」检查当前通道的系统镜像。助手可用时选择「更新 Armada 系统」并确认，暂存部署后会提示重启。进度来自原厂更新器的整体读数。也可在 Armada 系统详情查看当前版本，并从「通道与恢复」切换通道或回退。未安装助手时，可在原厂工具中完成安装。要确认某个驱动是否变化，需比较部署中的实际版本。

以 Odin 3 的 `20261109.dfed5d6` 部署为例，使用中的 `ath12k` 位于内核 `7.2.6` 的只读模块目录。已在当前 OSTree 部署中核对该文件，RPM 查询没有对应的独立驱动包。无线固件另有 `atheros-firmware` 版本记录。更新中心按 Armada 镜像更新这些组件，不单独替换内核模块。排查时可在升级前后运行以下只读命令，对照启动版本、模块文件和固件包，再复测同一网络上的连接和传输。

```sh
rpm-ostree status
uname -r
modinfo -n ath12k
rpm -q atheros-firmware
```

## 管理员安装与移除

在可信的构建环境核对安装程序和助手源码，记录两个文件的 SHA-256。将同一版文件传到设备，在受信任、仅管理员可写的目录中核对摘要后执行。保留这两个文件及摘要，用于移除和更换版本。不要在可被普通用户改写的目录中提权运行脚本。

```bash
sha256sum tools/install-update-helper.py platform/armada/update-helper
```

下例在设备上已核对的目录中执行，`HELPER_SHA256` 取自可信构建环境。

```bash
sudo /usr/bin/python3 -IBS tools/install-update-helper.py install \
    platform/armada/update-helper --sha256 "$HELPER_SHA256"
```

安装器写入以下三个 root 所有的文件。系统服务只在提交操作时启动。安装不会启动服务、更新系统或重启。

| 文件 | 用途 |
| --- | --- |
| `/usr/local/libexec/wdeck-update` | 固定请求入口和服务执行程序，0755 |
| `/etc/systemd/system/wdeck-armada-update.service` | 独立执行、阻止常规睡眠和关机、意外退出收尾，0644 |
| `/etc/polkit-1/rules.d/49-wdeck-update.rules` | 仅允许本机活动的 Armada 用户请求上述入口，0644 |

支持普通 `/usr/local` 和 Fedora 的 `/usr/local → /var/usrlocal`。安装器检查目录归属和写权限，拒绝未知链接、不同内容、权限异常或服务仍忙。重复安装同一版可补齐缺失文件。更换版本先用旧版移除，确认成功后再装新版。卸载前等待更新结束，使用同一套已核对文件。

```bash
sudo /usr/bin/python3 -IBS tools/install-update-helper.py uninstall \
    platform/armada/update-helper --sha256 "$HELPER_SHA256"
```

若安装中断，核对文件和服务现状后重试同一操作。文件遭外部修改时需由管理员先检查差异，安装程序会保留它。移除助手不会撤销已暂存的系统更新、已选择的频道或回退计划。

## 权限及任务生命周期

- 调用方式为 `/usr/bin/pkexec --disable-internal-agent /usr/local/libexec/wdeck-update <操作>`。入口只接受 `install`、`channel` 或 `rollback`。polkit 检查请求者，助手和系统服务再次用 logind 确认当前 seat0 属于该用户、活动、本地且未锁定。若用户服务未被 polkit 识别为本机活动会话，拒绝操作。不要为此放宽到所有远程或后台用户。
- 规则授予符合条件的同一用户进程请求这三种固定操作的能力，无法凭此验证物理按键或区分同一用户的各应用。需由设备管理员评估此范围。助手拒绝命令、路径、自定义仓库、凭据、活动部署不一致和多余字段。仅接受原厂签名部署与支持的公开频道。
- 标准输入为一份最多 16 KiB 的 JSON。所有操作都带官方仓库 `repository`、当前所选频道 `channel`、当前启动镜像摘要 `booted`。安装另带候选摘要 `target`、无认证 HTTP 代理 `proxy`（直连为 null）和 `no_proxy`。切换频道另带 `value`。回退另带已确认的上一部署 OSTree `checksum`。镜像摘要与 OSTree 校验值不可替换。
- 接受后返回 `{"accepted":true,"id":"…"}`，拒绝时返回 `{"error":"…"}`。授权进程失败或超时时，先刷新服务及任务状态。不要仅凭请求连接断开就重复提交。受理仅代表交接到系统服务。
- 服务启动前，短暂的 `/run/wdeck-update/request` 仅 root 可读写。服务认领后移除，延迟超过 25 秒的请求失效。每次只保留一个任务的 `/run/wdeck-update/status.json`，包含 `id`、`action`、`state`、`progress` 和 `error`。状态为 `running`、`done` 或 `failed`。代理、命令输出、诊断原文不写入公开状态。服务意外终止时，`ExecStopPost` 把未完成任务标为 `interrupted`。重启会清空运行时状态，之后以实际启动、待生效及回退部署为准。
- 外接电源必须在线，有可读的内置电量时要求至少 30%。更改频道无需外接电源。已有待生效部署或排队回退时阻止新的操作。入口通过文件锁和系统服务状态串行交接，执行前再检查原厂进程与部署。外部更新器不共用此锁，最终互斥由系统更新工具负责。
- 代理只传入本次镜像查询和原厂更新进程。助手使用固定的干净环境，显式设置大小写的代理与绕过变量，失败不会自行切换到直连。保留原厂签名和空间校验。频道会影响原版系统更新，Preview 对应镜像标签 `testing`。可识别的频道不保证已经发布镜像。
- 调用原厂 [armada-update](https://github.com/armada-os/armada/blob/dfed5d6/system_files/usr/libexec/armada/armada-update) 完成下载、导入和暂存。这是同一次操作，百分比是原厂综合进度。退出页面不会取消更新。原厂按可变频道标签安装，无法锁定远端标签。助手会在执行前比对目标摘要，结束后核对实际暂存摘要与镜像。若发布者在期间更换目标，可能已经暂存另一版，此时显示目标变化，必须重新查看系统状态，助手不会自动重启或覆盖。
- 回退和频道选择经由原厂 [Armada Tools](https://github.com/armada-os/armada/blob/dfed5d6/system_files/usr/lib/armada/armada_os.py) 执行。回退前根据已确认的 OSTree 校验值，在 rpm-ostree 中唯一定位上一部署。该部署必须兼容，签名引用必须与 Armada Tools 返回的旧镜像精确匹配，来源限于 `ghcr.io/armada-os/armada` 或 `ghcr.io/virtudude/armada` 的 `stable`、`beta`、`testing` 标签。未签名的历史部署、第三方镜像及自定义频道均不由 wDeck 回退，需在原版工具中评估和处理。
- 暂存成功后应保持供电并正常重启。关机阶段可能同步内核和 [OpenABL](https://github.com/armada-os/armada/blob/dfed5d6/packages/openabl-updater/README.md)。不要强制断电。回退指系统部署，不保证还原引导固件。若更新后 wDeck 无法通过启动兼容性检查，继续使用原版会话和 Armada Tools。

## 验证范围

`python3 -I -B tests/updates/test_helper.py` 使用临时目录、假系统调用和本地替身更新器，覆盖任务交接、授权、请求校验、代理环境、供电、并发、进度、更新目标变化、回退、服务中断及安装回滚。安装文件归属的正向用例需隔离环境中的 root。测试不安装系统服务。

首次在具体 Armada 版本启用前，需验证系统目录及 SELinux 标签、用户服务的 polkit 活动会话身份、实际 bootc 镜像字段、代理能否覆盖镜像层下载、关机同步和重启后的部署。隔离模拟不能证明上述实机行为。
