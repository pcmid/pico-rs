# pico-rs

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

`pico-rs` 是使用纯 Rust 编写的 Linux 原生 PICO 无线串流客户端与 OpenXR 运行时实现，兼容 PICO Connect 无线桌面串流与 PCVR 双目串流协议。

本项目以 **PICO Space Pro** 为主要实测与示例机型，同时支持 PICO 4 Ultra、PICO 4 Pro、PICO 4、PICO Neo 3 系列等头显型号的自动识别与接入。

## 界面预览

> 以下截图均在独立隔离、脱敏的本地环境中实拍，示例设备为 **PICO Space Pro**。

### 设备连接与实时串流状态

![设备连接与串流状态](docs/screenshots/device-connected.png)

### 游戏显示与画质参数设置

![游戏显示设置](docs/screenshots/settings-game.png)

### 后台服务、OpenXR 运行时与硬件能力诊断

![系统与硬件诊断](docs/screenshots/system-diagnostics.png)

### VR 双目推流与 90 Hz 追踪遥测

![追踪与链路遥测](docs/screenshots/tracking-telemetry.png)

## 核心特性

- **三组件分离设计**
  - `pico-agent`：独立常驻后台守护进程，负责局域网发现、协议会话、桌面与 VR 硬件编码、双向音频与 OpenXR 服务端。
  - `pico-gui`：基于 GPUI 的按需桌面控制面板（支持简体中文 / 英文）；关闭窗口后不会中断头显连接或正在运行的 VR 会话，支持一键启停后台服务与系统托盘常驻。
  - `pico-openxr`（`libopenxr_pico.so`）：轻量同步 OpenXR 1.x 运行时动态库，无后台线程池、零 `tokio` 依赖，通过 `DMA-BUF` / `Opaque FD` + `SYNC_FD` 与后台零拷贝协同提交帧。
- **局域网发现与免登录直连**
  - 支持 UDP `61537` 广播、mDNS（`_picoxrss2._tcp.local.`）自动发现，以及跨网段场景下的手动 IP 直连探测。
  - 支持免登录访客直连与 30 秒无线连接确认弹窗。
- **无线桌面串流与交互**
  - 跨显卡 Vulkan Video 硬件视频编码（H.264 / HEVC / HEVC 10-bit），GPU 计算着色器完成裁剪、缩放与 NV12/P010 色彩转换。
  - 自适应 Wayland 桌面采集：优先使用 `ext-image-copy-capture-v1`，依次回退至 `zwlr-screencopy-v1` 与 XDG Desktop Portal ScreenCast + PipeWire。
  - 支持多屏与动态虚拟扩展屏、物理屏无损切换串流分辨率、跨端剪贴板同步（纯文本、HTML、RTF、PNG 图片）、头显控制桌面指针/键盘，以及本机 `evdev` 键鼠反控头显。
- **无线 PCVR 串流与 OpenXR / OpenVR 集成**
  - 内置 8 档单眼清晰度预设（1728×1728 至 5184×5184）、AVC / HEVC / HEVC 10-bit 编码选择、可调码率与自适应码率（ABR）链路遥测，以及头显 90 Hz 6DoF、26 关节裸手手势追踪、眼动追踪与 52 维表情模拟数据通道。
  - OpenXR 1.x 运行时支持 `XR_KHR_vulkan_enable`、`XR_KHR_vulkan_enable2`、`XR_KHR_convert_timespec_time`、`XR_EXT_hand_tracking`、`XR_EXT_eye_gaze_interaction` 与 `XR_BD_controller_interaction`（实体 VR 手柄输入与震动尚未完成接入与真机测试，详见下方「当前限制」）。
  - 支持在控制面板一键切换 `~/.config/openxr/1/active_runtime.json` 并在切回时恢复原配置；检测到本机安装 `xrizer` 时会自动备份并接管 `~/.config/openvr/openvrpaths.vrpath` 以兼容 OpenVR 游戏。
  - 通过 `$XDG_STATE_HOME/pico-rs/openxr.sock` 回退套接字兼容 Steam Pressure Vessel 容器环境。
