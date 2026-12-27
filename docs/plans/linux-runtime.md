# x86_64 Gamescope 掌机的启动器与 Steam

启动器方案已审查并实施，会话使用完整运行器清单、单游戏确认和三态 Steam 根检查。范围包含普通 Linux 软件包安装的 Steam 客户端、受管冷启与退出、本地 Windows 游戏的 Proton 配对和只读预检。安装、启动入口、设备输入、渲染、Steam 更新页面和系统操作由平台与会话的其余模块负责。

## 入口和共享契约

- 在 `wdeck_launcher` 公开一个 `gamescope_x86() -> bool`，统一读取 `WDECK_PLATFORM=gamescope-x86_64` 并检查编译目标是 Linux x86_64。它选择平台配置。正式安装与受管权限仍由平台入口和会话核验，环境标记本身不产生授权。预览、普通桌面启动及标记错误时不启用这条受管路径。现有 ARM Armada 调用、包入口、客户端环境和 Proton 指纹算法不变。
- `apps/session/src/run.rs` 的 `Start::Game`、`Start::Steam`、管理和退出请求保持现有生命周期。将本地 `Runner::Proton` 的 ARM 硬编码改成 `wdeck_launcher::Runner::proton_for_current_session(steam_root)`，错误按平台映射。协议、报表、安装类型和 `RuntimeFingerprint` 的三个存储字段不变。保留 `SteamSettings::for_current_session()`、`SteamClient::{start,status,open_app_before,shutdown_checked}`、`SteamAppRun` 与 `ProcessIdentity` 的契约。
- `resolve_runtime(root)` 保留兼容入口。x86 的 `Work::Scan`、`Update::Catalog` 和会话 `Control` 必须传递完整 `RuntimeDiagnostic`，不能只留建议指纹。启动器接口为 `runtime_diagnostic(root) -> RuntimeDiagnostic`，含 `candidates: Vec<RuntimeCandidate>` 和 `recommended: Option<RuntimeChoice>`。每个 `RuntimeCandidate` 含稳定 `choice` 和 `availability: Result<RuntimeFingerprint, RuntimeProblem>`，`RuntimeChoice` 枚举只含 Armada 旧组合、x86 Proton 10 和 x86 Proton 11；问题区分缺 Proton、缺 Runtime、更新中、歧义与文件无效。`RuntimeChoice::label(self) -> &'static str` 和 `RuntimeProblem::message(self) -> &'static str` 提供本地展示。`RuntimeDiagnostic::candidate(choice)`、`recommended()` 及 `exact(&RuntimeFingerprint)` 返回相应的 `Option<&RuntimeCandidate>`。查旧 pin 是否出现在任一可用值中，和推荐值无关。检查和确认交给工作线程以 `resolve_runtime_choice(root, choice)` 为同一指定值重新计算。返回公开组合标识、数字构建号和问题枚举，授权仅在启动线程用实际绝对路径重验。用户未主动选择 x86 路径或操作相关入口时不因没有 Steam 或 Proton 弹提示。
- `steam.rs` 保留现有账户无关的生命周期和动作队列。账号库工作树负责 `catalogue.rs`、只读证据以及 `open_library_before`／`install_in_client`。本项在 `steam.rs` 只接客户端发现、启动命令和所有权策略，既有 `send_checked` 下的库及安装动作继续工作。平台选择、诊断和 Steam 更新的只读识别集中在启动器。合并时复核 `run.rs`、`steam.rs`、`lib.rs` 的接线。

## Steam 根的读回和保护

