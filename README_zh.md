<div align="center">

<img src="data/icons/hicolor/scalable/apps/vremote-gui.svg" width="96" height="96" alt="">

# vremote

**面向 Linux 生态的多设备语音遥控器后台服务、常驻 PipeWire 虚拟麦克风、CLI 与原生图形配置器**

[![License](https://img.shields.io/github/license/vinput-universe/vremote)](LICENSE)
[![CI](https://github.com/vinput-universe/vremote/actions/workflows/ci.yml/badge.svg)](https://github.com/vinput-universe/vremote/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/vinput-universe/vremote)](https://github.com/vinput-universe/vremote/releases)
[![Registry](https://img.shields.io/badge/设备库-vinput--registry-38bdf8)](https://github.com/vinput-universe/vinput-registry)

[English](README.md) | [中文](README_zh.md)

</div>

## 简介

大多数蓝牙/USB 语音遥控器（如小米蓝牙语音遥控器 2、各类 Android TV Voice 遥控器）通过私有 GATT / HID 协议传输语音，Linux 系统无法直接将其识别为标准麦克风，也难以自由定制按键手势。

`vremote` 为整个 Linux 桌面生态提供了一套干净、通用的解决方案：

- **常驻 PipeWire 虚拟麦克风（`vremote`）** — 暴露统一的 `16 kHz / 单声道 / S16_LE` `Audio/Source` 节点（`vremote`），遥控器休眠/断开不断流，会议软件、OBS、浏览器、任意语音识别引擎均可直接使用。
- **ATVV v0.4 & v1.0 蓝牙语音解码** — 原生 BlueZ GATT 监听、IMA-ADPCM 实时解码（支持 8 kHz 升采样与 16 kHz 原生）、单设备增益调节与多设备独占仲裁。
- **可编程按键手势与原始键码映射** — `evdev` 独占接管，支持单击、双击、长按与组合键，通过 `/dev/uinput` 发送任意键盘快捷键、执行系统命令或控制麦克风。
- **无需加入 `input` 用户组** — 根据同步的设备库生成严格的白名单 `udev TAG+="uaccess"` 规则（`vremote udev generate`），绝不将电脑主键盘暴露给普通用户权限。
- **原生极简图形配置器（`vremote-gui`）** — 纯 Rust CPU 自绘（`winit` + `softbuffer` + `resvg` + `freetype`/`fontconfig` + `AccessKit`），零 GPU 驱动依赖且空闲零重绘，按真实 SVG 矢量轮廓精准点击与高亮；内置 Wayland（`zwlr_layer_shell_v1` / `wl_keyboard`）与 X11（`x11rb`）原生原始 `evdev` 键码录制，天然区分左/右 `Shift`、`Alt`、`Ctrl`、`Super`，录发同层完全对齐。
- **可选联动 `vinput`** — 单个布尔开关（`vinput_sync`，也可绑定到遥控器任意按键随时在「纯麦克风」与「语音打字」间切换），通过 `org.vinput.Daemon.TranscribeStream` 零中转直传 16 kHz PCM 上屏。
- **云端设备库** — 设备 Profile、矢量 SVG 与多语言词条托管在 [`vinput-universe/vinput-registry`](https://github.com/vinput-universe/vinput-registry)，内置多镜像回退与 SHA-256 校验。

## 架构组成

| Crate / 二进制 | 职责 |
|---|---|
| `vremote-core` | 带版本校验的 Profile 解析、设备指纹匹配、IMA-ADPCM 解码、手势状态机、udev 规则生成、多语言 |
| `vremote-dbus` | Session D-Bus 契约定义（`org.vremote.Daemon` / `/org/vremote/Daemon`） |
| `vremote-daemon` | 后台常驻服务：BlueZ ATVV、PipeWire 虚拟麦、`evdev`/`uinput`、D-Bus 服务、本地覆盖持久化 |
| `vremote`（`vremote-cli`） | 命令行工具：状态查询、设备控制、同步上游设备库、生成/安装 udev 规则 |
| `vremote-gui` | 原生图形配置器（支持 Wayland 与 X11，纯 CPU 自绘） |

## 安装

### Arch Linux

从 [GitHub Releases](https://github.com/vinput-universe/vremote/releases/latest) 下载 `.pkg.tar.zst`（或通过 AUR `vremote-bin` 安装）：

```bash
sudo pacman -U vremote-*.pkg.tar.zst
```

### Fedora / openSUSE

从 [GitHub Releases](https://github.com/vinput-universe/vremote/releases/latest) 下载 `.rpm`（或启用 COPR 源）：

```bash
sudo dnf install ./vremote-*.rpm
```

### Ubuntu / Debian

从 [GitHub Releases](https://github.com/vinput-universe/vremote/releases/latest) 下载 `.deb`：

```bash
sudo apt install ./vremote_*.deb
```

### 从源码构建

需要 Rust >= 1.95（通过 `mise.toml` 管理）以及 Linux 开发库（`pipewire`、`dbus`、`wayland`、`xcb`、`xkbcommon`、`xkbcommon-x11`、`fontconfig`、`freetype2`、`clang`）。

```bash
git clone https://github.com/vinput-universe/vremote.git
cd vremote
mise install
mise exec -- cargo build --release --workspace
```

## 快速开始

1. **同步上游设备库与 SVG 外观**（自动校验 SHA-256）：
   ```bash
   vremote profile sync
   vremote profile list
   ```

2. **安装按设备白名单放行的 `udev` 规则**（无需加入 `input` 组）：
   ```bash
   vremote udev generate
   sudo vremote udev install
   ```

3. **打开图形配置器**（`vremote-gui`），在右下角开启「登录时启动后台服务」。服务会立即启动，并在以后的桌面登录时自动启动。关闭自启会保留当前会话。只想本次使用时，点击「立即启动」。这些操作需要已安装的 systemd 用户服务，命令行开启方式为 `systemctl --user enable --now vremote-daemon.service`。

4. **录制按键**时可以直接按 Esc，也可以录制含 Esc 的组合键。点击「取消录制」或弹窗外的空白区域可保留原绑定。

## CLI 常用命令

```bash
vremote daemon status                          # 查看服务状态、PipeWire 节点与 vinput 联动状态
vremote daemon reload                          # 重载配置
vremote device list                            # 列出已发现/已连接的遥控器实例
vremote device info <instance_id>              # 查看设备指纹、电量与当前 Profile
vremote device set-profile <id> <profile_id>   # 手动指定 Profile（传 auto 恢复自动匹配）
vremote device set-gain <id> <db>              # 调整单设备麦克风增益（-12.0..+18.0 dB）
vremote profile sync                           # 从 vinput-registry 同步最新配置与 SVG
vremote profile list                           # 列出本地已同步的 Profile
vremote profile info <profile_id>              # 查看 Profile 匹配规则与按键绑定
vremote udev generate                          # 输出 99-vremote.rules 内容
sudo vremote udev install                      # 写入 /etc/udev/rules.d/99-vremote.rules 并重载 udev
```

所有子命令均支持 `-j` / `--json` 输出结构化 JSON。

## 适配新遥控器

设备 Profile 和矢量外观图统一维护在 [`vinput-universe/vinput-registry`](https://github.com/vinput-universe/vinput-registry) 的 `resources/remotes/<vendor>/<model>/` 目录下：

- `profile.toml` — 硬件匹配规则（`vid`/`pid`/`version`/`model_number`/`service_uuid`）、音频传输/编解码参数、按键 evdev 映射与默认绑定
- `layout.svg` — 纯矢量外观图（不含 `<script>`、`<foreignObject>`、`<text>`），按 `id="btn-<button_id>"` 标注可交互按键

索引条目和设备 Profile 要求 `schema_version = "0.2.0"`。该版本对应首次采用此格式的软件版本，单纯修复软件问题时保持不变。本地实例文件在保存时记录当前协议版本，读取时允许版本缺失或不同。同步只更新设备库缓存，重启 daemon 后新 Profile 生效。

欢迎直接向 `vinput-registry` 提交新遥控器 PR！

## 许可证

[GPL-3.0-or-later](LICENSE)
