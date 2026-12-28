# 游戏库画面、运动与指针基线

## 范围与样本

P0 在 `11899de` 的隔离工作树运行，使用 Linux x86_64 的 `b406281` debug Home。两提交之间只有 Armada 电源助手、其测试和文档变更，Home 与依赖源码相同。这次没有构建或运行 ARM64 包。原二进制、两轮结果 `alpha`、`beta` 和比较报告 `noise.log` 留在构建环境的 `/root/wd-baseline40/` 下。截图、运行日志与二进制不进入 Git。

| 项目 | 取值 |
| --- | --- |
| Home SHA-256 | `161943a888c4c5e77c6f7db1cce9ef3dbfdc75e234e34a548d9c95df30db1c0b` |
| NotoSansCJK-Regular.ttc SHA-256 | `b76b0433203017ca80401b2ee0dd69350349871c4b19d504c34dbdd80541690a` |
| 渲染 | Xvfb 24 位、Slint winit-femtovg、软件 GL、LP_NUM_THREADS=3、Pillow 10.2.0 |
| 固定输入 | 每轮 1024×768 和 1280×720，深浅色各跑正常和减弱动效。时钟 17:40、电量 78%、Wi-Fi 与蓝牙开启 |
| 数据 | 33 个合成条目，名称顺序与加入时间固定。g00 透明标题图，g01 长标题，g02 缺图。其余封面用可逆的独立颜色标识游戏。每三个条目中一个收藏 |

每个尺寸的 `manifest.json` 包含完整数据、各图片摘要、字体和程序摘要。脚本复用同版本的 `tools/ui-smoke.py` 启动真实 Home，通过私有 socket 发送消息，拦截全部游戏命令，不启动 Session、游戏或正式库。改动 IPC 后应使用匹配各自客户端的驱动，保留基线程序和数据，禁止将两个版本的协议混用。

## 重跑

在带 Python 3.11 以上版本、Pillow（含 XCB）、fontconfig、Noto CJK 及 `tools/check-linux --ui` 相关依赖的 Linux 构建环境中运行。以下命令采用构建机的 root 私有挂载与网络命名空间，临时挂载只在子进程中生效。输出位置需为新的独立目录，脚本不会覆盖旧尺寸。

```bash
set -eu
home=/root/wd-baseline40/wdeck-home
out=$(mktemp -d)
export WD_ISOLATED=1 SLINT_BACKEND=winit-femtovg LIBGL_ALWAYS_SOFTWARE=1 LP_NUM_THREADS=3
unset DISPLAY WAYLAND_DISPLAY DBUS_SESSION_BUS_ADDRESS XAUTHORITY
for run in alpha beta; do
    for size in 1024x768 1280x720; do
        export XDG_RUNTIME_DIR="$out/runtime-$run-$size"
        mkdir -m 700 "$XDG_RUNTIME_DIR"
        unshare --net --mount --propagation private bash -ec '
            mount -t tmpfs -o mode=1777,size=4m,nosuid,nodev tmpfs /tmp/.X11-unix
            exec "$@"
        ' wdeck-x11 dbus-run-session -- xvfb-run -a \
            -s "-screen 0 ${size}x24 -nolisten tcp +extension RANDR +extension GLX" \
            python3 -B tools/library-baseline.py "$home" "$out/$run"
    done
done
python3 -B tools/compare-library-baseline.py "$out/alpha" "$out/beta" > "$out/noise.log"
tail -n 1 "$out/noise.log"
```

替换 `home` 可采集新候选。对照时将比较脚本的第一个参数设为已冻结的输出目录，第二个参数设为候选输出。可追加 `--only-r15` 只采指针，或指定 `--theme light --motion normal` 只采特定观感。部分采集仅用于定位，比较脚本要求两个完整集合。比较脚本对环境、用例完整性、静态像素和遮挡恢复做严格检查。运动与操作身份另行核对，静态比较通过不代表两者通过。

## P0 两轮实测

