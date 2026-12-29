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

移除或更新助手前，先退出 wDeck 并核对临时服务已停止、绑定已移除且恢复记录已清空。此后可删除 `/var/usrlocal/libexec/wdeck-power-session` 和 `/var/usrlocal/libexec/wdeck-armada-power` 中上面安装的三个 Python 文件。

## 验证

```sh
python3 -I -B platform/armada/power/test_lease.py
python3 -I -B platform/armada/power/test_profiles.py
```

测试覆盖临时风扇下限、三档插值和量化后的顺序、高温点、个人配置保留、CPU/GPU 校验、恢复失败保留记录、拒绝旧所有者和外部挂载、pidfd 退出通知。实机仍需核对三档切换的有效上限、温度下的风扇响应，以及正常退出和监督进程异常退出后的原厂状态。
