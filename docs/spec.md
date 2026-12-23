# `vremote` 协议与架构规范

> 定位：面向 Linux 桌面的**多设备语音遥控器驱动、常驻统一 PipeWire 虚拟麦克风与可视化按键手势配置器**。
> 技术栈：**全栈 Rust**（Daemon：`bluer` + `pipewire-rs` + `evdev`/`uinput` + `zbus`；GUI：`winit` + `softbuffer` + `resvg`/`tiny-skia` + `freetype-rs`/`fontconfig` + `accesskit`）。
> 安全底线：**零 WebView、零 Python、零 `input` 用户组**（仅通过精准 `udev TAG+="uaccess"` 放行白名单遥控器）。

---

## 1. 三层模型：硬件 Profile × 实体设备实例 × 用户映射

为彻底解决**多支遥控器共存、同型号区分、蓝牙休眠重连切换**问题，架构严格拆分为三层：

```text
[1] 上游硬件 Profile（只读，按型号 VID:PID 共享，纯语义 ID，不含硬编码展示文案）
      └─ 硬件匹配、音频协议与解码、物理按键表、layout.svg
[2] 实体设备实例（运行时动态发现，按 instance_id 唯一标识）
      └─ instance_id = "<bus>:<vid>:<pid>:<uniq_or_serial>"
         例：bluetooth:2717:32b8:e8:55:40:e1:12:2d
[3] 用户映射配置（本地可编辑，优先级：实例级覆盖 > 型号级覆盖 > 上游默认）
      └─ bindings（单击/双击/长按/组合键）、layers、单设备麦克风增益 gain_db
```

### 1.1 上游仓库集成（直接托管于 `vinput-universe/vinput-registry`）

不单独新建设备库仓库，直接作为 `vinput-registry` 的一等资源类型（`remotes`），与 `models` / `providers` / `adapters` / `triggers` / `receivers` 并列：

```text
vinput-universe/vinput-registry/
├── i18n/
│   ├── en_US.json                                  # 共享英文基准词典（复用现有 i18n 体系）
│   └── zh_CN.json                                  # 共享简体中文词典（CI 强校验键集合一致）
├── registry/
│   ├── models.json / providers.json / triggers.json / ...
│   └── remotes.json                                # 新增：遥控器资源索引清单
└── resources/
    └── remotes/
        ├── generic/
        │   └── atvv/
        │       ├── profile.toml
        │       ├── layout.svg
        │       └── README.md
        └── xiaomi/
            └── rc001_ms/
                ├── profile.toml
                ├── layout.svg
                └── README.md
```

`registry/remotes.json` 严格遵循 `vinput-registry` 现有字段规范（`id` / `short_id` / 回退 URL 数组 / `sha256`）：

```json
{
  "version": 1,
  "items": [
    {
      "id": "remote.xiaomi.rc001_ms",
      "short_id": "xiaomi-rc001-ms",
      "profile_urls": [
        "https://raw.githubusercontent.com/vinput-universe/vinput-registry/main/resources/remotes/xiaomi/rc001_ms/profile.toml",
        "https://gh-proxy.com/https://raw.githubusercontent.com/vinput-universe/vinput-registry/main/resources/remotes/xiaomi/rc001_ms/profile.toml",
        "https://ghfast.top/https://raw.githubusercontent.com/vinput-universe/vinput-registry/main/resources/remotes/xiaomi/rc001_ms/profile.toml"
      ],
      "profile_sha256": "<sha256>",
      "layout_urls": [
        "https://raw.githubusercontent.com/vinput-universe/vinput-registry/main/resources/remotes/xiaomi/rc001_ms/layout.svg",
        "https://gh-proxy.com/https://raw.githubusercontent.com/vinput-universe/vinput-registry/main/resources/remotes/xiaomi/rc001_ms/layout.svg",
        "https://ghfast.top/https://raw.githubusercontent.com/vinput-universe/vinput-registry/main/resources/remotes/xiaomi/rc001_ms/layout.svg"
      ],
      "layout_sha256": "<sha256>",
      "readme_url": "https://github.com/vinput-universe/vinput-registry/blob/main/resources/remotes/xiaomi/rc001_ms/README.md",
      "version": "1.1.0",
      "schema_version": "0.2.0"
    }
  ]
}
```

