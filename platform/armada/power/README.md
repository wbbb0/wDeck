# Armada 会话性能配置

支持 Pocket DS 和 Odin 3 的正式 wDeck 会话。管理员安装租约助手后，wDeck 启动核心前请 Armada 加载三档的 CPU、GPU 自动上限与风扇曲线。继续使用原厂档位选择、风扇控制和热保护。试运行、其他机型和未安装助手时沿用原有配置。

## 管理员安装

从同一已审核的源码版本取得以下四个文件。在可信构建环境记录 SHA-256，传到设备上仅管理员可写的目录并复核摘要。以下命令在 wDeck 会话之外执行。

```sh
sha256sum platform/armada/power/lease platform/armada/power/profiles.py \
    platform/armada/power/cpu.py platform/armada/handheld.py
sudo install -d -o root -g root -m 0755 \
    /var/usrlocal/libexec /var/usrlocal/libexec/wdeck-armada-power
sudo install -o root -g root -m 0644 platform/armada/power/profiles.py \
    platform/armada/power/cpu.py platform/armada/handheld.py \
    /var/usrlocal/libexec/wdeck-armada-power/
sudo install -o root -g root -m 0755 platform/armada/power/lease \
    /var/usrlocal/libexec/wdeck-power-session
```

助手只用设备已有的非交互 sudo 权限。安装不新增授权规则、启动服务或替换 Armada 文件。用户安装包不会激活助手。服务使用 Python pidfd 和 systemd；只在正式会话申请租约后启动。启用需要 root 管理且已存在的 `/etc/armada/power-profiles.conf`、Armada 电源服务与 PID 1 共用的挂载命名空间、可用的同步 Reload，以及目前支持的 SELinux 禁用部署。

## 自动风扇

临时配置用同一个机型下限生成三档曲线的低温段和 `[fan].min_pwm`。Odin 3 为 40，Pocket DS 为 32。调速仍由 Armada 执行，助手不直接写风扇节点。量化、升降速度、平滑、充电、休眠和失温保护沿用系统设置。两台样机的 `[suspend].fan_low_pwm` 均独立设为 51。若发行版省略此项，需先核实休眠是否会继承运行下限。

