# `vinput-remote` v3 协议与架构规范

> 定位：面向 Linux 桌面的**多设备语音遥控器驱动、常驻统一 PipeWire 虚拟麦克风与可视化按键手势配置器**。
> 技术栈：**全栈 Rust**（Daemon：`bluer` + `pipewire-rs` + `evdev`/`uinput` + `zbus`；GUI：**GPUI** + `usvg`）。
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
      "id": "remote.xiaomi.ble_voice_2717_32b8",
      "short_id": "xiaomi-ble-voice",
      "profile_urls": [
        "https://raw.githubusercontent.com/vinput-universe/vinput-registry/main/resources/remotes/xiaomi/ble_voice_2717_32b8/profile.toml",
        "https://gh-proxy.com/https://raw.githubusercontent.com/vinput-universe/vinput-registry/main/resources/remotes/xiaomi/ble_voice_2717_32b8/profile.toml",
        "https://ghfast.top/https://raw.githubusercontent.com/vinput-universe/vinput-registry/main/resources/remotes/xiaomi/ble_voice_2717_32b8/profile.toml"
      ],
      "profile_sha256": "<sha256>",
      "layout_urls": [
        "https://raw.githubusercontent.com/vinput-universe/vinput-registry/main/resources/remotes/xiaomi/ble_voice_2717_32b8/layout.svg",
        "https://gh-proxy.com/https://raw.githubusercontent.com/vinput-universe/vinput-registry/main/resources/remotes/xiaomi/ble_voice_2717_32b8/layout.svg",
        "https://ghfast.top/https://raw.githubusercontent.com/vinput-universe/vinput-registry/main/resources/remotes/xiaomi/ble_voice_2717_32b8/layout.svg"
      ],
      "layout_sha256": "<sha256>",
      "readme_url": "https://github.com/vinput-universe/vinput-registry/blob/main/resources/remotes/xiaomi/ble_voice_2717_32b8/README.md",
      "version": "1.0.0",
      "vinput_remote_version": ">= 0.1.0"
    }
  ]
}
```

下游软件 `vinput-remote` 本地加载优先级（由高到低）：
1. **用户实例映射**：`~/.config/vinput-remote/instances/<sanitized_instance_id>.toml`
2. **用户型号覆盖 / 本地 i18n**：`~/.config/vinput-remote/remotes/` 与 `~/.config/vinput-remote/i18n/<locale>.json`
3. **从 `vinput-registry` 同步的本地缓存**：`~/.local/share/vinput-remote/registry/`（`vinput-remote sync` 拉取并校验 `sha256`）
4. **随包内置的基线快照**：`/usr/share/vinput-remote/registry/`（离线开箱即用）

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
- **Locale 加载**：`en_US.json` 基准 → 叠加系统首选 locale（如 `zh_CN.json`）→ 叠加用户本地覆盖 `~/.config/vinput-remote/i18n/<locale>.json`。
- **设备标题查找**：`<profile_id>.title` → `<profile_id>`。
- **按键标签查找**：`<profile_id>.button.<button_id>` → `remote.button.<button_id>` → `<button_id>`（通用按键统一归入 `remote.button.*` 命名空间，不污染 `vinput-registry` 顶层键空间）。
- **CI 门禁**：校验所有 `<locale>.json` 与 `en_US.json` 键集合完全同步（0 缺失、0 废弃），且每个 `profile.toml` 的 `<profile_id>.title`、`<profile_id>.description` 及非标准按键 `id` 均存在有效翻译键。
- **GUI 自身界面**：GPUI 界面文案使用独立的 `app_i18n/<locale>.json`（同样走 `en_US` → 系统 locale 回退），并与上游设备库 i18n 共享同一套 locale 检测逻辑。

---

## 3. 统一驱动架构与声明式配置协议（`profile.toml` v3）

### 3.1 输入面统一 + 音频面三段正交解耦

市面上语音遥控器按底层协议收敛为 6 大类（Google ATVV、私有 HID Report、2.4G USB UAC、Apple Siri Remote、厂商强私有生态、无麦/标准蓝牙音频）。为避免按品牌堆叠重复驱动，Daemon 将其统一抽象为两条管道：

```text
[InputPlane — 100% 遥控器共用]
  evdev / hidraw ─▶ Gesture FSM (tap / double_tap / hold / chord) ─▶ Action Sink (uinput / vinput / shell)
                         │ (可选：按键触发开关麦 / 状态联动)
                         ▼
