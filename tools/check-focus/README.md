# wDeck 实机焦点验收

此工具用系统 Python 3、`libX11.so.6` 和 `libXtst.so.6`。实机运行需要受监督的临时 wDeck 会话。它读取指定核心进程的主 `DISPLAY` 和监督心跳，每次发键前重新核对两个测试窗口的标识、PID、进程启动时间、启动归属以及实际键盘与图形焦点。主显示出现未知应用或覆盖窗口时停止发送。请先关闭其他游戏、Steam 和导入窗口，等通知消失。测试时保持现场输入空闲，副屏和设备键均不参与本次回放。

## 准备窗口

以运行 wDeck 的同一用户进入一个不会抢主屏焦点的终端。指定当次受管 `wdeck-session` 的 PID，生成只存在于当前运行目录的两份桌面入口和两个原生游戏目录。

```sh
python3 -B /absolute/path/check-focus/focus_check.py prepare --session-pid PID
```

输出中的 `directory` 是本轮的唯一工作目录，下面记作 `TEST_DIR`。两种启动方式选其一，每次分别通过 wDeck 打开 **A 然后 B**。B 应保持在前台。

**桌面应用入口。** 将输出所列的两份 `.desktop` 放进 `${XDG_DATA_HOME:-$HOME/.local/share}/applications/`，再由 wDeck 的应用页逐个打开。文件名含本轮随机标识，可并存。示例使用独占文件名，测试后可移除这两份入口。它们通过 `/bin/sh` 调用生成的包装器，因此运行目录启用 `noexec` 时仍可用。

```sh
APP_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/applications"
mkdir -p -- "$APP_DIR"
install -m 644 -- "$TEST_DIR"/*.desktop "$APP_DIR/"
```

**原生安装。** 在 wDeck 中分别原地登记 `TEST_DIR/native-A` 和 `TEST_DIR/native-B`，各自创建独立安装，选原生运行器和目录内的 `run` 作为入口。使用默认渲染设置，两个测试窗口需在同一个主 X11 显示上。若运行目录禁止直接执行脚本，把两个 `run` 分别复制到两个独立的可执行游戏目录后再登记。运行目录原件需保留到测试结束。

普通终端直接运行包装器或外部 `gio launch` 不会建立 wDeck 任务归属。桌面方式核对 `WDECK_APP_RUN_ID`，原生方式核对 `WDECK_GAME_RUN_ID`，A、B 必须有两个不同的启动标识。wDeck 可从任务切换器用 `WM_DELETE_WINDOW` 正常关闭这两个窗口。

## 执行及结果

```sh
python3 -B /absolute/path/check-focus/focus_check.py run "$TEST_DIR"
```

默认用 Ctrl+Alt+Left 完成 100 次 A/B 前台交接。需要 100 个完整往返时加 `--round-trips 100`，这会验收 200 次交接。交接前后核对键盘窗口和 Gamescope 图形底图。每次确认新前台后发送一对专用探针按下与释放，核对 A、B 各自的完整序列。快捷键中的 Ctrl/Alt 事件也逐一核对，另键位不能泄漏到测试窗口。随后分别用 Alt+Tab 和 Ctrl+Alt+Q 验证后台切换器与侧栏各开合一次，开层期间保持原图形底图，收起后复核原窗的探针。

JSON 报告含切换数、完整往返数、按窗事件数、成功探针数、覆盖层开合时间和错误阶段。最近秩分位数以毫秒给出。时间从 XTest 批次准备发送起，到首次观察到正确且随后保持稳定的 X11 键盘焦点与 Gamescope 底图，包含本工具的检查和采样耗时。物理键、手柄保持态、副屏触点、帧呈现和零背光唤醒需单列验收。

| 返回码 | 结果 |
|---|---|
| `0` | 覆盖项及两个窗口的事件序列全部匹配 |
| `1` | 已进入回放，焦点或事件序列未通过。保留已收到的覆盖统计，停止继续发键 |
| `2` | 指令、会话、安全门控、环境或夹具准备不足，未进入有效回放 |

## 本地自测

```sh
python3 -B tools/check-focus/focus_check.py self-test
```

此命令启动专用 Xvfb，使用模拟的焦点仲裁和 Gamescope 根属性，真实测试 XTest、A/B 窗口收件、覆盖开合与守卫。WSLg 上在单独的 X11 socket 挂载命名空间中运行，例如开发环境的 `wd-x`。自测结果用于核对工具本身，真实 wDeck 核心的验收使用 `run`。

## 帧时间、首帧与静置

`latency.py` 只在 `enter --trial` 创建的诊断会话中向租用的虚拟手柄回放方向事件。关闭所有其他应用和浮动通知，确认主页处于最近游玩第一项，`grid` 则从全部游戏首行开始。`shift` 至少准备 14 个最近游玩项。`grid` 每轮向下 22 次、向上 22 次，至少准备 23 行。使用 `python3 -B tools/check-focus/latency.py first` 采集 32 次软件输入的首帧反馈。加 `--cycles 25` 可重复 25 个完整的四方向循环，得到 100 次首帧输入。每种模式的循环长度依方向序列而定。其他模式有 `rapid`、`snap`、`shift` 和 `grid`。工具同时读取 Gamescope v6 回调和本次核心及主页的时间记录。`all_routed` 只表示会话层每个输入时间窗里都有导航记录。实际选中项需另行核对，可见封面与点击 ID 由 `tools/home-hero-smoke.py` 回归。输出 JSON 含缺失数与百分位，不能当成物理触点到屏幕发光的延迟。

核对单击或动画终点时，在隔离画面上同时确认会话、焦点和测试内容。Pocket DS 的 Xwayland 有时让 `XGetImage` 读到旧窗口画面。请在 600 毫秒后用对应主屏的 `gamescopectl screenshot` 检查最终合成画面，用选框两端的中点匹配目标，不要仅凭目标列存在亮色就启动。对照见 [M1.5 验收](../../docs/validation/m1.5.md)。截图可能包含当前显示的所有内容，仅在自建测试场景使用。

`shoulders.py TEST_DIR --cycles 100` 对专用 A/B 测试窗口回放双肩按住、交接和释放。`ui_check.py` 只向已确认属于本次诊断库的 UI 发送输入，每次核对实际窗口身份和焦点，不用于真实游戏或正式库。

`python3 -B tools/check-focus/idle.py 45` 只读取受管会话核心作用域的 CPU 和 PSS。测量时不运行游戏、移动焦点或中途切换会话。口径见 [M1.5 正式库静置结果](../../docs/validation/m1.5.md)。

在主屏为 1920×1080 的隔离诊断会话中，打开文件管理的本地测试目录。目录内准备至少 96 个空文件夹，选中第一屏第二行。运行 `python3 -B tools/check-focus/scroll_cadence.py`。脚本仅向前台诊断版文件管理发送上下移动和十次向上拖动，记录 Gamescope 回调、渲染和实际滚动位置更新。切换焦点时要等脚本结束。遇到边界的手势不能计入惯性帧率。回调窗口、采样口径及限制见 [前台调度与帧率](../../docs/validation/foreground.md)。
