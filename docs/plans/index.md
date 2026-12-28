# wDeck 后续功能进度

从[功能盘点](../feature-gaps.md)中的实际使用路径拆项。每项先看方案，独立复审后实施，再做代码复核、回归和集成。[双机验收记录](../validation/ready-9cf84d6.md)列出交付包、两机实际验证范围和未测项目。独立分支、Linux 夹具和掌机实测分开记录。

| 项目 | 使用方式与验收重点 | 进度和设计 |
| --- | --- | --- |
| 手柄诊断 | 从当前游戏判断按键受谁控制，确认失焦、Fn、回中和虚拟设备 | [主线已接入](session-insights.md)，d8d22a4 |
| 游玩时长 | 详情只累计本机真实前台，扣掉启动和暂停 | [主线已接入](session-insights.md)，b9d4030 |
| 断点恢复 | 保留已落盘的文件和分块，区分强版本校验与需用户同意的抽样复用 | [主线已接入](remote-resume.md)，0e4c4dd、fd24eb2 |
| 存档交换与同步 | 手动关联、选择性导出导入、检查冲突、独立确认恢复和回退。目标为可写的本地或已挂载目录 | [主线已接入](save-exchange.md)，43ea220 |
| 中日文输入 | 普通框选择拼音、假名或日文表记，独立保护密码和失效接触 | [主线已接入](local-composition.md)，430a120 |
| RAR 自动修复 | 对缺卷与损坏在私有副本修复，复解且不清理原件 | [主线 6f7f6c0，真实 RAR5 与隔离 Samba 通过](rar-recovery.md) |
| WebDAV | 只读浏览和导入。检查 HTTPS、远端变更和续传 | [已复审及回环验证](remote-providers.md) |
| FTP 和 FTPS | 明确区分传输保护与明文，核对数据通道与结束状态 | [已复审及回环验证](remote-providers.md) |
| 文件整理 | 新建、改名、复制移动、回收与撤销，覆盖断电和同名替换 | [本地文件整理](file-actions.md)，已复核写前记录和发布后恢复 |
| 跨盘迁移 | 先复核新副本与库记录，再处理旧目录 | [已复审，双 ext4 及主线交互测试通过](library-transfer.md) |
| 手柄映射 | Xbox 逐键、混合输出，Fn 与失焦释放 | [已复审及两种分辨率验证](xbox-bindings.md) |
| 游戏性能浮层 | 控制中心开关、触摸拖动、限帧时的帧率与 CPU、GPU 负载 | [双机采样与可行性评估](performance-overlay.md)，尚未实现 |
| 前端更新 | 签名、兼容性、回退与数据保护 | [离线签名、断电与回退测试通过](frontend-updates.md)，fa3e0df |
| Steam 游戏补丁 | 两个入口共用游戏网格、文件选择弹窗与相对路径覆盖预览 | [设计提案](game-patches.md)，尚未实现 |
| Steam 账号库 | [多清单、本机安装核对、交给客户端安装与查看完整库](steam-account-library.md) | 已接入。登录和授权由 Steam 负责，自动同步授权待上游支持 |
| x86_64 掌机 | 独立登录、手柄、Proton、亮度、电源与恢复 | [已接入](ally-linux.md)，[座席与睡眠](ally-seat-activity.md)、[Linux 运行器](linux-runtime.md)和[试用说明](../install-ally.md)。完整 Gamescope 登录与硬件待验 |

[Steam 启动等待时查看客户端](steam-launch-decisions.md)是交付后的设计提案。按钮交互和窗口判断已分别做隔离验证，尚未集成到正式包。

签名和恢复演练只用一次性测试材料。真实账号的授权、生产签名材料和第三方需要用户选择的服务不随程序默认启用。按现有约定保留 Gamescope、Xwayland；宏、动态玻璃、全屏性能覆盖和重启后从游戏进程恢复仍在本轮范围外。
