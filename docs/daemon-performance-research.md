# vremote-daemon 常驻运行时性能调研（2026-12-18）

范围：常驻 daemon（不把 GUI 作为优化重点）；目标包括空闲功耗/唤醒次数、录音热路径、D-Bus/日志稳态开销、内存与线程数。调研方式：代码审计 + 已安装 `/usr/bin/vremote-daemon` 的 `/proc` 采样 + Exa deep search + `gh` 上游资料。

## 当前基线（已安装旧版）

只读观测（未修改/重启服务）：

- PID 15260，运行约 4 小时，RSS 10.7 MB，**PSS 6.23 MiB**（Anon 1.58 MiB + File 4.64 MiB），**11 个线程**，34 个 fd。
- 平均 CPU `ps` 0.1%（单核）；历史线程 CPU 主要集中在一个 tokio worker（累计 1332 ticks），另两个 tokio worker 217/184 ticks；4 个 tokio worker + blocking/async-io/zbus 等线程合计约 17 CPU 秒 / 4 小时 ≈ 0.12% 单核。
- `pw-virtual-mic`、`module-rt`、`data-loop.0`、`zbus::Connection` 线程 累计几乎为 0；后者说明 PipeWire 常驻虚拟麦和 D-Bus 线程本身空闲成本很低。
- 10 秒窗口内线程仅增加 2 ticks，合计上下文切换约 7.7 次/秒。旧版代码每 2 秒扫描 `/dev/input`（本机有 23 个 event 节点）；`eb3279e` 已改为 inotify，但**新引入的 watcher 线程 poll timeout 为 1 秒**，会带来 1 次/秒的常驻唤醒（此前已发现并修复为 60 秒，见下）。
- 注意：当前源码构建的 daemon 还没有替换系统里的旧二进制；不要直接启动第二份 daemon 去争抢真实 BlueZ/evdev/PipeWire 设备，硬件行为验证需要隔离会话或后续单独安排。

## 优先发现（按收益/风险排序）

### P0：立刻减少稳态唤醒与写日志

1. **inotify watcher 的 1 秒超时（已修，未提交）**
   - 位置：`crates/vremote-daemon/src/input.rs` 的 `watch_evdev_dir`。
   - 原实现用 `tv_sec: 1` 的 `poll` 只为检查 `wake_tx.is_closed()`：每秒唤醒 1 次（86,400 次/天），比原来每 2 秒扫描一次还会增加唤醒次数。虽然 CPU 比打开 23 个节点/ioctl 低，但常驻功耗不只看 CPU。
   - 已改为 60 秒超时（最多 1 次/分钟；daemon 退出由进程结束回收线程），并补注释。若需要更快释放线程，可改用 eventfd/self-pipe 在发送端 drop 时唤醒 `poll`，而不是缩短超时。
   - `RESCAN_AFTER_NOTIFY` 目前 30 秒（2 次/分钟），inotify 已覆盖新增/删除/权限变化；可评估拉长到 5 分钟，但应保留权限变化兜底。

2. **录音期间每 15 帧一条 `info!` 日志（约 4 条/秒）**
   - 位置：`crates/vremote-daemon/src/atvv.rs` 的 `decode_and_push_frame`（`log_frame = frame_count == 1 || frame_count.is_multiple_of(15)`）。
   - 每条还附带 `format!("{level_db:.1}")` 分配；systemd 下默认输出到 journald，持续说话时会产生每秒 4 次格式化/系统调用/日志写入，并唤醒 journald/磁盘，属于录音稳态的固定开销和电量消耗。
   - 建议：首帧保留一次 `info!`，常规帧改为 `debug!` 或每 60 帧（约 1 Hz）/每 5 秒一条，停止录音时已有 `AUDIO_STOP` 汇总；错误路径保持 `warn!`。
   - 同时可去掉 `rms_db = format!(...)` 的临时 `String` 分配（tracing 字段支持 `rms_db = level_db` 或 `format_args!`，注意可读性）。

