# 可携带的合成验收夹具

本目录只存测试源码。构建产物放入工作区外层的 `work/wdeck-fixtures`，避免把程序、凭据、存档或游戏资源提交到仓库。夹具没有真实游戏文件。执行前使用独立的测试库、Proton 前缀和新复制出的合成游戏目录。

## Windows 程序与加密分卷

在仓库根目录运行以下命令。脚本通过 vswhere 发现已安装的 MSVC x86/x64 工具，需要 Windows SDK 和 Python。可用 `-VCTools` 与 `-SdkVersion` 指定路径和版本。默认用 WinRAR 生成并测试 RAR 5 加密分卷，未安装 WinRAR 时可用 `-SkipRar`。

```powershell
powershell.exe -ExecutionPolicy Bypass -File tools/fixtures/build-windows.ps1
```

输出清单 `manifest.json` 记录 Windows GUI PE32 与 PE32+ 的机器类型、相对路径、种子值和 SHA-256。游戏目录为 `games/検証 VN/x86` 与 `games/検証 VN/x64`。分卷与恢复卷位于 `archives`，公开的合成密码是 `synthetic-wdeck-fixture`。验证正常导入时保留所有必需的 RAR 卷。带 .rev 的缺卷修复属于独立验收。

1. 为两份 PE 分别建立安装及专用前缀，从 wDeck 启动。主窗口标题包含位数和日文。观察日文字形、彩色移动图案和日志中的 D3D11 创建结果。F7 播放 0.5 秒的自制音调。所有视频帧与音频都由 Python 代码生成。
2. 用副屏对前台窗口送 F6、移动鼠标、单击左键，再用 wDeck 正常关闭。测试程序只记录这些专用计数，不保存自由输入文本或指针坐标。使用 `--auto-close` 可自动走普通 `WM_CLOSE` 并执行保存，测试交互关闭时不加该参数。
3. 退出后校验便携存档 `save/第一章.sav` 与 C 盘用户 AppData 下的 `wDeckFixture-32/続き/記録.sav` 或 `wDeckFixture-64/続き/記録.sav`。初次启动读取便携种子 7 与空前缀默认 0，第二次启动读取 8 和 1。正常退出各写入读数加一。按现有存档验证后，再用 wDeck 恢复上一份快照并重复核对读数。

```bash
python3 tests/fixtures/verify-windows.py '/path/to/検証 VN/x86' '/path/to/compatdata-for-x86' \
  --arch 32 --portable-read 7 --profile-read 0 --input
python3 tests/fixtures/verify-windows.py '/path/to/検証 VN/x86' '/path/to/compatdata-for-x86' \
  --arch 32 --portable-read 8 --profile-read 1
```

64 位样本将参数改为 `--arch 64` 并使用自己的游戏目录和前缀。可用 `--media` 和 `--graphics` 要求解码帧、音频 API、可用日文字形与 D3D11 硬件设备。耳听音频和观察文本、图案仍需人工确认。当前构建测试验证了 PE 结构及 RAR 完整性。

## Linux 无显示器回归

```bash
bash tests/fixtures/run-headless.sh
WD_FIXTURE_BARE_X11=1 bash tests/fixtures/run-headless.sh
```

依赖 Cargo、Python 3、Xvfb、xvfb-run、xauth、xprop 和 libX11。脚本创建两套临时 X 服务器，实际调用 wDeck 的 Launcher、Platform 和 Input 三个 Rust 模块，使用空的物理输入选择器和关闭的虚拟手柄。默认在 Xvfb 完成实际窗口聚焦后，夹具用根属性模拟 Gamescope 基础窗口确认。`WD_FIXTURE_BARE_X11=1` 单独验证裸 X11。运行不会使用已有桌面或真实设备。成功后报告路径和测试结论留在新建临时工作目录。

- 包装器退出后，脱离原会话与进程组的窗口仍用同一 Run Token 归属。事件报告只存 token 的哈希。
- 第一组模拟副屏触点触发唤醒，注入的试验键和点击被消费。第二组触点让真实 X11 输入后端把 F6、鼠标移动与一次左键点击送到主显示窗口。另一个 X 服务器上的副屏夹具无键和点击泄漏。
- Platform 根据受核验窗口身份发送 `WM_DELETE_WINDOW`，两窗口分别写入正常关闭标记，主窗口所属进程消失。

也可直接在隔离的 Linux ARM64 测试会话运行 `tools/fixtures/x11_window.py`，只需 Python 3 和 libX11。将脚本复制到新测试目录，再创建内容为 `WDECK-FIXTURE-1` 加换行的 `wdeck-fixture.marker`。使用 `--launcher` 可让包装器立即退出并留下子窗口。此路径用于 ARM64 设备上的窗口归属检查。Xvfb 回归覆盖合成输入与真正的 X11 投递，实体触控、Gamescope 主副屏焦点和硬件背光在设备上另验。
