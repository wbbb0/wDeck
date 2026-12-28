# wDeck 公开发行

Pocket DS 与 Odin 3 共用一份 Armada ARM64 完整包。正式版本来自 [wbbb0/wDeck 的 GitHub Releases](https://github.com/wbbb0/wDeck/releases)。掌机用已登记的公钥验签，使用设置中的代理路径匿名检查和下载。日常提交与推送不会启动发行。

## 准备候选

在有原生 Linux 验证环境的发行机上执行。把签名私钥、序号记录、下载回读和构建产物留在源码仓库之外。首次运行时，指定一个尚不存在的私有发行目录。初始值应覆盖此前发给任何已登记设备的最大序号，含试用包和中断的签发。之后所有正式版、试用版和续签都从这份记录领号，备份时保留单调递增的序号。

```bash
python3 -I -B tools/issue-release.py init "$issuer" --last "$last_issued_serial"
python3 -I -B tools/issue-release.py prepare "$issuer" "$revision" \
    --signing-key "$signing_key" --days 90
```

`prepare` 预留一个序号，然后由 `tools/verify-release` 从指定提交导出干净的源码。工作区与 Xvfb 检查通过后，`tools/package-delivery.py` 构建完整包。最后 `tools/sign-update.py` 签发 `release.json` 与 `release.sig`，生成标签 `wd-<serial>-<commit 前 12 位>`。失败时该序号仍视为已用。完成后输出完整提交和资产目录。用对应的 `delivery` 目录留存独立安装器、更新器及其可信校验材料。

清单有效期最长 90 天。过期用新序号重新签发。包里的树与设备已登记的树相同时，设备只推进签名重放保护记录，保留原安装目录和启动历史。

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

## 首次启用和直装

新设备先按 [完整安装说明](install.md) 核对可信交付摘要并安装。正常进入 wDeck 一次，确认正式游戏库准备就绪，再用具体版本目录内的工具登记签名公钥、序号、树摘要及来源。序号和摘要取自同次可信完整交付。公钥通过可信渠道随安装材料提供。

```bash
release="$HOME/.local/share/wdeck/releases/$tag"
python3 -I -B "$release/platform/armada/wdeck-update.py" enroll \
    --public "$public_key" --tree "$tree" --serial "$serial" --channel stable \
    --source https://api.github.com/repos/wbbb0/wDeck/releases/latest
```

如果首次登记因断电或磁盘写入失败而中断，在确认原版本和发行材料后重新运行同一条登记命令。工具只会为完全匹配的初始记录补齐缺失的可信配置。

已登记设备按原可信公钥和序号使用签名直装。先退出 wDeck 并等待本次会话结束，传入包含三个发行资产的绝对目录和预期标签。已运行过的版本内的更新器可用于同清单升级。首次从旧文件清单迁入时，使用经独立校验的完整交付目录内的 `wdeck-update.py` 与同批 `install-armada.py`。两种入口都检查原登记、原库和待装包。普通安装器会拒绝更改已登记设备的启动选择。

```bash
python3 -I -B "$trusted_tools/wdeck-update.py" direct "$assets" "$tag"
```

直装只临时读取指定目录。再次在线检查时继续使用已登记来源，保留两种方式共用的序号和回退记录。试用包从同一发行序号池签发，在线版本落后于本机时，设备保留已登记版本。已有本地目录或直连 HTTPS 来源的设备仍可通过相应来源检查更新。首次安装了交接能力的版本须通过正常入口完整启动一次。生效确认由就绪后的会话发起，关闭自动检查或断网时仍可完成。

同库签名包可以在更新中心安装，已选但尚未启动时可撤回。离线恢复沿用独立可信交付材料，参见 [恢复与数据库回退](install.md)。工具以正式库版本校验同库更新。当前跨库完整安装和备份恢复流程适用于未登记设备。已登记设备的跨库升级需另行实现并验证。
