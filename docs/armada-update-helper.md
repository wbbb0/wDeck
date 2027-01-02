# Armada 系统更新服务

wDeck 读取本机版本、频道、待重启状态和检查新版本时，无需安装此服务。下载并安装、切换频道和回退需要服务，由管理员另行安装。普通 ARM64 包及其安装器不会写入系统服务或 polkit 规则。这套接口仅供 wDeck 的 Armada 更新使用，不改变 Steam 客户端、原版游戏模式或桌面工具的网络配置。

## 无线驱动和系统组件

在「系统 → 更新」选择「检查更新」检查当前通道的系统镜像。服务可用时选择「更新 Armada 系统」并确认，暂存部署后会提示重启。进度来自原厂更新器的整体读数。也可在 Armada 系统详情查看当前版本，并从「通道与恢复」切换通道或回退。未安装服务时，可在原厂工具中完成安装。要确认某个驱动是否变化，需比较部署中的实际版本。

以 Odin 3 的 `20261109.dfed5d6` 部署为例，使用中的 `ath12k` 位于内核 `7.2.6` 的只读模块目录。已在当前 OSTree 部署中核对该文件，RPM 查询没有对应的独立驱动包。无线固件另有 `atheros-firmware` 版本记录。更新中心按 Armada 镜像更新这些组件，不单独替换内核模块。排查时可在升级前后运行以下只读命令，对照启动版本、模块文件和固件包，再复测同一网络上的连接和传输。

```sh
rpm-ostree status
uname -r
modinfo -n ath12k
rpm -q atheros-firmware
```

## 管理员安装与移除

在可信的构建环境核对安装程序和服务源码，记录两个文件的 SHA-256。将同一版文件传到设备，在受信任、仅管理员可写的目录中核对摘要后执行。保留这两个文件及摘要，用于移除和更换版本。不要在可被普通用户改写的目录中提权运行脚本。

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

支持普通 `/usr/local` 和 Fedora 的 `/usr/local → /var/usrlocal`。安装器检查目录归属和写权限，拒绝未知链接、不同内容、权限异常或服务仍忙。独立安装和受管维护共用运行目录锁及停止判定。只接受原单元或确认未安装的状态。附加配置仅允许系统默认的 `/usr/lib/systemd/system/service.d/10-timeout-abort.conf`，文件须非空且为常规文件，文件和各级目录须由 root 持有，不允许符号链接、组或其他用户写入。允许已停止的 `inactive/dead` 和 `failed/failed`，要求无排队作业、主进程、控制进程、有效待接管请求、未结束任务或厂商写入进程。无法核实则停止维护。

重复安装同一版可补齐缺失文件。独立安装器独占创建缺件，在写入、撤回和重载后核对文件身份与内容，并回读单元加载状态。遇到外部改动或新作业时，可能留下尚未恢复的文件。请保留现场，待服务停止后核实三份文件及系统单元，再决定是否补齐。更换版本先用旧版移除，确认成功后再装新版。卸载前等待更新结束，使用同一套已核对文件。

```bash
sudo /usr/bin/python3 -IBS tools/install-update-helper.py uninstall \
    platform/armada/update-helper --sha256 "$HELPER_SHA256"
```

若安装中断，核对文件和服务现状后重试同一操作。文件遭外部修改时需由管理员先检查差异，安装程序会保留它。移除服务不会撤销已暂存的系统更新、已选择的频道或回退计划。

## 权限及任务生命周期

