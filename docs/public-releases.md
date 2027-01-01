# wDeck 公开发行

Pocket DS 与 Odin 3 共用一份 Armada ARM64 完整包。正式版本来自 [wbbb0/wDeck 的 GitHub Releases](https://github.com/wbbb0/wDeck/releases)。掌机用已登记的公钥验签，使用设置中的代理路径匿名检查和下载。日常提交与推送不会启动发行。

## 首次安装

适用于已初始化 Steam 的 Armada 掌机。已登记并支持当前清单的设备直接看[日常更新](#日常更新)。老版本请先阅读[旧版迁入和首次登记](migration.md)，独立核验迁入工具后再安装。有旧版数据时先退出 wDeck 并备份游戏库和存档，保留旧包。使用掌机普通登录用户，建议通过 SSH 操作，方便在主页打开时完成登记。

1. 通过可信渠道取得本版源码工具和发行公钥，公钥另存为 `~/wdeck-public.pem`。独立核对工具版本、公钥指纹和预期发行标签。从[正式版页面](https://github.com/wbbb0/wDeck/releases/latest)下载该标签的 `release.json`、`release.sig` 和 `wd-….tar.xz`，单独放在 `~/wdeck-assets/`。无需 GitHub 账号。请保留工具用于离线恢复。

   若发行方提供的是 DER 公钥的 SHA-256 指纹，可用以下命令核对。工具或指纹无法确认时请先停止。

   ```bash
   openssl pkey -pubin -in ~/wdeck-public.pem -outform DER | sha256sum
   ```

2. 进入可信源码根目录，把下面的占位文字替换成通过独立渠道确认的完整标签，勿从下载的清单自动填入。工具会检查签名、标签、有效期、平台和整包，再把签名中的包摘要交给完整安装器复核。安装成功后请等待游戏、下载、云同步和系统更新结束，再从原版 Steam 游戏模式运行最后一行。全新安装会尝试开启下次开机进入 wDeck，可在电源设置关闭。

   ```bash
   tag='发行方独立确认的完整标签'
   python3 -IB tools/issue-release.py install ~/wdeck-assets --public ~/wdeck-public.pem --expected-tag "$tag"
   ```

   ```bash
   ~/.local/share/wdeck/current/platform/armada/enter
   ```

3. 确认主页、正式游戏库和返回原版入口正常。保持 wDeck 主页打开，从同一份源码执行一次登记。若更换终端，请先重新设置上一步的 `tag`。

   ```bash
   python3 -IB tools/issue-release.py enroll ~/wdeck-assets --public ~/wdeck-public.pem --expected-tag "$tag"
   ```

安装中断且还没登记时，重跑原安装命令。若版本目录已经落盘，工具只在未登记且完整目录仍与签名树相符时恢复启动选择，保留开机偏好。目录不符时保留现场，不要手动改链接或覆盖目录。

登记会重新验签，核实运行进程、正式库、版本目录和递增的心跳，然后调用该目录的更新器。登记中断后使用原材料重跑登记命令。仅完全相同的初始记录可补齐，已登记设备不会更换公钥或清空历史。首次登记没有上一版记录，无法通过签名恢复切回登记前的开发版。

## 日常更新

打开 **系统 → 更新 → wDeck**，检查更新，查看说明并选择 **更新 wDeck**。安装期间可继续使用应用。完成后默认稍后生效，也可选择 **现在切换**。先保存游戏，核对会关闭的应用，再确认切换。未保存的游戏进度可能丢失。若提示需要重新进入，退出 wDeck 后从正常入口进入。

尚未生效可在「版本与恢复」撤回。已生效可离线回到上一兼容版本。若进不了主页，退出 wDeck 和安装任务，在独立保留的可信源码根目录运行 `python3 -IB tools/wdeck-update.py recover` 查看建议目标，再按[离线恢复](install.md#签名更新后的离线恢复)核对并选择。没有可用目标时保留原目录和更新记录，勿删除记录或手改启动链接。

## 准备候选

在有原生 Linux 验证环境的发行机上执行。把签名私钥、序号记录、下载回读和构建产物留在源码仓库之外。首次运行时，指定一个尚不存在的私有发行目录。初始值应覆盖此前发给任何已登记设备的最大序号，含试用包和中断的签发。之后所有正式版、试用版和续签都从这份记录领号，备份时保留单调递增的序号。

```bash
python3 -I -B tools/issue-release.py init "$issuer" --last "$last_issued_serial"
python3 -I -B tools/issue-release.py prepare "$issuer" "$revision" \
    --signing-key "$signing_key" --days 90
```

`prepare` 预留一个序号，然后由 `tools/verify-release` 从指定提交导出干净的源码。工作区与 Xvfb 检查通过后，`tools/package-delivery.py` 构建完整包。最后 `tools/sign-update.py` 签发 `release.json` 与 `release.sig`，生成标签 `wd-<serial>-<commit 前 12 位>`。失败时该序号仍视为已用。完成后输出完整提交和资产目录。用对应的 `delivery` 目录留存独立安装器、更新器及其可信校验材料。

清单有效期最长 90 天。同一提交在不同目录重新构建时，部分程序的字节可能不同。需要给同一棵安装树续签时，应在有效期内验签留存的原包，从同一发行记录预留新序号，用新标签命名原包副本并签发。核对新旧清单的 `sha256` 和 `tree` 一致。若重新执行 `prepare` 得到不同的树，按新版本完整验收。

包里的树与当前生效版本相同时，设备只推进签名重放保护记录，保留原安装目录和启动历史。回退到另一版本后，带新标签和更高序号的续签包仍可正常升级。

## 完整包格式与组件材料

新构建默认使用 `wdeck-release-2`，在原签名清单字段之外要求 `min_updater: 2`。`release-layout.json` 位于包内，其摘要列入 `SHA256SUMS`，再由原发行公钥签署的 `tree` 约束。它记录平台、库版本、最低更新器、协议范围、目录以及每个文件的路径、大小、权限和 SHA-256。安装、签发、启动、回退和监督器均复用安装器的树校验；Journal 的版本、序号和回退字段不变。

ARM 完整包还携带可选的 `power` 和 `armada-update` 组件材料，固定在 `system/power/` 与 `system/armada-update/`。每组记录内容摘要作为版本、协议范围、最低更新器和 `relogin` 生效方式。单元和策略由现有 `install-update-helper.py` 常量生成。元数据不含系统目标路径或可执行安装命令，普通解包、校验、启动和选择版本均不会安装或启用这些材料。实际系统状态、授权、兼容性和安装事务由受信系统安装入口另行核实。Firefox 扩展仍使用 Mozilla 签名链。

校验限制为最多 128 个文件、固定目录与文件白名单、单文件 64 MiB、解包总量 256 MiB、元数据 64 KiB，XZ 解码器内存上限 64 MiB。拒绝重复项、链接、设备文件、稀疏文件、异常路径、扩展头超限、平台混用、不完整组件以及不相符的权限和摘要。归档中的文件权限为 `0755` 或 `0644`，安装后收紧为 `0700` 或 `0600`。未知目录保留并报告，不纳入清理。

旧 `wdeck-release-1` 和已登记树仍按旧集合校验，不添加 Journal 字段，不重置来源或高水位。新签发工具继续识别并签署既有 v1 原包；为隔离兼容验证构建旧格式时可显式设置 `WDECK_RELEASE_FORMAT=1`。旧工具会拒绝 v2，不能据此宣称旧设备可直接在线更新。迁入应使用独立核验的新版工具走签名 `direct`，之后完整重新登录；原可信工具及 v1 回退材料须保留。

旧版设备和首次登记另见[旧版迁入和首次登记](migration.md)。

GitHub 客户端仅下载当前唯一标签对应的 `release.json`、`release.sig` 与 `<tag>.tar.xz`。最多允许 32 个资产，额外附件不下载；所有条目的名称、ID、归属和大小受限且不能重复。发行工具仍只生成三个正式资产。GitHub 正文仅作为有界纯文本显示，不决定安装操作。

计划支持即时切换时，提前在不同的干净构建目录做双包对照。保持 Rust 工具链、目标、依赖和构建配置一致，建议两次都设置 `CARGO_INCREMENTAL=0`。从上一版的可信源码根目录对两份有效签名资产运行以下检查。

```bash
python3 -IB tools/issue-release.py verify "$new_assets" --public "$public_key" --resident-from "$old_assets"
```

工具核对序号递增、发行树不同、旧包交接脚本与本地可信脚本相符，再按旧监督器的 `RESIDENT` 逐项比较文件摘要，包括 `bin/wdeck-performance-recover`。仅比较更新包内容，不执行包内脚本。同树续签只用普通 `verify`。常驻组件变化时先排查构建目录、工具链或代码差异，必要的改动通过下次完整登录生效。不要跳过监督器核验。静态比对通过后仍须实测切换、激活和回退。

## 草稿与发布

核对 `prepare` 输出，令 `tag`、`commit` 和 `assets` 对应该次签发。把简短更新说明写入 `notes` 文件，正文会在掌机上限长显示。

```bash
git tag "$tag" "$commit"
git push origin "refs/tags/$tag"
git ls-remote origin "refs/tags/$tag"

gh release create "$tag" --repo wbbb0/wDeck --verify-tag --draft \
    --title "$tag" --notes-file "$notes" \
    "$assets/release.json" "$assets/release.sig" "$assets/$tag.tar.xz"
gh release view "$tag" --repo wbbb0/wDeck \
    --json tagName,isDraft,isPrerelease,assets
mkdir -m 700 "$readback"
gh release download "$tag" --repo wbbb0/wDeck --dir "$readback"
diff -qr "$assets" "$readback"
python3 -I -B tools/issue-release.py verify "$readback" --public "$public_key"
```

远端标签须指向完整提交。草稿应有上述三个资产，且资产名称与本地一致。回读校验使用独立留存的发行公钥。用上一发行版的可信工具对回读包做签名更新验收，检查安装待生效、撤回、重新安装、生效和离线回退。使用两个不同的包，按 [双包验收](../tests/updates/README.md) 运行。首次交接版本的 ARM 文件清单有扩展，旧安装器无法接收该整包。首次迁入走下面的可信完整交付，后续发行从已支持新清单的版本验收。

草稿通过回读和验收后发布，并将其标为 latest。再检查公开接口返回预期标签以及同一组资产。

```bash
gh release edit "$tag" --repo wbbb0/wDeck --draft=false --latest
curl -fsS https://api.github.com/repos/wbbb0/wDeck/releases/latest
```

相关接口见 [GitHub 最新正式版](https://docs.github.com/en/rest/releases/releases#get-the-latest-release)、[GitHub 下载资产](https://docs.github.com/en/rest/releases/assets#get-a-release-asset)及 [GitHub 限流处理](https://docs.github.com/en/rest/using-the-rest-api/best-practices-for-using-the-rest-api#handle-rate-limit-errors-appropriately)。

## 登记细节和直装

发行方可单独提供同一提交的 `tools/` 目录供首次安装和恢复。只需保留其中的 `issue-release.py`、`sign-update.py`、`install-armada.py`、`wdeck-update.py` 和 `device-status.py`。不分发私钥。上面的登记入口会自动填写以下参数。序号和树摘要来自已验签的 `release.json`。其中 `tree` 必须等于具体版本目录下 `SHA256SUMS` 文件自身的 SHA-256。外层 `delivery/SHA256SUMS` 只用于[完整交付校验](install.md#安装)。

```bash
release="$HOME/.local/share/wdeck/releases/$tag"
python3 -I -B "$release/platform/armada/wdeck-update.py" enroll \
    --public "$public_key" --tree "$tree" --serial "$serial" --channel stable \
    --source https://api.github.com/repos/wbbb0/wDeck/releases/latest
```

已登记设备按原可信公钥和序号使用签名直装。先退出 wDeck 并等待本次会话结束，传入包含三个发行资产的绝对目录和预期标签。已运行过的版本内的更新器可用于同清单升级。首次从旧文件清单迁入时，使用经独立校验的完整交付目录内的 `wdeck-update.py` 与同批 `install-armada.py`。两种入口都检查原登记、原库和待装包。普通安装器会拒绝更改已登记设备的启动选择。

```bash
python3 -I -B "$trusted_tools/wdeck-update.py" direct "$assets" "$tag"
```

直装只临时读取指定目录。再次在线检查时继续使用已登记来源，保留两种方式共用的序号和回退记录。试用包从同一发行序号池签发，在线版本落后于本机时，设备保留已登记版本。已有本地目录或直连 HTTPS 来源的设备仍可通过相应来源检查更新。首次安装了交接能力的版本须通过正常入口完整启动一次。生效确认由就绪后的会话发起，关闭自动检查或断网时仍可完成。

同库签名包可以在更新中心安装，已选但尚未启动时可撤回。离线恢复沿用独立可信交付材料，参见 [恢复与数据库回退](install.md)。工具以正式库版本校验同库更新。当前跨库完整安装和备份恢复流程适用于未登记设备。已登记设备的跨库升级需另行实现并验证。