- **双向音频**
  - 基于 PipeWire 提供 48 kHz 双声道 PCM 桌面音频下行与头显麦克风上行，支持「仅头戴 / 仅电脑 / 同时发声」切换及麦克风音量调节。

## 工作区结构

| Crate | 类型 | 说明 |
| :--- | :--- | :--- |
| `crates/pico-protocol` | 库 | 无状态线缆分帧、局域网发现、Protobuf 业务消息与参数换算 |
| `crates/pico-ipc` | 库 | 本机 UDS 控制/渲染 IPC、`SCM_RIGHTS` FD 传递与 `PICOTRK2` 追踪共享内存 |
| `crates/pico-agent` | 可执行文件 (`pico-agent`) | 后台守护进程：网络协议、桌面采集、Vulkan Video 编码、音频与 OpenXR 服务端 |
| `crates/pico-gui` | 可执行文件 (`pico-gui`) | 基于 GPUI 的控制面板前端，仅通过 `gui.sock` 与后台通信 |
| `crates/pico-openxr` | 动态库 (`libopenxr_pico.so`) | OpenXR 1.x Loader 可加载运行时库 |

更多架构与线缆协议细节见：
- [架构设计说明](docs/ARCHITECTURE.md)
- [阶段 1 线缆协议规格](docs/STAGE1_PROTOCOL_SPEC.md)
- [阶段 2 无线桌面、VR 双目与追踪协议规格](docs/STAGE2_PROTOCOL_SPEC.md)

## 运行与构建要求

### 运行环境

- **操作系统**：Linux（x86_64），推荐 Wayland 桌面环境。
- **显卡与驱动**：支持 Vulkan 1.1+ 与 Vulkan Video 硬件编码扩展（`VK_KHR_video_encode_queue`，以及 `VK_KHR_video_encode_h264` / `VK_KHR_video_encode_h265`）的 GPU 与驱动（Mesa RADV / ANV 或 NVIDIA 专有驱动）。
- **音频**：PipeWire（用于桌面音频捕获与头显虚拟麦克风）。
- **OpenVR 游戏（可选）**：安装 `xrizer`（如 `/opt/xrizer` 或通过 `PICO_XRIZER_PATH` 指定）后，可在激活 PICO XR 时自动接管 OpenVR。

### 编译依赖

- **Rust 工具链**：支持 Rust Edition `2024`（Rust 1.85 及以上）。
- **系统开发包**：`pkg-config`、`clang` / `libclang`、`pipewire` 开发头文件（`libpipewire-0.3` / `libspa`）、`wayland`、`libxkbcommon`、`libxkbcommon-x11`、`libxcb`、`fontconfig`、`freetype`。

### 从源码构建

```bash
git clone https://github.com/pcmid/pico-rs.git
cd pico-rs
cargo build --release --workspace
```

构建完成后，主要产物位于 `target/release/`：
- `target/release/pico-agent`
- `target/release/pico-gui`
- `target/release/libopenxr_pico.so`

运行工作区测试：

```bash
cargo test --workspace
```

## 快速上手（以 PICO Space Pro 为例）

1. **启动客户端**：直接运行 `./target/release/pico-gui`（后台未启动时会自动尝试拉起同目录下的 `pico-agent`），也可以先在终端单独启动 `./target/release/pico-agent`。
2. **在 PICO Space Pro 中连接电脑**：
   - **局域网自动发现**：确保 PC 与 **PICO Space Pro** 处于同一局域网，在头显内打开 PICO 互联即可发现当前 PC。
   - **跨网段手动直连**：在头显内输入控制面板展示的本机 IP 与手动探测端口（例如 `192.0.2.10:52766`），或在「设备」页填写头显的 `IP:端口`（例如 `192.0.2.24:33263`；仅当该设备已命中局域网发现缓存时才可省略端口只填 IP）发起连接。
   - 首次无线连接时，在控制面板弹出的确认框中点击同意即可建立会话。
