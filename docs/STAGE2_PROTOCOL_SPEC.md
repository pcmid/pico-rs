# PICO Connect v20.6.7（PICO Space Pro）阶段 2 无线桌面、VR 双目出画与 90 Hz 追踪协议实证规格书

本文档将阶段 2 硬件镜像零丢包实机抓包（`S09` 活跃桌面串流 / 多屏 / 切分辨率 / UDP 探针，`S10` + `S10b` 活跃 VR 双目视频流 / 90 Hz 6DoF / 眼追 / 26 关节手势 / 52 维面捕 / 优雅退出切换）合并归档为洁净室、100% 脱敏的线缆协议事实依据。所有字节偏移、大小端、Protobuf 数字 tag、枚举整数值、编码参数与状态机时序均直接核实自实测样本，增量衔接 [docs/STAGE1_PROTOCOL_SPEC.md](STAGE1_PROTOCOL_SPEC.md)。

---

## 零、实测样本总览与洁净室边界声明

### 1. 抓包样本与 TCP 按序重组核验（全部已 100% 脱敏）

| 样本场景 | 总包数 / 字节量 | 丢包 | 覆盖动作与配置 | TCP `seq` 重组完整性核验 |
| :--- | :---: | :---: | :--- | :--- |
| **`S09` 桌面串流与多屏切分辨率** (`S09_desktop.pcapng`) | `47,629` 包<br>`91,695,761 B`<br>(`200.32s`) | `0` | 物理主屏 `3840x2160@60Hz` HEVC 起流 → 2 次活跃流切分辨率（`2560x1600@60Hz` ↔ `3840x2160@60Hz`）→ 动态新增虚拟屏 `PICODisplay0` 双屏并行（`2560x1440@90Hz` → `3840x2160@90Hz`）→ 逆向 `0xbd 0x01` 按需 IDR → 5 轮 `"PUPB"` 单播 UDP 探针 → 双向 48 kHz PCM 音频 → 头显主动断开后长连接保活 | 主连接 `<PC_IP>:<pc_port> <-> <HMD_IP>:33263`：<br>• `PC->HMD`：`72,928,045 B`（`gaps=0`，`6,718` 个多路复用帧，尾部残留 `0 B`）<br>• `HMD->PC`：`15,599,428 B`（`gaps=0`，`9,548` 个多路复用帧，尾部残留 `0 B`） |
| **`S10` VR 双目出画与 6DoF / 眼追** (`S10_vr_6dof.pcapng`) | `144,645` 包<br>`544,744,828 B`<br>(`253.51s`) | `0` | `handTracking: false`、`faceTrackingMode: 0`；桌面起流 → 拉起 SteamVR → 60 Mbps 双目独立通道 H.264 出画（`960x960` AADT）→ 休眠唤醒触发双目 `0xbd 0x01` IDR → 活跃 90 Hz 6DoF 与眼追 → PC 主动断开并在 `500.8 ms` 后后台自动重连完成全套 Ch0/Ch1 握手 | 连接 `#0`：<br>• `PC->HMD`：`505,859,156 B`（`gaps=0`，`19,325` 帧，残留 `0 B`）<br>• `HMD->PC`：`24,570,497 B`（`gaps=0`，`28,592` 帧，残留 `0 B`）<br>连接 `#1`：<br>• `PC->HMD`：`11,757 B`（`250` 帧）；`HMD->PC`：`10,876 B`（`248` 帧） |
| **`S10b` 26 关节手势、52 维面捕与优雅退回桌面** (`S10b_hand_face.pcapng`) | `213,546` 包<br>`828,043,292 B`<br>(`180.0+s`) | `0` | `handTracking: true`、`faceTrackingMode: 1`；桌面起流 → 拉起 SteamVR → 先左手张开/握拳/捏合 → 再右手同套动作 → 双手移动转腕 → 眨眼/扫视/张嘴笑 → 优雅退出 VR 切回桌面流 → 头显主动断开 | 主连接：<br>• `PC->HMD`：`755,940,914 B`（`gaps=0`，`22,765` 帧，残留 `0 B`）<br>• `HMD->PC`：`51,860,813 B`（`gaps=0`，`53,430` 帧，残留 `0 B`） |

- **实验端点（敏感信息已全部脱敏）**：
  - **PC 端**：`<PC_IP>`，桌面端官方 `PICO Connect v20.6.7.8`（Switch 传输层版本 `"2.5.6.7"`），`device_id="<REDACTED_PC_UUID>"`，主机名 `"<REDACTED_PC_HOSTNAME>"`，物理主屏 `<REDACTED_PHYSICAL_DISPLAY>`（`3840x2160@60Hz`，`display_id="359063537"`）与运行期虚拟屏 `PICODisplay0`（`display_id="371094729"`）。
  - **头显端**：`<HMD_IP>:33263`，PICO Space Pro（代号 `swan` / `Android`，`app_version_code=2006007000`，`app_version_name="20.6.7"`），`device_id="<REDACTED_HMD_SN>"`，账号标识 `"<REDACTED_ACCOUNT_UID>"`。

