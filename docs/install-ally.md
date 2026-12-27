# 在 ROG Ally 系列上试用 wDeck

适用已有 Linux 桌面的 x86_64 机器。普通安装只在当前用户的目录里选定一个版本。主屏上的游戏库、右侧的全局侧栏、后台切换器和虚拟键盘沿用同一套界面。下文区分桌面预览和完整登录，首批机型的实际按键、背光、休眠与恢复仍要在掌机上逐项验收。Pocket DS 和 Odin 3 请使用 [ARM64 安装说明](install.md)。

## 第一次打开

1. 确认发行版本来自可信来源，另行核对发行者提供的摘要。取得同一批的安装器和 **x86_64** 压缩包。请勿用管理员账户运行安装器。安装器会按机器架构、平台清单和内部摘要逐项核对，检查动态依赖，保留上一版。
2. 在文件所在目录运行下面的命令。`tag` 使用交付的版本名，`bundle` 使用对应文件名。需要 Python 3.11 或更高版本。

```sh
sha256sum --check SHA256SUMS
tag=wd-offline-36
bundle="$tag.tar.xz"
python3 -I -B install-armada.py "$tag" --archive "$bundle" --sha256 "$(sha256sum "$bundle" | cut -d' ' -f1)"
entry="$HOME/.local/share/wdeck/current/platform/armada/linux-entry.py"
python3 -I -B "$entry" --check
```

3. 保持当前桌面登录，运行 `python3 -I -B "$entry" --preview`。这是一个使用嵌套 Gamescope 的 1280×720 窗口。方向键或鼠标可浏览示例库，回车和菜单不会启动程序。按 Esc 返回主页，再按 Esc 退出。预览不打开正式库、不独占手柄、不控制系统。未识别机型也可以预览。需要可用的图形驱动、Vulkan、Gamescope 的 SDL 后端和 Xwayland。
4. 完整登录前再看一次检查结果。缺项应先在桌面解决，保留一个可用的桌面入口。检查不会申请手柄接管。尚未安装或仅由发行版预装 Steam 启动器时可以先用本地库。已有 Steam 正在运行时先正常退出。若安装路径有坏链接、索引不完整或有多个候选，先用系统 Steam 检查库。

## 添加登录选项

受支持的 DMI 主板编号是 RC71L、RC72LA、RC73XA 和 RC73YA，并需同时核对制造商和内置输入来源。完整登录需要 systemd-logind 的本地活动 seat0、可选 Wayland 会话的登录管理器、系统 D-Bus、Python dbus 和 GLib、InputPlumber 的原厂按键配置、可用的内置手柄与读写权限。显示侧需要能直接使用 DRM 的系统版 `/usr/bin/gamescope` 和单个 Xwayland。普通 Linux 发行版差异见[设计与回退条件](plans/ally-linux.md)。

管理员只需在系统支持的会话目录安装下列两个**经独立核对的固定文件**。建议从可信发布源单独取得这两个文件，放在管理员控制的位置。若路径已有其他入口，先核对归属，勿覆盖。只读系统使用发行版支持的本地软件包方式安装。不要将用户主目录中的脚本作为管理员程序，也不需要启用自动登录。

```sh
install -Dm755 wdeck-login /usr/local/libexec/wdeck-login
install -Dm644 wdeck.desktop /usr/share/wayland-sessions/wdeck.desktop
```

下一次登录在会话列表里选 **wDeck**。该选项对本机其他账户也可见，每个账户只读取自己的安装。退出时选「电源选项 → 返回登录界面」，然后可以换回桌面。若登录管理器会记住上一次选择，请手动改回原会话。无人要求时不改默认启动项。登录失败后在原桌面重新运行 `--check`，再查当次日志。

## 功能与排查

- **手柄**。XInput 和混合映射需要访问 `/dev/uinput`。缺少委派时冻结不可用。背键按 M1、M2 显示，按键图和绑定编辑见[验证记录](validation/ally-controller.md)。若外接设备造成识别歧义，先断开外接手柄再检查。
- **电源和显示**。掌机的系统电源键与音量键由发行版接收。wDeck 只请求实际可用的亮度、音量和睡眠功能。背光需要一个可确认的 AMD eDP 内屏和 logind 授权。自动熄屏交由系统，wDeck 不将内屏亮度降至零。可用的游戏画面缩放与滤镜取决于嵌套运行器，主合成器限帧和原厂性能配置默认不写。
- **Steam**。当前面向原生软件包，未覆盖 Flatpak 或 Snap。先从桌面初始化官方客户端及所需的 Proton 和 Linux Runtime，再完全退出客户端。wDeck 只会在用户请求时启动受管实例。首次运行本地 Windows 游戏前可核对、选择组合。详见[运行器](plans/linux-runtime.md)。个人代理只影响 wDeck 和由它启动的软件，原有桌面设置不变。系统更新由发行版负责。
- **手柄恢复**。先确认没有活动的 wDeck 会话。在桌面运行 `python3 -I -B "$entry" --recover`。只尝试恢复本机、对应服务和已登记的临时租约。若用户后来改过配置、服务已经更换或记录不足，恢复会停止并保留记录。缺少图形运行库时仍可验证恢复脚本。不要直接删除租约。
- **查看日志**。使用 `journalctl -b _UID="$(id -u)" --grep='wDeck|gamescope'` 查看当前启动日志。部分登录管理器另有独立会话日志。分享前检查用户名、目录、设备和网络名称。
- **升级与回退**。签名更新后无法登录时，使用交付包里的两个独立工具，按[签名更新后的离线恢复](install.md#签名更新后的离线恢复)处理。普通安装可重新安装同平台的新版本，或运行 `python3 -I -B install-armada.py 之前的版本名` 选择仍在本地的版本，下一次登录生效。若库版本不兼容，按[回退说明](install.md#回到升级前的游戏库)先保护当前数据。此平台只接收同架构和同平台的 wDeck 签名更新。要移除登录项，请管理员按原安装方法撤回这两个固定文件，保留用户的游戏、设置和备份。

## 构建和验证

在确认过的同一份源码中打包。交付目录同时包含安装器、独立恢复工具和登录项。请通过独立可信渠道提供清单摘要。

```sh
mkdir -p dist/x86_64
bash tools/package-linux x86_64 "$PWD/dist/x86_64/wd-offline-36.tar.xz"
install -m 644 tools/{install-armada.py,wdeck-update.py} platform/armada/wdeck.desktop dist/x86_64/
install -m 755 platform/armada/wdeck-login dist/x86_64/
(cd dist/x86_64 && sha256sum wd-offline-36.tar.xz install-armada.py wdeck-update.py wdeck-login wdeck.desktop > SHA256SUMS)
```

ARM64 的原命令 `bash tools/package-arm64` 继续可用。入口和合成显示验证见[登录测试](validation/ally-session.md)。
