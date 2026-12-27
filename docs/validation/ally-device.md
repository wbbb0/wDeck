# ROG Ally 系统设备操作

## 设置页与会话接口

- 受管 x86_64 Gamescope 会话通过现有「显示 → 主屏亮度」和侧栏亮度使用 `Device::main_backlight()` 与 `Device::set_main_brightness_percent(expected, percent)`。输入范围为 1–100%，换算时向上取整。调用方传入上次读取的请求值，显示值使用面板报告的实际亮度。范围无效、读取失效或写入未经确认时，页面刷新设备读数。
- 背光能力来自同一 AMD PCI 设备上的已连接 eDP 和唯一原生背光。较旧的 GPU 级节点还要求该 GPU 只有一个内屏连接器。外接屏、固件背光、身份含糊、只读或当前读数无效时隐藏亮度入口。读取使用设备工作线程。 [Linux AMDGPU 背光注册与回读](https://raw.githubusercontent.com/torvalds/linux/v6.12/drivers/gpu/drm/amd/display/amdgpu_dm/amdgpu_dm.c)
- 设置页保留读取时的内屏身份和上限。提交前重新核对活动登录、该面板身份、上限及旧请求值，调用对应 logind 会话的 `SetBrightness("backlight", …)`。同一目标的连续两次实际回读与请求值都匹配才确认成功。等待回读时硬件状态发生变化会报告失效，操作只提交一次。 [systemd-logind 会话接口](https://www.freedesktop.org/software/systemd/man/latest/org.freedesktop.login1.html)
- 软件音量、静音、音频端点、Wi-Fi 和蓝牙沿用现有页面与适配器。无线写入绑定原服务的唯一 D-Bus 名称，断开 Wi-Fi 前复核当前接入点和连接。常规音频以座席复核后的实际端点作为写入目标。设备写入须通过当前发行目录 `platform/armada/ally.py` 的本地 Wayland 登录核验，切换到其他座席、锁屏、关闭登录和准备休眠时停止发起写入。最终设备核对须在开始校验座席后的半秒内完成，休眠时间计入期限。过期请求需刷新后重试。绑定取自已运行的发行版程序与受管登录的原始进程链。
- 电池、供电及通用音频设备读数可继续读取。Ally 的亮度只走百分比入口，副屏、ARM 原始亮度覆盖、厂商更新助手与内置声卡重新初始化均不可用。空闲和电源策略由会话协调。

## 离线验证

在 Linux 启用项目依赖后，执行以下命令。

```sh
cargo test --locked -p wdeck-device
cargo clippy --locked -p wdeck-device --all-targets -- -D warnings
cargo check --locked -p wdeck-device --target aarch64-unknown-linux-gnu
dbus-run-session -- /usr/bin/python3 -I -B crates/device/tests/platform_test.py
```

设备夹具使用临时 sysfs 和私有 D-Bus。用例覆盖现代及旧内核目录拓扑、外屏仍保持本机面板、多个候选、只读和坏读数、请求值变化、面板重枚举、避免零亮度、实际回读稳定性、真实座席授权函数以及锁屏后拒绝再次提交。配对和无线沿用原平台回归。

待 x86 实机验证内屏识别、最低可用亮度、外屏接入、亮度稳定回读、锁屏或休眠后的写入拒绝与解锁后恢复，以及音频和无线的系统授权。