### 2. 未实测项与不推测边界声明
1. **未开机物理手柄字段**：`S10` 与 `S10b` 抓包期间物理 VR 手柄未开机；`DevicePoseEvent` 中左右手柄 `(type=2, idx=1)`、`(type=2, idx=2)` 条目始终不含 `field 3 (is_valid)` 且 `field 5 / 6` 为空串；`ControllerButtonEvent` 仅观测到起流初态 `{ 2: 1 }` 与 `{ 2: 2 }` 两条复位帧。**未实测手柄按键掩码、摇杆轴与扳机浮点 tag，实现层必须仅保留已知槽位并安全跳过未知 protobuf tag，严禁臆造 tag。**
2. **速度槽位字节**：`DevicePoseEvent` 与 `ViewLocationsEvent` 每条位姿末尾的 `field 7` 与 `field 8` 在全部 `13,323` 帧中恒为 `0a 00 12 00`（内含空 `field 1` 和 `field 2`），未实测非空线速度/角速度编码，实现层安全跳过扩展 tag。
3. **未配对身体追踪器与语音口型 Hybrid 模式**：`ChangeBodyTrackingStateEvent` 无 `field 3` 消息体；`S10b` 为 `faceTrackingMode = 1`（纯视觉面捕），`FacialSimulationDataEvent.field_5`（20 维 Viseme）下标 `2..19` 全程恒为 `0.0`。
4. **AADT 非线性反变换公式**：`S10` 实证 `VideoTrack` 声明逻辑单眼 `1920x1920`、实际 H.264 编码 `960x960` 并伴随视频头 `[32..40]` 逐眼动态注视中心 `(u, v)`，但未抓获头显侧反变换着色器数学公式。实现层严禁凭空捏造非线性扭曲公式，须默认/可配置采用保守直线编码（如 `1:1` `coded == src` 或 `1/2` 线性缩放协商）并在真机实测确认。
5. **其他未触发场景**：桌面 H.264 回退流、单窗口串流（`display_type = 3`）、VR 活跃 ABR 触发 `autoRatePanel.active = true` 的调码率信令、QUIC / USB / DP 直连模式均未在 `S09`/`S10`/`S10b` 中触发。

---

## 一、传输层总览与 TCP 非对称多路复用通道机制

### 1. 传输职责定性（媒体与 90 Hz 追踪 100% 走 TCP，单播 UDP 仅作 `"PUPB"` 探针）
- **TCP 主连接 `<PC_IP> <-> <HMD_IP>:33263`**：唯一媒体与控制连接，承载 Ch0 保活/时钟同步、Ch1 主业务信令、双向 48 kHz PCM 音频、单/双屏桌面 HEVC 视频、双目 VR 独立通道 H.264 视频，以及双向 `0x20 0xC9` 会话控制与 90 Hz 追踪事件流。
- **单播 UDP**：100% 全部报文前 4 字节均为 `"PUPB"`（`0x50 0x55 0x50 0x42`），仅用于测量往返 RTT、MTU 可达性与头显侧累计丢包率，**不传输任何音视频或追踪数据**。
- **广播 UDP `61537`**：双向 500 ms 发现广播（PC 与头显均发送同构 61 B `BroadcastMessage`）。

### 2. TCP Switch 通用 5 字节大端帧头与四类内层载荷格式

```text
+------------------+----------------------------+-------------------------------+
| channel_id (u8)  | payload_len (u32 BE, 大端) | payload (payload_len 字节)    |
+------------------+----------------------------+-------------------------------+
 偏移 0 (1 字节)    偏移 1..5 (4 字节)           偏移 5 .. 5+payload_len
```

按通道职责，`payload` 存在 4 种封装格式：
1. **建连魔数通道 `Ch 0xFE` (`254`)**：固定 `12 B`：`"PRC1"` (`50 52 43 31`) + 8 字节随机会话令牌。
2. **Switch 底层控制通道 `Ch 0x00`**：`0x30` Request（`{ 1: cmd, 2: seq, 3: body }`） / `0x40` Response（`{ 1: echo_seq, 3: body }`）。
3. **`"PICOConnect"` 业务信令通道 `Ch 0x01`**：**无前置字节**，直接为裸 `EventMessage` Protobuf `{ 2: event_type, [3: contents] }`。
4. **会话控制与高频追踪通道（`ControlTrack`：`HMD->PC Ch 0x04`、`PC->HMD Ch 0x06`，未完成协商前官方首包可能误落 `Ch 0xFF`）**：**强制前置 2 字节大端头 `0x20 0xC9`（`0x2000 | 201`）**，偏移 `+2` 起才是 `EventMessage` Protobuf！

### 3. 非对称通道协商机制（与 `"PDC"` `ch=2` 天然正交无冲突）
1. **起流与切模式全程 `0` 条新增 Ch0 `AllocateSwitchChannelEvent`**：Ch0 仅在 TCP 刚建连时静态分配一次（PC 分配 `"PICOConnect"=1`；头显分配 `"PICOConnect"=1` 与 `"PDC"=2`）。
2. **接收端本地通道号寻址**：在 Ch1 `SetStreamingSessionParamRequest / Response`（`tag 202: SessionParam`）的每个 `TransportParam { 1: connection_type=2(TCP), 4: direction(1=Send, 2=Recv, 3=Duplex), 5: channel_id }` 中，**`channel_id` 始终填报文发送方自己本地分配的槽位号**；发送数据帧时，Switch 帧头 `[channel: u8]` **必须填对端声明的 `channel_id`**。
3. **双向精确通道对照总表**：