下游软件 `vremote` 本地加载优先级（由高到低）：
1. **用户实例映射**：`~/.config/vremote/instances/<sanitized_instance_id>.toml`
2. **用户型号覆盖 / 本地 i18n**：`~/.config/vremote/remotes/` 与 `~/.config/vremote/i18n/<locale>.json`
3. **从 `vinput-registry` 同步的本地缓存**：`~/.local/share/vremote/registry/`（`vremote sync` 拉取并校验 `sha256`）
4. **随包内置的基线快照**：`/usr/share/vremote/registry/`（离线开箱即用）

---

## 2. 国际化协议（完全对齐 `vinput-registry` i18n）

### 2.1 核心原则
- **`profile.toml` 严禁硬编码多语言展示文本**：只保留稳定的语义 `id`（如 `remote.xiaomi.ble_voice_2717_32b8`、`voice`、`home`）。
- **扁平 JSON 词典**（`i18n/<locale>.json`），与 `vinput-registry` 保持 100% 一致的键命名风格：

```json
// vinput-registry/i18n/en_US.json（增量键）
{
  "remote.button.power": "Power",
  "remote.button.voice": "Voice",
  "remote.button.up": "Up",
  "remote.button.down": "Down",
  "remote.button.left": "Left",
  "remote.button.right": "Right",
  "remote.button.ok": "OK",
  "remote.button.back": "Back",
  "remote.button.home": "Home",
  "remote.button.menu": "Menu",
  "remote.button.vol_up": "Volume +",
  "remote.button.vol_down": "Volume -",
  "remote.button.mute": "Mute",

  "remote.generic.atvv.title": "Generic ATVV Voice Remote",
  "remote.generic.atvv.description": "Generic Android TV Voice over BLE remote profile.",
  "remote.xiaomi.ble_voice_2717_32b8.title": "Xiaomi Bluetooth Voice Remote",
  "remote.xiaomi.ble_voice_2717_32b8.description": "Xiaomi BLE voice remote (2717:32B8) using ATVV IMA-ADPCM.",
  "remote.xiaomi.ble_voice_2717_32b8.button.mi_key": "Xiaomi Key"
}
```

```json
// vinput-registry/i18n/zh_CN.json（增量键）
{
  "remote.button.power": "电源",
  "remote.button.voice": "语音",
  "remote.button.up": "上",
  "remote.button.down": "下",
  "remote.button.left": "左",
  "remote.button.right": "右",
  "remote.button.ok": "确认",
  "remote.button.back": "返回",
  "remote.button.home": "主页",
  "remote.button.menu": "菜单",
  "remote.button.vol_up": "音量 +",
  "remote.button.vol_down": "音量 -",
  "remote.button.mute": "静音",

  "remote.generic.atvv.title": "通用 ATVV 蓝牙语音遥控器",
  "remote.generic.atvv.description": "兼容 Android TV Voice (BLE) 协议的通用语音遥控器配置。",
  "remote.xiaomi.ble_voice_2717_32b8.title": "小米蓝牙语音遥控器",
  "remote.xiaomi.ble_voice_2717_32b8.description": "小米蓝牙语音遥控器（2717:32B8），基于 ATVV IMA-ADPCM 协议。",
  "remote.xiaomi.ble_voice_2717_32b8.button.mi_key": "小米键"
}
```

### 2.2 词典合并与回退链
- **Locale 加载**：`en_US.json` 基准 → 叠加系统首选 locale（如 `zh_CN.json`）→ 叠加用户本地覆盖 `~/.config/vremote/i18n/<locale>.json`。
- **设备标题查找**：`<profile_id>.title` → `<profile_id>`。
- **按键标签查找**：`<profile_id>.button.<button_id>` → `remote.button.<button_id>` → `<button_id>`（通用按键统一归入 `remote.button.*` 命名空间，不污染 `vinput-registry` 顶层键空间）。
- **CI 门禁**：校验所有 `<locale>.json` 与 `en_US.json` 键集合完全同步（0 缺失、0 废弃），且每个 `profile.toml` 的 `<profile_id>.title`、`<profile_id>.description` 及非标准按键 `id` 均存在有效翻译键。
- **GUI 自身界面**：GUI 界面文案使用独立的 `app_i18n/<locale>.json`（同样走 `en_US` → 系统 locale 回退），并与上游设备库 i18n 共享同一套 locale 检测逻辑。

