# Banana Native 运行器

wDeck 在 Linux ARM64 正式会话中提供 Banana Native。可先离线导入自己的 Switch 2 NUP 本体，再按需安装运行器。所有游戏共用一个版本，系统不下载游戏，也不管理游戏版本。保留原始 NUP，准备包只包含运行所需的部分数据。

## 安装与启动

1. 在更新中心选择「检查更新」，或在 Banana Native 详情按 Y 单独检查。可用更新会显示版本和包大小。选择安装或更新并确认后可查看下载和安装进度。「版本与恢复」中可查看发布来源、上次成功检查时间和回退选项。已安装的运行器沿用更新中心的检查频率。
2. 打开游戏详情。wDeck 会核对本体 ID 和该构建实际列出的 Switch 2 宿主。缺少宿主时可检查更新。找到宿主只表示可以尝试，游戏内容、驱动或内存条件仍可能影响运行。
3. 首次选择「准备并启动」或从运行器页「提前准备」。准备需要较多内存，先退出其他 Banana 游戏。开始生成新包前至少需要 2 GiB 可用空间，实际占用随游戏和工具而变化。进度百分比表示当前阶段的完成度，进入下一阶段时会重新计数。运行器未提供计数时只显示阶段名称。准备过程可取消。离开进度页后会继续准备，完成时不会自动启动。
4. 准备完成后通过游戏库正常启动。后续先核对文件身份和准备包，只有需要重新准备时才完整读取 NUP 并计算摘要。变更文件或移动安装后按页面提示重新核验。
5. 首次进入游戏窗口时，Banana 还可能显示 `Compiling shaders`。这是针对当前 GPU 和驱动的着色器编译，和 wDeck 的准备进度分开计数。建议等它完成。游戏或驱动变更后可能需要重新编译。

更新包可在游戏运行时下载。准备切换时会等待已排队、运行中或已暂停的 Banana 游戏退出，并等到存档备份收尾。此时可以取消切换或切回游戏。更新中心可离线回退上一版。回退保留当前存档，建议更新前先备份重要存档。

## 网络和依赖

- 运行器来自 [Eden 上的 endSly 社区发布](https://git.eden-emu.dev/endSly/BananaNative-AppImage/releases)。wDeck 查询 [最新发布接口](https://git.eden-emu.dev/api/v1/repos/endSly/BananaNative-AppImage/releases/latest)，仅接受对应的 ARM64 AppImage 与同名校验文件。下载后比对完整大小和 SHA-256。同源摘要无法独立验证发布者。检查失败、同标签换包、发布倒退和校验失败都会保留已有安装。
- 「网络代理 → wDeck」同时用于检查、下载和准备工具。按运行器版本和已有工具情况，准备可能另从 GitHub、PyPI、微软等来源下载 Python、依赖包和 .NET。后续工具下载由上游脚本执行，超出 AppImage 校验范围。脚本运行期间无法更换代理，网络变化会停止本次临时准备并提示重试。已校验的本地缓存仍可复用。游戏进程单独隔离网络。
- 系统需要 `curl`、Python 3、`tar`、`xz` 和支持 `--ro-bind-fd` 及 `--size` 的 Bubblewrap。解包优先使用 `unsquashfs`，系统未安装时使用已核验 AppImage 自带的提取入口。两者均在离线隔离环境中运行，无需挂载 FUSE。`spirv-val` 可由系统或运行器提供。
- 实际启动需要可用的 ARM64 动态库、Vulkan 驱动及 `VK_EXT_map_memory_placed`，还需可访问的本地 X11 文件套接字。安装时会检查宿主架构、动态依赖和 Vulkan 加载器。具体 GPU 能力、性能和输入仍需在目标掌机上验证。

## 数据位置

下列路径相对 wDeck 数据目录，默认位于 `~/.local/share/wdeck`。

| 位置 | 用途 |
| --- | --- |
| `runtimes/banana/active.json` | 一次原子替换选中当前和上一份运行器。启动时重新核验当前文件，有有效上一版时可从损坏的当前版本回退 |
| `runtimes/banana/<版本目录 UUID>/` | 解包的只读程序 `app` 和该版本的准备工具 `tools` |
| `cache/emulation/<安装 UUID>/banana/` | 可重建的准备包与 `ready.json`，绑定输入摘要、安装位置、宿主接口和着色器工具版本 |
| `emulation/<安装 UUID>/banana/` | 存档、运行器配置和每次游戏产生的数据。存档管理只识别受支持的存档目录及伴随文件 |

更新时，新版本会离线核对旧工具的着色器链、Python、.NET 和依赖。空间允许时，兼容工具会独立复制到新版本目录，保留上一版供离线回退。工具缺失或不兼容时，用户确认准备后再补齐。同一版本下其他兼容的准备包可继续复用。

如果下载、准备或切换过程中断，下一次启动会在后台分批回收已确认归属且未使用的暂存和孤立目录。正在使用、有索引引用或归属不明的目录会保留。索引损坏时停止自动回收对应目录。

同一本体的不同安装各自持有准备包与存档。脚本获得私有 HOME 和 XDG 目录，用户无需修改游戏文件名。受管启动先在手柄隔离环境中只读挂载已核验的文件，再把它映射到运行器的私有路径。中间的显示进程即使关闭继承的文件描述符，也不会改变游戏来源。首版支持本体内已有的附加内容，不会把同目录中的其他文件交给运行器。脚本自行调整 CPU 频率的功能已关闭。

## 开发验证

常规测试不访问网络，也不需要真实游戏。实机测试范围与未验证项见[导入器与 Banana 验收](validation/import-banana.md)。

```sh
cargo test --locked -p wdeck-launcher banana
cargo test --locked -p wdeck-session banana
```

额外的隔离测试需在临时 HOME、独立会话总线和 Xvfb 中运行，启用 Bubblewrap 用户命名空间，确保 `/tmp/.X11-unix` 在启动 Xvfb 时可写。构建 `wdeck-home` 与 `wdeck-session` 后设置 `WD_ISOLATED=1` 并将 `WD_STORAGE_BIN` 指向构建目录。

```sh
cargo test --locked -p wdeck-launcher mounted_input_survives -- --ignored
cargo test --locked -p wdeck-session banana_actor -- --ignored
cargo test --locked -p wdeck-session compatible_pack_needs -- --ignored
cargo test --locked -p wdeck-session recovery_waits_for_a_lingering -- --ignored
cargo test --locked -p wdeck-session synthetic_nup_is_sandboxed -- --ignored
```

`WD_BANANA_EVIDENCE` 可指向包含 `release.json`、对应社区 AppImage 和同名 `.sha256` 的本地临时目录。以下第一项验证真实制品解包和宿主探测，第二项会主动联网下载最新社区包至临时目录。两项都需要 Bubblewrap。请在独立测试环境按需运行，不要提交外部制品。

```sh
cargo test --locked -p wdeck-session real_banana_appimage -- --ignored
WD_BANANA_LIVE_CHECK=1 cargo test --locked -p wdeck-session live_banana_community -- --ignored
```

合成 NUP 和模拟脚本可验证交互、取消、输入绑定、进程归属、缓存及存档发现。发布验收还需用授权游戏在掌机上检查真实准备工具、图形、音频、手柄、暂停恢复和退出备份。