[AudioPlane — Transport × Deframer × Codec 三段正交组合]
  1. Transport : atvv | hidraw_report | pipewire_capture | apple_siri | none
  2. Deframer  : atvv_6b | header_strip | apple_siri_101b | passthrough
  3. Codec     : ima_adpcm | opus | pcm_s16le | msbc
                         │
                         ▼
             统一 PipeWire 常驻虚拟麦（16kHz / mono / S16_LE + 单设备增益 + 多设备仲裁）
```

Rust 代码只维护上述通用积木；**`profile.toml` 是每种型号的声明式装配图纸**（设备匹配 + `udev` 白名单 + 音频管道拼装 + 硬件 quirks 调优 + 按键归一化与默认手势），90% 新设备只需提交 `profile.toml` 与 `layout.svg`，无需修改 Rust 代码。

- **实施节奏**：
  - **P0（覆盖 ~50%+）**：`InputPlane` + `atvv` + `atvv_6b` + `ima_adpcm` + PipeWire 常驻虚拟麦
  - **P1（覆盖 ~90%）**：`hidraw_report`（Telink/Nordic/Fire TV）+ `pipewire_capture`（G10S/G20S/MX3 等 2.4G UAC）+ `opus`
  - **P2（特色生态）**：Apple Siri Remote（含触控板）、LG Magic Remote（IMU 飞鼠）等社区扩展

### 3.2 `profile.toml` 示例（小米蓝牙语音遥控器 2 / RC001-MS）

> **同 `VID:PID` 多外观消歧**：不同型号可能共用 `VID:PID`（如小米 `2717:32b8` 同时包含 `RC001-MS` 与 `RC003-MS`），`[match]` 支持按 BLE DIS `model_number`（`0x2a24`）、`version`（`id/version`）、`name` 逐级精准匹配，同时 `InstanceOverride` 支持 `profile_override` 手动切换外观/型号兜底。

```toml
schema_version = 3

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
# 三段正交组合：
# - ATVV（小米/极米/当贝/Shield）：transport=atvv + deframer=atvv_6b + codec=ima_adpcm|opus
# - 私有 HID（Telink/Nordic/Fire TV）：transport=hidraw_report + deframer=header_strip + codec=ima_adpcm|opus
# - 2.4G UAC（G10S/G20S/MX3）：transport=pipewire_capture + deframer=passthrough + codec=pcm_s16le
# - Apple Siri Remote：transport=apple_siri + deframer=apple_siri_101b + codec=opus
# - 无麦遥控器/翻页笔：transport=none
transport = { kind = "atvv", tx_uuid = "ab5e0002-5a21-4f05-bc7d-af01f617b664", rx_uuid = "ab5e0003-5a21-4f05-bc7d-af01f617b664", ctl_uuid = "ab5e0004-5a21-4f05-bc7d-af01f617b664" }
deframer  = { kind = "atvv_6b" }                        # 3B App(seq BE + pad) + 3B DVI(pred BE + idx) + 128B
codec     = { kind = "ima_adpcm", preferred_sample_rate = 16000 } # 协商优先 16kHz，回退 8kHz 自动重采样
mic_trigger = "push_to_talk"                            # "push_to_talk" | "toggle"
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
action = { type = "vinput", cmd = "start", mode = "normal", ime = true }

[[input.bindings]]
on = "voice"
gesture = "double_tap"
action = { type = "vinput", cmd = "start", mode = "command", ime = true }