| 业务轨道（`SessionParam` 路径） | PC `Request` (`dir`, `local_ch`) | 头显 `Response` (`dir`, `local_ch`) | `PC -> HMD` 线缆 `ch` | `HMD -> PC` 线缆 `ch` | 实测承载内容 |
| :--- | :---: | :---: | :---: | :---: | :--- |
| **PC 扬声器下行音轨** (`202.4[0]`) | `dir=1 (Send)`, `ch=2` | `dir=2 (Recv)`, **`ch=3`** | **`0x03`** | —（无逆向包） | 0B 内层头，固定 `1,920 B` `s16le` 48kHz 双声道 PCM（10 ms） |
| **头显麦克风上行音轨** (`202.4[1]`) | `dir=2 (Recv)`, **`ch=3`** | `dir=1 (Send)`, `ch=4` | —（无逆向包） | **`0x03`** | 0B 内层头，固定 `1,920 B` `s16le` 48kHz 双声道 PCM（恒定 100 Hz） |
| **视频轨 0** (`202.5[0]`, 主屏 / `"left_eye"`) | `dir=1 (Send)`, **`ch=5`** | `dir=2 (Recv)`, **`ch=5`** | **`0x05`** | **`0x05`** | 下行：`60 B` 视频头 + 主屏 HEVC / 左眼 H.264 AU<br>上行：裸 `2 B` `0xbd 0x01`（按需请求 IDR） |
| **视频轨 1** (`202.5[1]`, 虚拟屏 / `"right_eye"`) | `dir=1 (Send)`, **`ch=6`** | `dir=2 (Recv)`, **`ch=7`** | **`0x07`** | **`0x06`** | 下行：`60 B` 视频头 + 虚拟屏 HEVC / 右眼 H.264 AU<br>上行：裸 `2 B` `0xbd 0x01`（按需请求 IDR） |
| **会话控制与高频追踪轨** (`202.6`) | `dir=3 (Duplex)`, **`ch=4`** | `dir=3 (Duplex)`, **`ch=6`** | **`0x06`** | **`0x04`** | **双向强制 `0x20 0xC9` 前缀**：<br>• 上行 `Ch 0x04`：90 Hz 位姿/眼追/26 关节手势/52 维面捕/光学/VSync/`ControllerButtonEvent`<br>• 下行 `Ch 0x06`：1 Hz `ChangeConfigEvent` (`autoRatePanel`) |

> 工程规范：我方服务端须等待 `SetStreamingSessionParamResponse` 完成对端通道绑定后再启动 `autoRatePanel` 推送，绝不向未初始化通道 `0xFF` 发送帧，且不硬编码对端发送通道号，始终按对端 `Response` 返回的 `channel_id` 路由。

---

## 二、会话参数协商、桌面多屏/切分辨率与桌面↔VR 状态机

### 1. `SetStreamingSessionParamRequest / Response` 全字段与三种形态

#### 外层报文（Ch1 裸 `EventMessage`）
- **`SetStreamingSessionParamRequest`**（`PC -> HMD`）：
  - `101: string request_id`（8 字符随机 ID）
  - `201: int32 action_type`：**`0`/省略 = 停视频过渡态**、**`1` = 桌面串流**、**`2` = SteamVR / VR 双目串流**
  - `202: SessionParam session_param`
  - `203: string config_json`（桌面起流/增屏携桌面 JSON；VR 起流携完整 VR `game` JSON；**过渡态与 `ChangeDisplayStreamingParam` 切分辨率时省略**）
  - `204: string audio_config_json`（起流/增屏/VR 携带；**过渡态与 `ChangeDisplayStreamingParam` 省略**）
- **`SetStreamingSessionParamResponse`**（`HMD -> PC`）：
  - `101: string request_id`、`201: int32 action_type`、`202: SessionParam session_param`（**注意无 `102: RpcResult`**）。

#### 嵌套 `SessionParam` (`tag 202`) 结构表
- `1: string session_id`（同一连接期内跨切分辨率、增删虚拟屏、桌面↔VR 切换全程复用）
- `2: string session_name`（固定 `"streaming"`）
- `4: repeated AudioTrack`（固定 2 条：PC 扬声器 + 头显麦克风，`codec=1(PCM), channels=2, bit_depth=16, sample_rate=48000`，`framing={ 1: 3 }`）
- `5: repeated VideoTrack`（过渡态省略；桌面态 1~N 屏；VR 态固定 2 条 `"left_eye"` + `"right_eye"`）：
  - `1: string track_id`
  - `2: string display_or_eye_name`（桌面填 `display_id`，VR 固定填 `"left_eye"` / `"right_eye"`）
  - `3: VideoCodecParam { 1: codec (1=H.264/AVC, 2=HEVC), 2: coded_width, 3: coded_height, 4: bitrate_kbps, 5: frame_rate }`
  - `4: TransportParam { 1: connection_type=2, 4: direction, 5: channel_id }`
  - `5: StreamFramingParam { 1: 3 }`
  - `6: uint32 src_width`、`7: uint32 src_height`、`8: uint32 display_width`、`9: uint32 display_height`