3. **无 GUI 时仍在发 15 Hz `AudioLevel` D-Bus 信号**
   - 位置：`crates/vremote-daemon/src/atvv.rs` 调用 `daemon_state.emit_audio_level`；`dbus_server.rs::pump_dbus_signals` 常驻订阅 `broadcast` 并逐个 `await` 发信号。
   - GUI 只在配置时打开，而正常每次语音捕获（数秒到数分钟）都会产生 15 次/秒的：`broadcast` 克隆/发送、tokio 唤醒、zbus 序列化、session bus socket 写入，并唤醒 dbus-daemon（有 GUI 时还触发 GUI 重绘）。当前没有任何“是否有监听者”的判断。
   - 建议 A（推荐）：给 `org.vremote.Daemon` 增加显式电平订阅开关（例如 `SetAudioLevelEnabled(bool)`，GUI 启动时开启、退出时可关闭；或 GUI 在总线上声明一个 well-known name，daemon 监听 `NameOwnerChanged`）。无 GUI 时完全不发音频 D-Bus 信号，保留 `active=false` 停止事件或只在启用时发。
   - 建议 B（小改动）：保持协议但把电平信号降到 10 Hz；同时评估 GUI 未连接时 CLI/第三方是否需要该信号（当前仓库里只有 GUI 使用 `receive_audio_level`）。
   - 注意向后兼容：新增方法不影响旧客户端的请求路径。

4. **BlueZ device watcher 的 2 秒错误回退循环**
   - 位置：`crates/vremote-daemon/src/atvv.rs::wait_for_reconnect`：`device.events().await` 失败时用 2 秒 sleep 重试；`watch_device_lifecycle` 外层会回到 `is_connected` / `is_services_resolved` 两个 D-Bus 查询。
   - 在 BlueZ 异常/适配器不可用时，每个已跟踪设备每 2 秒发起一轮 D-Bus 调用，长期会变成持续唤醒和 CPU。建议指数退避（2s→4s→…→60s，事件恢复后重置），并在设备已从适配器移除时结束 watcher（同时清理 `tracked` 集合，当前 adapter 事件会清，但 watcher 自身需退出）。
   - `run_evdev_device` 空闲时 `sleep_dur = 3600s` 的 tokio timer 只在设备事件时重置，成本很低；无需改。
   - 设备事件流 `device.events()` 每个 BlueZ 设备都订阅全部 `Device1` 属性变化；设备多时每个 RSSI/属性变化都会唤醒所有 watcher 做过滤。建议后续按 `Connected/ServicesResolved` 等关键属性尽量在上游流侧过滤，或只为候选设备建立完整 watcher（收益依蓝牙环境而定，需先采样）。

### P1：录音链路与运行时结构实测后再改

5. **Tokio 线程模型：4 个 worker 可能过多**
   - 现状：`main.rs` 使用默认 `#[tokio::main]`（等价 `flavor = "multi_thread"`）。Tokio 官方文档：multi-thread 默认每个 CPU 一个 worker 线程；低负载、纯 I/O 的服务可考虑 `current_thread`，也可用 `worker_threads` 显式设 1/2。本机 4 核 → 4 个 `tokio-rt-worker`，但 daemon 只有 BlueZ 事件、D-Bus、少量定时器和音频帧任务。
   - 建议原型：
     - A：`#[tokio::main(flavor = "current_thread")]`
     - B：`#[tokio::main(flavor = "multi_thread", worker_threads = 2)]`
   - 观测：PSS（当前 File 4.64 MiB 可因线程栈下降；Anon 1.58 MiB）、线程数（11→?）、上下文切换/唤醒、BlueZ 连接/断连恢复延迟、D-Bus 请求延迟、真实录音是否丢帧。
   - 风险：async 路径里有同步阻塞调用，单线程运行时会被它们卡住：`state.rs` 的 `std::fs::read_to_string/write/create_dir_all`、`input.rs::scan_evdev_nodes` 的 `std::fs::read_dir`/`Device::open`/ioctl、`atvv.rs` 的同步 `PipeWriter::write_all`、`tracing-subscriber` 同步 stdout 写。若用 current_thread，给配置/扫描加 `spawn_blocking` 或改成异步 IO，且验证启动/热插拔期间 D-Bus/BLE 无延迟尖峰。若只把 worker_threads 降为 2，阻塞风险显著降低。