---

## 3. 统一驱动架构与声明式配置协议

### 3.0 配置协议版本

`schema_version` 是首次引入当前配置格式的 vremote 版本号，使用不带 `v` 的完整字符串。当前为 `"0.2.0"`。只有格式或语义发生变化时才更新 `CONFIG_SCHEMA_VERSION`。例如只修复界面的 0.2.1 仍可使用 0.2.0 的配置。

| 字段 | 用途 |
| --- | --- |
| `VERSION` 和 Cargo workspace 版本 | 本次软件发布 |
| `registry/remotes.json` 顶层 `version` | 索引格式 |
| 每个条目的 `version` | 设备资源修订号，按设备单独更新 |
| 索引条目和 Profile 的 `schema_version` | 必须与客户端支持的配置协议完全相等 |
| 实例文件的 `schema_version` | 保存时记录当前协议版本，读取时忽略 |
| `protocol_version` | 遥控器握手时报告的硬件协议版本 |

发布新配置协议时，同步更新两个仓库的版本常量、全部 Profile、索引条目和 SHA-256。同步先在临时目录中校验索引、配置与资源，成功后整体替换缓存。失败时保留当前缓存。常驻 daemon 在启动时加载设备库，更新后需重启服务。

实例文件示例（`~/.config/vremote/instances/<id>.toml`）

```toml
schema_version = "0.2.0"
gain_db = 3.0
interaction_model = "hold_to_talk"
```

实例文件缺失时使用设备默认值。daemon 按当前字段解析已有实例，版本号缺失或不同不影响加载、编辑和重置。读取和同步上游都不会改写实例文件。


### 3.1 输入面统一 + 音频面三段正交解耦

市面上语音遥控器按底层协议收敛为 6 大类（Google ATVV、私有 HID Report、2.4G USB UAC、Apple Siri Remote、厂商强私有生态、无麦/标准蓝牙音频）。为避免按品牌堆叠重复驱动，Daemon 将其统一抽象为两条管道：

```text
[InputPlane — 100% 遥控器共用]
  evdev / hidraw ─▶ Gesture FSM (tap / double_tap / hold / chord) ─▶ Action Sink (uinput / vinput / shell)
                         │ (可选：按键触发开关麦 / 状态联动)
                         ▼
[AudioPlane — Transport × VoiceProtocol(Dialect) × Codec 正交解耦]
  1. Transport     : BlueZ GATT (atvv) | hidraw_report | pipewire_capture | apple_siri | none
  2. VoiceProtocol : `vremote_core::protocol::VoiceProtocol` 抽象 + 工厂（按 `transport` 实例化）
                     └─ ATVV 内部分 `AtvvDialect`（v0.4e `0x0004` / v1.0 `0x0100`），协议版本自动决定帧解包格式
  3. Codec / DSP   : ima_adpcm | opus | pcm_s16le | msbc + 8k→16k 重采样 + 单设备 gain_db + 主机侧静音门控
                         │
                         ▼
             统一 `VoiceSession` + PipeWire 常驻虚拟麦（16kHz / mono / S16_LE + 多设备仲裁）
```

Rust 代码只维护上述通用积木；**`profile.toml` 是每种型号的声明式装配图纸**（设备匹配 + `udev` 白名单 + 音频管道拼装 + 硬件 quirks 调优 + 按键归一化与默认手势），90% 新设备只需提交 `profile.toml` 与 `layout.svg`，无需修改 Rust 代码。

- **实施节奏**：
  - **P0（覆盖 ~50%+）**：`InputPlane` + `VoiceProtocol`/`AtvvProtocol`（统一 v0.4e & v1.0）+ `ima_adpcm` + PipeWire 常驻虚拟麦
  - **P1（覆盖 ~90%）**：`hidraw_report`（Telink/Nordic/Fire TV）+ `pipewire_capture`（G10S/G20S/MX3 等 2.4G UAC）+ `opus`
  - **P2（特色生态）**：Apple Siri Remote（含触控板）、LG Magic Remote（IMU 飞鼠）等社区扩展

### 3.2 `profile.toml` 示例（小米蓝牙语音遥控器 2 / RC001-MS）

