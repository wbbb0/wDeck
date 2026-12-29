# Steam 补丁挂载验证

在 Linux 上执行 `cargo test --locked -p wdeck-launcher -p wdeck-session patch`。另在私有挂载命名空间中运行 launcher 集成测试 `steam_patch::bind_mount_nested_libraries_and_mid_scan_remounts`，确认同卷嵌套、别名及检查中途换挂载无法通过，无关的独立库仍可选择。

## 正式库只读检查

仅在允许读取该库时，以日常运行用户执行以下命令。`SESSION_TEST` 指向对应架构的 wdeck-session Rust 单测程序。

```sh
WD_INSPECT_STEAM=1 "$SESSION_TEST" --ignored --exact patch_jobs::tests::read_only_steam_targets --nocapture
```

核对游戏库中 Ready 安装数、检查总数和通过数。程序复核 Steam 目标、清单和当前目录身份，另列无会话租约时的客户端状态。它不取得会话授权、不选择补丁，也不写游戏。Steam 已运行时应单独记录客户端检查结果。

## 隔离写入

使用没有 Steam 活动的测试环境。每次在本地 Btrfs 上创建全新空的私有目录 `FIXTURE`，不传正式主目录。需有创建和清理测试子卷的权限。

```sh
HOME="$FIXTURE" WDECK_PATCH_FIXTURE="$FIXTURE" WD_PATCH_SUBVOLUME=1 \
  "$SESSION_TEST" --exact patch_jobs::tests::guarded_publication --nocapture
```

测试将虚构库的 `steamapps` 建成嵌套子卷，核实父子目录的设备号不同，走目录选择、预览、暂存、授权、发布和清理。覆盖撤销许可、取消、任务重开、游戏运行状态变化及来源替换。成功后检查测试目录的 `verified` 标记。另换空目录并加上 `WD_PATCH_ZIP=1`，用文件行选择 ZIP。需要 Python 3、与单测同目录的 `wdeck-rar-worker`、Bubblewrap 和 libarchive。

测试退出后只清理本次 `FIXTURE` 中的 `.local/share/Steam/steamapps` 子卷和临时文件。对照 [Session 测试](../../apps/session/src/patch_jobs/tests.rs) 和[两入口验收](../plans/game-patches.md#分步验收)分别记录工作线程、页面与实机结果。