- `6: ControlTrack { 1: track_id, 2: TransportParam }`
- `7: UdpProbeParam { 1: port, 2: uint64 probe_session_id, 3: mode_or_version=1 }`（过渡态省略；桌面切分辨率时 PC 复用原端口与 `probe_session_id`，但头显每次 `Response` 均重新绑定新端口；增屏与切 VR 时双方重开新端口与新 64 位 `probe_session_id`）。

#### 三种形态对比
| 字段 | 形态 A：桌面串流 | 形态 B：过渡停流态 | 形态 C：VR 双目串流 |
| :--- | :--- | :--- | :--- |
| `201: action_type` | `1` | 省略（`0`） | `2` |
| `202.5: video_tracks` | 1~N 条显示器轨，`codec=2 (HEVC)`，`coded_height = ceil(H/64)*64`，`6..9 = 可视 W/H` | 省略（`0` 条） | 2 条 `"left_eye"` + `"right_eye"`，实测 `codec=1 (H.264)`、`src=1920x1920`、`coded=960x960`、单眼 `30,720 kbps`、`fps=72`（随后头显回传 `90.0 Hz`） |
| `202.7: udp_probe` | 携带 | 省略 | 新端口 + 新 `probe_session_id` |
| `203 / 204` JSON | `StartDisplayStreaming` 携带；`ChangeDisplayStreamingParam` 省略 | 省略 | 携带完整 VR `game` JSON + `audio` JSON |

### 2. 桌面起流、切分辨率与统计/输入信令（关键 tag 差异陷阱）
1. **`StartDisplayStreaming` vs `ChangeDisplayStreamingParam` tag 陷阱**：
   - `StartDisplayStreamingRequest`：`101: request_id`, **`102: repeated DisplayStreamingParam`**；
   - `StartDisplayStreamingResponse`：`101: request_id`, `102: RpcResult`, **`201: repeated DisplayStreamingParam`**；
   - **`ChangeDisplayStreamingParamRequest`**：`101: request_id`, **`201: repeated DisplayStreamingParam`**（**注意是 `201` 而非 `102`！**）；
   - **`ChangeDisplayStreamingParamResponse`**：`101: request_id`, `102: RpcResult`, **`201: repeated DisplayStreamingParam`**；
   - PC Response 中 `DisplayStreamingParam.302 (capture_resolution)` 省略 `scale`（proto3 置 `0.0`），头显 Request 携带 `scale = 1.0`。
   - `StopDisplayStreamingRequest`：`101: request_id`, `201: int32 reason_or_flag`, `202: string display_id`；`StopDisplayStreamingResponse`：`101: request_id`, `102: RpcResult`。
2. **头显桌面请求码率精确整数公式（5 次协商 100% 吻合）**：
   $$\text{bitrate\_kbps} = \left\lfloor 81920 \times \frac{\text{width} \times \text{height} \times \text{frame\_rate}}{3840 \times 2160 \times 60} \right\rfloor$$
   实测：`3840x2160@60 -> 81920`、`2560x1600@60 -> 40454`、`2560x1440@90 -> 54613`、`3840x2160@90 -> 122880`。
3. **起流双帧紧邻连发**：PC 收到 `StartDisplayStreamingRequest` 或 `ChangeDisplayStreamingParamRequest` 后不等 `SetStreamingSessionParamResponse`，直接连发 `SetStreamingSessionParamRequest` + `StartDisplayStreamingResponse` / `ChangeDisplayStreamingParamResponse`；收到头显 `SetStreamingSessionParamResponse` 后再启动视频推送与 UDP 探针。
4. **桌面统计与键鼠光标事件（Ch1）**：
   - **`UpdateDesktopStreamingStatisticsEvent`**（`HMD -> PC`，约 3 Hz）：`1: total_rx_bitrate_kbps`, `2: fps`, `3: clock_offset_ms`, `5: latency_or_decode_ms`, `7: adjusted_ts_delta_ms`, `8: repeated DisplayStreamStat`, `9: active_flag_or_version`；子结构 `DisplayStreamStat` 中 **`1: string display_id_nul` 末尾带 1 字节 `\x00` C 结束符**（解析必须剥离尾 `\0`），另有 `1001: max_target_bitrate_kbps (= bitrate*1.2)`, `1002: target_fps`, `1003: clock_offset_ms`, `1004: last_frame_pc_ts_ms`, `1005: decode_or_net_ms`, `1007: adjusted_ts_delta_ms`, `1008: width`, `1009: height`, `1010: codec`。
   - **`MotionEvent`**（`HMD -> PC`，36 B）：`101: uint64 hmd_timestamp_ms`, `102: string display_id`, `201: int32 source_or_tool_type (7)`, `202: int32 action (2=MOVE, 7=HOVER_MOVE, 9=HOVER_ENTER, 10=HOVER_EXIT)`, `203: float norm_x`, `204: float norm_y`。
   - **`MouseCursorStyleEvent`**（`PC -> HMD`）：`1: int32 cursor_style`（`0, 1, 2, 4, 6`）。
   - **`XRShellInputButtonEvent`**（`HMD -> PC`）：`101: uint64 sample_time_ms`, `201: int32 button (99 / 2)`, `202: int32 extra_code`, `203: bool pressed`。