> **同 `VID:PID` 多外观消歧**：不同型号可能共用 `VID:PID`（如小米 `2717:32b8` 同时包含 `RC001-MS` 与 `RC003-MS`），`[match]` 支持按 BLE DIS `model_number`（`0x2a24`）、`version`（`id/version`）、`name` 逐级精准匹配，同时 `InstanceOverride` 支持 `profile_override` 手动切换外观/型号兜底。

```toml
schema_version = "0.2.0"

[meta]
id = "remote.xiaomi.rc001_ms"                           # 展示名/描述由 vinput-registry/i18n/<locale>.json 提供
vendor = "xiaomi"
model = "RC001-MS"

[match]
bus = "bluetooth"                                       # "bluetooth" | "usb"
bustype = "0005"                                        # 内核 id/bustype：0005=BT, 0003=USB
vid = "2717"                                            # 4 位小写 hex（通配时省略）
pid = "32b8"                                            # 4 位小写 hex（通配时省略）
version = "00a4"                                        # 可选：PnP id/version
model_number = "RC001"                                  # 可选：BLE DIS 0x2a24 Model Number
service_uuid = "ab5e0001-5a21-4f05-bc7d-af01f617b664"   # 可选

[audio]
# 音频管线装配：
# - ATVV（小米/Chromecast/G20S Pro/极米/当贝/Shield）：transport=atvv + codec=ima_adpcm
#   （ATVV 的 v0.4e 6 字节帧头 vs v1.0 无头连续流由 `CAPS_RESP` 协商版本自动选择，无需手填 deframer）
# - 私有 HID（Telink/Nordic/Fire TV）：transport=hidraw_report + deframer=header_strip + codec=ima_adpcm|opus
# - 2.4G UAC（G10S/G20S/MX3）：transport=pipewire_capture + deframer=passthrough + codec=pcm_s16le
# - Apple Siri Remote：transport=apple_siri + deframer=apple_siri_101b + codec=opus
# - 无麦遥控器/翻页笔：transport=none
transport = { kind = "atvv", tx_uuid = "ab5e0002-5a21-4f05-bc7d-af01f617b664", rx_uuid = "ab5e0003-5a21-4f05-bc7d-af01f617b664", ctl_uuid = "ab5e0004-5a21-4f05-bc7d-af01f617b664" }
codec     = { kind = "ima_adpcm", preferred_sample_rate = 16000 } # 协商优先 16kHz，回退 8kHz 自动重采样
interaction_model = "hold_to_talk"                      # "auto" | "on_request" | "press_to_talk" | "hold_to_talk"
default_gain_db = 0.0

[input]
grab = true                                             # 独占 EVIOCGRAB：防原键值泄漏与误触 KEY_POWER 关机
double_tap_ms = 280
hold_ms = 400
chord_window_ms = 80

# 物理按键表：不含硬编码文案，显示名由 i18n 自动解析；每个 id 对应 layout.svg 的 id="btn-<id>"
[[input.buttons]]
id = "power"
evdev = "KEY_POWER"

[[input.buttons]]
id = "voice"
evdev = "KEY_SEARCH"

# ...其余按键（up/down/left/right/ok/back/home/menu/vol_up/vol_down）

[[input.bindings]]
on = "voice"
gesture = "hold"
action = { type = "mic", op = "hold_to_talk" }

[[input.bindings]]
on = "voice"
gesture = "double_tap"
action = { type = "mic", op = "toggle_mute" }

[[input.bindings]]
on = "home+right"
gesture = "tap"
action = { type = "key", keys = ["KEY_LEFTALT", "KEY_TAB"] }
```

---

## 4. 多设备蓝牙切换与热插拔机制