[[input.bindings]]
on = "home+right"
gesture = "tap"
action = { type = "key", keys = ["KEY_LEFTALT", "KEY_TAB"] }
```

---

## 4. 多设备蓝牙切换与热插拔机制

### 4.1 休眠重连与 `evdev` 编号漂移
- **BlueZ 侧**：`bluer` 持续监听 `org.bluez` 的 `InterfacesAdded` 与 `PropertiesChanged`（`Connected` / `ServicesResolved`）。休眠断连后保留实例状态；重连后自动重新订阅 `RX`+`CTL` 并走 `GET_CAPS` 握手。
- **`evdev` 侧**：监听内核 `udev` netlink 热插拔事件，通过 `ATTRS{uniq}`（蓝牙 MAC）或 USB `serial`/`phys` 自动把新分配的 `/dev/input/eventY` 重新挂载到对应 `instance_id`。
- **ATVV 停止信号双兼容**：状态机同时兼容 `AUDIO_STOP (0x00)` 与 Toggle 模式下再次发来的 `START_SEARCH (0x08)`。

### 4.2 常驻统一 PipeWire 虚拟麦与多设备仲裁
- **常驻不销毁**：Daemon 在独立 OS 线程运行 PipeWire `MainLoopRc`，暴露唯一常驻 `Audio/Source` 节点（默认 `vinput_remote`，描述随 locale 渲染），设置 `node.pause-on-idle = false`、`node.suspend-on-idle = false`。空闲/休眠时输出静音，切换遥控器时下游应用永不掉麦。
- **统一输出格式**：虚拟麦固定输出 `16kHz / mono / S16_LE`，不同遥控器采样率（8kHz / 16kHz / 48kHz）在汇入前统一完成单设备 `gain_db` 与重采样。
- **多设备音频仲裁**：默认 `first_active_lock`（先开口锁定至松手），可选 `last_pressed_preempt`。

---

## 5. 交互式 SVG 布局协议（`layout.svg` v3）

- 必须声明显式 `viewBox="0 0 W H"`；禁止 `<script>`、`<foreignObject>`、外部 `<image>`、SMIL `<animate>` 及内嵌多语言 `<text>`（图标纯 `<path>`，文字标签统一由 GPUI 按 i18n 渲染，避免 SVG 绑定单一语言或字体缺失）。
- 约定语义 `id`：
  - `body`：机身底座
  - `btn-<button_id>`：与 `profile.toml` 的 `[[input.buttons]].id` 严格一一对应（CI 强校验）
  - `mic-hole`（可选）：声波脉冲动画原点
  - `led-status`（可选）：连接 / 录音 / 低电量状态指示灯
- **GPUI 渲染管线**：通过 `usvg` 解析单张 `layout.svg`，剥离 `body` 底图并提取每个 `btn-*` 的精确包围盒与路径，在 GPUI 中构建独立交互元素与 120 FPS 按压 / 发光 / 声波动画。

---

## 6. 安全权限模型（实机 `udevadm` 验证，零 `input` 组）

由 `vinput-remote generate-udev` 从上游设备库自动生成 `/etc/udev/rules.d/99-vinput-remote.rules`，**仅放行白名单遥控器，绝不暴露主键盘**：

```udev
# Auto-generated by vinput-remote (never grants access to main keyboards; no 'input' group required)
# Xiaomi Bluetooth Voice Remote (bus=0005, vid=2717, pid=32b8)
SUBSYSTEM=="input", KERNEL=="event*", ATTRS{id/bustype}=="0005", ATTRS{id/vendor}=="2717", ATTRS{id/product}=="32b8", TAG+="uaccess"
SUBSYSTEM=="hidraw", ATTRS{id/bustype}=="0005", ATTRS{id/vendor}=="2717", ATTRS{id/product}=="32b8", TAG+="uaccess"

# Virtual keyboard injection via /dev/uinput for active seat user
KERNEL=="uinput", SUBSYSTEM=="misc", TAG+="uaccess", OPTIONS+="static_node=uinput"
```

---

## 7. Daemon ↔ GUI Session D-Bus 协议（`org.vinput.Remote` / `org.vinput.Remote1`）

| 类型 | 名称 | 语义 |
| :--- | :--- | :--- |
| Method | `ListInstances()` | 返回所有已发现/已配对遥控器实例（`instance_id`, `profile_id`, `connected`, `active_audio`, `battery`, `pipewire_node`；展示名由 GUI 按 `profile_id` 查 i18n 渲染） |
| Method | `ReloadConfig()` | 热重载上游 Profile、i18n 词典与用户实例覆盖配置 |
| Method | `SetLearnMode(instance_id, enabled)` | 开启按键学习模式（暂停映射执行，仅推送原始 `evdev` 键码给 GUI） |
| Method | `SetMicActive(instance_id, active)` | 手动开/关指定遥控器的麦克风采集 |
| Signal | `InstanceChanged(instance_id, connected, active_audio, battery)` | 多设备连接、休眠、切换与电量实时同步 |
| Signal | `ButtonEvent(instance_id, button_id, raw_code, phase, gesture)` | 实时按键与手势事件，驱动 GPUI 对应设备 SVG 高亮按压动画 |
| Signal | `AudioLevel(instance_id, active, rms_db)` | 录音期间约 30Hz 推送电平，驱动 `mic-hole` 声波动画 |