### 3. SteamVR 生命周期、追踪开关与桌面↔VR 完整切换时序（Ch1）
| 消息名 | 方向 | Protobuf 字段与关键陷阱 |
| :--- | :---: | :--- |
| `GetSteamVRStateRequest` / `Response` | 双向 | Req: `101: request_id`；Resp: `101: request_id`, `102: RpcResult`, `201: int32 state`（`0`=未启动, `1`=待命） |
| `LaunchSteamVRRequest` / `Response` | 双向 | Req: `101: request_id`；**Resp 陷阱：`RpcResult` 在 `tag 201` 而非 `102`！**（`101: request_id`, `201: RpcResult`） |
| `UpdateSteamVRStateEvent` | `PC -> HMD` | `101: int32 steamvr_state`（`1`=待命/退出 VR 触发回切桌面、`2`=驱动就绪触发头显停桌面并起 VR、`3`=VR 串流活跃中） |
| `StartSteamVRStreamingRequest` / `Response` | 双向 | Req: `101: request_id`；Resp: `101: request_id`, `102: RpcResult` |
| `UpdateSteamVRAppEvent` | `PC -> HMD` | `101: int32 state_or_valid`, `201: string app_title`, `202: string app_key` |
| `ChangeBodyTrackingStateEvent` | `PC -> HMD` | `1: uint32 enabled`（关闭时省略 `field 3` 为空体） |
| `ChangeHandTrackingStateEvent` | `PC -> HMD` | `1: uint32 enabled`（关闭省略；开启 `08 01`） |
| `ChangeFaceTrackingStateEvent` | `PC -> HMD` | `1: uint32 enabled`, `2: uint32 face_tracking_mode`（`mode=1` 为 `08 01 10 01`） |
| `StreamingDebugOptionsEvent` | `PC -> HMD` | `1: int32 mode (2)`, `6: uint64 pc_uptime_ms` |
| `UpdateStreamingStatisticsEvent` | `PC -> HMD` | `1: unix_epoch_ms`, `4: 1`, `5: 1`, `7: fps`, `8: latency_ms`, `9: gpu_metric`, `11: gpu_name` |

- **桌面 → VR 切流顺序**：`LaunchSteamVRRequest/Response` → `UpdateSteamVRStateEvent(2)` → `StopDisplayStreamingRequest` → 过渡态 `SetStreamingSessionParamRequest(0)` + `StopDisplayStreamingResponse` → `SetStreamingSessionParamResponse(0)` → `StartSteamVRStreamingRequest` → `StreamingDebugOptionsEvent` + VR 态 `SetStreamingSessionParamRequest(2)` + `StartSteamVRStreamingResponse` + `UpdateSteamVRStateEvent(3)` + 追踪/配置/应用事件 → `SetStreamingSessionParamResponse(2)` → `ChangeFaceTrackingStateEvent` + `ChangeHandTrackingStateEvent` → 头显推送光学初值并启动 90 Hz 上行，PC 在 `Ch 0x05` / `Ch 0x07` 推送左右眼 `frame_index = 0` 首对 IDR。
- **优雅退出 VR → 切回桌面顺序**：PC 连发过渡态 `SetStreamingSessionParamRequest(0)` + `UpdateSteamVRStateEvent(1)` + `StreamingDebugOptionsEvent` 并停发双目视频 → 头显回复过渡态 `Response` 并停发 90 Hz 追踪 → 头显自动重发 `StartDisplayStreamingRequest` → PC 协商桌面态 `SetStreamingSessionParamRequest(1)` 无缝恢复桌面流。

---

## 三、60 字节混合端序视频包头、码流编码、按需 IDR 与双向音频规范

### 1. 60 字节（`0x3C`）混合大小端视频包头（桌面与 VR 共用）

每个视频 Switch 帧固定承载 **1 个完整 Annex-B Access Unit（无应用层分片头）**：`[ch: u8][len: be32][60B VideoFrameHeader][Annex-B Bitstream]`。

> **两大核心陷阱（必须严格遵守）**：
> 1. **混合端序**：偏移 `[4..40]` 的 9 个 IEEE-754 `float32` 为 **小端序（Little-Endian）**，而偏移 `[0..4]` 与 `[40..60]` 全部整型字段均为 **大端序（Big-Endian）**。
> 2. **伪起始码陷阱**：当 `frame_index == 1`（`[0..4]`) 或 `encode_duration_ms == 1`（`[52..56]`）时，包头内字节恰好为 `00 00 00 01`！解析端**严禁**扫描 `00 00 00 01`，必须**固定跳过前 `60` 字节**读取 `payload[60..]`。