### 4.1 休眠重连、`evdev` 编号漂移与 ATVV 多版本统一协议
- **BlueZ 侧**：`bluer` 持续监听 `org.bluez` 的 `InterfacesAdded` 与 `PropertiesChanged`（`Connected` / `ServicesResolved`）。休眠断连后保留实例状态；重连后自动重新订阅 `RX`+`CTL` 并发送 6 字节 `GET_CAPS` (`[0x0A, 0x01, 0x00, 0x00, 0x03, supported_models]`) 握手。
- **`evdev` 侧**：通过 Tokio `AsyncFd<OwnedFd>` 监听 `inotify` 目录事件，按 `ATTRS{uniq}`（蓝牙 MAC）或 USB `serial`/`phys` 自动将重排后的 `/dev/input/eventY` 重新挂载到对应 `instance_id`。
- **ATVV 双版本方言（`AtvvDialect`）**：
  - **v0.4e (`0x0004`)**：`CAPS_RESP` 为 2 字节大端 codec 掩码 + `frame_size` + `bytes_per_char`，无交互模型字节（固定 `on_request`）；音频帧带 6 字节头（逐帧重置 ADPCM 状态）；`MIC_OPEN` 为 `[0x0C, 0x00, codec]`、`MIC_CLOSE` 为 `[0x0D]`；无 `MIC_EXTEND`（保活回退重发 `MIC_OPEN`）。
  - **v1.0 (`0x0100`)**：`CAPS_RESP` 为 1 字节 codec 掩码 + 1 字节 `interaction_model` + `frame_size` + `extra(DLE)`；音频帧无头连续 ADPCM 流，收到 `AUDIO_SYNC (0x0A)` 时重置 predictor/step_index 并支持 16kHz↔8kHz 动态切换；`AUDIO_START` 携带 `(reason, codec, stream_id)`，`AUDIO_STOP` 携带 `reason`（`0x00` MIC_CLOSE / `0x02` HoldToTalkRelease / `0x04` UpcomingStream / `0x08` TransferTimeout / `0x10` NotificationsDisabled）；`MIC_CLOSE`/`MIC_EXTEND` 必须携带当前活跃 `stream_id`；`MIC_OPEN_ERROR(0x0F80)` 不得中断进行中的 `hold_to_talk`/`press_to_talk` 流。
- **三种交互模型与统一动作语义**：
  - **`on_request` (`0x00`)**：遥控器每次按语音键发 `START_SEARCH (0x08)`，主机发 `MIC_OPEN` 开麦，流中再次 `START_SEARCH` 或主机动作发 `MIC_CLOSE` 停麦（支持点按开关麦）。
  - **`press_to_talk` (`0x01`)**：按下发 `AUDIO_START(reason=1)`，松手不停止，持续到主机 `MIC_CLOSE(stream_id)` 或远端超时（支持点按开关麦）。
  - **`hold_to_talk` (`0x03`)**：按下发 `AUDIO_START(reason=3)`、松手固件立即 `AUDIO_STOP(reason=2)`；主机拒绝无效的 `toggle_capture`/`SetMicActive(true)`，仅保留主动中止 `SetMicActive(false)` 与长按期每 8 秒一次 `MIC_EXTEND` 保活（覆盖 15–60s Audio Transfer Timeout）。
  - **`toggle_mute`**：主机侧静音门控（将推入虚拟麦与 `vinput_sync` 的 PCM 置零），适用于所有交互模型。
  - 固件存在协商谎报（如 RC001-MS）时，可通过 `profile.toml` 或实例覆盖中的 `interaction_model = "hold_to_talk"` 声明式覆写，绝不在 Rust 代码中按 VID:PID 分支。

### 4.2 常驻统一 PipeWire 虚拟麦与多设备仲裁
- **常驻不销毁**：Daemon 在独立 OS 线程运行 PipeWire `MainLoopRc`，暴露唯一常驻 `Audio/Source` 节点（默认 `vremote`，描述随 locale 渲染），设置 `node.pause-on-idle = false`、`node.suspend-on-idle = false`。空闲/休眠时输出静音，切换遥控器时下游应用永不掉麦。
- **统一输出格式**：虚拟麦固定输出 `16kHz / mono / S16_LE`，不同遥控器采样率（8kHz / 16kHz / 48kHz）在汇入前统一完成单设备 `gain_db` 与重采样。
- **多设备音频仲裁**：默认 `first_active_lock`（先开口锁定至松手），可选 `last_pressed_preempt`。

---

## 5. 交互式 SVG 布局协议（`layout.svg`）

- 必须声明显式 `viewBox="0 0 W H"`；禁止 `<script>`、`<foreignObject>`、外部 `<image>`、SMIL `<animate>` 及内嵌多语言 `<text>`（图标纯 `<path>`，文字标签统一由 GUI 按 i18n 渲染，避免 SVG 绑定单一语言或字体缺失）。
- 约定语义 `id`：
  - `body`：机身底座
  - `btn-<button_id>`：与 `profile.toml` 的 `[[input.buttons]].id` 严格一一对应（CI 强校验）
  - `mic-hole`（可选）：声波脉冲动画原点
  - `led-status`（可选）：连接 / 录音 / 低电量状态指示灯
