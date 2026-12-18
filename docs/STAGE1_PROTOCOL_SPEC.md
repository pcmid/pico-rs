# PICO Connect v20.6.7.8（PICO Space Pro）阶段 1 协议实证规格书

- **目标版本与环境**：Windows 官方客户端 `PICO Connect v20.6.7.8`（`service_version="2.5.6.7"`，`app_version_code=10`，`app_version_name="20.6.7"`）↔ 头显 PICO Space Pro（`swan` / `Android`，`app_version_code=2006007000`，`app_version_name="20.6.7"`，系统版本 `c000_rf01_bv1.0.1_sv6.3.1_202612040221_swan_b19307_user`）。
- **实验网络拓扑**：Windows 10 VM（标准 VGA `Microsoft Basic Render Driver (0x1414:0x008c)`，无 GPU 直通；VM IP `<VM_IP>`，宿主机 NAT `<PC_IP>`）↔ 跨 VLAN 路由器 ↔ 头显 `<HMD_IP>`（5 GHz Wi-Fi）。
- **对照基线**：[`xkeyC/pico-connect-linux`](https://github.com/xkeyC/pico-connect-linux)（commit `8468333` / `fdc07b6`）及官方安装包 `PICOConnect-v20.6.7.8-win32-x64-CN.exe` 内的只读 `app.asar`（`index.js`、`pages/app/index.*.js`）与 `PICO Connect.Remote Control.exe` 字符串表。
- **采集样本总览（共 6 组 7 个 pcapng，合计 30,534 包，全程 0 丢包，已脱敏无敏感标识）**：

| 场景 | pcapng 文件 | 包数 | 覆盖协议面（帧号均为 `ip.addr == <VM_IP>` 单侧去重视图） |
| :--- | :--- | :---: | :--- |
| `S00` (G0) | `S00_net_g0_startup_discovery_20261213_r01.pcapng` | 68 | 服务启动监听双端口、UDP `61537` 广播、IPv4/IPv6 mDNS 浏览 |
| `S01` (`r01`+`r02`) | `S01_net_manual_ip_connect_20261213_r01.pcapng`<br>`S01_net_manual_ip_connect_20261213_r02.pcapng` | 5,907<br>1,196 | 手动 IP 19B 探测、反向 TCP 建连、`PRC1`、Ch0 RPC、Switch 通道分配、无线确认弹窗全状态机、建连瞬间 `StartDisplayStreaming` 编码器校验失败、1 Hz `streaming_qos_sample` |
| `S07` | `S07_net_config_perf_devmode_20261213_r01.pcapng` | 5,141 | 18 条 `ChangeConfigEvent`（性能面板、桌面锐化/抗闪烁、ASW、图像锐化、超分、Gamma、色彩增强、开发者模式与 Alpha/Depth）、`kbd_forward` 状态翻转、`InputDeviceEvent` 滚轮 |
| `S08` | `S08_net_vr_openxr_control_probe_20261213_r01.pcapng` | 3,346 | 12 条 `ChangeConfigEvent`（`vstChromaKey` 10 字段、手势追踪、手柄灵敏度、表情模拟、OpenXR `runtime` 切换与自动回退）、本机 IPC `pc_admin_registry` |
| `S05_S06` | `S05_S06_net_pc_clip_audio_abr_20261213_r01.pcapng` | 6,362 | 11 条 `ChangeConfigEvent`（剪贴板开关、桌面头部锁定音频、麦克风、声音输出 `hmd`/`pc`/`both`、自动码率）+ 2 条 `ClipboardUpdateEvent` |
| `S05_hmd` | `S05_net_hmd_res_vdisp_pch_disconnect_20261213_r01.pcapng` | 8,514 | 虚拟屏完整生命周期（`AddVirtualDisplay` → `StartDisplayStreaming` → `SetDisplayResolution` × 4 + `UpdateDisplayLayoutEvent` → `CloseDisplay` + `UpdateDisplayEvent`）、PCH 禁/启 2 轮（`PCHActiveEvent`）、头显主动断开（`DisconnectFromPeerDevice`）与长连接保活验证 |

> 全量 `protoc --decode` 核验结果：上述 7 个 pcapng 中 **未知 `event_type = 0`、未知 Protobuf 字段编号 = 0**；全部线上消息结构均命中 `xkeyC/pico-connect-linux/proto/` 定义，但存在多处语义、默认值、枚举取值、状态机时序及本地 IPC 边界差异（下文逐节标明）。

---

## 一、服务发现、手动 IP 直连与传输分帧规范（`S00` + `S01`）

### 1. 监听端口与局域网发现（`S00`）
- **双 TCP 监听端口**（`g0/ports_and_processes_snapshot.txt`、`g0/ps_service_startup_summary_sanitized.log:76-96`）：
  - 主服务监听 `0.0.0.0:0`（OS 分配动态端口，本次为 `52765`）；
  - 手动 IP 探测端口由 `manual_server.cpp:101` 独立监听（本次为 `52766`），通过本机 `ManualDetectInfoEvent` 上报给 UI 展示为 `<PC_IP>:52766`（`g0/vm_g0_guest_ready.png`、`s05_hmd_disconnected.png`）。
- **UDP 广播**（`S00` 40 包）：仅绑定并发送 **UDP `61537 -> 255.255.255.255:61537`**（VM 周期 500ms；UDP `61375`/`61735` 均为 0 包），载荷 61B 明文 `ps_service::BroadcastMessage { password: "PicoStreamingServiceDiscoveryBroadcast000", id: "xre_6vD2Lu88", port: 52765 }`。
- **mDNS 浏览**（`S00` IPv4/IPv6 各 14 包）：`PICO Streaming Service.Detector.exe` 绑定 UDP `5353`，按 VM 周期 1000ms 向 `224.0.0.251:5353` 与 `[ff02::fb]:5353` 发 `ANY _picoxrss2._tcp.local`。

### 2. 手动 IP 直连 19 字节探测协议（`S01_r01 f#304–312`）
- **线格式（非 Protobuf，纯 ASCII 单行单向文本）**：
  - 头显主动 TCP 连接 PC 的 `manual_server` 端口（`<HMD_IP>:43142 -> <VM_IP>:52766`）；
  - `f#307` 发送 19 字节：`68 6d 64 5f 76 4b 46 4a 47 56 4f 72 20 33 33 32 36 33 0a` = `"hmd_vKFJGVOr 33263\n"`；
  - 语法：`<remote_service_id><0x20><headset_tcp_port 十进制字符串><0x0A>`；
  - 头显发完立即 TCP FIN；PC 不回写任何应用层字节，提取 **TCP 对端源 IP + `remote_service_id` + `port`** 写入发现缓存后关闭短连接。
  - 边界实证（`g0/ps_service_startup_summary_sanitized.log:142-160`）：空连接直接关闭会导致官方解析出 `port=0` 并触发无效 `connect(peer_ip:0)`（WSA `10049`）；我方实现须严格校验 `remote_service_id` 非空且不等于本机 `service_id`、`1 <= port <= 65535`。

### 3. 反向 TCP 建连、分帧、重连头与双层连接模型（`S01_r01 f#311–339` + `S05_hmd f#7291–8514`）
- **全程明文无加密**（免登录/访客模式）：TCP 帧头 `[channel: u8][payload_len: be32][payload]`（最大 32 MiB）；Ch0 使用 `0x30` Request / `0x40` Response / `0x2000|(cmd&0x0FFF)` Notify；Switch 通道（Ch1 `"PICOConnect"`）为**裸 `ps_rpc::EventMessage` Protobuf**（无 `0x30`/`0x40`/`0x20C9` 外壳）。
- **反向建连与握手时序**（`S01_r01 f#311–339`，自 `52766` SYN 起全流程 89.4ms）：
  1. 收到 19B 后 `1.04ms`（`f#311`），PC 主动 TCP SYN 拨号 `<HMD_IP>:33263`（收发缓冲 2 MiB、DSCP `34`/AF41）；
  2. `f#315` `PC -> HMD`：17 字节重连头 `[0xFE][len=12]["PRC1"][8B random token]`；
  3. `f#316–322` 双向 Ch0 `REQ/RESP cmd=3001 (KEEP_ALIVE)`；
  4. `f#323` **`HMD -> PC`**（注意：TCP 虽由 PC 拨出，但 Ch0 服务建连由头显发起）：`REQ cmd=101 (CONNECT_PEER_SERVICE)`（`connection_id="lEn3BQ"`）→ `f#324` `PC -> HMD` `RESP Success`（`service_type=kStreamingServiceMRExternal`）；
  5. `f#325–333` 双向 Ch0 `REQ cmd=201 (PROCESS_SERVICE_REQUEST)` -> `AllocateSwitchChannelEvent`：PC 分配 `"PICOConnect": ch=1`；头显并行分配 **`"PICOConnect": ch=1`** 与 **`"PDC": ch=2`**（阶段 1 全程 `ch=2` 无业务帧）；
  6. `f#330` `PC -> HMD` Ch1：`ResetConnectPermissionEvent { reason: { result_code: 0x100003FD, description: "Init Connect Permission" }, state_type: Idle }`；
  7. `f#335` `HMD -> PC` Ch1：`ApplyConnectPermissionRequest { device_info, connection_type: kConnectionTcp, token: "<REDACTED_16DIGIT>" }`（访客模式头显仍附带 16 位数字串）→ `f#337` `PC -> HMD` `ApplyConnectPermissionResponse { Success, state_type: Idle, app_info, config_json_string }`（日志 `verify=0, token_matched=1`）；
  8. `f#339` `HMD -> PC` Ch1：`ConnectToExternalDeviceRequest`。
- **双层连接模型（`S05_hmd` 实证）**：
  - **底层传输/服务通道层（TCP + Ch0 `connection_id` + Switch 通道）**：持久存活；头显应用层断开后 **TCP 不断开**（`S05_hmd` 断开后 43.2s 内 0 FIN / 0 RST，双向 Ch0 `KeepAlive` 与 PC→HMD `ClockSync` 持续按 1 Hz 周期运行）；
  - **上层业务会话层（Ch1 `PICOConnect` 状态机：`Idle <-> Connecting <-> Connected`）**：由 `ConnectToExternalDevice` 与 `DisconnectFromPeerDevice` 切换。

---

## 二、无线确认弹窗状态机与握手字段差异（`S01`）

### 1. 无线确认弹窗全状态机（`confirmWirelessConnect=true`）
| 阶段 | 实证帧号 / 日志 | 精确 Ch1 RPC 报文与结果码 |
| :--- | :--- | :--- |
| **挂起等待确认** | `S01_r01 f#339`、`pico_connect_s01:9` | PC 状态切至 `kPICOConnectStateConnecting`，延迟发送 `ConnectToExternalDeviceResponse`，启动 `30.000s`（VM 时钟）确认定时器。 |
| **挂起期间头显重发** | `S01_r01 f#610–1004`（6 次） | PC 立即回 `ConnectToExternalDeviceResponse`（**不含 `config_json_str`**）：**`result_code = 268436484 (0x10000404)`**、`"Invalid Peer PICO Connect State"`、`state_type = Connecting`。 |
| **头显端主动取消** | `S01_r01 f#1286–1287`、`ps_service_s01:1207–1209` | 头显发 **`CancelWifiConnectConfirmRequest`**；PC **不回 `ConnectToExternalDeviceResponse`**，仅回发 **`UpdateDeviceStateEvent { state_type: Idle, config_json_string }`** 并关闭弹窗。 |
| **点击「拒绝」或 30s 超时** | 拒绝：`S01_r01 f#3876–3877`；超时：`f#1080–1081` 等多轮 | **两者线缆报文完全一致**：① `ConnectToExternalDeviceResponse { result_code: -1, "Failed", state_type: Idle, config_json_str }`；② `+0.1ms` 发 `UpdateDeviceStateEvent { state_type: Idle, config_json_string }`。 |
| **点击「同意连接」** | `S01_r02 f#86–87`、`ps_service_s01:5677–5682` | ① `ConnectToExternalDeviceResponse { result_code: 0(省略), "Success", state_type: Connected, config_json_str (此时新增 audio.bypass=false) }`；② `+1.4ms` 发 `UpdateGameEnvStateEvent { result_code: -1, "Failed" }`（单头显时不向目标头显发 `UpdateDeviceStateEvent`）。 |

### 2. `PICOConnectAppInfo`、`DeviceInfo` 与 `config_json_string` 对照 `xkeyC` 差异
- **`PICOConnectAppInfo` & `DeviceInfo`**（`S01_r01 f#324,337,3876` / `S01_r02 f#86`）：
  - `app_version_name = "20.6.7"`（3 段，非 `"20.6.7.8"`）、`app_version_code = 10`、`platform_type = "win32"`、`app_info.device_id` 未下发（`xkeyC` 填 PC UUID）；
  - `service_info.service_name` = PC 主机名（`xkeyC` 填 `"StreamingServiceExternal"`）；
  - `external_device_info`：服务层发 `os_type="Windows", device_version="Invalid"`，Electron 响应层发 `os_type="win32", device_version="10.0.19045"`。
- **`config_json_string`（5 个顶层对象：`audio`/`connect`/`desktop`/`game`/`virtualDisplays`）**：
  - 官方在同意连接（`S01_r02 f#86`）起新增 **`audio.bypass: false`**（`xkeyC` 缺失）；
  - **`game.vstChromaKey`**：未修改过前在初始握手中**省略**（`ap(undefined)` 返回 `undefined`）；一旦配置后仅发送 **10 字段**（**不含** `xkeyC` 额外塞入的 `"edgeSmoothing": true`）；
  - **`game.bodyTracker`**：14 个 `jointType` 相同，官方默认启用 8 个关节（`0,4,5,9,10,11,18,19` 为 `true`，`xkeyC` 全 `false`）；
  - **`virtualDisplays[]`**：`index.js:1806649` 核实元素结构为 `{ displayId, width, height, frameRate, positionX, positionY, rotation }`（Windows 上限 3 块、macOS 上限 2 块；`xkeyC` 始终发 `[]`）；
  - **`connect.verification` / `token`**：启动初始化为 `true / "invalid"`，访客模式上线后为 `false / ""`。

---

## 三、`ChangeConfigEvent` 全量配置映射规范（`S07` + `S08` + `S05_S06`）

- **通用规则**：共采集 41 条线上 `ChangeConfigEvent`（`S07` 18 + `S08` 12 + `S05_S06` 11），全部为**纯增量 JSON**，无应答帧；本地 `settings.json` 中的 `lab.*` 项在线缆上统一拍平至顶层 `"game"` 对象。

| 线缆 JSON 键 | UI 控件与取值范围 | UI → 线缆精确换算 / 枚举映射（pcap + `app.asar` 双重实证） | 代表实测帧号 | 对照 `xkeyC` 差异 |
| :--- | :--- | :--- | :--- | :--- |
| `desktop.sharpenRate` | 文字锐化 `0..100%`（默认 `0%`） | `ui < 95 ? ui / 100 : 0.95` | `S07 f#415` (`0.41`), `f#604` (`0`) | 一致 |
| `desktop.mipmapBias` | 抗闪烁强度 `-1.00..0.50`（默认 `-0.25`） | 1:1 透传并夹持 `[-1, 0.5]` | `S07 f#507` (`-0.05`) | `xkeyC` 硬编码 `-0.25` |
| `desktop.clipboard` | 跨端剪贴板开关（默认 `false`） | 布尔直传；开启后启动 PC 剪贴板监听 | `S05_S06 f#3033` (`false`), `f#3302` (`true`) | `xkeyC` 未实现推送 |
| `game.performancePanel` | 游戏串流性能面板开关 | 布尔直传 | `S07 f#119` (`true`), `f#229` (`false`) | 一致 |
| `game.asw` | 插帧（ASW）开关 | 布尔直传 | `S07 f#732` (`true`), `f#824` (`false`) | 一致 |
| `game.sharpenRate` | 图像锐化 `0..100%`（默认 `75%`） | `ui < 95 ? ui / 100 : 0.95` | `S07 f#1060` (`0.3`) | 一致 |
| `game.superResolution` | 视频超分开关 | 布尔直传 | `S07 f#1146` (`true`), `f#1342` (`false`) | 一致 |
| `game.gamma` | 伽马值 `0.50..1.50`（步进 `0.01`，默认 `1.00`） | 非 DP-VR：`wire = 0.9 * ui`；DP-VR：`wire = dpvrGamma` | `S07 f#1257` (`1.16 -> 1.044`) | 一致 |
| `game.colorMode` | 色彩增强 4 选下拉 | `关闭 -> "none"`（**联动同包下发** `gamma: 1.11 * 0.9`）；`自然 -> "default"`（默认）；`生动 -> "rec2020"`；`鲜艳 -> "hsv1_4"` | `S07 f#3042` (`"default"`) | **`xkeyC` 枚举错误**（非 DP-VR 误用 `"vivid"/"bright"/"natural"`） |
| `game.developerMode`、`alpha_extension`、`depth_extension` | PICOXR 开发者模式与 Alpha/Depth 开关 | 切总开关仅发 `developerMode`（全量快照中 `alpha_extension = !!developerMode && alpha`）；切子开关分别发 `alpha_extension` / `depth_extension` | `S07 f#2714,4659,4760,4876,4965,5055` | `xkeyC` 缺 `developerMode` 与动态切换 |
| `game.vstChromaKey` | VST 颜色透视模式 | 严格 **10 字段**：`enabled`、`algorithm`(默认 `3`)、`keyColor`(`[0,1]^3`)、`similarity`(`0..0.6`)、`smoothness`(`0.0001..0.3`)、`spill`(`0..1`)、`saturationGuard`(`0.02..1`)、`svWeight`(`0..1`)、`transparency`(`0..1`)、`historyColors`(≤10 项 `{keyColor,transparency}`) | `S08 f#258` (`enabled:true`), `f#538` (`enabled:false`) | **`xkeyC` 多发无效字段 `edgeSmoothing`** |
| `game.handTracking` | 手势追踪开关 | 布尔直传 | `S08 f#713,2444,2651` | 一致 |
| `game.controllerSensitivity` | 手柄灵敏度 `0..100%`（默认 `50%`） | `Math.round(0.5 * ui_pct)`（范围 `0..50`，默认 `25`） | `S08 f#2375` (`74%->37`), `f#2568` (`50%->25`) | `xkeyC` 硬编码 `25` |
| `game.faceTrackingMode` + `faceTrackingTransferProtocol` | 表情模拟 4 选下拉 | 成对下发：`关闭 -> (0,0)`、`面部追踪(FT) -> (1,0)`、`混合驱动(FT+Lipsync) -> (4,0)`、`兼容VRCFT -> (1,2)` | `S08 f#2790` (`1,0`), `f#2910` (`0,0`) | `xkeyC` 开启面捕恒设 `protocol=2` |
| `game.runtime` | OpenXR 运行时 2 选下拉 | `SteamVR -> "steamxr"`（默认）；`PICO XR -> "openxr"`；本机切换失败后自动发 `ChangeConfigEvent` 回滚 | `S08 f#3044` (`openxr`), `f#3189` (`steamxr`), `f#3192` (`openxr` 回滚) | `xkeyC` 无该字段 |
| `game.autoBitrate` | 通用/自动码率开关（注意归属 `"game"`） | 布尔直传 | `S05_S06 f#5811` (`false`), `f#6040` (`true`) | `xkeyC` 无单键增量下发 |
| `audio.desktopSpatialAudioEnabled` | 桌面串流头部锁定音频开关（默认 `true`） | 布尔直传 | `S05_S06 f#3981` (`false`), `f#4225` (`true`) | `xkeyC` 硬编码 `false` |
| `audio.mic` | 头戴麦克风开关（默认 `true`） | 布尔直传 | `S05_S06 f#4435` (`false`), `f#4664` (`true`) | 一致 |
| `audio.output` | 声音输出 3 选下拉（默认 `"both"`） | `仅头戴发声 -> "hmd"`、`仅电脑发声 -> "pc"`、`头戴和电脑同时发声 -> "both"` | `S05_S06 f#4945` (`hmd`), `f#5235` (`pc`), `f#5523` (`both`) | 一致 |

---

## 四、桌面剪贴板、虚拟屏全生命周期、PCH 与主动断开规范（`S05_S06` + `S05_hmd`）

### 1. 跨端剪贴板 `ClipboardUpdateEvent`（`S05_S06 f#3387, f#3547` + `index.js:1770220`）
- **线缆实证**：
  - `f#3387`（开启剪贴板 1.000s VM 周期后自动推送初始值 `"init_reset"`）：`01 00000030 12 14 "ClipboardUpdateEvent" 1a 18 12 0a "text/plain" 1a 0a "init_reset"`；
  - `f#3547`（写入 `"pico_clip_test_20261213"` 后推送）：`01 0000003d 12 14 "ClipboardUpdateEvent" 1a 25 12 0a "text/plain" 1a 17 "pico_clip_test_20261213"`；
  - **`index`（tag `1`）规则**：纯文本线缆包**未编码 tag `1`**（proto3 默认值 `0`，无自增序号）；Electron 日志 `clipboard changed: 36/48` 仅为本地 OS `GetClipboardChangeCount()` 变更计数，不上链。
  - **MIME 优先级与上限（`index.js:1770380`）**：`image/png`|`image/jpeg` → `("image/png", "", PNG bytes)`；`text/html` → `("text/html", plainText, UTF-8 HTML bytes)`；`application/rtf`|`text/rtf` → `("application/rtf", plainText, UTF-8 RTF bytes)`；否则 `("text/plain", plainText, b"")`；载荷均限制 `< 1,000,000` 字节；头显收到后无应用层回包。
  - **与 `xkeyC` 差异**：`xkeyC` (`session.rs:2943`) 仅打日志，未实现双向剪贴板读写。

### 2. 虚拟屏全生命周期与分辨率切换（`S05_hmd f#5182–6365`）
1. **添加虚拟屏（`f#5182 -> f#5222 -> f#5223`）**：
   - `HMD -> PC` `AddVirtualDisplayRequest { request_id: "4da9yAdL", frame_rate: 90 }`；
   - PC 创建 `\\.\DISPLAY2`（`display_id="371097774"`, `display_type=kDisplayTypePICOVirtual(2)`, `display_name="PICODisplay0"`, `refresh_rate_khz=90` 单位为 Hz, `origin_x=1280, origin_y=0`, 默认 `2560x1440`, 暴露 4 档 16:9 分辨率 `[3840x2160, 3200x1800, 2880x1620, 2560x1440]` + 末尾重复 1 条 `2560x1440`）；
   - PC 严格按序发送：**① `AddVirtualDisplayResponse`（`f#5222`）→ ② `+0.1ms` `UpdateDisplayEvent { add_flag: true, display_info }`（`f#5223`）**（官方未发 `PCHWindowMapEvent`；`xkeyC` 未发 `UpdateDisplayEvent`）。
2. **自动起流尝试与无 GPU 边界（`f#5265 -> f#5280`）**：
   - 头显 `+125.4ms` 主动发 `StartDisplayStreamingRequest { display_id: "371097774", 2560x1440@90Hz, bitrate_kbps: 54613 }`；
   - `Remote Control.exe` 对 `PICODisplay0` Desktop Duplication 采帧成功，但 `PICO Streaming Service.exe` 在 `video_encoder_windows.cpp:95` 拒绝 `Microsoft Basic Render Driver (0x1414:0x008c)`（HEVC 与回退 H.264 均报 `Invalid Encoder`，未发生软件编码回退），回滚 `MediaSession`、不下发 `SetStreamingSessionParamRequest`，线上直接回 `StartDisplayStreamingResponse { result_code: 268436487 (0x10000407), "Invalid Streaming Content Param" }`；随后 `StopDisplayStreamingRequest` 仅走本地 Named Pipe 销毁采集任务。
   - 头显 `DesktopStreamingHmdEvent`（`f#5445`）由单屏更新为 `display_names: ["<REDACTED_PC_HOSTNAME>", "PICODisplay0"]`、`display_id: ["280461964", "371097774"]`。
3. **4 次切换虚拟屏分辨率（`f#5818–6094`）**：
   - 依次切换 `2880x1620`（`f#5818/5819/5821`）→ `3200x1800`（`f#5913/5914/5917`）→ `3840x2160`（`f#6018/6019/6021`）→ `2560x1440`（`f#6092/6093/6094`）；
   - **固定三帧时序**：`HMD -> PC` `SetDisplayResolutionRequest { request_id, display_id, resolution { w, h, scale: 1 } }` → `PC -> HMD` `+14.6–22.6ms` `SetDisplayResolutionResponse { Success, display_id, resolution }` → `PC -> HMD` **`+28.6–33.2ms` `UpdateDisplayLayoutEvent { display_info: [仅变更屏单项, origin_x: 1280, current_resolution: 新分辨率, scale: 1] }`**（注意即使 Windows DPI 变为 `1.25`/`1.5`，线上 `DisplayInfo.scale` 仍报 `1`）；
   - 本次无活跃视频流，线上未触发 `ChangeDisplayStreamingParamRequest` / 流重建（活跃流切分辨率行为留待阶段 2 GPU 直通验证）；
   - **与 `xkeyC` 差异**：`xkeyC` (`session.rs:2725`) 仅空桩回 OK，未调分辨率亦未发 `UpdateDisplayLayoutEvent`。
4. **关闭虚拟屏（`f#6311 -> f#6320 -> f#6322`）**：
   - `HMD -> PC` `CloseDisplayRequest { request_id: "sVwMTQo4", display_id: ["371097774"] }` → `PC -> HMD` `+53.2ms` `CloseDisplayResponse { Success, display_id: ["371097774"] }` → `PC -> HMD` **`+5.8ms` `UpdateDisplayEvent { add_flag: false (proto3 省略), display_info }`（`f#6322`）** → `f#6365` 头显 `DesktopStreamingHmdEvent` 恢复单屏；
   - **与 `xkeyC` 差异**：`xkeyC` (`session.rs:2700`) 未补发 `UpdateDisplayEvent(add_flag=false)`。

### 3. PCH 键鼠反控禁/启非对称交互（`S05_hmd f#6463–7246` + `S01_r02 f#100–101`）
- 2 轮完整「禁用 -> 恢复」全程均为 `PCHActiveEvent`（**0 条 `PCHEnableEvent` / `PCHRequestEvent`**），呈现明确**非对称确认规则**：
  - **禁用（`active=false`）**：`HMD -> PC` 发 `DynamicCommandEvent("kbd_forward_off")` + **`PCHActiveEvent`（0 字节 contents，`active=false` 省略，`f#6464`/`f#7215`）**；PC 执行 `LeaveHmdControl`（恢复采集光标、释放拦截），**不回显 `PCHActiveEvent`**。
  - **恢复（`active=true`）**：`HMD -> PC` 发 `DynamicCommandEvent("kbd_forward_off")` + **`PCHActiveEvent { active: true }`（2 字节 `08 01`，`f#6534`/`f#7244`）**；PC 执行 `EnterHmdControl` 后 **`+0.8–1.2ms` 原样回显 `PCHActiveEvent { active: true }`（`f#6535`/`f#7246`）**。
- **反控输入帧格式（`S07`/`S08`/`S05_hmd`）**：
  - 鼠标点击（18B/16B）：`InputDeviceEvent { type: kInputDeviceMouse, down: true|false, relative: {}, absolute: { x, y } }`；
  - 鼠标滚轮（13B）：`InputDeviceEvent { type: kInputDeviceMouse, keycode: 101, relative: { y: -100|-200|200 }, absolute: {} }`；
  - 重置键盘（4B，`S01_r02 f#138`、`S05_hmd f#5298,6310`）：仅在 `kbd_forward` 由 `on -> off` 边沿翻转时由 PC 发 `InputDeviceEvent { relative: {}, absolute: {} }`（`22 00 2a 00`）。
- **与 `xkeyC` 差异**：`xkeyC` 未处理 `HMD -> PC` 主动发来的 `PCHActiveEvent`。

### 4. `DynamicCommandEvent` 线缆与本地 IPC 边界汇总（`S01` + `S07` + `S08` + `S05_S06` + `S05_hmd`）
- **线缆 `HMD -> PC`**：
  1. `streaming_qos_sample`（JSON，1 Hz 推送：`{"command":"streaming_qos_sample","final_rx_kbps":...,"statistic":"instant","window_ms":0,"sample_time_ms":...,"connection_type":"wifi"}`），无活跃流时服务端记 `drop streaming_qos_sample without streaming session`；
  2. `"show_desktop_share_notification"`（纯字符串，建连瞬间触发桌面共享通知）；
  3. `"kbd_forward_on"` / `"kbd_forward_off"`（纯字符串）：全部 41/41 条 `PC -> HMD` `ChangeConfigEvent` 发出后 `3.2–7.6ms`（1 RTT），头显均会回发 1 条当前 `kbd_forward_*` 状态（无额外伴随帧；`S07 f#2906` 证实在无 `ChangeConfigEvent` 下头显也可主动翻转）；客户端按幂等状态机处理，仅在 `on -> off` 边沿发 4B 重置键盘帧；
  4. `"take_over_keyboard_mouse"` / `"take_over_keyboard_mouse_off"`（`index.js:1840800` 核实，阶段 1 未触发）。
- **纯本机 Named Pipe IPC（不上 TCP 线缆）**：`pc_admin_registry` / `pc_admin_registry_result`（含 `op="set_openxr_active_runtime"`）、`pc_steamvr_result`（`install_driver`/`uninstall_driver`）、`pc_steamvr_helper_event`、`pc_upload_streaming_logs`。

### 5. 头显主动断开与状态清理（`S05_hmd f#7291–8514`）
- **线缆报文**：`f#7291` `HMD -> PC` `DisconnectFromPeerDeviceRequest { reason: { description: "Disconnect" }, connection_type: kConnectionTcp }` → `+0.4ms` `f#7294` `PC -> HMD` `DisconnectFromPeerDeviceResponse { result: Success }`（服务层直接响应并置状态为 `kPICOConnectStateIdle`）。
- **断开后行为**：
  - Ch1 无 `UpdateDeviceStateEvent` / `ResetConnectPermissionEvent` / `ReleaseSwitchChannelEvent`，且进入 `Idle` 后服务拒绝向头显转发 `InputDeviceEvent`（防 `invalid state_type`）；
  - **TCP 连接保持不断开**，Ch0 `KeepAlive` + `ClockSync` 持续保活（实测持续 43.2s 至抓包结束），供下次 `ConnectToExternalDeviceRequest` 直接复用；
  - PC 本地执行 `UnloadHmdControl`、恢复物理屏隐私态与主屏、重置 UI 至「等待头戴接入」。

---

## 五、登录、账号同步与登录后设备发现机制（`app.asar` 静态实证）

- **登录方式（外部浏览器 SSO + 自定义协议回调 + PKCE 换票）**：
  - 拉起系统默认浏览器访问：`https://sso.picoxr.com/passport?service=https://pico-streaming-sso.picoxr.com/`；
  - 浏览器重定向至自定义 URL Scheme：`pico-connect-sw://login-callback?code_challenge=<...>&code_verifier=<...>&ticket=<...>`；
  - 主进程 `axios` 调用 `POST https://pico-streaming-sso.picoxr.com/passport/user/login_by_verify_ticket/?aid=436101`（Header `sdk-version: 2`，Form `language=en&need_bind_mobile=0&scene=pkce_login&code_challenge=...&code_verifier=...&verify_ticket=...`），取响应头 `x-tt-token`（加密存储）与 JSON `user_id`/`user_id_str`；再调用 `GET https://pico-streaming-sso.picoxr.com/passport/account/info/v2/`（Header `x-tt-token`）拉取 `user_id_str`、`name`、`avatar_url`。退出登录仅清本地存储并切回访客态，不调云端接口。
- **向服务同步账号与同账号发现机制**：
  - 官方 `v20.6.7.8` **不发送 `UpdateAccountLoginInfoEvent`**，而是经 `ChangeConfigEvent` 同步 `{"connect":{"autoConnect":true,"verification":true,"token":"<user_id_str>"}}`（并触发 `RemoteConfigUserIdUpdateRequest({"userId":"<user_id_str>"})`）；
  - 静态 JS 源码与运行时日志中**无云端设备列表、云端信令、WebSocket 或 STUN/TURN 打洞**，登录后设备发现仍走纯局域网三通道（UDP `61537` / mDNS `5353` / 手动 `52766`）；
  - 同账号校验（Private Access）在局域网 TCP `ApplyConnectPermission` RPC 中由服务本地比对 `connect.verification` 与 `connect.token == user_id_str`（登录同账号后按源码逻辑免无线确认弹窗直连；`PICO Streaming Service.exe` 原生二进制登录后是否额外发起未在 `g0`/`s01` 出现的外联未实测）。

---

## 六、面向方案 3 首版开发的实施边界（阶段 1 已实证 vs 阶段 2 待验证）

### 1. 阶段 1 已 100% 实证、可直接开工实现的模块
1. **发现与传输核心（`pico-agent`）**：UDP `61537` 广播、mDNS `_picoxrss2._tcp.local.`、手动 IP 19B ASCII `manual_server` 短连接监听 + 反向 TCP 拨号、17B `PRC1` 重连头、明文 `[ch:u8][len:be32]` 分帧、Ch0 RPC（`KeepAlive`/`ClockSync`/`ConnectPeerService`/`AllocateSwitchChannel`）与双层连接保活架构。
2. **访客免登录建连与无线确认弹窗状态机**：`ResetConnectPermission` → `ApplyConnectPermission` → `ConnectToExternalDevice`（完整挂起/重发 `0x10000404`/头显取消 `CancelWifiConnectConfirmRequest`/拒绝或 30s 超时 `-1` + `UpdateDeviceStateEvent`/同意 `0` + `UpdateGameEnvStateEvent`）→ `DisconnectFromPeerDevice` 清理链路；以及基于 `user_id_str` 的同账号本地校验机制。
3. **GPUI 全量设置页与 `ChangeConfigEvent` 增量同步引擎**：本文第三节全部 19 组配置项的精确 JSON 键、数值换算（`gamma × 0.9`、`controllerSensitivity × 0.5`、`sharpenRate` 0.95 上限）、4 档 `colorMode`（含 `"none"` 联动 `gamma`）、10 字段 `vstChromaKey`（无 `edgeSmoothing`）、4 档表情模拟 `(mode, protocol)`、`runtime` 本地 OpenXR 切换与失败回滚、`developerMode` / `alpha_extension` / `depth_extension` 与音频/ABR 开关。
4. **桌面控制面与剪贴板/PCH 状态机**：`ClipboardUpdateEvent` 双向同步（含 4 类 MIME 与 `< 1MB` 限制、`index=0`）、`AddVirtualDisplay` / `SetDisplayResolution` / `CloseDisplay` 完整响应与 `UpdateDisplayEvent` / `UpdateDisplayLayoutEvent` 补发时序、`PCHActiveEvent` 非对称确认（`true` 回显、`false` 不回显）与 `InputDeviceEvent` 鼠标/滚轮/键盘重置、`DynamicCommandEvent`（`kbd_forward_*` / `streaming_qos_sample` / `show_desktop_share_notification`）。
5. **音频基线参数**：`S01` `ps_service` 日志已实证桌面建流默认音频参数为双向 `kPcm / 2ch / 16-bit / 48000Hz / kDynamic`（发送 ch2、接收 ch3），与 `xkeyC` 已验证 PCM 封装一致。

### 2. 明确留待阶段 2（GPU 直通或物理直连实机）补证的协议项
1. **活跃媒体会话与 ABR 动态调码率机制（须 GPU 直通）**：`SetStreamingSessionParamRequest` 完整桌面/VR 字段、`SessionParam.udp_probe` / `UdpProbeSession` UDP 探针报文格式、`AbrSessionRuntime` 如何消费 1 Hz `streaming_qos_sample` 与 UDP 探针动态升降码率、活跃视频流下 `SetDisplayResolution` 触发的 `ChangeDisplayStreamingParamRequest` / 流重建时序、真实桌面 HDR 元数据/SEI 与桌面空间音频活跃多声道/位姿字段。
2. **QUIC 传输模式（`lab.quic=true`，`S02` 未录）**：QUIC 生效阶段（控制面还是媒体面）、UDP 端口、ALPN、TLS 1.3 证书策略及多流映射。
3. **USB CSP 透传与 DP-PCVR 物理直连（`S04` 未录 + 须物理 DP 输出）**：官方 Windows USB 枚举/控制请求/Bulk 队列及 DP 模式切换防卡死时序、`dpMode` 1/2/3 与 457-bit 逐眼元数据实机校验。
4. **独立 OpenXR（`openxr_runtime.proto`）与 MR/空间应用实机起流（须 GPU 直通）**：`StartOpenXRStreaming` / `StopOpenXRStreaming` / `UpdateOpenXrAppEvent`、`StartSpatialStreaming`、视频帧 `AlphaBlend`/`Depth`/`PassthroughLayers` 编码打包、`kDisplayTypeWindow = 3` 选窗口枚举/真起流、以及 SteamVR 应用列表与 VR 内叠加设置同步。
5. **非协议层的本机 Wayland/`niri` 能力边界（已实测纠偏）**：`niri` 当前缺少虚拟输出（`#3800` OPEN）、`InputCapture`（`#823` OPEN）、`RemoteDesktop`（`#390` OPEN）及多路 Portal ScreenCast 缺陷（`#2302` OPEN）；**但本机 `/usr/bin/niri 26.04` 与 `YaLTeR/niri` 上游已原生支持 `output "..." { drm-lease }` 配置项与热重载动态出租非 `non-desktop` DP 口（无需打补丁）**。

---

## 七、附录：阶段 1 线缆二进制头、Protobuf 字段编号与枚举整数值对照表

> 数据来源说明：本节全部协议字节布局、Protobuf 数字 tag、枚举整数值、mDNS 服务名与 `bodyTracker` 关节编号，均提取自阶段 1 自采 30,534 包实测记录（经 `tshark` 与 `protoc --decode_raw` 一手核验）并由本地洁净室归档 `archive/v1-m1` 回填，使本规格书自包含；未在阶段 1 实测包中出现的字段不列入本表。

### 1. mDNS 服务类型与局域网发现补充常数
- **UDP 广播端口与校验口令**：端口 `61537`（广播至 `255.255.255.255:61537`），`BroadcastMessage`：`1: string password = "PicoStreamingServiceDiscoveryBroadcast000"`，`2: string id`（如 `"xre_6vD2Lu88"`），`3: uint32 port`（主 TCP 端口，如 `52765`；12 字节 `id` 下编码长度固定为 61 字节）。
- **mDNS 服务类型**：`_picoxrss2._tcp.local.`（UDP `5353` 多播地址 `224.0.0.251:5353` 与 `[ff02::fb]:5353`，阶段 1 `S00` 实测捕获到 PC 端周期发送 DNS `ANY _picoxrss2._tcp.local.` 查询）。
- **手动探测单行上限与校验**：`<remote_service_id><0x20><port><0x0A>`（允许兼容剔除行尾可选 `\r`，单行总长不超过 `256` 字节，`remote_service_id` 为非空可见无空白 ASCII 且不等于本机 `service_id`，`1 <= port <= 65535`）。
- **默认版本常数（`S01_r01` 实测）**：`service_version = "2.5.6.7"`，`app_version_name = "20.6.7"`，`app_version_code = 10`。

### 2. Ch0（`channel = 0x00`）三种包头与内置命令载荷布局

Ch0 外层仍为标准 TCP 多路复用帧 `[0x00][payload_len: be32][ch0_data]`，`ch0_data` 按首字节区分三种格式：

| 包类型 | 首字节特征 | 精确字节布局 |
| :--- | :--- | :--- |
| **Request** | `ch0_data[0] == 0x30` | `[0x30]` + Protobuf `Ch0RequestEnvelope { 1: uint32 cmd, 2: uint32 seq, 3: bytes payload }` |
| **Response** | `ch0_data[0] == 0x40` | `[0x40]` + Protobuf `Ch0ResponseEnvelope { 1: uint32 seq, 2: int32 error_code, 3: bytes payload }` |
| **Notify** | `(ch0_data[0] & 0xF0) == 0x20` | `[be16(0x2000 \| (cmd & 0x0FFF))]` + `payload`（2 字节大端头，如 `cmd=201` 为 `0x20C9`） |

**Ch0 已实证命令号与载荷 Protobuf 字段 tag**：

| 命令号 `cmd` | 命令名 | 请求 / 响应载荷字段 tag |
| :---: | :--- | :--- |
| `101` | `CONNECT_PEER_SERVICE` | **Request**：`1: DeviceInfo device_info`, `2: ServiceInfo service_info`, `3: string connection_id`, `4: string session_token`<br>**Response**：`1: RpcResult result`, `2: DeviceInfo device_info`, `3: ServiceInfo service_info`, `4: string connection_id`, `5: string session_token` |
| `201` | `PROCESS_SERVICE_REQUEST` | **Request**：外层为 `EventMessage { 2: string event_type = "AllocateSwitchChannelEvent", 3: bytes contents }`，内层 `AllocateSwitchChannelEvent { 1: string service_name, 2: uint32 channel_id }`（实测 `"PICOConnect" -> 1`，头显额外发 `"PDC" -> 2`）<br>**Response**：`ProcessServiceResponse { 3: RpcResult result }` |
| `3001` | `KEEP_ALIVE` | **Request & Response** 同构 `KeepAliveMessage`：`1: uint64 timestamp_ms`, `2: string service_id`, `3: string connection_id`（`101` 完成前为空省略）, `4: string service_version` |
| `3002` | `CLOCK_SYNC` | **Request** `ClockSyncRequest`：`1: uint32 seq`, `2: uint64 client_send_us`（`t1`）<br>**Response** `ClockSyncResponse`：`1: uint32 seq`, `2: uint64 client_send_us`（`t1`）, `3: uint64 server_recv_us`（`t2`）, `4: uint64 server_send_us`（`t3`）<br>**四时间戳 NTP 公式**（客户端在 `t4 = client_recv_us` 收到响应，用 `i128` 中间运算防溢出）：<br>`offset_us = ((t2 - t1) + (t3 - t4)) / 2`（正值表示对端时钟领先本机时钟），`wire_rtt_us = max(0, (t4 - t1) - (t3 - t2))` |

### 3. 枚举整数值与结果码实测表

- **RPC 结果码 `RpcResult.result_code`**：
  - `0`：成功（proto3 线缆省略 tag 1，`description = "Success"`）
  - `-1`：通用失败（`description = "Failed"`）
  - `0x100003FD`（`268436477`）：`"Init Connect Permission"`
  - `0x10000404`（`268436484`）：`"Invalid Peer PICO Connect State"`
  - `0x10000407`（`268436487`）：`"Invalid Streaming Content Param"`
- **`ServiceType`**：`0 = Default`，`1 = StreamingServiceMrExternal`（`kStreamingServiceMRExternal`）
- **`ConnectionType`**：`0 = Unknown`，`2 = Tcp`（`kConnectionTcp = 2`）
- **`PicoConnectState`（`state_type`）**：`0 = Unknown`，`1 = Idle`，`2 = Connecting`，`3 = Connected`
- **`DisplayType`**：`0 = Unknown`，`1 = Physical`，`2 = PicoVirtual`（`kDisplayTypePICOVirtual`），`3 = Window`（`kDisplayTypeWindow`）
- **`BatteryDeviceType`**：`0 = Unknown`，`1 = Head`，`2 = HandController`
- **`HandSide`**：`0 = Unknown`，`1 = Left`，`2 = Right`
- **`InputDeviceType`**：`0 = Keyboard`，`1 = Mouse`（滚轮事件 `keycode = 101`）

### 4. 共用子结构与 Ch1（`"PICOConnect"` 裸 `EventMessage`）全部实证消息字段 tag 表

Switch 控制通道（实测 `channel = 1`）直接承载裸 `EventMessage`：
- `EventMessage`：`2: string event_type`（事件名字符串，如 `"ClipboardUpdateEvent"`），`3: bytes contents`（对应内层 Protobuf 序列化字节）。

| 消息 / 子结构名 | 授权阶段 | 实测 Protobuf 字段定义（`tag: type name`） |
| :--- | :---: | :--- |
| `RpcResult` | 共用 | `1: int32 result_code`, `2: string description` |
| `DeviceInfo` | 共用 | `1: string device_id`, `2: string device_name`, `3: string device_os_type`, `4: string device_version` |
| `ServiceInfo` | 共用 | `1: string service_id`, `2: string service_name`, `3: string service_version`, `4: int32 service_type` |
| `PICOConnectAppInfo` | 共用 | `1001: int32 app_version_code`, `1002: string app_version_name`, `2001: string platform_type`, `2002: string platform_version_name`, `3001: string cpu_model`, `3002: string memory_size`, `3003: string graphics_card` |
| `DisplayResolution` | 共用 | `1: float width`, `2: float height`, `3: double scale`（实测恒发 `1.0`） |
| `DisplayInfo` | 共用 | `101: string display_id`, `102: int32 display_type`, `103: string display_name`, `104: uint32 refresh_rate_khz`（线缆实测单位为 Hz）, `105: bool main_display`, `106: bool connected`, `107: bool capturable`, `201: float origin_x`, `202: float origin_y`, `203: DisplayResolution current_resolution`, `204: repeated DisplayResolution resolution_list`, `205: int32 rotation_clockwise_degree` |
| `DisplayStreamingParam` | 共用 | `101: string display_id`, `201: DisplayResolution resolution`, `202: uint32 frame_rate`, `203: uint32 bitrate_kbps`, `301: RpcResult reason`, `302: DisplayResolution capture_resolution` |
| `ResetConnectPermissionEvent` | PreAuth | `1: RpcResult reason`, `101: int32 state_type` |
| `ApplyConnectPermissionRequest` | PreAuth | `101: DeviceInfo device_info`, `102: int32 connection_type`, `201: string token` |
| `ApplyConnectPermissionResponse` | PreAuth | `101: RpcResult result`, `102: DeviceInfo external_device_info`, `103: int32 connection_type`, `104: int32 state_type`, `201: PICOConnectAppInfo app_info`, `202: string config_json_string` |
| `ConnectToExternalDeviceRequest` | PreAuth | `1: DeviceInfo external_device_info`, `2: int32 connection_type`, `3: string local_address`, `4: string peer_address`, `5: bool is_only_km_reverse_control`, `101: DeviceInfo hmd_device_info`, `102: PICOConnectAppInfo app_info` |
| `ConnectToExternalDeviceResponse` | PreAuth | `1: RpcResult result`, `101: DeviceInfo hmd_device_info`, `102: DeviceInfo external_device_info`, `103: int32 connection_type`, `201: int32 state_type`, `202: string config_json_str` |
| `CancelWifiConnectConfirmRequest` | PreAuth | `1: DeviceInfo external_device_info`, `2: int32 connection_type` |
| `UpdateDeviceStateEvent` | PreAuth | `101: DeviceInfo hmd_device_info`, `102: DeviceInfo external_device_info`, `103: int32 connection_type`, `104: int32 state_type`, `202: string config_json_string` |
| `UpdateGameEnvStateEvent` | PreAuth | `101: RpcResult result` |
| `DisconnectFromPeerDeviceRequest` | PreAuth | `101: DeviceInfo hmd_device_info`, `102: DeviceInfo external_device_info`, `103: int32 connection_type`, `201: RpcResult reason` |
| `DisconnectFromPeerDeviceResponse` | PreAuth | `1: RpcResult result`, `101: DeviceInfo hmd_device_info`, `102: DeviceInfo external_device_info`, `103: int32 connection_type` |
| `ChangeConfigEvent` | Auth | `101: string config_json_string` |
| `ClipboardUpdateEvent` | Auth | `1: uint32 index`（恒 `0` 省略）, `2: string mime_type`, `3: string text`, `4: bytes data` |
| `StartDisplayDetectRequest` | Auth | `101: string request_id` |
| `StartDisplayDetectResponse` | Auth | `101: string request_id`, `102: RpcResult result`, `201: repeated DisplayInfo display_infos` |
| `AddVirtualDisplayRequest` | Auth | `101: string request_id`, `201: uint32 frame_rate` |
| `AddVirtualDisplayResponse` | Auth | `101: string request_id`, `102: RpcResult result`, `201: DisplayInfo display_info` |
| `UpdateDisplayEvent` | Auth | `101: bool add_flag`, `201: DisplayInfo display_info` |
| `StartDisplayStreamingRequest` | Auth | `101: string request_id`, `102: repeated DisplayStreamingParam streaming_params` |
| `StartDisplayStreamingResponse` | Auth | `101: string request_id`, `102: RpcResult result`, `201: repeated DisplayStreamingParam streaming_params` |
| `SetDisplayResolutionRequest` | Auth | `101: string request_id`, `201: string display_id`, `202: DisplayResolution resolution` |
| `SetDisplayResolutionResponse` | Auth | `101: string request_id`, `102: RpcResult result`, `201: string display_id`, `202: DisplayResolution resolution` |
| `UpdateDisplayLayoutEvent` | Auth | `101: repeated DisplayInfo display_info` |
| `CloseDisplayRequest` | Auth | `101: string request_id`, `201: repeated string display_id` |
| `CloseDisplayResponse` | Auth | `101: string request_id`, `102: RpcResult result`, `201: repeated string display_id` |
| `DesktopStreamingHmdEvent` | Auth | `1: string wireless_channel`, `2: string wireless_rssi`, `3: string wireless_speed`, `4: string wireless_frequency`, `10: string usb_type`, `11: string usb_speed`, `12: repeated string display_names`, `13: repeated string display_id` |
| `DeviceBatteryVolumesEvent` | Auth | `1: repeated DeviceBatteryVolume device_battery_volume`；子项 `DeviceBatteryVolume`：`1: int32 device_type`, `2: int32 hand_side`, `3: bool active`, `4: uint32 battery_percent` |
| `PCHActiveEvent` | Auth | `1: bool active`, `2: bool show_cursor` |
| `InputDeviceEvent` | Auth | `1: int32 device_type`, `2: int32 keycode`, `3: bool down`, `4: Point2D relative`, `5: Point2D absolute`；子项 `Point2D`：`1: float x`, `2: float y` |
| `DynamicCommandEvent` | Auth | `1: string command` |
| `GetSteamVRStateRequest` | Auth | `101: string request_id` |
| `GetSteamVRStateResponse` | Auth | `101: string request_id`, `102: RpcResult result`, `201: int32 state` |
| `UpdateSteamVRStateEvent` | Auth | `101: int32 steamvr_state` |
| `XRShellInputButtonEvent` | Auth | `201: int32 button` |

### 5. `config_json_string` 补充常数
- **`game.bodyTracker` 默认 14 关节列表**：元素结构 `{ "enableFlag": bool, "jointType": u32 }`，14 个 `jointType` 依次为 `[0, 1, 2, 4, 5, 9, 10, 11, 16, 17, 18, 19, 20, 21]`，其中默认 `enableFlag = true` 的 8 个关节为 `0, 4, 5, 9, 10, 11, 18, 19`，其余 `1, 2, 16, 17, 20, 21` 默认 `false`。
- **`game.alpha_extension` 与 `game.depth_extension`**：全量与增量线缆 JSON 键名固定为下划线 `"alpha_extension"` 与 `"depth_extension"`；在全量 `config_json_string` 投影时计算 `"alpha_extension": developerMode && alpha`、`"depth_extension": developerMode && depth`。
- **`connect` 对象线缆键名**：`autoConnect`、`autoKmReverseControl`、`confirmWirelessConnect`、`token`、`verification`。
