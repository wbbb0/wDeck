# 真实升级与隔离回退

从候选源码根目录运行。只传入可信、已留存的源码和包。旧包与候选包都应由 `tools/package-linux` 生成。保留原始归档和对应版本的 `tools` 目录，至少包含 `sign-update.py`、`install-armada.py` 和 `wdeck-update.py`。示例中的变量均指绝对路径。

## 两个平台的整包核对

```bash
python3 -I -B tests/updates/test_real_release.py "$OLD_X86" "$NEW_X86" \
    --old-tools "$OLD_TOOLS" --inspect-only gamescope-x86_64
python3 -I -B tests/updates/test_real_release.py "$OLD_ARM" "$NEW_ARM" \
    --old-tools "$OLD_TOOLS" --inspect-only armada-aarch64
```

两份同库版本归档由新版检查器核对清单、ELF、大小和哈希。同格式还要求旧检查器给出相同结果；从 v1 迁入 v2 时，另要求旧检查器真实拒绝新包，输出 `old_format_rejected`，不能记为旧版在线升级通过。另查归档权限以及包内安装器、更新器是否与对应源码一致。输出的 `minimum_free` 是两套更新器中较大的空间需求，单位为字节。这里不解包、不执行包内程序。实际可用空间、动态依赖与进程行为需在原生环境检查。

`python3 -IB tests/updates/test_format.py` 使用临时树和密钥覆盖新旧清单、组件材料、权限、异常归档和额外 GitHub 资产。`python3 -IB tests/updates/test_format_frontend.py` 复用现有事务用例，以已登记 v1 树和 v2 候选验证准备、撤回、重试、重放保护、签名直装、生效及离线恢复；它使用可信新版工具，不能代替旧工具迁入和实机验证。

## 原生升级及跨库回退

在对应架构的隔离 Linux 构建环境运行，需 Python 3.11+、OpenSSL、util-linux、可用的离线 Rust 依赖、允许执行的本地 `/tmp` 及创建网络命名空间的权限。在 x86_64 的 wDeck-Build 中执行下列命令。原生 aarch64 环境换用两个 ARM 包。

```bash
export CARGO_TARGET_DIR="$R07_WORK/target"
bash tests/updates/check-real-release "$OLD_TOOLS" "$OLD_X86" "$NEW_X86"
```

包装脚本由 root 在专用构建环境中运行。脚本仅编译用于读取目录身份的测试，向独立临时目录复制所需脚本及归档，使用空闲数字 UID/GID、只读输入、私有 HOME/XDG 和仅有回环接口的网络命名空间运行测试，结束清理本次临时目录。脚本不读取正式库，不传入设备凭据。重复验证跨版跳升时，换用支持相同更新协议和库版本的更早实包及配套工具。

- 同库用例用旧安装器安装旧包，使用临时签名密钥和本地发布源验证更新、取消、安装中断后的离线恢复、签名直装、撤回、原来源重试、启动确认和回退。启动确认使用各自包内的更新程序，图形会话另测。首次迁入包含交接文件的新 ARM 包时，单独核对旧工具拒绝扩展的清单，再用同批可信新工具走签名直装。后续双包均支持新清单时走常规在线更新事务。
- 跨库用例在独立目录建立 v7 备份及 v8 测试库，记录由 `RootIdentity::capture` 采集。当前安装器从原始候选包选择 `wdeck-session`。直接调用与安装器回退均验证同名同内容替换后拒绝、原目录放回后成功。检查拒绝前后选择和数据库、成功后的 v7 数据和保留的 v8 副本、存档及备份。直接调用沿用 JSON 标准输入、20 秒超时和 0/1 退出码。
- 默认回退目标为合成的 v7 标记包。若另有对应平台真实 v7 归档，可作为第四个参数传入。可从 `32608735b06580f579e6d8c87291e071e7f864d1` 导出源码，用该版本的 `tools/package-linux` 生成。两种方式均为受控 SQLite 夹具，不能据此认定旧版图形会话或真实迁移已通过。

## 真实会话迁移

独立运行仓库现有的隔离会话测试。无 Git 元数据的构建副本需提供 `84d3412` 的干净源码导出，报告目录须尚不存在。

```bash
WDECK_M1_CHECKOUT="$M1_EXPORT" CARGO_TARGET_DIR="$R07_WORK/reliability-target" \
    bash tools/check-reliability "$R07_WORK/session-report" --checks upgrade migrate
```