- **GUI 渲染管线**：通过 `resvg`/`usvg` 解析单张 `layout.svg`，在后台线程光栅化 `body` 底图并提取每个 `btn-*` 的精确 1x 命中蒙版与矢量轮廓；选中/悬停/按压高亮按需懒渲染并经 `tiny-skia` + `softbuffer` 提交，零 GPU 驱动依赖且空闲零重绘。

---

## 6. 安全权限模型（实机 `udevadm` 验证，零 `input` 组）

由 `vremote generate-udev` 从上游设备库自动生成 `/etc/udev/rules.d/99-vremote.rules`，**仅放行白名单遥控器，绝不暴露主键盘**：

```udev
# Auto-generated by vremote (never grants access to main keyboards; no 'input' group required)
# Xiaomi Bluetooth Voice Remote (bus=0005, vid=2717, pid=32b8)
SUBSYSTEM=="input", KERNEL=="event*", ATTRS{id/bustype}=="0005", ATTRS{id/vendor}=="2717", ATTRS{id/product}=="32b8", TAG+="uaccess"
SUBSYSTEM=="hidraw", ATTRS{id/bustype}=="0005", ATTRS{id/vendor}=="2717", ATTRS{id/product}=="32b8", TAG+="uaccess"

# Virtual keyboard injection via /dev/uinput for active seat user
KERNEL=="uinput", SUBSYSTEM=="misc", TAG+="uaccess", OPTIONS+="static_node=uinput"
```

---

## 7. Daemon ↔ GUI Session D-Bus 协议（`org.vremote.Daemon` / `/org/vremote/Daemon`）

| 类型 | 名称 | 语义 |
| :--- | :--- | :--- |
| Method | `GetStatus()` | 返回 Daemon 运行态、PipeWire 节点名、活跃麦实例、连接数、学习模式与 `vinput_sync` |
| Method | `ListInstances()` | 返回所有遥控器实例（含 `instance_id`, `profile_id`, `connected`, `active_audio`, `muted`, `battery`, `gain_db`, `protocol_version`, `interaction_model`, `supports_toggle_capture`） |
| Method | `ReloadConfig()` | 目前仅记录请求，尚未实现运行时重载 |
| Method | `SetLearnMode(instance_id, enabled)` | 开启按键学习模式（暂停映射执行，仅推送原始 `evdev` 键码给 GUI） |
| Method | `SetMicActive(instance_id, active)` | 手动开/关指定遥控器的麦克风采集（`hold_to_talk` 设备拒绝主动开麦，允许中止当前流） |
| Method | `SetMicMuted(instance_id, muted)` | 开启/关闭指定遥控器的主机侧静音门控 |
| Method | `SetInstanceProfile(instance_id, profile_id)` | 手动覆盖实例 Profile（空字符串恢复自动匹配） |
| Method | `SetInstanceGain(instance_id, gain_db)` | 调整并更新单设备麦克风增益（dB） |
| Method | `SetVinputSync(enabled)` | 开启/关闭与 `org.vinput.Daemon.TranscribeStream` 的语音联动 |
| Method | `SetAudioLevelListener(unique_name)` | GUI 按自身唯一总线名订阅录音电平；对端断开时 Daemon 自动回收订阅 |
| Method | `GetInstanceBindings / SetInstanceBinding / ResetInstanceBindings` | 查询、保存与重置实例级按键手势覆盖配置 |
| Signal | `InstanceChanged(info)` | 多设备连接、休眠、切换、协商能力、静音与电量实时同步 |
| Signal | `ButtonEvent(event)` | 实时按键与手势事件，驱动 GUI 对应设备 SVG 高亮按压反馈 |
| Signal | `AudioLevel(instance_id, active, rms_db)` | 录音期间按需约 15Hz 推送电平给已注册监听者，停麦时推送一次 `active=false` |
| Signal | `VinputSyncChanged(enabled)` | `vinput_sync` 状态变化时实时同步到 GUI |