3. **运行 PCVR 游戏**：
   - 在控制面板进入 **设置 → 实验室 → OpenXR 运行时**，选择 **PICO XR**，后台会自动写入 `~/.config/openxr/1/active_runtime.json`（若本机已安装 `xrizer`，会同步备份并接管 `~/.config/openvr/openvrpaths.vrpath`）。
   - 在 **PICO Space Pro** 中进入 PCVR 模式后，直接启动支持 OpenXR（或经 `xrizer` 转换的 OpenVR）的游戏即可。
   - 在 **系统与诊断** 页面可随时查看后台状态、OpenXR / `xrizer` 激活路径、硬件能力探测矩阵、实时码率与 90 Hz 追踪遥测，以及导出本地诊断日志。

## 配置文件、运行目录与常用环境变量

### 默认路径

| 路径 | 用途 |
| :--- | :--- |
| `~/.config/pico-rs/agent_config.json` | 后台 `pico-agent` 持久化配置（串流参数、连接策略、语言与 OpenXR 偏好） |
| `~/.config/pico-rs/gui.json` | 前端 `pico-gui` 本地界面偏好（如关闭窗口最小化到托盘） |
| `$XDG_RUNTIME_DIR/pico-rs/` | 运行时套接字与单实例锁（`gui.sock`、`openxr.sock`、`agent.lock`、`gui.lock`） |
| `~/.local/state/pico-rs/` | 容器直通回退套接字 `openxr.sock` 及后台日志文件 |

### 常用环境变量

| 环境变量 | 说明 |
| :--- | :--- |
| `PICO_RS_RUNTIME_DIR` | 覆盖三端默认运行时目录（需绝对路径，默认 `$XDG_RUNTIME_DIR/pico-rs`） |
| `PICO_RS_STATE_DIR` | 覆盖容器直通状态目录（默认 `$XDG_STATE_HOME/pico-rs` 或 `~/.local/state/pico-rs`；设为空串可显式禁用） |
| `PICO_RS_LOG_DIR` | 覆盖后台日志目录 |
| `PICO_RS_AGENT_BIN` | 指定 `pico-gui` 启动后台时使用的 `pico-agent` 可执行文件路径 |
| `PICO_OPENXR_LIBRARY_PATH` | 指定写入 OpenXR manifest 的 `libopenxr_pico.so` 绝对路径；未设置或为空白时，依次按文件存在性检查 `pico-agent` 可执行文件同目录下的 `libopenxr_pico.so`、`/usr/lib/libopenxr_pico.so`、`/usr/lib/pico-rs/libopenxr_pico.so`、`/usr/local/lib/libopenxr_pico.so`，均不存在时回退到 `/usr/lib/libopenxr_pico.so`（若动态库安装在其他自定义路径，可显式设置此变量） |
| `PICO_OPENXR_SOCKET` | 强制指定 `libopenxr_pico.so` 连接的 `openxr.sock` 路径 |
| `PICO_XRIZER_PATH` | 覆盖 `xrizer` 探测目录（设为空串可禁用自动探测） |
| `RUST_LOG` | 调整日志级别（例如 `info`、`debug`） |

## 当前限制

- **实体 VR 手柄**：因手头暂时没有实体 VR 手柄，目前尚未完成实体手柄按键/摇杆/扳机输入与震动反馈的接入和真机测试；当前已支持头显 6DoF、眼动追踪与 26 关节裸手手势。
- **有线连接**：USB 串流与 DP-PCVR 有线直连推流目前尚未开放（当前已支持 Wayland DRM Lease 连接器能力探测）。
- **传输协议**：当前使用局域网 TCP 多路复用 + `"PUPB"` 单播 UDP 链路探针，QUIC 传输模式尚未启用。
- **平台范围**：仅面向 Linux 桌面与 OpenXR 生态，不覆盖 Windows / macOS。

## 开源协议

本项目基于 [MIT License](LICENSE) 开源。