| 字节偏移 | 长度 | 类型与端序 | 字段名 | 桌面模式 (`S09`) 与 VR 模式 (`S10` / `S10b`) 精确语义 |
| :---: | :---: | :---: | :--- | :--- |
| `0 .. 4` | `4 B` | `uint32 BE` | `frame_index` | 起流或该屏切分辨率重建编码器时从 `0` 单调递增 `+1`；按需 `0xbd 0x01` IDR **不归零**；VR 左右眼成对相同。 |
| `4 .. 20` | `16 B` | `4 × f32 LE` | `pose_qx, qy, qz, qw` | 桌面恒为 `0`；VR 为渲染位姿单位四元数，**实测相对上行 `DevicePoseEvent.6` 整体取反 `-q`**（$SO(3)$ 中 $-q$ 与 $+q$ 等价），同帧左右眼完全一致。 |
| `20 .. 32` | `12 B` | `3 × f32 LE` | `pose_px, py, pz` | 桌面恒为 `0`；VR 为渲染头显位置（米），与对应上行 `DevicePoseEvent.5` 一致。 |
| `32 .. 40` | `8 B` | `2 × f32 LE` | `foveation_u, v` | 桌面恒为 `0`；VR 为**逐眼独立**的 AADT 注视中心归一化坐标 $(u, v) \in [0, 1]^2$，按 `1/256` 量化。 |
| `40 .. 48` | `8 B` | `uint64 BE` | `timestamp_ns` | 桌面填 PC 单调时钟纳秒；VR **原样回显上行 `DevicePoseEvent` 的头显 `CLOCK_MONOTONIC` 纳秒**供 ATW 使用。 |
| `48 .. 52` | `4 B` | `uint32 BE` | `send_ts_or_pose_age_ms` | 桌面填 PC 发包单调毫秒（头显在 `UpdateDesktopStreamingStatisticsEvent.8.1004` 原样回传）；VR 填位姿年龄/管线延迟毫秒数（正常 `2..5 ms`）。 |
| `52 .. 56` | `4 B` | `uint32 BE` | `encode_duration_ms` | 单帧编码耗时（毫秒）。 |
| `56 .. 60` | `4 B` | `uint32 BE` | `render_duration_ns` | 桌面与 VR 首帧恒为 `0`；VR 活跃期填 PC 合成/渲染耗时（纳秒，同帧左右眼一致）。 |
| `60 .. N` | `N-60 B` | Annex-B | `bitstream` | 恒以 4 字节起始码 `00 00 00 01` 开头，0 B 帧，无限 GOP：<br>• 桌面 HEVC：`[VPS+SPS+PPS+IDR]` / `[TRAIL_R]`，`Main`，编码高度 64 像素对齐且 SPS 无 `conformance_window` 裁切（头显按 `VideoTrack.6..9` 裁去底部黑边）；<br>• VR 双目 H.264：`[SPS+PPS+IDR]` / `[Non-IDR]`，左眼 `Ch 0x05`、右眼 `Ch 0x07` 独立推送。 |

### 2. 2 字节按需 IDR 关键帧请求反馈（`0xbd 0x01`）
- 线格式：头显向对应 `VideoTrack` 的 PC 本地通道号（主屏/左眼 `Ch 0x05`，虚拟屏/右眼 `Ch 0x06`）发送 **2 字节裸二进制载荷 `0xbd 0x01`**（整帧 7 B：`[ch][00 00 00 02][bd 01]`）。
- PC 收到后立即触发该路编码器 `force_idr` 输出带参数集的 IDR 关键帧，且**不归零 `frame_index`**。

### 3. 双向 48 kHz PCM 音频（`Ch 0x03`）
- 双向均无内层应用头，帧载荷恒定 **`1,920 B`**（`48,000 Hz × 10 ms × 2 ch × s16le`）。

---

## 四、90 Hz 高频追踪、眼追、26 关节手势、52 维面捕与光学同步（`HMD -> PC Ch 0x04`）

全部事件均封装在 `ControlTrack`（PC 本地 `ch=4`），带 `0x20 0xC9` 2 字节前缀 + `EventMessage`。坐标系遵循 OpenXR 右手局部地面系（`+X` 右、`+Y` 上、`-Z` 前），全部追踪时间戳同源于头显 `CLOCK_MONOTONIC` 纳秒。基础子消息：`Vec3f { 1: x, 2: y, 3: z }`、`Vec2f { 1: u, 2: v }`、`Quatf { 1: qx, 2: qy, 3: qz, 4: qw }`。

### 1. 关键 wire tag 陷阱速查（实现层必须严格校验）
1. **`HandPosef` 与 `EyeHeadPosef` 字段顺序相反**：
   - **`EyeTrackingDataEvent.field_1002`（`EyeHeadPosef`）**：**`tag 1 = Vec3f position_m`，`tag 2 = Quatf orientation_xyzw`**；
   - **`HandJointLocationsEvent` 内全部位姿（`HandPosef`：`2[].2`、`4.2`、`5.{1..4}.5`）**：**`tag 1 = Quatf orientation_xyzw`，`tag 2 = Vec3f position_m`**（与 OpenXR `XrPosef` 内存顺序一致）。
