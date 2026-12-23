# wDeck

为 Linux 掌机开发的本地游戏库与游戏会话。首台验证机是运行 Armada 的 AYANEO Pocket DS。目标是在网络、Steam 或副屏不可用时，仍能浏览并启动本地安装。

本仓库单独管理程序、测试和部署工具。游戏、封面、账号、口令和设备配置均保留在本机。使用前请先阅读 [开发与验收约定](docs/architecture.md)。

- `apps/session` 管理本次登录、图形焦点、输入归属、游戏目录和后台作业。
- `apps/home`、`apps/import`、`apps/files` 与 `apps/shell` 共享 `crates/ui` 和 `crates/protocol`。侧栏、任务切换器和副屏各有独立窗口。
- `crates` 下的设备、导入、元数据和运行器适配器可以分别测试。
- `platform/armada` 是一次性会话入口和平台工具。系统原有登录方式作为恢复入口保留。
