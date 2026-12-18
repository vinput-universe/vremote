# vremote 常驻性能复测与下一轮建议

2026-12-18，基于 [8a90c6d](https://github.com/vinput-universe/vremote/tree/8a90c6d91f6884b15e6f296b830faabbd0a854bf)。本次用 Exa 查协议和官方文档，用 `gh` 核对锁定版本的上游源码，再在本机做隔离对照。此前的 [daemon 调研](daemon-performance-research.md) 和 [GUI 调研](performance-research.md) 记录了历史版本。

优先处理两个已复现的问题。**缩小 D-Bus 订阅范围**能减少与遥控器无关的后台活动。**恢复失效的 inotify 监听**能避免热插拔长期依赖兜底扫描。录音期间先处理慢读端和会话结束，再考虑降低线程数。

## 环境和测量边界

Linux x86_64。使用 `cargo build --workspace --release --locked --offline` 构建的 daemon，经 `install -s` 复制。系统服务仍运行 `/usr/bin/vremote-daemon`，与测试二进制不同。全部对照在 Bubblewrap 的独立进程、挂载和网络命名空间中运行，使用私有 `dbus-daemon`、PipeWire、空配置和空的 `/dev/input`。未连接系统总线、真实 BlueZ、uinput、遥控器或录音应用。测试期间私有虚拟麦进入 `Paused`。未测真实功耗、完整录音延迟或硬件丢帧。

### 1. 无 GUI 也会处理无关客户端的连接变化

[dbus_server.rs](../crates/vremote-daemon/src/dbus_server.rs#L181) 无条件订阅所有 `NameOwnerChanged`，在名称消失时调用 [state.rs](../crates/vremote-daemon/src/state.rs#L356) 获取监听集合写锁。这个订阅的实际用途只是清理电平监听者。

用同一个二进制，不开 GUI。每批依次启动 100 个 `dbus-send` 进程，各向 `org.freedesktop.DBus` 调用一次 `GetId` 后退出，末尾等 400 ms 排空。没有请求发往 vremote。对每个线程的 `/proc/PID/task/TID/schedstat` 第一列和第三列求和取增量，分别得到 daemon 自身累计 CPU 时间和调度次数。每组取三批中位数。

| 私有总线条件 | 每 100 个连接的 CPU 时间 | 调度次数 |
| --- | ---: | ---: |
| 正常投递 | 26.69 ms | 643 |
| 对照组屏蔽 `NameOwnerChanged` | 0.031 ms | 2 |

对照组只用于归因，在私有总线策略里对该接口和成员设置 `deny receive`。生产环境需要保留目标客户端断开通知。数字包含进程自身其他活动，不含测试客户端和总线进程的 CPU。调度次数不能换算为硬件唤醒次数。日常收益取决于同一会话里其他应用的连接频率。

**建议**

- 保留 `SetAudioLevelListener(s)` 签名兼容现有 GUI，按请求消息头的实际发送者识别注册者。对每个已注册唯一名设置 `arg0` 匹配，重复注册复用同一条规则，最后一个监听者退出后撤销监听。先装规则再验证名称仍有所有者，覆盖注册时即退出的情况。
- 将监听任务的生命周期与主信号转发分开。当前安装监听失败会退出服务函数，流结束会退出转发循环。电平功能失败时仍应能获取状态、转发按键和设置绑定。GUI 应先接收电平信号再注册，并覆盖 daemon 重启后的重新注册。
- [atvv.rs](../crates/vremote-daemon/src/atvv.rs#L737) 在检查订阅者前已每四帧计算一次 RMS。把计算推迟到有订阅者或需要首帧日志时，保留启停、PCM 输出和原有上报节奏。注册只决定是否广播，当前信号没有逐客户端定向。另需同步 [协议说明](spec.md#L299)，其中仍写约 30 Hz。
- 验收覆盖无 GUI、两个 GUI、重复注册、先后退出、异常退出与重连，确认无关连接不再唤起处理，最后一个 GUI 退出后停止计算周期 RMS。

依据包括 [D-Bus 的名称变化语义](https://dbus.freedesktop.org/doc/dbus-specification.html#bus-messages-name-owner-changed)、[zbus 5.13.2 的按目标名称过滤实现](https://github.com/z-galaxy/zbus/blob/3c2fae5077a52dc12fe098a403d27a56c414b93b/zbus/src/proxy/mod.rs#L1004-L1025) 和 [zbus 信号参数过滤](https://docs.rs/zbus/5.13.2/zbus/proxy/struct.Proxy.html#method.receive_signal_with_args)。

### 2. 输入目录重建后没有恢复监听

在隔离环境的空目录内，启动时 `/proc/PID/fdinfo/*` 存在 `inotify wd`。移除并重建该目录，等待 32 秒，创建普通占位文件 `event0` 后再次检查，仍没有有效 watch。这个实验只验证目录监听生命周期，未模拟真实 evdev 事件。请勿在宿主机的 `/dev/input` 上执行目录替换。

[input.rs](../crates/vremote-daemon/src/input.rs#L33) 在启动时装好 watch，主动发送一次通知，随后管理器也立即扫描。事件读取只检查队列溢出和 `event*` 文件名，忽略了不带文件名的目录失效事件。管理器自身保留发送端，线程退出不会让接收端自然关闭，`watched` 也不会重置。30 秒兜底仍能发现设备，但无法重新注册监听。另一个边界是 worker 持续启动失败后立即触发下一轮扫描。

**建议** 使用 Tokio `AsyncFd` 接管已有非阻塞 inotify fd，直接等待就绪、退出或兜底定时器，去掉单独线程的 60 秒退出检查。失效、移走和读取失败时丢弃旧监听并退回 2 秒重试。重新建立后全量核对一次。正常事件合并同批变动，保留权限变化与编号复用处理。区分正常拔出和连续打开失败，对后者加退避。恢复机制通过测试前保留现有 30 秒兜底。

依据包括 [inotify 事件说明](https://man7.org/linux/man-pages/man7/inotify.7.html)、[Tokio AsyncFd 就绪与清除规则](https://docs.rs/tokio/1.54.2/tokio/io/unix/struct.AsyncFd.html) 和 [现有 worker 退出路径](../crates/vremote-daemon/src/input.rs#L226-L241)。

### 3. 录音链路的优先级

**先验证慢读端和会话结束。** [ATVV 写管道](../crates/vremote-daemon/src/atvv.rs#L722-L730) 在接收任务里同步 `write_all`。读端停滞、管道填满后，该任务会阻塞，连停止控制包也无法及时处理。`AUDIO_STOP` 会清空累积数据并关闭管道，但 [Toggle 停止](../crates/vremote-daemon/src/atvv.rs#L610-L622) 没有相同的收尾动作。建议统一停止路径并用有界的独立写任务，约定超时后关闭本次转写并报告错误，保持虚拟麦输出。测试应让模拟读端停止读取，检查控制包处理延迟、EOF、再次开麦和 PCM 顺序。依据见 [Linux pipe](https://man7.org/linux/man-pages/man7/pipe.7.html) 与 [Tokio 非阻塞管道](https://github.com/tokio-rs/tokio/blob/6eb667dfcfb290b906e40949bb2eccf27a6212fc/tokio/src/net/unix/pipe.rs#L564-L671)。

**批量读取环形缓冲。** 在本机用 release 优化编译临时 Rust 微基准，使用锁定的 `ringbuf 0.4.8`、16,000 样本环，每轮 100,000 次，每次先写入指定数量的样本，再写出 320 样本的 S16LE 块，缺口补零。两种实现交替运行六轮，取每块用时中位数，核对最终块内容。该测试含写入和格式转换，单线程运行，未经过 PipeWire 调度。

| 每次可读样本 | 原逐样本 `try_pop` | `pop_slice` 和批量补零 |
| ---: | ---: | ---: |
| 0 | 390 ns | 72 ns |
| 127 | 1,985 ns | 103 ns |
| 320 | 4,377 ns | 117 ns |

按满块每秒 50 次换算，差约 0.21 ms CPU 时间/秒，约占单核 0.021 个百分点。优先价值在实时回调的余量。保持回调内无分配、无锁、无日志。另测 [当前 320 样本上限](../crates/vremote-daemon/src/pipewire_mic.rs#L282-L307) 与下游请求的匹配情况。`buffer.requested()` 在 [pipewire 0.9.2](https://docs.rs/pipewire/0.9.2/src/pipewire/buffer.rs.html#40-43) 受 `v0_3_49` 特性控制，当前依赖图未启用。建议分开验证批量读取和帧数策略，并测试无读端积压、停止再开、切换设备时有无旧音频残留。

依据包括 [ringbuf 批处理建议](https://github.com/agerasev/ringbuf/blob/390fd9c92ec12c059a3267c3f0d618a6c3ae2c29/README.md)、[PipeWire 实时约束](https://docs.pipewire.org/page_streams.html) 和 [官方音源示例](https://github.com/PipeWire/pipewire/blob/master/src/examples/audio-src.c)。

**真机再试 BlueZ `AcquireNotify`。** [当前 RX 和 CTL](../crates/vremote-daemon/src/atvv.rs#L392-L410) 均走 `notify()`。可以仅对高频 RX 尝试 `notify_io()`，通过文件描述符收包。用至少 MTU 大小的复用缓冲和 `AsyncRead`，因为 `recv()` 自身仍创建 `Vec`。该功能有独占和重协商限制，失败时回退到原通知方式，断线后重新获取。验证首帧、尾帧、控制包与音频的先后顺序和休眠重连。另一个独立问题是 [启动时 BlueZ 不可用会直接返回](../crates/vremote-daemon/src/atvv.rs#L47-L67)，现有指数退避只覆盖 `device.events()` 建立失败。

依据包括 [BlueZ 接口](https://github.com/bluez/bluez/blob/master/doc/org.bluez.GattCharacteristic.rst)、[bluer 0.17.4 的 notify_io](https://github.com/bluez/bluer/blob/8072d9cc6d034f1bfc464dda338d19a14f9badaf/bluer/src/gatt/remote.rs#L410-L444) 和 [读取缓冲实现](https://github.com/bluez/bluer/blob/8072d9cc6d034f1bfc464dda338d19a14f9badaf/bluer/src/gatt/mod.rs#L143-L205)。

### 4. 暂缓收缩 Tokio 线程池和升级 GUI 框架

同一二进制仅在隔离进程内设置 `TOKIO_WORKER_THREADS`，按 4、2、2、4 的顺序运行，每次启动后采一次内存并运行三批 100 个短连接。排除与编译重叠的预跑。下表为每个配置两次启动的内存均值和六批累计 CPU 时间均值。

| Tokio worker 配置 | 进程线程总数 | PSS | 匿名 PSS | 每批 CPU 时间 |
| ---: | ---: | ---: | ---: | ---: |
| 4 | 12 | 6,982 KiB | 1,832 KiB | 27.10 ms |
| 2 | 10 | 6,884 KiB | 1,766 KiB | 27.40 ms |

本次未见 CPU 改善。PSS 受共享页影响，匿名部分只差 66 KiB。没有录音压力数据支持切换单线程。另可单独比较 zbus 的 `tokio` 后端，当前 `cargo tree -p vremote-daemon -e features -i zbus` 显示默认 `async-io`。验证时要同时检查 GUI、CLI 和工作区构建的特性合并。依据见 [Tokio 运行时配置](https://docs.rs/tokio/1.54.2/tokio/runtime/) 和 [zbus 5.13.2 执行器实现](https://github.com/z-galaxy/zbus/blob/3c2fae5077a52dc12fe098a403d27a56c414b93b/zbus/src/abstractions/executor.rs#L23-L65)。

GUI 只在配置时运行。当前 [布局任务](../crates/vremote-gui/src/main.rs#L537-L584) 为每个首次显示的型号创建独立线程，代次校验能阻止过期结果写回，无法取消已开始的计算。若频繁切换出现卡顿，先试有界并发和优先处理最新选择。上游 [缓存重构 #648](https://github.com/zed-industries/gpui/pull/648) 已合并，[局部呈现 #334](https://github.com/zed-industries/gpui/pull/334) 和 [异步 SVG #693](https://github.com/zed-industries/gpui/pull/693) 调研时仍开放。vremote 自行生成 `RenderImage`，上游针对 `img()` 矢量输入的优化不直接覆盖本项目的解析路径。

## 隔离原型验证（A/B/C，2026-12-18）

在 `/tmp/vr-abc.BLJxJS` 中从 `8a90c6d` 建立独立源码副本，用同一套 Bubblewrap 私有会话总线、私有 PipeWire、空 `/dev/input` 环境和 `install -s` 后的 release 二进制做对照。基线、`A`（D-Bus 精确订阅）、`B`（inotify AsyncFd）、`C`（zbus Tokio 后端）以及组合 `AB`、`ABC` 全部通过功能 smoke；正式工作区未修改。

### 四轮交替测量的中位数

测试顺序为正序、逆序、正序、逆序；每轮每个变体测一次。每批 churn 为 100 个无关 `dbus-send` 短连接，另加 300 ms 排空；CPU 时间来自 `/proc/PID/task/TID/schedstat` 求和。

| 变体 | 线程数 | 匿名 PSS（KiB） | 100 个无关连接 CPU（ms） | 调度次数 | `GetStatus` 中位延迟（µs） |
| --- | ---: | ---: | ---: | ---: | ---: |
| 基线 | 12 | 1668 | 28.23 | 671 | 224 |
| A | 12 | 1582 | 0.04 | 1 | 231 |
| B | 11 | 1634 | 26.64 | 646 | 265 |
| C | 10 | 1526 | 18.24 | 203 | 237 |
| AB | 11 | 1630 | 0.04 | 1 | 258 |
| ABC | 9 | 1470 | 0.00 | 0 | 221 |

所有变体空闲窗口均为 0–1 次调度（约 0–0.04 ms CPU / 0.45 s）；没有观察到空闲回归。总 PSS/RSS 受文件页共享影响波动较大，本表不比较总 PSS。`GetStatus` 延迟差异在噪声范围内，没有观察到明显退化；需要更多样本才能判断延迟改善。

### 功能验证

- **A / AB / ABC**：两个测试客户端重复调用 `SetAudioLevelListener` 成功；强杀第一个后，daemon 连接上只剩另一个 GUI 的 `arg0` 精确匹配规则；第二个退出后，规则被移除。A 原型使用 `connection.executor().spawn`，因此在 zbus 默认 `async-io` 和 Tokio 后端下都能运行；旧 GUI 不调用新方法，仍兼容；新 GUI 对旧 daemon 忽略未知方法。
- **B / AB / ABC**：每个变体从 12 线程降为 11（组合 C 为 9）；创建、`chmod`、重命名、删除后重建文件都触发通知。目录整体删除并重建后，watcher 在测试中约 1.7 s 恢复监听（等待期间目录不存在，命中 2 s 兜底重试间隔），基线在 3 s 检查窗口内没有恢复（此前 32 s 复测也仍无 watch）。
- **C / ABC**：`cargo check --workspace --release --offline --locked` 在隔离副本中通过；仍建议合入前运行完整测试和 GUI 实机 smoke。原型用根 `Cargo.toml` 的 `zbus = { default-features = false, features = ["tokio"] }`，会影响 workspace 所有使用 zbus 的 crate，不能只凭 daemon 编译通过就上线。
- **B 的工程注意点**：Tokio 1.54 的 `AsyncFd::register` 在本项目 workspace 的 `unsafe_code = "deny"` 下不能用；原型暂时用 `#[allow(deprecated)] AsyncFd::new`。合入时需要决定接受带注释的 `allow(deprecated)`，或引入安全封装/替代方案。

### 原型结论

- **A 已验证值得做**：因果对照明确，把无关客户端连接处理开销从约 28 ms/100 连接降到约 0.04 ms，并且正确清理匹配规则。建议优先合入。
- **B 已验证解决可靠性问题**：移除 1 个线程并恢复目录重建后的 inotify 监听；性能本身与基线相同（不处理 D-Bus churn 时）。建议合入前优化监听失效后的重试节奏并处理 Tokio API 约束。
- **C 有明显运行时收益**：少 2 个线程、匿名 PSS 少约 140 KiB，且把无关连接的 CPU/调度降低约三分之一；与 A 组合后可做到 9 线程、匿名 PSS 1470 KiB、churn 调度 0。需要完整 workspace 回归后再决定是否接受全局 zbus feature 变更。
- 未验证：真实 BlueZ/evdev 设备、真实音频录音、实际硬件功耗/唤醒次数；隔离环境中虚拟麦为 Paused，且没有 GUI/BLE/音频压力。

完整复现脚本与原始日志在 `/tmp/vr-abc.BLJxJS`（含 `logs/bench1..4`、`logs/smoke-*`、`logs/workspace-check`、`logs/rebuild3`）；原型副本未合入正式仓库。

## 正式工作区落地状态（2026-12-18）

- **A 已合入**：`dbus_server.rs` 按发送者校验并设置每个 GUI 独立的 `NameOwnerChanged(arg0=unique_name)` 匹配；`state.rs` 的注册去重；`vremote-dbus` 契约补充。`mise run ci`、`mise run check:changed` 通过；当前源码 release daemon 在隔离环境 smoke 的结果与原型一致（无关 churn 约 0.02–0.06 ms / 1–2 slices，强杀后规则自动清理）。
- **B 已合入，无 fallback 轮询**：新增 `async_fd.rs`，在该极小模块内使用 `#[allow(unsafe_code)]` + `// SAFETY:` 注释封装 Tokio 1.54 推荐的 `AsyncFd::register_with_interest(OwnedFd, Interest::READABLE)`；`input.rs` 删除专用 watcher 线程与 30s/2s 周期 fallback 扫描，改为事件驱动的 watcher 失效重装（目录缺失时仅对 watcher 初始化做 200ms→5s 退避重试）+ worker 退出唤醒扫描；目录删除重建恢复测试约 0.45s（`restored 9`），线程 12→11；新增 `inotify_reports_watch_invalidation` 单测。`mise run ci`、`mise run check:changed` 通过（33 个测试）。
- **C 已完成完整副本验证并已应用到正式工作区**：在包含 A 的副本中改为 zbus Tokio 后端后，`cargo test --workspace --offline --locked`（32 tests）、`cargo clippy --workspace --all-targets --offline --locked -- -D warnings`、release GUI/CLI/daemon 构建全部通过；Xvfb + 模拟 daemon 的 11 个 GUI 状态截图与上一轮逐像素一致（预热后差异 0）；CLI `daemon status` / `device list` 在模拟 daemon 下正常；此前隔离 daemon 基准（线程 12→10，匿名 PSS 1668→1526 KiB，无关 churn 28.23→18.24 ms）。正式工作区应用 C（根 `Cargo.toml` 的 zbus feature + `Cargo.lock`）后，`mise run ci` 与 `mise run check:changed` 再次通过（33 个测试）；A+B+C 尚未提交。