6. **PipeWire RT 进程回调：批量取数 + 正确使用 requested**
   - `pipewire_mic.rs::fill_audio_buffer` 目前在 RT 回调里 `frames = max_frames.min(320)` 后逐样本 `consumer.try_pop().unwrap_or(0)`，每秒 16,000 次原子/分支操作。单核占用很小（pw-virtual-mic 累计 1 tick / 4h），但属于 RT 热路径，且硬编码 320 帧可能忽略 `pw_buffer.requested`；官方 `audio-src.c` 用 `requested`（有值时）和缓冲区 `maxsize` 取最小值。
   - 建议：在回调内用栈上 `[i16; 320]`（或按实际最大 quantum 定长）调用 ringbuf 的 `pop_slice` 批量取样本，未取满部分补零，再转成小端字节写入 SPA buffer；仍保持零分配、无锁、无日志、无阻塞。参考官方 [PipeWire Streams 文档](https://docs.pipewire.org/page_streams.html) 的 RT 约束与 [audio-src.c](https://github.com/PipeWire/pipewire/blob/master/src/examples/audio-src.c)。
   - `VirtualMicWriter::push_samples` 每帧做 arbiter 锁 + ring producer 锁 + 推入；60 帧/秒下开销极小，可顺带把 owner 校验与生产合并或缓存所有权，优先级低。
   - `vinput_sync` 开启时，`atvv.rs` 在 tokio 任务里对 `std::io::pipe` 做同步 `write_all`；若 vinput 消费端变慢可能阻塞 tokio worker（尤其 current_thread 方案），应改到 `spawn_blocking`/非阻塞写并定义背压策略（丢帧/关闭 pipe），用真实 vinput 录音测试。

7. **常驻 PipeWire 节点保持策略**
   - 需求明确要求虚拟麦常驻（不丢下游麦克风），当前 `node.pause-on-idle=false` + `suspend-on-idle=false` 是正确取舍。实测 PipeWire 线程空闲几乎零 CPU，不建议为了省电恢复 suspend；如需进一步降低空闲功耗，应优先处理上面的 1 秒 poll、录音日志和 D-Bus 信号，而不是动 PipeWire 节点生命周期。

### P2：规模/启动/二进制与长期维护

8. **BlueZ 连接时的重复查询缓存**
   - `match_ble_device` 每次重连会多次调用 BlueZ 属性：`uuids`、`modalias`、`name`、`battery_percentage`，并通过 GATT 读 DIS `0x2a24` model number，随后克隆匹配 profile。连接频率低，不影响空闲功耗，但会增加每次重连延迟/D-Bus 流量；可按 `(adapter, address, modalias/uuids)` 缓存指纹/profile，型号读取失败时缓存失败结果避免反复 GATT 读。
9. **启动与二进制**：daemon strip 后约 7.6 MiB，无重复 zbus（树里只有 zbus 5.13.2；GPUI 侧的 zbus 6 不影响 daemon）。内存 PSS 6.2 MiB 已很低；优化重心不是继续瘦身。若做 profile 实验，优先用 `spawn_blocking` 替代同步 fs 后测 current_thread，而不是 ThinLTO（全 workspace ThinLTO 只省 0.54 MiB，见 GUI 报告）。
10. **观测体系**：
    - 空闲与录音时用 `samply record -p <pid>` / `cargo flamegraph` 采样真实 daemon；用 `/proc/<pid>/task/*/stat`、`/proc/<pid>/task/*/status` 的 `voluntary_ctxt_switches`、`schedstat` 量化唤醒/CPU；`strace -c -f -p <pid>`（若安装）看 syscall；`journalctl --user -u vremote-daemon` 统计日志行速率。
    - 建立隔离的可重复 daemon benchmark：重放 `atvv.rs` 的 `handle_rx_packet` 帧序列（可用现有 `replay.rs`/rustc 思路或 unit bench），分别打开/关闭 vinput_sync、8k/16k 采样、不同 gains；与真实硬件验证分开，避免为测试占用真实设备。
    - 建议把上述 `docs/performance-research.md` 的 GUI 结论作为次要附录；本轮重点跟踪 daemon 的唤醒/日志/D-Bus 稳态指标。

## 本轮已落地（未提交）

1. ✅ `crates/vremote-daemon/src/input.rs`：inotify watcher 轮询超时 1s → 60s（消除 86,400 次/天空闲唤醒；后续可进一步用 self-pipe/eventfd 替代超时）。
2. ✅ `crates/vremote-daemon/src/atvv.rs`：录音期日志从每 15 帧（约 4 条/秒）`info!` 降为首帧一条 `info!` + 停止时现有汇总，去掉周期日志的 `format!` 临时字符串。
3. ✅ `crates/vremote-dbus` + daemon + GUI：新增 `SetAudioLevelListener(unique_name)`；daemon 通过 `NameOwnerChanged` 在 GUI 断连/崩溃时自动移除监听者，**默认不发送 `AudioLevel` D-Bus 信号**；GUI 连接后注册自己的 unique name。旧 daemon 仍会继续广播，旧 GUI 与新 daemon 组合不会收到电平信号（新 GUI 协议调用失败时静默忽略，不影响连接）。
4. ✅ `crates/vremote-daemon/src/atvv.rs`：`wait_for_reconnect` 在 `device.events()` 失败时改为 2s→4s→…→60s 指数退避，事件流恢复后重置；新增单元测试。
5. ⏳ 原型：Tokio `current_thread` / `worker_threads = 2` 对比（含同步 fs/pipe 的 `spawn_blocking` 处理），真实录音下用 `samply` 验证 CPU/PSS/延迟。
6. ⏳ 后续：PipeWire RT 回调批量 `pop_slice`/`buffer.requested()`，BlueZ 指纹缓存，D-Bus 电平 10 Hz 评估。

本轮新增测试：daemon `state::tests::audio_level_events_require_a_connected_listener`、`atvv::tests::reconnect_delay_doubles_and_caps`，连同既有 inotify 测试需通过 `cargo test -p vremote-daemon`。

## 参考来源

- Tokio 官方运行时文档：<https://docs.rs/tokio/latest/tokio/runtime/>、`#[tokio::main]` 的 `flavor` / `worker_threads` 默认说明：<https://docs.rs/tokio/latest/tokio/attr.main.html>
- PipeWire Streams（process 回调在 RT 线程、不得阻塞/文件操作、dequeue/queue 在回调内）：<https://docs.pipewire.org/page_streams.html>
- PipeWire 官方 `audio-src.c`（`requested` 帧数处理与 RT process 模式）：<https://github.com/PipeWire/pipewire/blob/master/src/examples/audio-src.c>
- ringbuf `Consumer::pop_slice`：本地 `ringbuf-0.4.8/src/traits/consumer.rs`（批量出队，无逐样本原子操作）
- PipeWire `pw_buffer.requested`：本地 `pipewire-0.9.2/src/buffer.rs:41`
- 本仓库代码：`crates/vremote-daemon/src/{main,input,atvv,pipewire_mic,state,dbus_server}.rs`；`crates/vremote-gui/src/dbus_bridge.rs`（GUI 是唯一消费 `receive_audio_level` 的客户端）
- 系统观测：只读 `/usr/bin/vremote-daemon` PID 15260 的 `/proc` 线程/`smaps_rollup`/`schedstat` 采样
- GUI 侧上游调研见同目录 [`performance-research.md`](./performance-research.md)