2. **`FacialSimulationDataEvent.field_4` 为非字母序 PICO 官方 52 维 `BlendShapeIndex`**：packed `float32 LE × 52`（`208 B`），严禁套用 Apple ARKit 字母表顺序；`mode = 1` 下忽略 `field 5`（20 维 Viseme，`80 B`）。
3. **`FovChangedEvent` 直接携带 OpenXR `XrFovf` 弧度（radians）而非正切值**：头显本地直接将 `XrView.fov` 弧度写入 `FovChangedEvent`，PC 侧经有限性与 `(-pi/2, +pi/2)` 视锥合法性校验后必须**原样写入** OpenXR `XrFovf`（**严禁二次取 `atan()`**；真机实测左眼弧度 `[-0.916273, +0.741740, +0.752371, -0.752371]` 即 `[-52.50°, +42.50°, +43.11°, -43.11°]`，右眼 `[-0.741740, +0.916273, +0.752371, -0.752371]` 即 `[-42.50°, +52.50°, +43.11°, -43.11°]`）。
4. **`SyncManagerStatsEvent.field_2` 为 8 字节 `fixed64` (`double` LE，wire type 1)**：首帧省略，稳态收敛至 `~90.0 Hz`；`field 1` 为头显 VSync `CLOCK_MONOTONIC` 纳秒时间戳（相邻差 `11,111,111 ns`）。

### 2. 各高频追踪与光学事件完整字段表
- **`DevicePoseEvent`（90 Hz）**：`1: repeated TrackedDevicePose`（4 条：`(1, 0)` HMD 主位姿、`(4, 0)` HMD 预测位姿、`(2, 1)` 左手柄、`(2, 2)` 右手柄）。
  - `TrackedDevicePose`：`1: device_type`, `2: sub_index`, `3: bool is_valid`, `4: uint64 timestamp_ns`, `5: Vec3f position_m`, `6: Quatf orientation_xyzw`, `7/8: 空速度预留槽 { 1: b"", 2: b"" }`。
- **`EyeTrackingDataEvent`（90 Hz）**：`1: uint64 timestamp_ns`, `1001: bool head_pose_valid`, `1002: EyeHeadPosef`, `2001: bool eye_tracking_active`, `2003: BinocularGazeData`, `2004: EyeGazeData2D { 1: left_gaze_x, 2: left_gaze_y, 3: right_gaze_x, 4: right_gaze_y }`（头显按单眼视锥归一化后的 NDC `[-1.0, +1.0]`，`+x` 向右、`+y` 向上，经 `s_x = ((x + 1) * 0.5).clamp(7/24, 17/24)`、`s_y = ((1 - y) * 0.5).clamp(7/24, 17/24)` 与 `g = (1.5 * s - 0.25).clamp(0.1875, 0.8125)` 映射为 ET-AADT 第一级网格中心）。
  - `BinocularGazeData`：`1/2: left/right_eye_status_mask (0x09A4/0x01A4/0x0004)`, `3: combined_status_mask (0x0603/0x0003/0)`, `4/5/6: left/right/combined_gaze_origin_m`, `7/8/9: left/right/combined_gaze_dir`, `10/11: left/right_eye_openness`（闭眼 `0.0` 省略）, `12/13: left/right_pupil_diameter_mm`（可能为 `NaN`，须 `is_finite()` 防护）, `14/15: reserved empty`, `16: legacy_lhs_gaze_dir (-gx,+gy,-gz)`, `17: legacy_gaze_valid`, `18/19: left/right_pupil_sensor_uv`。
- **`HandJointLocationsEvent`（90 Hz，开启手势时）**：`1: repeated SingleHandData`（2 条：`1001=1` 左手、`1001=2` 右手；`1: is_active`, `2: repeated HandJoint` 共 26 个完全匹配 OpenXR `XrHandJointEXT 0..25`, `4: HandAimState { 1: aim_status_flags (0x03/0x07), 2: HandPosef, 4: index_pinch_strength }`, `5: HandInteractionState { 1..4: HandInteractionAction { 1: is_valid, 2: is_tracked, 3: is_ready, 4: analog_value, 5: HandPosef } }`, `1002: timestamp_ns`）。
  - `HandJoint`：`1: location_flags (0x0F)`, `2: HandPosef (1: quat, 2: pos)`, `3: float radius_m (0.015)`。
