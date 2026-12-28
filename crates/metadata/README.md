# 游戏资料来源

编辑器按用户选择分别查询来源，也能离线手填。匹配返回候选，字段采用及作品关联由编辑器分别处理。名称、游戏目录、制作组和来源编号之间没有隐含的移动或合并规则。

| 来源 | 查询 | 可用信息 |
| --- | --- | --- |
| [VNDB](https://api.vndb.org/kana) | 标题、作品或发行版编号、对应作品或发行版链接 | 名称、别名、制作组、发行资料、作品封面和发行版正面或数字封面。过滤其他作品的图片，不请求截图 |
| [Steam 商店](https://store.steampowered.com/) | 标题、`steam:620` 或商店作品链接 | StoreSearch 检索，确认候选后调用 IStoreBrowseService/GetItems。读取开发商、发行日期、库封面、横图和商店图。只使用接口明确提供的图片路径 |
| [SteamCMD.net](https://www.steamcmd.net/) 库素材 | 点击「获取库素材」按显示的 AppID 查询。支持数字、Steam 编号或商店链接 | 独立第三方服务，仅发送数字 AppID。读取库标题图、竖图、横图和库头图，优先高清，同分辨率按简体中文、繁体中文、英语排序。只从 Steam 官方 CDN 获取图片，不改变基本资料、关联或启动方式 |
| [Bangumi](https://bangumi.github.io/api/) | 标题、`bangumi:10038` 或条目链接 | 使用 v0 游戏条目，优先提供条目原名，中文名和别名可在文字页按 A 选用。也可获取发行日期、开发和封面。缺少可信的开发者编号时只提供名称 |
| [IGDB](https://api-docs.igdb.com/) | 标题或 `igdb:123` 形式的游戏编号 | 读取平台、开发者、别名、首发日、封面和宣传图。需自行配置访问凭据 |

普通商店搜索把纯数字作为游戏名称检索。Steam 商店接口及图片的可用性取决于商店地区、版本和条目，不要求登录 Steam 客户端。使用 Steam 元数据不改变本地游戏的安装方式。网络请求使用 wDeck 的代理设置，仅访问固定的 HTTPS 接口和按来源校验过的图片地址，不跟随重定向。未评级图片可直接预览。敏感和剧透图片仍需确认。

## 本地文件与平台

选择启动入口后，后台会读取已就绪的 EXE 或 [NUP v1](https://github.com/a55uka/nup/blob/meow/SPEC.md)。NUP 探测只读取文件头、目录表和本体的可选资料。目录表上限为 64 MiB，包记录最多 512 条。可选资料超过 8 MiB 时跳过资料读取。必须存在唯一的本体记录，单独的补丁和附加内容不能作为游戏入口。

目录表可以在字符串池末尾结束，也可以用零补齐到下一个 16 字节边界。摘要覆盖完整的目录表。包资料既可放在目录表与文件数据区之间，也可放在数据区内的独立位置。资料不能跨越数据区起点，不能与目录表、文件或其他包的资料重叠。导入、修复和启动使用相同的校验规则。

可选资料可提供多语言标题、发行商和图标。游戏名优先采用包内默认标题。NUP 未标明原作语言，默认标题缺失或无效时按包内顺序采用第一个有效标题，其他不同的标题保留为别名候选。图标仍优先匹配界面语言。发行商不会自动填到开发商字段。缺少资料时仍可按文件名搜索或手填。文件名末尾的本体 ID 和版本标记会从搜索建议中去除。游戏文件和目录只在本地处理。

同名搜索结果优先展示平台相符的候选，未知平台的候选仍可查看。作品首发日不自动填入特定平台的发行日期。NUP 格式同时用于多个平台，入库前需确认平台，启动支持情况由运行器单独判断。

## IGDB 配置

可选。使用 [IGDB 认证文档](https://api-docs.igdb.com/#authentication)要求的 Twitch Client ID 和有效的 App Access Token。将两项放入当前 Linux 用户的 `$XDG_CONFIG_HOME/wdeck/igdb.json`。未设置 XDG_CONFIG_HOME 时读取 `~/.config/wdeck/igdb.json`。此文件需归当前用户，权限建议 `0600`，不允许链接。请勿把凭据提交到仓库或写入命令参数。

```json
{
  "client_id": "<Client ID>",
  "access_token": "<App Access Token without Bearer prefix>"
}
```

首次检测配置后，来源按钮的可用状态在本次会话内保留。初次添加配置后重启 wDeck。每次查询都会重新安全打开配置文件，因此已启用的凭据到期后可直接更新文件再重试。令牌只通过查询进程的标准输入传入，不传给图片解码器，不保存在游戏记录中。

## 草稿与图片

在「文字资料」中，按 **A** 展开候选，按 **X** 或点击铅笔输入。没有候选时按 A 可直接输入，游戏分类只能从列表中选择。用 **LB / RB** 切换标签。

在「图片素材」中按名称和分辨率查看图片，选中后设置用途。入口中读到的图标会自动列出。没有可读图标时仍可选本地图片。

资料查询连接最多等待 12 秒，图片连接最多等待 25 秒，包含代理隧道和 TLS 握手。图片每次请求总时限 120 秒，连续 30 秒传输速率低于每秒 1 字节会提前结束，临时网络故障最多再试一次。单张图片缺失、无效或超限时跳过，网络超时时暂停自动预览。可以手动重试或直接选择本地图片。保留草稿返回后不再开始下一张预览，重新进入草稿后继续。

解码器位于 Bubblewrap 内。它仅能写入当前请求的私有暂存目录，只有远端图片请求启用网络。草稿目录必须位于通过文件系统检查的 `/dev/shm` 临时内存文件系统中，不可用时拒绝图片操作。单张原始图片上限 24 MiB、单边 8192 像素、总像素 16 Mi，缩略图最长边 384 像素。每个草稿最多保留 64 组图和 96 MiB，会话合计上限 256 MiB。这些限额统计已接纳的图对，另有受并发限制的获取和解码过程。

草稿结束后移除所在的私有目录。下一次会话首次使用图片时会核对独占文件锁，清理上一次异常退出留下的本应用草稿。确认时只将最终选用的图对按摘要写入正式图片目录。若碰到同名而内容不同的文件，保留原件并撤回本批次已写入的新文件。

## 验证

在隔离的 Linux 构建副本执行 `cargo test --locked -p wdeck-metadata` 和 `cargo test --locked -p wdeck-workflow --lib local_worker::`。以下额外检查需要公网访问，会检索固定的公开条目并在 Bubblewrap 内读取样例封面。测试代理按需通过不带凭据的 `WDECK_TEST_METADATA_PROXY` 传入。

```sh
cargo test --locked -p wdeck-metadata live_public -- --ignored
# 另向 SteamCMD.net 查询 2492660，向 VNDB 查询 v62721，临时下载三张样图
cargo test --locked -p wdeck-metadata live_library_artwork -- --ignored --nocapture
cargo build --locked -p wdeck-workflow --bin wdeck-workflow-metadata
export WD_TEST_BWRAP=/usr/bin/bwrap
export WD_TEST_METADATA_WORKER="$(pwd)/target/debug/wdeck-workflow-metadata"
cargo test --locked -p wdeck-workflow --lib live_cover_downloads -- --ignored
```