- 共享入口 `steam_root_discovery() -> SteamRootDiscovery` 提供 `state: SteamRootState`、`protected_roots: Vec<PathBuf>`、`protection_complete: bool`。状态为 `Absent`、`Ready(SteamRoot)` 或 `Unavailable(SteamRootProblem)`。`SteamRoot` 暴露规范路径与本次物理标识（设备、inode 和可读 mount ID），用于短期启动、文件与安装凭据的相等检查。旧 `default_steam_root() -> Option<PathBuf>` 只给无需推断空闲和授权的兼容显示/只读入口。Linux x86 仅在所有已知候选明确不存在且无未完成初始化痕迹时确认为未装。坏链接、多个不同根、不可读或不完整安装返回明确不可用。根调查先确认磁盘路径，同一个已受管客户端运行中仍可得到唯一根。进程归属和外部 helper 由动作或空闲检查单独否决，包括根不存在时。根查找不能根据客户端的环境变量或账户数据做猜测。
- `verify_session_steam_idle() -> Result<()>` 使用三态，确定未装且无进程可直接成功；唯一根调用原 Steam 清单、下载、云日志和进程检查；不明确时保守返回错误。主会话将 `--check-steam-idle` 与 `idle.rs::work_idle` 接到该检查，不能从 `None` 推断空闲或跳过核验。ARM 正常路径使用原检查；x86 睡眠、更新、退出与切回系统共用三态结果。
- 保护集合与可管理实例分开。对所有已真实识别的根保留有效的原始候选路径、已解析别名目标、合法库索引中可达和暂未挂载的绝对库路径，以及运行中客户端最后验证过的根。涵盖 `~/.steam/{root,steam}`、标准默认根及实际 XDG 数据根，并按目录身份去重但保留不同入口。歧义不能把任何一个候选根从保护集合删掉。受保护根的索引坏到无法枚举时，主会话收到不完整结果，在依赖否定 Steam 归属的文件删除、导入纳管与迁移入口停止相应动作。已知目录依然受到保护，普通浏览和与这些授权无关的操作仍可用。运行中发生根切换时，旧根留在保护集合直至原客户端结束。主会话接 `library.rs::protected_roots` 和 Steam 清单导入的保护边界。
- Steam 账号库已从独立工作树提供 `SteamPresence.root` 的规范路径和逐卷 `RootIdentity`/mount 复核。沿用其 `install_in_client` 的最终检查回调传证据根。创建请求时保存同一进程、根物理标识和冷启代次，派发前重新发现唯一根，并比较证据扫描根、现存客户端冷启根与即时发现结果。逐卷缺席复核及账号页面一次性 permit 仍保留。根切到 B、原根被重新挂载或原 Steam A 仍运行时不能把 B 的缺席证据给 A 发安装。发现歧义时拒绝提交，用户回到 Steam 当前入口重新核对。

## 普通 Steam 客户端