- 每个组合取空库、单款、32 款、33 款、长标题、缺图、推荐区播放和更多、停止出现和移除、横排末尾入口、遮挡前后、网格、菜单、收藏、搜索结果共 17 张原尺寸画面。滚动与加载留出 500 ms，再等间隔 90 ms 的两帧逐像素一致。搜索后核实 A 只指向 g01。
- 136 对静态图全图逐通道一致，差异 0 像素，没有遮罩。比较器另以单像素绿色通道增加 1 验证，定位到唯一的差异像素。两轮 16 组遮挡恢复与同轮遮挡前均一致。每次失活但仍可见时选中框消失，差异矩形按左上含、右下不含记为 1024×768 的 `(34,497,164,685)` 与 1280×720 的 `(42,408,205,616)`。修复后遮挡中的背景应参照 `before-cover.png`，此处用 Activation 模拟遮挡，没有叠上实际 Shell。
- 每轮 48 段连续画面，覆盖选中框单步、快速反向、居中横滚、拖动、横排进入网格、遮挡恢复。各目录 `trace.json` 的 `actions` 记注入起止时间，`frames` 记每次取图的起止时间、无损完整画面文件名、探针处游戏 ID、选中框长直边范围。时间单位为相对开始的毫秒。相邻相同画面共享 PNG。只用连续 64 像素的主题色竖线估计边框位置，避免混入按钮等装饰。卡片裁剪或移出视口时该值可能为空，须看原帧。
- 正常单步每段出现 4–6 种边框范围，1024×768 左边从 35 移至 172，1280×720 从 43 移至 215。减弱动效只有两端。正常横滚出现 4–9 种边框范围，减弱动效同一位置的卡片由 g04 换成 g05。首轮 1280×720 浅色快速反向没有采到中间位移，第二轮同场景采到 6 种范围。采集负载与帧相位会变化，不能按帧号硬对齐。
- P0 采样时选中框位置、宽高和圆角同用 145 ms、`cubic-bezier(0.2,0.77,0.14,1)`、`2.4 × Palette.u` 及 `Palette.accent-edge`。视口和横排进入网格用 220 ms。现行曲线见 `crates/ui/ui/theme.slint` 的 `Curves.navigation`，圆角与尺寸同时到达的回归见 `crates/ui/tests/game_grid.rs`。实测轨迹用于确认动画存在、方向、反向和落点。Xvfb 取图无法精确验证时长、手持设备上屏帧率或实触延迟。

## R15 旧版命中

每轮每尺寸在深色正常动效下跑 14 个独立客户端。用 xdotool 在固定屏幕位置注入鼠标。以 `r15/<场景>/input/trace.json` 和无损图为准，`result.json` 中 `visible_at_events` 按动作顺序记录注入前最后一次取图的像素 ID。空值表示该像素无法辨认。普通移动依次记录方向键、按下、松开，双击再加一次按下和松开。右键在按下时打开菜单。`direct` 是指针本身发出的命令，`probe` 是随后单独按 A 读取选中项或菜单首项的命令，不得算成第二次指针操作。

| 操作 | 两轮实测 |
| --- | --- |
| 纯选中框移动 | 两尺寸同一点可见 g04。单击后 A 作用于 g04，双击直接发出一次 Play g04，右键后 A 作用于 Favorite g04 |
| 横排滚动与远移返回 | 1024×768 的 (617,606) 和 1280×720 的 (771,517) 在按下、松开前都显示 g04，单击后 A 却指向 g05。右键菜单也指向 g05。横排双击直接启动 g05 一次，第二击有时已越过卡片边界 |
| 网格滚动 | 1280×720 的 (771,271) 可见 g04，单击及右键操作指向 g11。首轮双击四次按下或松开前全为 g04，直接启动 g11 一次。1024×768 的 (617,217) 这一组均命中 g04 |
| 快速反向 | 第一轮两尺寸按下、松开前都显示 g05，A 探针指向 g04。第二轮大尺寸探针像素无法辨认 |
| 按住后重排或失活 | 两轮两尺寸均未直接发出游戏动作，A 探针仍指向原选择 g00。重排时同一像素从 g04 换为 g03 |
| 快速拖动后双击 | 首轮两尺寸无直接启动，第二轮各启动一次。取图看不到内部是否真的进入惯性和刹车，不能据此认定刹车已通过或必现失效。需在输入测试中明确区分刹车与有效首击 |

`apps/home/src/library.rs::coord` 使用目标 shift 和 scroll，`library.slint` 使用插值中的视口偏移。上述错位应修复。复测须同时检查按下、松开和操作对象，动画中无法证实身份时允许取消。不得通过移除动画、放宽像素比较或将不同对象的两次点击合并来获得通过。
