# vremote 性能优化调研（2026-12-18）

调研基线：仓库 `main` @ `eb3279e`；当前依赖 `gpui 0.3.0`（crates.io 最新版，对应上游提交 `531fd5df`，2026-12-09 发布）；截至 2026-12-18，`zed-industries/gpui` 的 `main` 已比 `0.3.0` 领先约 271 个提交。

调研方式：Exa deep search + `gh`（GitHub issues / PRs / 源码）。以下每条结论都给出来源；上游 benchmark 是 GPUI 自己的微基准，不等同于 vremote 的收益。

## 已落地（GUI 第二轮，未提交）

- `main.rs` / `svg_remote.rs`：`RemoteLayout` 只保存 SVG 源；首次显示型号时用独立线程执行 `parse_and_render_svg`，完成后通过 oneshot 回到 GPUI 主线程更新缓存并请求重绘，不再阻塞主线程约 20–25 ms（模型切换/首屏）。`RegistrySynced` 会递增 generation 并清空缓存，避免旧任务覆盖新配置。
- `svg_remote.rs`：每个按键的选中/按下高亮矢量图改为 `OnceLock` 懒生成（首次选中/按下才渲染并缓存），不再在型号首次加载时预生成所有按键的两套图；命中蒙版和基础底图仍预生成。
- `main.rs`：`WindowOptions` 显式设置 `inactive_frame_interval = 100ms`、`low_power_frame_interval = 200ms`（默认 30fps），减少失焦/低电量时重绘。
- 暂缓：`AudioMeter` 拆分为独立 cached Entity。本地 `gpui 0.3.0` 的 cached 视图在父视图脏时受 `window.refreshing` 限制，且需要固定尺寸缓存样式，收益要等包含 #648 FrameRecord 的下一版 GPUI 才能完整发挥；不为了微小收益冒险改像素布局。
- 验证：release GUI 与上一轮截图逐像素对比（11 个交互状态差异为 0；音频回放 stop 状态与初始状态差异为 0；active 截图仅有实时 dB/宽度差异）。

## 已确认的本地基线

- 第一轮（`eb3279e` 内）：GUI 事件驱动后，离线空闲 CPU 4.41% → 0.83%，在线空闲 3.08% → 0.58%（Xvfb/llvmpipe，单核口径）。
- 第二轮（同提交）：30 Hz 音量 + 10 Hz 按键回放场景 CPU ≈50.9% → 47.5%（约 -7%）；音量上报降到约 15 Hz；daemon 音频帧复用缓冲、去掉逐帧 `Vec` 分配；`/dev/input` 从每 2 秒扫描改为 inotify + 30 秒兜底。
- ThinLTO 实测：全量构建约 26 分钟，三二进制合计 48.44 MiB → 47.90 MiB（-0.54 MiB），未采用。
- 当前 GUI 仍是每次音量变化驱动整窗重绘；窗口大小 840×580。Xvfb 使用软件渲染，绝对 CPU 不能直接外推到用户桌面（Wayland/river）。

## 上游 GPUI 的关键发现

### 1. 0.3.0 之后有大规模重绘缓存重构（最值得跟踪）