更新时同步安装 `profiles.py` 和 `lease`。退出会话后按下文的恢复流程重新加载原配置。助手校验风扇管理模式，具体 PWM 仍需在转速稳定后复核。测量条件及限制见[低温风扇曲线](../../../docs/validation/power-profiles.md#低温风扇曲线)。

## CPU 加速

正式会话控制中心的「系统」页在性能预设下方显示「CPU 加速」。每次进入默认自动，选择只保留到本次会话结束。关闭限制大核上限，自动只在低温且出现负载时短时提高，持续允许较高上限但仍按温度回落。性能档已使用最高实测上限，自动和持续在该档均保持原值。具体上限和验收见[性能验证](../../../docs/validation/power-profiles.md)。

服务只接受租约所属 UID 和监督进程的直接子进程 `wdeck-session` 的一条本地连接。性能线程校验对端为 root。协议只传三种模式及确认，不能传频率、路径或命令。旧助手、缺少 `cpu.py`、机型频点或温区校验不通过、无法建立连接时保留原有预设入口，隐藏加速项。旧核心不连接时保持静态三档。连接中断会撤回仍可确认归属的额外上限，本代继续持有静态三档。切换核心时会在本代退出后恢复并释放原租约，随后以新租约启动下一代。回退同样重新申请，均默认自动。

## 作用与恢复

- 助手保留原个人配置的其它设置，生成仅 root 可读的临时文件。读取期间绑定到原厂覆盖路径，Reload 返回即卸载绑定。它回读当前档位、CPU 上限和 GPU 自动上限。原文件内容及厂商配置无需改动。
- 同一时刻只有一个租约。正常退出先清理 wDeck 的每游戏性能状态，再从未覆盖的厂商与管理员文件同步 Reload。恢复失败会阻止由 wDeck 发起的桌面切换、关机或重启，上一会话留下的恢复记录也适用。服务通过 pidfd 等待监督进程退出，systemd 的 `ExecStopPost` 在监督进程或服务异常时负责恢复。恢复只卸载经确认属于此租约的绑定挂载。
- 控制连接断开时，若助手无法确认已归还自己写入的大核上限，服务会报告 `CPU ceiling release unconfirmed` 并立即由同一 `ExecStopPost` 恢复原始配置。恢复记录保留到检查通过。
- 切换模式、自动升降和断开归还共用异步回读。写入后仍读到原上限时，助手最多等待 40 ms，只做回读。确认各簇符合预期后才更新归属并向核心回执。写入后超时、读写错误或出现第三种上限组合会报告 `CPU write unconfirmed`，通过 `ExecStopPost` 恢复，避免把尚未生效的写入误判为已经归还。
- 动态核对档位时用系统的 `/usr/bin/busctl` 直读 Armada 的 `org.armada.Power1.GetStatus`，单次超时 160 ms，不复用上次结果。租约初始加载和退出恢复仍使用 `armada-power status`。
- 避免在申请或恢复时同时重载 Armada 电源服务、编辑电源配置或更新系统。这些管理员操作不使用 wDeck 的互斥锁。已有挂载、环境变化或校验失败会拒绝或撤回会话配置。普通退出会使用当时存在的原配置，因此外部有意修改的配置仍然生效。
- 若日志提示恢复待处理，先查看 `journalctl -u wdeck-armada-power-session.service` 与 `findmnt --mountpoint /etc/armada/power-profiles.conf`，排查冲突或恢复原厂服务后再重新进入正式会话。运行时记录保存在 `/run/wdeck-armada-power` 供下一次启动恢复。不要直接删除记录或盲目卸载未知挂载。

移除或更新助手前，先退出 wDeck 并核对临时服务已停止、绑定已移除且恢复记录已清空。若有可选风扇适配，移除助手前先按下文撤销适配。此后可删除 `/var/usrlocal/libexec/wdeck-power-session` 和 `/var/usrlocal/libexec/wdeck-armada-power` 中上面安装的三个 Python 文件。

## 可选风扇控制

以下扩展在 Armada 原有的电源服务内运行。仅支持通过下列检查的 Odin 3 和 Pocket DS。普通安装包不会安装特权文件。仅更新前端、未安装扩展或授权失败时无法应用新的高温点，原有自动控制继续工作。不要单独运行第二个风扇服务。

| 设备树型号和首个 compatible | 三档可调内容 | 正常运行下限 |
| --- | --- | --- |
| AYN Odin 3 · `ayn,odin3` | 四个联动点、95°C 末点、升降速、低温停转和起转增压 | 转动时 PWM 40 |
| AYANEO Pocket DS · `ayaneo,pocketds` | 每档仅调 95°C 末点。低中温沿用该档的原始 PWM 点和系统升降速度 | PWM 32，不开放停转和增压 |

两机各档的末点默认 100%，允许 80%–100% 整数。正常曲线从前一点插值到末点，之后保持末点值。每次采样取有效热点和滤波温度的较高者，达到 95°C 时立即保证至少实际档的末点输出，80% 为 PWM 204，100% 为 255。末点不按 8 量化。充电、故障、睡眠、内核与固件保护各自保留，不能把末点当成输出上限或硬件安全温度。

### 安装前核对

1. 在 wDeck 会话外，确认无人使用掌机、供电正常、温度平稳、没有待恢复租约和绑定挂载。记录两个配置文件的摘要、原始单元及所有 drop-in、服务状态、原助手文件和权限，在受信的管理员目录中备份。确保可以现场撤回改动。先完成隔离验证，再安排受控重启。
2. 核对实际单元为 root、原始 `ExecStart` 仅运行下列脚本、自动重启和 15 秒看门狗有效，原 `--fan-safe` 退出保障保留。若路径、参数、沙箱权限或摘要不同，继续使用原厂服务。不要放宽单元权限。核实内核板名、pwmfan 驱动、唯一正确的 hwmon 来源、`pwm1_enable=3`、量化 8 和上限 255。脚本的原厂摘要为 `aaabfa35b90ac325838c59118e41fb43294f197201cec1477d1429e589e30129`。
3. 在安装前核实 `armada-power status` 为 `fan_mode=managed`。风扇应来自 `/sys/devices/platform/pwm-fan/hwmon/hwmon*/`，不能按 hwmon 编号识别。检查 `/sys/class/thermal/thermal_zone*/cdev*` 的绑定，确认没有温区控制 `pwm-fan`，也没有其它调速服务。`cooling_device*` 本身存在不能说明有温区绑定。核实 CPU、GPU 等控制温区可读，供电状态可辨，转速有反馈时记录实际读数。Pocket DS 已核对的系统参数为每 3 秒升 36、降 6，平滑系数 0.5，睡眠低温 51、55°C 起或失温 128。不同系统版本须独立核对。
4. 先备份，再按「管理员安装」安装同一审核版本的基础助手，连同下列扩展一并更新。只从 root 控制的暂存目录安装，勿从可被普通用户编辑的检出目录执行。首次安装需确认以下单元片段路径未占用。已有适配时先核对其归属，退出正式会话并备份对应版本的全部文件。以下命令使用 Bash。

```bash
set -e
systemctl cat armada-powerd.service
systemctl show armada-powerd.service -p ExecStart -p ExecStopPost -p MainPID -p User -p WatchdogUSec -p Restart
sha256sum /usr/libexec/armada/armada-powerd /etc/armada/power-profiles.conf /usr/share/armada/power-profiles.conf
sha256sum platform/armada/power/{fan-service,fan_adapter.py,fan_hardware.py,fan_policy.py,50-wdeck-fan.conf}
D=/var/usrlocal/libexec/wdeck-armada-power
sudo install -o root -g root -m 0644 platform/armada/power/{fan-service,fan_adapter.py,fan_hardware.py,fan_policy.py} "$D/"
sha256sum "$D"/{fan-service,fan_adapter.py,fan_hardware.py,fan_policy.py,profiles.py,cpu.py,handheld.py} /var/usrlocal/libexec/wdeck-power-session
for name in fan-service fan_adapter.py fan_hardware.py fan_policy.py profiles.py cpu.py; do
    cmp "platform/armada/power/$name" "$D/$name"
done
cmp platform/armada/handheld.py "$D/handheld.py"
cmp platform/armada/power/lease /var/usrlocal/libexec/wdeck-power-session
unit=/etc/systemd/system/armada-powerd.service.d/50-wdeck-fan.conf
sudo install -D -o root -g root -m 0644 platform/armada/power/50-wdeck-fan.conf "$unit"
cmp platform/armada/power/50-wdeck-fan.conf "$unit"
sudo systemctl daemon-reload
sudo systemctl restart armada-powerd.service
systemctl status armada-powerd.service
```

单元先检查 `/run/wdeck-fan-fallback`，再按摘要加载同版本的 `fan-service`。启动器缺失、损坏或载入异常时直接在同一个 PID 执行原厂程序。修改启动器后需同步更新单元中的 SHA-256。启动器在导入适配代码前独占创建熔断文件，核验 root 管理的代码、机型和实际脚本摘要，仅在匹配时为原厂进程选择控制器子类。参数调用（包括 `--fan-safe`）及版本不符均转原厂程序。正常退出移除熔断文件，适配载入失败、异常退出或控制故障会保留，防止同一启动周期反复尝试。先核验无租约的自动调节、看门狗连续正常、原厂退出保障和原配置摘要，异常立即回退。

### 授权、读回与保护

- 租约服务对照 systemd 主 PID 和 root 对端，一次握手后持有独立连接。电源服务审查 root 对端和当前登记的 watcher，复核机型、监督者 UID、进程和启动时刻，监听 pidfd。申请时重新核实风扇、温区绑定、实际最低值与调速参数。仅在此期间为监督者的直属 `wdeck-session` 开放独立抽象套接字 `wdeck-fan-v1-<监督者 PID>`。CPU v1 通道和定时采样保持独立。核心死亡、连接断开、租约撤销或 Reload 时取消自定义，立即重采样、恢复自动输出、核实回读。断开后重连必须重新握手并发完整三档。
- 按行收发不超过 4096 字节的 UTF-8 JSON，单次一问一答。仅支持 hello、status、apply、preview、renew、cancel。应用绑定能力版本、连接代次和递增序号，三档一起验证。accepted 为接收的配置修订，applied 仅在实际档成功写入或确认保持并核实 PWM 后成立。没有可信测速时只报告 PWM。服务不接受自定义路径、直接写占空比或更改传感器的命令。
- 真实控制温度沿用最高三个有效温区的整数均值和原厂滤波。热点独立保留毫摄氏度精度。仅在限制确实抬高目标时报告生效的最高下限，试听同时考虑真实温度需求。缺温区、温区身份变化、读取超过 500 ms、读数异常或供电不明时撤试听，立即取 128、现有输出、可用热点与充电保护的最大值。原有多段高温下限仍用于故障和归还。睡眠走原厂分支。Odin 3 升降档分别按每 3 秒 18/36/60 与 3/6/12 PWM 限速，过期不补写。
- 试听只改目标计算。0 为实时，1–17 为 20–100°C 的 5°C 步进。真实散热需求限制试听下界，模拟与实际回差分开。正常历史仍按原周期演算。试听升降每 300 ms 最多 24 PWM，稳定后只保留失效截止。前台续约失联 1.8 秒或 30 秒无新动作自动撤销，撤销、切实际档、睡眠和故障都会让旧试听代次失效。
- 已认证且序号有效的旧代次试听或续约只返回当前状态，保留三档配置，不延长新试听。logind 的 `PrepareForSleep` 和原厂独立的 Suspend/Resume 都会使旧试听失效。仅有 logind 通知时，入睡前撤试听、交回自动目标，唤醒后重新采样。CPU/GPU 和原厂独立睡眠分支不变。
- 受控输出与上次写入不符、Pocket DS 意外读到零或上报异常时关闭适配通道。核实风扇身份后，安全输出至少取原厂故障值、最后确认值、待确认目标、当前读数、热点和充电下限中的最大值，独立回读成功后交还原厂。读数不可信且节点身份仍可靠时尝试 255。身份或输出无法确认时保留标志并以失败状态退出，交原单元的退出保障及自动重启恢复。现场应核对重启后的原厂主进程、真实输出与日志，不能用自动重启代替恢复确认。
- 临时标志 `/run/wdeck-armada-power/fan-active` 表示尚未确认归还。恢复未核实会保留租约记录。先查服务日志、温区、供电、实际节点和原厂配置，核对主 PID 和绑定挂载。若断电或原服务故障导致无法核实，先恢复受信服务，现场确认正输出及真实转动并保留故障证据，按原租约恢复流程处理。不要用删除标志或清空记录绕过未确认的恢复。

### Odin 3 低温停转与起转增压

匹配的 Odin 3 适配随握手直接提供停转能力。每档默认开启低温停转，低于首点停转，停转后达到首点加滞回温差再起转。关闭时低温沿用首点输出，运行下限为 PWM 40。热点和充电保护优先。保存过的档位保留原开关；恢复默认仅清除当前档覆盖。

前四个点的温度为 20–94°C，至少间隔 1°C，输出从 0% 到末点值单调不减。手势按同一份起始曲线推移越过的邻点，结束时会话根据原页面和目标点重算整组。开启停转时，首点加滞回区间最高为 51°C，超出时只左移首点。即使请求为 0%，也只有停转策略允许且实际温度、热点与供电条件满足时才可停转。

起转增压与停转独立，每档默认开启，强度默认 50%（PWM 128），可按 5% 在 20–100% 之间调整。增压时长默认 1.0 秒，可按 0.1 秒在 0.2–3.0 秒之间调整，以整数毫秒保存。关闭后保留强度和时长，正常起转仅使用曲线和保护下限。增压只在实际输出从零转为非零时生效，起转取曲线目标、增压和保护下限中的最大值。回读确认时锁定本次强度和时长，独立计时，到期重算，原有 3 秒控制周期不变。改值、重发、撤销、切档和重连不会重新计时。失温、失联和故障恢复仍执行安全策略，休眠保留原厂独立分支。

PWM 回读只能证明输出设定，不能推断叶轮确已复起。真实冷机、热机、供电变化及低强度下的持续旋转仍需独立物理观察。不要在运行中的服务旁增设写者或故意升温。出现异常时关闭停转并恢复默认增压，核实实际散热，必要时撤销适配。

### 兼容与撤销

新核心在 v1 的 hello 同时请求 `hot`、`boost`、`linked`。Pocket DS 只接受完整握手，返回 `hot=true`、`linked=true`、`boost=false` 和 `stop=false`，用 `fixed` 提供各档的温度及原始 PWM 前缀，提交时只允许改变 `hot` 百分比。旧核心和旧助手在 Pocket DS 继续用静态三档。Odin 3 兼容原有普通握手与增压联动握手，未协商 `hot` 时仍是旧四点曲线和原保护线。旧适配明确拒绝扩展时，新核心回退普通握手。回退再升级后应复核已保存的档位和高温点。

撤销整个适配时先退出 wDeck 并核对真实自动输出和恢复记录。仅移出本次部署的 `50-wdeck-fan.conf`，再执行 `systemctl daemon-reload` 和受控重启。核对原始单元、原厂可执行文件、看门狗、自动风扇、两个配置摘要和无挂载后，才能移除新增适配文件，按需恢复备份助手。若适配崩溃后需重新试用，先在原厂服务运行时排除原因、保留日志并核实旧适配进程已退出，再由管理员移走遗留的启动熔断文件。

以下命令从同一份已核验源码撤销对应片段。若内容已变化，先检查管理员或系统的其它变更。

```bash
set -e
unit=/etc/systemd/system/armada-powerd.service.d/50-wdeck-fan.conf
cmp platform/armada/power/50-wdeck-fan.conf "$unit"
backup=$(sudo mktemp -d /var/tmp/wdeck-fan.XXXXXXXX)
sudo mv -- "$unit" "$backup/"
sudo systemctl daemon-reload
sudo systemctl restart armada-powerd.service
systemctl show armada-powerd.service -p ActiveState -p ExecStart -p ExecStopPost -p WatchdogUSec
armada-power status
sha256sum /etc/armada/power-profiles.conf /usr/share/armada/power-profiles.conf
```

## 验证

```sh
python3 -I -B platform/armada/power/test_lease.py
python3 -I -B platform/armada/power/test_profiles.py
python3 -I -B platform/armada/power/test_fan.py
python3 -I -B platform/armada/power/test_pocket_fan.py
```

测试覆盖临时风扇下限、三档插值和量化后的顺序、高温点、个人配置保留、CPU/GPU 校验、恢复失败保留记录、拒绝旧所有者和外部挂载、pidfd 退出通知。风扇适配测试使用临时节点，真实套接字测试需要 PyGObject 和 GLib，缺少时会显示跳过。实机仍需核对三档切换的有效上限、温度下的风扇响应，以及正常退出和监督进程异常退出后的原厂状态。