- 使用发行版自带的用户态启动入口，首批核准 `/usr/bin/steam` 与 `/usr/games/steam`，核对可执行常规文件、系统包位置及其可接受的规范化链接，拒绝指向 Flatpak、Snap、Armada 或用户启动脚本。两个路径落到同一对象则合并。两个不同入口无法确认归属时停在诊断，提示用发行版自带客户端核对一次。避免从 `PATH` 或 `.desktop` 展开任意命令。不直接调用库内的 `steam` ELF。发行版可能经由包装脚本设置启动器依赖、AppArmor 或重新执行。
- x86 优先沿客户端的 `~/.steam/root`、`~/.steam/steam` 用户数据指向核对同一 Steam 根；无有效链接时允许符合常规布局的 `$XDG_DATA_HOME/Steam`（绝对值）或 `~/.local/share/Steam`。有多个不同可信根且无法确认当前入口时报告歧义。Steam 根、运行器库、客户端进程和更新检查使用同一发现规则。拒绝 Flatpak/Snap 根或失效链接，不复制、修复或另建用户配置。用户尚未完成 Steam 首次初始化时，在主动诊断中提示先用系统 Steam 完成初始化。wDeck 不读取登录变量、账号配置或身份记录。
- x86 冷启用同一系统入口，无 Armada 的 `--desktop` 和 `-steamdeck`。遵循当前平台的控制器抓取决定；只有正式受管环境使用既有 `-nojoy` 及虚拟 Xbox 限定，命令行不以这些参数作为 x86 所有权证明。保持普通客户端的桌面和更新通道选择；不强塞 `STEAM_ROOT`、`STEAM_RUNTIME`、`STEAM_COMPAT_*`、`-gamepadui`、`-noupdate`、`-no-cef-sandbox` 等。复用 X11 环境清理、明确的本会话 `DISPLAY` 与控制令牌。保留用户的实际 HOME、XDG、D-Bus 和客户端自己的安装设置。已配置的 Steam 代理只注入冷启动，与 Armada 使用相同安全参数构造，凭据和任意参数不出现在诊断。
- 启动前两次复核本用户进程，仍有外部 Steam、无法可靠分类的主客户端候选或同一登录残余 helper 时保持现有拒绝。x86 候选经同一用户、规范化 Steam 根内已知发行版客户端布局、可执行文件身份、本次冷启 UUID、X11 显示、真实子进程出生时间和启动亲缘证明结合验证。当前常见布局含 `steamrt64/steam` 与旧 `ubuntu12_32/steam`，不同挂载命名空间用 `/proc/<pid>/exe` 文件身份比对已获准文件。 `comm=steam` 只用于发现候选。路径、参数、根下任意同名文件或环境令牌均不足以单独授予控制。PID 变化不得沿用旧的 Ready 或持有中的请求。仅当前核验的更新树允许等待，正常自重启由发行版入口处理；ARM 的已有 42 限次分支保持，x86 不照搬退出码或猜测未知分支。
- 受管游戏、打开库和安装仍走现有短进程命令和 Steam URI。控制进程带 `-ifrunning`，由启动线程实际 `Child` 和出生身份登记，短暂存在的控制程序不成为 UI 客户端。会话及 broker 共用这份归属判定。允许现代启动器由 shell/SteamRT3 进程做 exec 或 fork 转交，但初次窗口与所有权证明仍依已追踪的启动亲缘。控制 helper 退出后在 reaping 前取同一 Child 的出生身份，不把瞬时 pid 变成长期授权。客户端在不同容器或方式下若不能重建证明，提示通过 Steam 原界面完成动作。
- `SteamClient::observe() -> Result<SteamObservation>` 提供同一稳定 census 的 `status`、`processes`、`isolated` 以及可供已确认请求携带的 `SteamClientLease`（冷启代次、已验客户端 `ProcessIdentity`、根身份）。必要的重采样替代整份旧结果，不拼接。在 `run.rs::poll` 以这一次观察发布 Ready、owner、窗口成员和 broker 能力；停止、失证、疑似其他实例时不发布任何新成员权利。若已登记关闭，只能等待或核对原实例退出，不在 `Stopping` 从主候选中挑第一个当 owner。成员要求可证的客户端/启动树，Steam token 或后代关系之一不足以认领新的 x86 实例。
- 新进程出生身份、同 PID 更换主执行文件、冷启根变化、失去宿主服务或外部实例出现时，先令旧 lease 失效并撤销旧私有输出/暂停证据。队列绑定冷启代次，等待初次 Ready 的命令只能在原可证启动树内执行；任何 Ready 换代先清理排队游戏、打开库、安装许可、关闭和重启意图。客户端重新核验可就绪，但旧命令不能搭载。受管 Steam 账号库若已发布旧的确认页，复用许可撤销，确保同 PID exec 后也重新确认。所有派发再次验证同一 lease 和期限，既有 ARM 动作为兼容包装入口。
- 正常退出继续要求当前受管实例、无会话排队或运行中的游戏、可核对的清单/下载/云存档状态及系统更新许可。执行前在工作线程核验原身份、期限和请求，向原实例发送 `steam -ifrunning -shutdown`。终止状态需要实际观察原实例与 helper 退场，抢先出现外部实例或失去归属时停止等待且取消重启意图。Steam 单实例命令没有原子按 PID 投递的公开接口，因此在窗口替换、同时另启且无法复核时保守交回客户端退出菜单，不以命令进程退出码推断目标已退出。不删除 socket、PID 文件、前缀或缓存，不发送强杀信号。