- 调用方式为 `/usr/bin/pkexec --disable-internal-agent /usr/local/libexec/wdeck-update <操作>`。原厂操作仅允许 `install`、`channel` 或 `rollback`，另外提供限于过期请求的 `--reconcile`。polkit 检查请求者，服务和系统服务再次用 logind 确认当前 seat0 属于该用户、活动、本地且未锁定。若用户服务未被 polkit 识别为本机活动会话，拒绝操作。不要为此放宽到所有远程或后台用户。
- 规则授予符合条件的同一用户进程请求这三种固定操作的能力，无法凭此验证物理按键或区分同一用户的各应用。需由设备管理员评估此范围。服务拒绝命令、路径、自定义仓库、凭据、活动部署不一致和多余字段。仅接受原厂签名部署与支持的公开频道。
- 核对服务身份后，普通用户可直接运行 `/usr/local/libexec/wdeck-update --protocol` 查询协议。当前输出 `2`。此查询不接触系统服务，不能单独证明单元、规则、原厂依赖或当前授权可用。旧接口缺少操作标识或目标时保留只读查询。
- 标准输入为一份最多 16 KiB 的 JSON。每次操作由会话先保存唯一 `id`（32 位小写十六进制）、动作及目标，再交接给服务。所有请求带 `id`、官方仓库 `repository`、当前所选频道 `channel`、当前启动镜像摘要 `booted`。安装另带候选摘要 `target`、无认证 HTTP 代理 `proxy`（直连为 null）和 `no_proxy`。切换频道另带 `value`。回退另带已确认的上一部署 OSTree `checksum`。镜像摘要与 OSTree 校验值不可替换。
- 受理时返回 `{"accepted":true,"id":"…","action":"…","target":"…"}`。这里和任务状态中的 `target` 按动作分别取安装摘要、频道值或回退校验值。受理后仍需核对终态。拒绝返回 `{"error":"…"}`，其中 `unconfirmed` 表示交接未确认。遇到该结果、超时、退出或丢失回执时，先按已保存的标识、动作及目标核对系统服务、记录和真实部署，未确认前禁止重发。单凭目标相同无法区分原厂工具独立完成的操作。
- `/run/wdeck-update/request` 仅 root 可读写。服务认领后先发布 `running` 再移除请求，延迟超过 25 秒的请求在认领时失效。最新任务的 `status.json` 包含 `id`、`action`、`target`、`state`、`progress` 和 `error`。命令成功且复查目标吻合才写入 `done`。失败写入 `failed`，不承诺已撤销原厂动作。代理、命令输出、诊断原文不写入公开状态。
- 若提交方写入请求后退出且服务一直未接管，可用 `--reconcile` 传入仅含原 `id` 的 JSON。只处理同一用户的请求，与服务认领、收尾和维护共用运行目录锁。确认请求完整且已过 25 秒期限、单元确实停止、无厂商写入进程和未结束任务时，仅结算为 `interrupted`，返回 `{"reconciled":true,"id":"…"}`。之后仍须读回终态。该入口不会启动更新服务或执行原厂操作。维护检查也会在锁内结算符合条件的过期请求。遇到旧版格式，只允许核实完整目标后按中断收尾。原请求无法核实时保留现场，禁止直接删除或重新发起操作。
- 在同一运行目录先独占写入终态 `<id>.json`，再更新最新任务。服务意外终止时，`ExecStopPost` 用已保存的终态补齐快照，未完成的标为 `interrupted`。若收尾也中断，快照仍为 `running`，维护方仅在锁内确认服务停止、无待接管请求和厂商写入进程后，才用标识、动作和目标全部匹配的独立终态恢复快照。缺少终态或记录不一致时继续阻止维护和新操作。同一标识不能覆盖记录或再次执行。每次开机至多保留 256 条终态，每条最多 4096 字节，满额时以 `limit` 拒绝新请求。重启会清空这些记录，之后须重新核实实际启动、待生效和回退部署。
- 外接电源必须在线，有可读的内置电量时要求至少 30%。更改频道无需外接电源。已有待生效部署或排队回退时阻止新的操作。入口通过文件锁和系统服务状态串行交接，执行前再检查原厂进程与部署。外部更新器不共用此锁，最终互斥由系统更新工具负责。
- 代理只传入本次镜像查询和原厂更新进程。服务使用固定的干净环境，显式设置大小写的代理与绕过变量，失败不会自行切换到直连。保留原厂签名和空间校验。频道会影响原版系统更新，Preview 对应镜像标签 `testing`。可识别的频道不保证已经发布镜像。
- 调用原厂 [armada-update](https://github.com/armada-os/armada/blob/dfed5d6/system_files/usr/libexec/armada/armada-update) 完成下载、导入和暂存。这是同一次操作，百分比是原厂综合进度。退出页面不会取消更新。原厂按可变频道标签安装，无法锁定远端标签。服务会在执行前比对目标摘要，结束后核对实际暂存摘要与镜像。若发布者在期间更换目标，可能已经暂存另一版，此时显示目标变化，必须重新查看系统状态，服务不会自动重启或覆盖。
- 回退和频道选择经由原厂 [Armada Tools](https://github.com/armada-os/armada/blob/dfed5d6/system_files/usr/lib/armada/armada_os.py) 执行。回退前根据已确认的 OSTree 校验值，在 rpm-ostree 中唯一定位上一部署。该部署必须兼容，签名引用必须与 Armada Tools 返回的旧镜像精确匹配，来源限于 `ghcr.io/armada-os/armada` 或 `ghcr.io/virtudude/armada` 的 `stable`、`beta`、`testing` 标签。未签名的历史部署、第三方镜像及自定义频道均不由 wDeck 回退，需在原版工具中评估和处理。
- 暂存成功后应保持供电并正常重启。关机阶段可能同步内核和 [OpenABL](https://github.com/armada-os/armada/blob/dfed5d6/packages/openabl-updater/README.md)。不要强制断电。回退指系统部署，不保证还原引导固件。若更新后 wDeck 无法通过启动兼容性检查，继续使用原版会话和 Armada Tools。

## 验证范围

`python3 -I -B tests/updates/test_helper.py` 使用临时目录、假系统调用和本地替身更新器，覆盖交接前后超时、丢回执、同标识重复请求、首次读取终态、记录上限、授权、请求校验、代理、断网、供电、厂商竞争、进度、目标变化、回退、服务中断、维护互斥及安装回滚。安装文件归属的正向用例需隔离环境中的 root。测试不安装系统服务。

首次在具体 Armada 版本启用前，需验证系统目录及 SELinux 标签、用户服务的 polkit 活动会话身份、实际 bootc 镜像字段、代理能否覆盖镜像层下载、关机同步和重启后的部署。隔离模拟不能证明上述实机行为。
