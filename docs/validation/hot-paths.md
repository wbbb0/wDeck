# 性能与并发回归

在 Linux 的同一空闲构建环境中，用 `device` 配置、同一文件系统和同一批数据比较。微基准用合成文件和内存数据库，不读用户资料。复制用例在 `TMPDIR` 下建临时目录，需要至少 1 GiB 可用空间。

```sh
cargo test --locked --profile device -p wdeck-session measure_unchanged_steam_catalog -- --ignored --nocapture
cargo test --locked --profile device -p wdeck-ui benchmark_remote_listing_page_indices -- --ignored --nocapture
cargo test --locked --profile device -p wdeck-storage measure_plain_copy_verification_cost -- --ignored --nocapture --test-threads=1
```

| 验证项 | 工作量 | 一次 WSL 对照结果 |
| --- | --- | --- |
| Steam 安装信息核对 | 1,000 个 Steam 条目、2,000 个本地条目，25 次无变化扫描 | 中位数 11.77 → 0.114 ms，P95 12.83 → 0.135 ms |
| 网络目录筛选 | 32,768 行，筛选 `Game`，取页 512 次 | 逐页扫描共 613 ms。建立索引 1.28 ms，之后取页共 0.059 ms |
| 普通复制 | 1 × 256 MiB 和 256 × 1 MiB | 两组逻辑读取量均从约 1,792 MiB 降至 1,536 MiB |

首项的基线是 `3b03bbb` 的 `reconcile_roots`，使用相同测试夹具并去掉旧签名不接收的当前记录参数。测试同时要求无变化时无写入、单个标题变更只写一行。它不包含发现磁盘和读取 Steam 清单的时间。第二项在同一进程比对筛选结果，未计入网络和界面绘制。第三项用额外一次完整读回作为对照，统计 Linux 的逻辑读取字节。样本主要命中页缓存，不能用来估算实际介质吞吐。

## 交互与故障

- 封面队列满时更换可见范围，已开始的一张和新页面两张均能完成，未开始的旧请求退出。隐藏后同一路径再次请求时，旧回执不能覆盖新结果。
- 受管手柄在 64 节点目录中只复核两条已知路径，混合模式仍发现其他手柄。节点被替换时撤销旧归属。
- 阻塞登录清理，核对另一台服务器的目录仍可返回。覆盖登录提交前后取消、票据缺失、客户端断开、退出与配置写回的竞争。
- 窗口命令排满后依次送入两组窗口和空列表，核对最终清空、原有命令顺序不变。改名、改 PID 和销窗另在隔离 Xvfb 中验证。
- 熄屏和睡眠同一期限时优先判断睡眠。在慢预检期间按电源键、切换供电或离开座席，迟到的预检结果不得覆盖新状态。
- 普通复制在暂存检查点后修改文件、增添嵌套文件或放入额外目录项，应拒绝发布。重开任务后只有核验通过的暂存可以清理。

常规回归执行 `bash tools/check-linux --ui`。桌面帧间隔与内存按[前台调度与测量](foreground.md)单独记录。合成界面测试无法证明掌机实际上屏帧率。