Valve 的普通启动器是系统包装器。Debian 和 Arch 的打包路径不同，当前 Linux Steam 包含容器化的 64 位客户端，另可存在旧 32 位客户端布局。这也是选择发行版入口、启动时保留 Valve 自有环境和分开识别启动/游戏容器的依据。[Valve 启动器](https://repo.steampowered.com/steam/) [Debian 路径](https://packages.debian.org/trixie/amd64/steam-installer/filelist) [Arch 路径](https://archlinux.org/packages/multilib/x86_64/steam/files/) [Valve Linux 客户端说明](https://github.com/ValveSoftware/steam-for-linux/blob/master/README.md) [Valve 64 位容器客户端公告](https://www.steamdeck.com/en/news?p=5&s=)

### Steam 冷启中的 Bubblewrap

现有 `SteamClient::start` 在冷启创建 broker，再向启动命令附上 `PRESSURE_VESSEL_BWRAP`。ARM 维持原逻辑。x86 会遇到 Steam 自身的 SteamRT3 启动容器及向外启动游戏的 host 服务。当前 `--args FD … pv-adverb` 仅证明是容器调用，不能区分两者；现有包装器还会从所有分支剥离 broker 环境。启动器应通过同一 broker 的短事务约束这条差异。 [Valve 对 SteamRT3.0 host 启动链的说明](https://github.com/ValveSoftware/steam-for-linux/issues/13031)

1. 普通能力探测保持原 Bubblewrap 参数。对 x86 冷启阶段需要容器的启动链，只有 broker 已确认同一启动代次与亲缘、能验证客户端入口及没有任何游戏或冲突身份时，才可透传客户端启动参数和这次 broker 连接所需的最小环境。仅移交 broker socket 和现行包装配置，Steam 客户端容器不分配游戏资源。不能只看形状匹配、空 AppID 或全局环境位就放行，也不能在已有游戏身份但授权失败时把它当成客户端。
2. 继续使用权限为 0700 的私有目录和已核实的 `/usr/bin/bwrap`。x86 优先使用本次受管会话已核实、Valve 客户端容器可达的用户运行目录。必要时只让已验证的引导调用看到这个狭窄目录；禁止放宽整个宿主目录或用任意容器变通手段。透传不把游戏或冻结令牌带进客户端。首次验证必须实际检查内层游戏包装器能连接原 broker；若 Valve 自行选择容器或不传这组环境，不声称已经获得私有手柄或冻结权限。
3. 游戏保留当前 wrapper 执行文件身份、socket 对端 UID/PID、时限、唯一 AppID、匹配 `STEAM_COMPAT_APP_ID`、当前客户端与真实来源的综合检查。新版游戏包装器可能是已证明的 host launcher service 的后代，而非容器内主客户端的直接后代。只在该服务由同一已登记的冷启动树产生、具有精确的 Valve 可执行文件及 `--alongside-steam`、出生身份和令牌，并且可与最终唯一 Ready 客户端关联时接受这条亲缘，后续租用、复验和冻结共用该证据。证据丢失立即撤销，不添加按进程名猜测的例外。若实测无法建立这一链，先保留普通 Steam UI 功能，继续沿用无独占隔离时的中立/键鼠提示；已进入受管游戏包装则以空设备视图失败收束。不会为了原样转发绕开隔离，也不会把软件的成功冷启当成游戏通过。

## 本地 Windows 游戏的配套运行器

这里的 Proton 只用于 wDeck 登记的本地 Windows 游戏。Steam AppID 游戏继续由客户端读取其自身 `CompatToolMapping` 和用户启动选项；wDeck 不改 Steam 关联、下载、不注册自定义工具，也不借用 Steam 的官方游戏前缀。

| 本地候选 | Proton AppID 与标准安装名 | 所需容器 AppID 与标准安装名 |
| --- | --- | --- |
| Valve Proton 11.0 | 4628710 · `Proton 11.0` | 4183110 · `SteamLinuxRuntime_4` |
| Valve Proton 10.0 | 3658110 · `Proton 10.0` | 1628350 · `SteamLinuxRuntime_sniper` |

Valve 文档明确 11 及后续版本使用 Runtime 4，8 至 10 使用 Runtime 3。支持范围由上表的具体 AppID 决定。未来主版本、Experimental、Hotfix、GE、第三方工具和 ARM 包先留给 Steam 本身。仅发现相似目录或显示名时不能加入。 [Valve Runtime 对照](https://github.com/ValveSoftware/steam-runtime/blob/master/README.md) [Proton 11 x86 manifest](https://github.com/ValveSoftware/Proton/blob/proton_11.0/toolmanifest_x86_64.vdf) [Proton 10 manifest](https://github.com/ValveSoftware/Proton/blob/proton_10.0/toolmanifest_runtime.vdf) [Proton 11 AppID](https://steamdb.info/app/4628710/config/) [Proton 10 AppID](https://steamdb.info/app/3658110/config/) [Runtime 4 AppID](https://steamdb.info/app/4183110/config/) [sniper AppID](https://steamdb.info/app/1628350/config/)

- 复用 `catalogue` 的本机 Steam 库解析与 appmanifest 校验。按四个已核准的精确 AppID 查找，核对 `appmanifest_<id>.acf` 内部 ID、安装目录、已安装状态和非零构建号。沿已登记库允许 Proton 与 Runtime 分别放在不同本地卷。规范化路径、限制在该库的真实 `steamapps/common`，入口与关键文件必须留在对应安装树。单个 AppID 在可达库里有多个不同安装对象时标记歧义；失联库、坏清单、缺文件、下载中、待更新和显示完整却缺执行文件分别报告。不会因一个不相干的游戏缺失而判断整个运行器不可用。
- 校验 Proton 的 `toolmanifest.vdf` 有正确依赖 AppID、已支持版本与 `/proton %verb%` 通道；缺失、重复或矛盾均不降格猜测。以已核实的相对名称构建固定命令，不执行清单字符串。核对 Proton 的 `proton`、Runtime 的 `_v2-entry-point`、用于辨认架构的 `files/bin/wineserver` 和 `pressure-vessel/bin/pressure-vessel-wrap`。对原生样本验证 ELF64、little-endian 和 x86-64 machine，避免两个脚本伪装成正确架构。x86 指纹包含两 AppID、规范化安装位置、两构建号、清单内稳定版本证据、入口/版本文件与上述关键文件的有界身份。把运行状态和检查时间排除。入口路径、实际文件、配对或版本改变就需要重验。它不是全目录 Steam depot 完整性检查，无法据此声称整个运行器通过官方验证。 [Proton 11 构建产物规则](https://github.com/ValveSoftware/Proton/blob/proton_11.0/Makefile.in) [Proton 10 构建产物规则](https://github.com/ValveSoftware/Proton/blob/proton_10.0/Makefile.in)
- 两组完整时，初次建议稳定版 11.0 + Runtime 4。只有 10.0 这组完整时，明确显示 10.0 + sniper，并说明另一组未就绪。有多个可用候选时可以按游戏明确选择任一组。保留游戏已经确认的任一仍可用精确指纹，即使之后安装了更高建议项。同一游戏已固定的组合失效时不自动尝试另一组、不在向下切换后默默复用可能已经更新的前缀。确认对话框列出当前与所选候选、会复用此游戏自己的前缀以及可能需要回滚存档的影响。使用现有确认和备份流程。保存与启动都重算所选组合；候选变化、票据过期、失焦、准备前缀期间的构建或文件改动会拒绝。已有另一套仍可用指纹时，Play 可以原样启动；设置页可主动更换，更新影响列表不能显示误报。
- 首页、收藏和详情等无 pin 的 x86 Play 先展示可用组合和确切版本，引导完成按游戏的授权确认，不能走 `pin_for_launch` 对未显示建议值自动落库的 ARM 兼容分支。确认票据包含安装 ID、记录旧 pin、所选 `RuntimeChoice`、指纹和请求 UUID。复用原授权页，在同一记录与票据上异步重新核对所选组合成功后单独保存，再回到 Play。取消、过期、记录变化或复核失败时保留旧 pin。其后的普通 `Start::Game` 带已经确认的 `expected_runtime`，实际启动失败不改这项设置。启动器收到缺失的 x86 pin 时返回需要确认。
- 将 `game.rs::resolve_tools` 按宿主分派，x86 新 resolver 与现有 ARM resolver 只共享实际启动和前缀准备。ARM 原 `Proton 11.0 (ARM64)` + `SteamLinuxRuntime_4-arm64` 安装查找及 `wdeck-proton11-arm64-slr4` 的字节流严格保留。x86 使用独立指纹域；老版本或另一架构的指纹可读且不会误判相等，不需要数据库迁移。
- 两宿主继续走同一个 `_v2-entry-point --verb=waitforexitandrun -- <proton> waitforexitandrun <exe>`，Windows PE 校验、游戏相对路径、脚本参数边界、独立 compatdata 及锁、locale 准备、独立缓存、Xwayland、游戏手柄和 cgroup 顺序不变。仅传本次核实的 `STEAM_COMPAT_TOOL_PATHS`、`STEAM_COMPAT_CLIENT_INSTALL_PATH`、`STEAM_COMPAT_INSTALL_PATH`、`STEAM_COMPAT_DATA_PATH`。移除宿主遗留 Wine/Proton/旧 Steam 运行时环境，保留针对本次配对生成的 locale 值，x86 不加 ARM FEX 或容器绕过参数。持有这次解析的文件身份，指纹与相关文件在授权临界点重验再 spawn；合理的安装器换代失败走明确原因，不自动改用另一配对或全局 Wine。

## Steam 客户端版本的只读识别

`crates/launcher/src/steam_update.rs` 目前只识别 Armada 的两个 `steamdeck_*_linuxarm64` 通道和 `linuxarm64` 版本键。将本机平台作为常量分支，不更改 ARM 选择规则。x86 使用发现的同一 Steam 根和普通通道：

| 已识别标记 | 读取的本地记录和远端固定清单基名 | 版本键 |
| --- | --- | --- |
| `package/beta` 不存在，稳定记录完整 | `steam_client_ubuntu12` | `ubuntu12` |
| `package/beta` 精确为 `publicbeta` | `steam_client_publicbeta_ubuntu12` | `ubuntu12` |

读取对应的非空 `.installed` 证据与有界 `.manifest`，`.installed` 的格式字段不当版本。未知、空、不能读、歧义或读间切换都返回具名的“请在 Steam 中检查”。同时保留另一通道历史文件时，按当前明确通道取对应键，不取目录中的最大版本。远端检查只允许现有 Valve 固定白名单 HTTPS 路径，继续复用代理与限时工具，结果仅作版本提示。查询前后重读本地通道和版本；启动、关闭、更新批准和当前页面位置由主会话协调。进度日志仍是提示，并使用同一 Steam 根。设计用公开更新记录核对普通通道名，测试用离线夹具，不接触真实账号或本机 Steam 内容。 [Valve 候选通道跟踪](https://github.com/ValveSoftware/gamescope/issues/1272) [公开通道记录](https://github.com/tfabris/BC-250#check-if-your-steam-client-is-updated)

## 审查后的验证

- 先以仓库 WSL 私有树和 Linux x86_64 零 Steam 假库测试。覆盖 Linux x86_64 显式入口、普通桌面未授权、双平台标记与 ARM 原指纹字节锁定；探测从同一根查到发行版入口与 XDG/链接、同 inode 去重、多根、过期路径、Flatpak 和错误架构的拒绝。无候选、两个均可用、一个更新、伪同名、AppID 或依赖错、构建为零、文件缺失、目录或符号链接替换、GPU/外部系统能力缺失充分区分。
- 使用合成 Steam 脚本和可识别的 Linux 测试进程验证实际冷启 argv、父链、环境、重新 exec 或 fork 后出生身份、母 PID 退出、已存在外部进程或 helper、短控制进程退出、快速重启、游戏窗口回执、退出等待、同期游戏/下载/云、PID 和更新换代、重启中出现另一用户态 Steam，以及受管更新后再进。覆盖同一 PID exec 后 lease 过期和 A/B 状态与成员不会混发。额外覆盖 XDG 和 `~/.steam/root` 迁移、根指向坏链或歧义时不能判空闲、确认清单安装前换根与旧根保护。额外构造客户端自身的容器、宿主 launcher service 在客户端旁支以及真实 bwrap 构建在 WSL 可用时的两游戏路径，检查 socket 可达性、伪造进程或 host service 拒绝、撤销和中立。命令向黄金 ARM 夹具与 x86 夹具盘点，不调用真正 Steam。对无法真实复现的 Valve 父链形状或内层环境传递单列限制。
- 构造两组合成兼容工具和一只最小 PE 标本，以真实 launcher 调用检查固定 argv、路径有空格、环境清理、prefix 隔离、locale、运行器文件在 UI 确认后或最后发起前换代、多个候选仍保留原授权。x86 默认无授权时不建前缀、不尝试第二个工具。仅通过目标 worker 重新确认的指纹才可运行。
- 版本识别的 ARM 与 x86 各套正反用例覆盖 stable/beta、旧文件残留、缺失 inventory、版本为零、未知通道、磁盘状态变化和固定 URL。测试 stub 只返回合成清单，脚本不发真实更新或读取个人配置。
- 完成定向 `cargo test --locked -p wdeck-launcher -p wdeck-session`、严格 Clippy、ARM64 交叉检查；必要时在本次合并副本复跑 `tools/check-linux --ui`。本地证据来自合成包和真实 WSL 内核，ROG Ally 手柄、真人 Steam 登录、普通发行版实际 SteamRT3 冷启、权限和恢复留待以后授权实机验收。

## 启动器实现核对

- `steam_paths` 提供统一平台和 Steam 根诊断。客户端冷启、普通 Steam 更新与 Proton 使用同一根身份，账号库安装最后保留原客户端租约和卷审批。
- `steam::native` 用普通发行版包装器启动。只允许在当前引导树内等候可识别的包装器，短命控制进程按已登记的出生身份及同树子进程识别。会话和游戏 broker 的存活判断共用这两条证据。卸载或退出前按 Steam 游戏活动阻止操作，覆盖独立 SteamRT3 进程树与非商店游戏。
- `game::runtime` 逐个展示两种可用组合和缺失原因。规范化入口路径计入单游戏授权指纹。实际运行前重验工具，最后复核来源卷、任务期限和 Steam 根身份。
- 离线验证使用合成路径、真实 Linux 进程及独立 PID 和网络命名空间。另以 ARM64 交叉检查和 Armada 客户端 42 自重启测试覆盖现有平台兼容。实际发行版 Steam 登录、SteamRT3 生产包的硬件输入与 Gamescope 设备需要实机另验。

## 会话入口

- 从游戏详情、游戏设置或首页 Play 进入逐游戏的 Proton 选择。x86 首次启动和已确认组合失效时先选择再确认。确认时用所选组合重读一次，并核对目录身份、游戏资料和焦点代次。取消或重读失败保留原选择。
- `wdeck-session --check-runtime` 只检查本机，列出每组构建号、缺项和建议。它不会打开 Steam、下载运行器或写入游戏库。`--check-steam-idle` 在明确未安装且没有 Steam 进程时通过，在库路径不明时停止自动操作。
- 路径保护从扫描线程接收所有已识别的 Steam 根、别名和库。运行中的客户端继续保留之前的保护范围。文件写入线程再次核对根和库位置，路径仓促变更或索引无法确认时显示检查原因。