| PR | 状态 | 内容 | 对本项目的意义 |
| --- | --- | --- | --- |
| [#648](https://github.com/zed-industries/gpui/pull/648) | 已合并 2026-12-18 | 用每子树 `FrameRecord` 替换旧的范围式 cached 实体架构，支持脏父节点复用干净子节点 | 上游微基准：dense cached tree leaf bounds 55.74M→8.88M instructions（**-84%**），hover 27.14M→12.27M（-55%），mixed -34%；见正文表格 |
| [#310](https://github.com/zed-industries/gpui/pull/310) | 已合并 2026-12-11 | `Scene::replay` 不再克隆整个 `Primitive`，无嵌套 layer 不再重建 | 缓存视图重放变快；[release note](https://github.com/zed-industries/gpui/blob/main/release_notes/changed/faster-cached-view-replay.md) |
| [#559](https://github.com/zed-industries/gpui/pull/559) / [#609](https://github.com/zed-industries/gpui/pull/609) | 已合并 2026-12-15 | 修复 cached view 只重放完整录制、并把录制/重放移入 `Window` | 旧版 cached view 有正确性缺陷 |
| [#714](https://github.com/zed-industries/gpui/pull/714) | 已合并 2026-12-17 | X11 窗口最小化但 WM 保持 mapped 时用 `_NET_WM_STATE_HIDDEN` 暂停刷新循环 | 测试中最小化窗口 frame callback 30→0；本地 0.3.0 缺此修复 |
| [#741](https://github.com/zed-industries/gpui/pull/741) | 已合并 2026-12-17 | sprite atlas 所有权移到渲染线程，`Rc`/`RefCell`/`Cell` 替代互斥锁 | 降低渲染路径锁竞争 |
| [#521](https://github.com/zed-industries/gpui/pull/521) | 已合并 2026-12-14 | `resvg`/`usvg` 升级到 0.51，`skrifa` 到 0.50 | 我们为和 GPUI 共享 resvg 固定在 0.49；升级 GPUI 时需同步升级 |
| [#334](https://github.com/zed-industries/gpui/pull/334) | **开放** | Linux 上按场景差异只重绘/提交损坏区域（依赖 wgpu 31 的 `present_with_damage`） | 对应 issue [#15166](https://github.com/zed-industries/zed/issues/15166)：当前每次呈现都报告整窗损坏，合成器整窗重绘。尚未合入 |
| [#693](https://github.com/zed-industries/gpui/pull/693) | **开放** | `img()` 矢量 SVG 在后台执行器分批光栅化，不再在 paint 路径阻塞首帧 | 方向与我们的按需 SVG 渲染一致，可先在本项目实现同类方案 |
| [#426](https://github.com/zed-industries/gpui/pull/426) | **开放** | 可复用静态/共享 SVG 数据 | 可用于多型号重复布局 |

**0.3.0 本地源码证据**：`gpui-0.3.0/src/view.rs:550` 在 `window.refreshing` 为真时跳过 cached 子视图复用 (`&& !window.refreshing`)，`:562` 在父视图重渲染时把 `refreshing=true`。也就是说：**0.3.0 中一个脏的父 cached 视图会迫使嵌套的干净 cached 子视图重新渲染**；#648 正是为解决这个问题（PR 描述 + release note：“允许脏 cached parent 复用干净 nested cached children”）。

> 结论：升级到下一个包含 #648 的 GPUI 版本，是把当前“音量变化 → 整窗重渲染”成本降下来的最高杠杆项之一；但 `0.3.0` 是当前 crates.io 最新发布版，需等下一版（或实验分支锁定 main 提交并承担迁移风险）。

### 2. cached/retained 视图的正确用法

- GPUI 性能文档（社区文档 [gpui-ce performance guide](https://docs.rs/gpui-ce/latest/gpui/_documentation/guides/performance/index.html)、[retained rendering](https://docs.rs/gpui-ce/latest/gpui/_documentation/concepts/retained_rendering/index.html)）指出：**每帧都被 `notify` 的视图无法从缓存获益**；只有真正高频变化的部分应被单独设为 Entity，静态子树不接收通知即可被保留。`render` 内不要做文件读取/光栅化等重活。
- issue [#94](https://github.com/zed-industries/gpui/issues/94)（仍开放）：存在动画元素时 GPUI 会触发整应用布局重算/重绘，Zed 侧 30–40% CPU，评论中的 workaround 是关闭动画（`reduce_motion`）。vremote 的音量表就是当前唯一的动画元素。
- issue [#225](https://github.com/zed-industries/gpui/issues/225)：cached view 的缓存 key 包含 bounds origin；在可滚动容器里移动会每帧 miss，滚动开销接近全量重排（涉及滚动列表；vremote 设备库列表若以后虚拟化/缓存在先留意）。

### 3. 当前 GPUI 在 Linux 上的已知风险/限制

- issue [#130](https://github.com/zed-industries/gpui/issues/130)（开放）：GNOME Wayland 锁屏/解锁后主线程在 Wayland socket EAGAIN 上 100% CPU 空转、窗口无响应。
- issue [#619](https://github.com/zed-industries/gpui/issues/619)（开放）：无 3D 加速的 KVM/QXL 虚拟机上 GPUI CPU 远高于其他应用。
- issue [#138](https://github.com/zed-industries/gpui/issues/138)（开放）：`WgpuContext::instance()` 初始化时加载所有已安装 Mesa ICD，会映射 lavapipe/LLVM、Dozen 等未使用软件栈，增加启动内存/开销。
- 好消息：Wayland 的 demand-driven 渲染循环 PR [#60690](https://github.com/zed-industries/zed/pull/60690)（2026-08-21 合入）已在 0.3.0 中；X11 隐藏窗口的刷新暂停也在本地 0.3.0 的 `gpui_platform_linux/src/linux/x11/client.rs` 可见（`update_refresh_loop` 在 `Hidden` 时移除定时器）。

### 4. Frame pacing / WindowOptions（0.3.0 可直接用）

本地 `gpui-0.3.0/src/platform.rs`：`WindowOptions` 已提供三个显式帧间隔：

- `inactive_frame_interval`：默认 `Some(33.333ms)`（约 30fps）
- `low_power_frame_interval`：默认 `Some(33.333ms)`
- `thermal_frame_interval`：默认 `Some(16.667ms)`
- 最长有效间隔生效；`None` 表示禁用。`gpui::Window::draw` 中的 `minimum_frame_interval` 会据此限制非活跃/低电量/热压下的重绘速度。

vremote 只有音频表在动，未聚焦时可考虑显式设为 100ms（10fps）左右；但聚焦时不受 inactive 限制，主要节省后台/失焦时的重绘。

## 构建与二进制体积

- Cargo 官方 profile 参考（[Cargo Book: Profiles](https://doc.rust-lang.org/cargo/reference/profiles.html)）：release 默认 `opt-level=3`、`strip="none"`、`lto=false`、`panic="unwind"`、`codegen-units=16`；可调 `lto="thin"/"fat"`、`strip`、`opt-level="s"/"z"`、`codegen-units=1`、`panic="abort"`。注意 `panic="abort"` 会改变异常行为，`opt-level` 越界不一定单调更优。
- Rust Performance Book（[Build Configuration](https://nnethercote.github.io/perf-book/build-configuration.html)）：所有构建配置都要用基准验证；PGO/BOLT 属于更进一步的选项，先做 profile 再决定。
- **本项目 ThinLTO 实测不划算**：约 26 分钟换 0.54 MiB；其他 profile 组合（`opt-level="s"`/per-package override）可做小矩阵实验，但预期收益主要在体积而非 UI 帧耗时。
- **GUI 体积里的上游依赖冗余（实测符号）**：`gpui 0.3.0` 与 `gpui_renderer_wgpu 0.3.0` 的 `Cargo.toml` 对 `image` 启用了 `default-features = true` + bmp/dds/exr/ff/gif/hdr/ico/jpeg/png/pnm/qoi/rayon/tga/tiff/webp；而 vremote 只用到 RGBA 帧/`RenderImage`，不做图片格式解码。当前未 strip 的 `target/release/vremote-gui` 里符号体积约：`zune_jpeg` 0.71 MiB、`exr` 0.26 MiB、`image_webp` 0.25 MiB、`image` 0.19 MiB、`tiff` 0.07 MiB、`weezl` 0.03 MiB 等，合计约 1.5–1.7 MiB（strip 后代码仍在）。方向：给上游提 PR/issue 将 `image` 编解码 feature 变成可选，或在本地 `[patch.crates-io]` 裁剪 `gpui`/`gpui_renderer_wgpu` 的 `image` features 并验证编译/测试；这比 ThinLTO 性价比高。

## 性能定位工具（来自上游与外部工具）

- GPUI 上游 benchmark 规范（仓库 [`.agents/skills/gpui-bench/SKILL.md`](https://github.com/zed-industries/gpui/blob/main/.agents/skills/gpui-bench/SKILL.md)）：
  - 用 `gpui_platform` 的 `bench-support` feature、`#[gpui::bench]`、`generated::BenchAppContext`、无头渲染器；测量 `foreground-instructions`/wall time，同一 commit 对比，先跑 smoke/quick 模式，**不要并行运行测量**。
  - 避免在 benchmark graph 里启用 `test-support`；用 `cargo tree -e features -i gpui` 检查 feature 泄漏。
- `samply`（<https://github.com/mstange/samply>）：Linux/macOS/Windows 的采样 profiler，可用 `samply record -- target/release/vremote-gui` 看真实桌面上的热点；`cargo flamegraph`（<https://github.com/flamegraph-rs/flamegraph>）生成火焰图。
- `cargo bloat`（<https://github.com/RazrFalcon/cargo-bloat>）：查看二进制符号体积（用于验证上面的 `image` feature 裁剪收益）。
- Wayland 协议级检查：`WAYLAND_DEBUG=1 target/release/vremote-gui 2>&1 | grep -E 'frame|damage|commit'`（见 issue #15166 的排查方法），可验证是否每帧提交整窗、隐藏时是否仍有 frame callback。
- 真实环境对比：当前 Xvfb 用 llvmpipe 软件渲染；用户实际是 Wayland（river）/wayland-1，且本机 `/usr/bin/vremote-gui` 还是旧构建。后续数值应优先在真实 Wayland 会话记录，再保留 Xvfb 作为可重复回归基线。

## 建议的下一批实验（按优先级）

1. **升级 GPUI 到含 #648（FrameRecord retained mode）的版本，并拆分音频表视图**（最高杠杆，需等新版/或实验 pin commit）：
   - 把 `AudioMeter` 拆成独立 `Entity` + 单独更新，静态区域（顶栏、遥控器 canvas、配置面板、服务栏）不再随音量事件重建。
   - 先做一个最小原型：同一份回放脚本下测 CPU、渲染次数和输入延迟；同时检查 #648 与本地代码兼容性（`resvg 0.49→0.51`）。
   - 预期依据：上游 cached tree 微基准 -55% ~ -84%，但我们的 840×580 窗口需实测验证，不能直接引用为收益承诺。
2. **把 SVG/高亮图光栅化移出主线程 + 按键级懒生成**（0.3.0 即可做）：
   - 当前 `RemoteLayout::rendered()` 在主线程同步做整型号 SVG 解析 + 每个按键选中/按下两套高亮图生成；实测首次显示约 20–25 ms，32 型号冷切换约 0.9 s（磁盘缓存/批量模型模拟）。
   - 参考上游开放 PR #693 的异步分批思路：先缓存 SVG 几何/命中蒙版，按键高亮图首次选中/按下时生成；重光栅化放后台线程/GPUI background executor，完成后切回主线程发图（避免在 `render` 中做 I/O/解析）。
3. **帧率与可见性策略**：
   - 评估把音频表刷新从 15 Hz 再降到 10 Hz（或按失焦/低功耗状态通过 `WindowOptions` 设为 100–200ms）对视觉与 CPU 的影响；
   - 等上游 #714（已合并、待新版）修复 X11 最小化仍刷新问题；实测 Wayland 锁屏/解锁（#130）和隐藏窗口行为。当前 `/usr/bin/vremote-gui` 旧构建的 dialog hint 已不在源码，可见 `eb3279e` 源码构建才是基准。
4. **损坏区域重绘（#334）**：等其合并并随 GPUI 发布后，Linux 下音频表局部更新可避免整窗合成器重绘；当前阶段只能用减少帧数/减少重绘触达来缓解。
5. **体积优化**：给 GPUI 上游提 issue/PR 将 `image` 编解码 features 设为按需启用；若短期需要，可用本地 patch fork 验证可裁剪 ~1.5 MiB；ThinLTO 不再投入。
6. **daemon 只在真实录音负载下继续优化**：当前 daemon 空闲 CPU 已很低（旧安装版约 0.07%，单核口径）；先用 `samply`/`heaptrack` 在真实 ATVV 录音会话定位热点，再决定是否优化 PipeWire/zbus/解码；不要凭猜测扩大改动。

## 参考链接

- GPUI 仓库：<https://github.com/zed-industries/gpui>
- PR #648 FrameRecord：<https://github.com/zed-industries/gpui/pull/648>
- PR #310 Scene::replay：<https://github.com/zed-industries/gpui/pull/310>
- PR #714 X11 minimized：<https://github.com/zed-industries/gpui/pull/714>
- PR #521 resvg/usvg：<https://github.com/zed-industries/gpui/pull/521>
- PR #334 damage regions：<https://github.com/zed-industries/gpui/pull/334>
- PR #693 async SVG：<https://github.com/zed-industries/gpui/pull/693>
- issue #15166（zed）：<https://github.com/zed-industries/zed/issues/15166>
- issue #94 animated elements：<https://github.com/zed-industries/gpui/issues/94>
- issue #130 Wayland lock/unlock：<https://github.com/zed-industries/gpui/issues/130>
- issue #619/ #138：<https://github.com/zed-industries/gpui/issues/619>、<https://github.com/zed-industries/gpui/issues/138>
- Cargo profiles：<https://doc.rust-lang.org/cargo/reference/profiles.html>
- Rust Performance Book build configuration：<https://nnethercote.github.io/perf-book/build-configuration.html>
- samply：<https://github.com/mstange/samply>；flamegraph：<https://github.com/flamegraph-rs/flamegraph>；cargo-bloat：<https://github.com/RazrFalcon/cargo-bloat>