- **`FacialSimulationDataEvent`（90 Hz，开启面捕时，恒定 340 B）**：`1: tracking_mode`, `2: upper_face_valid`, `3: lower_face_valid`, `4: packed float[52] expression_weights_52`, `5: packed float[20] lipsync_viseme_weights_20`, `1001: timestamp_ns`。
  - 52 维 `BlendShapeIndex (0..51)` 官方非字母序索引：
    `0: EyeLookDown_L`, `1: NoseSneer_L`, `2: EyeLookIn_L`, `3: BrowInnerUp`, `4: BrowDown_R`, `5: MouthClose`, `6: MouthLowerDown_R`, `7: JawOpen`, `8: MouthUpperUp_R`, `9: MouthShrugUpper`, `10: MouthFunnel`, `11: EyeLookIn_R`, `12: EyeLookDown_R`, `13: NoseSneer_R`, `14: MouthRollUpper`, `15: JawRight`, `16: BrowDown_L`, `17: MouthShrugLower`, `18: MouthRollLower`, `19: MouthSmile_L`, `20: MouthPress_L`, `21: MouthSmile_R`, `22: MouthPress_R`, `23: MouthDimple_R`, `24: MouthLeft`, `25: JawForward`, `26: EyeSquint_L`, `27: MouthFrown_L`, `28: EyeBlink_L`, `29: CheekSquint_L`, `30: BrowOuterUp_L`, `31: EyeLookUp_L`, `32: JawLeft`, `33: MouthStretch_L`, `34: MouthPucker`, `35: EyeLookUp_R`, `36: BrowOuterUp_R`, `37: CheekSquint_R`, `38: EyeBlink_R`, `39: MouthUpperUp_L`, `40: MouthFrown_R`, `41: EyeSquint_R`, `42: MouthStretch_R`, `43: CheekPuff`, `44: EyeLookOut_L`, `45: EyeLookOut_R`, `46: EyeWide_R`, `47: EyeWide_L`, `48: MouthRight`, `49: MouthDimple_L`, `50: MouthLowerDown_L`, `51: TongueOut`。
  - 20 维 Viseme (`52..71`)：`PP, CH, o, O, I, u, RR, XX, aa, i, FF, U, TH, kk, SS, e, DD, E, nn, sil`。
- **光学、层高、同步与手柄复位事件**：
  - `FovChangedEvent`：`1: repeated EyeFov { 1: eye_id (1=L, 2=R), 2: angle_left, 3: angle_right, 4: angle_up, 5: angle_down }`（直接为 OpenXR `XrFovf` 弧度）；
  - `IpdChangedEvent`：`1: float ipd_meters`（实测 `0.0629 m`）；
  - `ViewLocationsEvent`：`1: repeated TrackedDevicePose (device_type=3, sub_index=1/2)`、`2: uint64 event_timestamp_ns`；
  - `UpdateLocalSpaceHeightEvent`：`1: float floor_height_meters`；
  - `SyncManagerStatsEvent`：`1: uint64 hmd_vsync_timestamp_ns`、`2: double (fixed64) estimated_refresh_hz`、`3: uint64 vsync_phase_or_interval_ns`；
  - `ControllerButtonEvent`：`2: uint32 controller_id (1=L, 2=R)`（已知槽位；其余未知 tag 安全跳过）。

---

## 五、`"PUPB"` 单播 UDP 链路探针与 `autoRatePanel` 对照规范

### 1. `"PUPB"` 请求（`64 B` / `1,200 B`）与响应（`40 B`）全大端二进制布局
- **`PC -> HMD` 请求**（桌面 `10 Hz` 全 `64 B`；VR `13.5 Hz` 每 3 个 `64 B` 插 1 个 `1,200 B` MTU 探针）：
  - `[0..4]` `"PUPB"` (`50 55 50 42`)、`[4]` `version = 0x01`、`[5]` `msg_type = 0x01`、`[6..8]` `flags: u16 BE`（`64 B` 为 `0x0000`，`1,200 B` 为 `0x0100`）；
  - `[8..16]` `probe_session_id: u64 BE`（与 `SessionParam.202.7.2` 一致）；
  - `[16..20]` `seq: u32 BE`（从 `1` 起严格递增；同一 PC UDP 端口跨头显换端口连续不归零）；
  - `[20..28]` `pc_send_ts_ms: u64 BE`（PC 本地单调毫秒时钟）；
  - `[28..64]` 或 `[28..1200]` 全 `0x00` 填充字节。
- **`HMD -> PC` 响应**（固定 `40 B`）：
  - `[0..4]` `"PUPB"`、`[4]` `0x01`、`[5]` `0x02`、`[6..8]` `0x0000`；
  - `[8..16]` `probe_session_id: u64 BE`、`[16..20]` `echo_seq: u32 BE`、`[20..28]` `echo_pc_send_ts_ms: u64 BE`；
  - `[28..36]` `rx_cumulative_bytes: u64 BE`（头显当前端口累计收到探针载荷字节数）；
  - `[36..40]` `rx_cumulative_pkts: u32 BE`（头显当前端口累计收到探针包数，用于计算下行丢包率 `1 - Δrx_pkts / Δseq`）。

### 2. `autoRatePanel` 1 Hz 推送公式（`PC -> HMD ControlTrack`）
- 经 `0x20 0xC9` + `ChangeConfigEvent` 每 `1.0 s` 推送 `{"autoRatePanel":{"active":false,"qosRatio":<f64>,"targetKbps":<u32>}}`：
  $$\text{qosRatio} = \frac{\text{final\_rx\_kbps}}{\text{game.bitrateMbps} \times 1000.0}$$
- 桌面串流与 `S10`/`S10b` VR 抓包中 `autoRatePanel.active` 全程为 `false`，桌面目标码率由头显请求参数静态确定，VR 双目默认按配置总码率均分给左右眼。
