# pico-rs v2 架构规范

本文档定义 `pico-rs` v2 的工作区模块划分、进程职责、状态生命周期、跨进程通信协议以及阶段 1 与阶段 2（M2-A / M2-B / M3）的实现边界。协议行为与报文事实均以 [docs/STAGE1_PROTOCOL_SPEC.md](STAGE1_PROTOCOL_SPEC.md) 与 [docs/STAGE2_PROTOCOL_SPEC.md](STAGE2_PROTOCOL_SPEC.md)（基于官方客户端 `PICO Connect v20.6.7.8` 与头显 `PICO Space Pro` 的实测记录）为准。

---

## 一、5 个 Crate 的单向依赖关系、职责与编译期限制

工作区由 5 个职责单一的 crate 组成，依赖方向严格自上而下，不允许反向依赖或跨层混用重型运行时。

```mermaid
flowchart TD
    GUI["pico-gui (按需 GPUI 控制面板进程)"]
    AGENT["pico-agent (常驻后台守护进程)"]
    OXR["pico-openxr (libopenxr_pico.so 动态库)"]
    IPC_CTRL["pico-ipc (features = control)"]
    IPC_RENDER["pico-ipc (default-features = false, features = render)"]
    PROTO["pico-protocol (纯函数线缆编解码与值类型)"]

    GUI --> IPC_CTRL
    AGENT --> IPC_CTRL
    AGENT --> IPC_RENDER
    AGENT --> PROTO
    OXR --> IPC_RENDER
    IPC_CTRL --> PROTO
```

### 各 Crate 唯一职责与硬限制

1. **`pico-protocol`**
   - **职责**：纯无状态的线缆多路复用分帧（`[channel: u8][payload_len: u32 BE][payload]`、`0xFE` `PRC1` 前导帧与 `0x20 0xC9` 会话控制/高频追踪分帧）、局域网发现与 19 字节手动 IP 探测报文编解码、Ch0 二进制头编解码与四时间戳时钟偏移纯函数计算、阶段 1 与阶段 2 洁净室手写 `prost` Protobuf 消息结构（含非对称 `SetStreamingSessionParam` 桌面/过渡/VR 三态协商、桌面统计与键鼠光标、SteamVR 生命周期切换、90 Hz 6DoF/眼追/26 关节手势/52 维面捕/光学/VSync 同步事件，严格区分相反字段序的 `EyeHeadPosef` 与 `HandPosef` 并前向兼容跳过未知 tag）、60 字节混合端序视频包头（含 VR `-q` 旋转回填与 `1/256` 注视中心量化）、2 字节 `0xbd 0x01` 按需 IDR 反馈、`"PUPB"` (`64 B` / `1,200 B` / `40 B`) 单播 UDP 探针编解码、PICO 头显机型代号/型号友好名称映射纯函数（`friendly_headset_name`）、4 种剪贴板 MIME 归一化与内容判等，以及按信任边界拆分的配置类型（`StreamingSettings`、`HostConnectPolicy`、`PeerConfigPatch`）和按授权阶段拆分的 Ch1 事件类型（`PreAuthCh1Event`、`AuthCh1Event`）。
   - **硬限制**：不定义任何可变会话状态机对象；不做任何网络、文件或标准输入输出 I/O；不依赖 `tokio` 或 `libc`；不调用 `std::time::SystemTime`、`Instant` 或 `clock_gettime` 等任何系统时钟接口。

2. **`pico-ipc`（协议版本 `v2.0`）**
   - **职责**：
     - 基础模块（`default = []`）：全仓唯一调用系统单调时钟与墙钟的强类型时间模块（`MonotonicNs`、`WallUnixUs`、`WallUnixMs`）；`$XDG_RUNTIME_DIR/pico-rs`（权限 `0o700`）运行时目录校验与基于 `flock(LOCK_EX | LOCK_NB)` 的非阻塞 `SingleInstanceLock`；`v2.0` 主次版本协商；基于 `UnixStream` 与 `SCM_RIGHTS` 的同步帧与文件描述符安全收发；`PICOTRK2`（`abi_version = 3`）物理分槽追踪与动态光学共享内存读写器（含 1 Hz 链路/电量原子区、独立 `OpticalShmSlot` 动态光学参数槽与 90/120 Hz 双缓冲位姿/手势/眼追/52 维面捕槽）。
     - `feature = "render"`：`openxr.sock` 同步渲染 RPC 关联类型特征 `RenderRpc`、客户端调用封装、服务端单向分配的 Swapchain 描述（`SwapchainBacking`）及四态槽位状态机 `SwapchainSlotTracker`。
     - `feature = "control"`：`gui.sock` 自包含状态快照 `DaemonStateView`（含 `TrackingTelemetryView` 与 `StreamingTelemetryView`）、带 `request_id` 的双工控制命令与响应、独立可丢弃诊断流 `DiagnosticFrame`（含 `StreamingTelemetry`、`TrackingTelemetry`、`LinkTelemetry` 与 `LogBatch`），以及向 `pico-gui` 重导出的 `StreamingSettings`、`VstChromaKey`、`friendly_headset_name` 和参数校验换算纯函数。
   - **硬限制**：在 `default` 与 `render` 特性下，依赖树中绝不出现 `tokio` 和 `pico-protocol`；全 crate 绝不引入 GPUI、Vulkan 或 OpenXR FFI 依赖。

3. **`pico-agent`**
   - **职责**：独立常驻后台进程（持有 `agent.lock`），负责局域网广播/mDNS/手动探测监听、后台非阻塞带超时反向 TCP 建连、Ch0/Ch1 状态推进、追踪共享内存写入、OpenXR Swapchain 统一分配与帧调度、按需拉起或收割 `pico-gui` 子进程，以及音视频与桌面采集编解码管线。
   - **硬限制**：绝不链接 `gpui-kit`；核心状态中枢 `DaemonCore`（按职责拆分为 `crates/pico-agent/src/daemon_core/{mod,config_store,gui_supervisor,session_state,openxr_server,pch_and_input,abr_and_telemetry,protocol_handlers,wireless_control,control_ipc}.rs`）由单个异步任务独占持有，内部彻底零 `Mutex`；下行 10 ms PCM 音频帧由直发任务经 `MediaSessionGate` 门控后直写媒体出站队列，不每包穿过 `DaemonCore`；连接尚未进入 `Authorized` 状态前，绝不打开下行桌面系统音频捕获（PC → 头显）或上行头显麦克风虚拟源写入（头显 → PC），也绝不放行任何 `AuthCh1Event`。

4. **`pico-gui`**
   - **职责**：独立按需运行的 GPUI 图形控制面板进程（基于 `gpui-kit 1.0.0`，持有 `gui.lock`）；启动后连接 `gui.sock` 完成 `v2.0` 握手并直接基于最新 `DaemonStateView` 渲染界面，设置表单 `SettingsFormState` 按单字段合并后台快照（仅保留当前防抖或在途写请求覆盖的字段草稿）；后台离线时支持从顶部横幅与设备连接页一键拉起脱离自身生命周期常驻运行的 `pico-agent`，后台在线时支持经 `gui.sock` 优雅停止 `pico-agent`（活跃头显连接或活跃 OpenXR 会话下强制二次确认）；用户关闭窗口时发送 `Detach` 后退出进程，不影响后台 `pico-agent` 与 VR 会话运行。
   - **硬限制**：`Cargo.toml` 绝不直接依赖 `pico-protocol`；绝不直接读写后台本地配置文件；绝不依赖一次性推送事件来弹出或恢复无线连接确认框（一律从 `DaemonStateView` 内嵌的挂起确认字段渲染）；绝不在前端重复手写协议参数换算公式。

5. **`pico-openxr`**
   - **职责**：加载进宿主 VR 游戏进程的 OpenXR 运行时动态库 `libopenxr_pico.so`（`cdylib`），导出 C ABI 符号 `xrNegotiateLoaderRuntimeInterface`（全入口覆盖 `std::panic::catch_unwind`），通过只读 `PICOTRK2` 共享内存无锁读取高频位姿，在 `xrWaitFrame` 按 `CLOCK_MONOTONIC` 绝对显示周期节流，并通过共享实例 `client_token` 的零后台线程连接池 `RenderIpcPool` 与 `pico-agent` 并发交互帧生命周期与导入型 Swapchain 句柄（避免 `xrWaitSwapchainImage` 阻塞期独占单连接锁或乱序；附加连接建连失败统一标记池传输丢失并按会话/实例作用域映射 `XR_ERROR_SESSION_LOST` / `XR_ERROR_INSTANCE_LOST`）。
   - **硬限制**：依赖 `pico-ipc` 时固定配置 `default-features = false, features = ["render"]`；全依赖树彻底零 `tokio`、零 `pico-protocol`、零 `gpui-kit`；绝不在宿主游戏进程内拉起后台线程池；绝不在客户端自行分配本地导出型 Swapchain 图像；仅在 OpenXR `XR_KHR_vulkan_enable` / `XR_KHR_vulkan_enable2` 规范允许的函数入口内串行访问宿主 `VkQueue`（会话/实例销毁统一通过 `VkDevice` 上的 `VkFence` 回收同步资源，绝不跨入口调用 `vkQueueWaitIdle`）。

---

## 二、单任务零内部 `Mutex` 的 `DaemonCore` 与 RAII `ConnectionSlot`

### 1. `DaemonCore` 单任务所有权结构

`pico-agent` 控制面不采用多线程共享锁模型，而是由单个异步事件循环任务独占持有 `DaemonCore`：

- `config_store: HostConfigStore`（`daemon_core/config_store.rs`）：唯一持久化配置真值源，持有串流参数 `StreamingSettings`、宿主机私有连接策略 `HostConnectPolicy`、界面语言偏好 `ui_language: UiLanguagePreference`、宿主机 OpenXR 运行时偏好 `openxr_preferred_runtime: Option<OpenXrRuntimeChoice>` 与手动探测监听端点信息。
- `connection: ConnectionSlot`（`connection_slot.rs` + `daemon_core/session_state.rs`）：当前唯一活跃头显连接槽位；所有会话级运行态（无线推流工作线程与协商轨道 `SessionWirelessState`、PCH 反控状态 `SessionPchState`、90 Hz `TrackingIngestor`、多屏光标样式追踪器 `MultiDisplayCursorStyleTracker`、在途异步虚拟屏集合与待落盘远端剪贴板队列）均内聚在 `AuthorizedSession` 中。
- `openxr_registry: OpenXrRegistry`（`daemon_core/openxr_server.rs`）：当前连接的 OpenXR 客户端逻辑实例（支持同实例 `client_token` 多连接池引用计数，拒绝同一物理 socket 重复 `RenderHandshakeRequest`）、会话帧状态（含 `EndSession` 双端帧与槽位同步重置）及服务端 Swapchain 槽位状态表。
- `gui_supervisor: GuiSupervisor`（`daemon_core/gui_supervisor.rs`）：持有 `Option<tokio::process::Child>`，负责在托盘点击或收到无线确认请求时按需拉起唯一 `pico-gui` 子进程并回收退出状态。
- `media_gate: Arc<MediaSessionGate>`：供数据面线程无锁校验当前授权世代的原子门禁。
- `state_tx: tokio::sync::watch::Sender<Arc<DaemonStateView>>`（`daemon_core/abr_and_telemetry.rs`）：每次 `DaemonCore` 状态变更后递增 `revision` 并生成最新不可变 `DaemonStateView` 快照广播给控制连接。
- 双通道 TCP 出站与非阻塞拨号（`protocol_session.rs`、`runtime.rs`、`daemon_core/protocol_handlers.rs`）：主动反向拨号在事件循环外异步执行并强制连接超时；已建立连接的 TCP 写任务拆分为高优控制通道 `ControlOutboundItem`（Ch0/Ch1、`autoRatePanel` 及在 `write_all` 前即时采样 `t1`/`t3` 的 `ClockSync`）与可背压媒体通道 `MediaOutboundItem`（单路桌面/直通音频帧及 VR 双目同 `frame_index` 原子成对入队/丢弃的 `StereoPair`）。

### 2. `ConnectionSlot` 五态带载荷枚举

每个阶段允许存活的凭证、定时器句柄和会话资源直接绑定在对应的枚举变体上，无法跨状态残留：

1. `Disconnected`：无活跃 TCP 连接。
2. `HandshakingCh0`：持有单调递增的 `ConnId` 与底层连接句柄。底层读写任务上报 EOF 或错误时必须携带其 `ConnId`，仅当与当前槽位 `ConnId` 一致时才触发清理，防止旧连接延迟关闭误杀已抢占成功的新连接。
3. `Ch1Idle`：底层 TCP、Ch0 `connection_id` 与 `"PICOConnect"` Switch 通道均已就绪，上层业务处于 `Idle`（底层保持 1Hz Ch0 `KeepAlive` 与 `ClockSync` 保活）。预校验通过的权限凭据 `pre_verified: Option<VerifiedPermission>` **仅在此变体内存活**。
4. `AwaitingWirelessConfirm`：当宿主机启用无线连接确认且头显发起连接请求时进入该状态，内嵌 `PendingConfirmCtx`（含 `request_token`、头显名称、对端 IP、截止单调时间）以及在 `Drop` 时自动取消的 30 秒超时定时器句柄。此阶段若收到头显重发连接请求，立即按实测返回错误码 `0x10000404`（`Connecting` 态且不附带 `config_json_str`）；若收到头显 `CancelWifiConnectConfirmRequest`，回发 `UpdateDeviceStateEvent(Idle)` 并退回 `Ch1Idle`。
5. `Authorized(AuthorizedSession)`：仅在鉴权通过或用户点击同意后构造 `AuthorizedSession`，独占持有虚拟显示器列表、PCH 键鼠反控激活态、`kbd_forward` 键盘转发状态、头显与手柄电量、链路统计信息，以及绑定在 `MediaSessionGate` 上的 `MediaGrant` 守卫。

### 3. 统一替换与 RAII 自动清理

新连接抢占、传输层断链、30 秒超时或主动断开，统一通过替换 `DaemonCore.connection` 完成：

- 旧 `AwaitingWirelessConfirm` 被替换时，其内部 30 秒定时器句柄在 `Drop` 中自动取消，不会在后续连接中误触发超时。
- 旧 `AuthorizedSession` 被替换时：
  1. 先通知会话内所有桌面与 VR 编码工作线程非阻塞退出并销毁 `"PUPB"` UDP 探针，会话级无线、PCH、追踪摄取、光标样式、在途虚拟屏与远端剪贴板队列随结构体销毁自动清空；
  2. 虚拟显示器资源在捕获线程停止后随会话销毁回收；
  3. 调用 `TrackingShmWriter::clear_session_if_gen(session_gen)` 按世代比较并清零 `PICOTRK2` 共享内存的 `session_gen`（防止新会话抢占后被旧会话 `Drop` 误清），使 OpenXR 客户端在断开时立即感知会话结束并停止读取旧位姿；
  4. `MediaGrant` 的 `Drop` 自动将 `MediaSessionGate` 内的原子世代按世代 CAS 清零，数据面下行桌面系统音频捕获（PC → 头显）与上行头显麦克风虚拟源写入（头显 → PC）立即停止处理旧会话帧，剪贴板同步立即停用。

### 4. `disconnect_enabled` 与断开线缆报文同源派生

`ConnectionSlot` 提供单一状态查询/转换方法，同时决定 `DaemonStateView.disconnect_enabled` 与执行主动断开时发送的线缆报文，避免前后端状态判断分叉：

- `Disconnected` / `HandshakingCh0` / `Ch1Idle`：`disconnect_enabled = false`，不发送业务断开报文。
- `AwaitingWirelessConfirm`：`disconnect_enabled = true`；触发断开（拒绝本次无线连接）时，发送阶段 1 实测拒绝双帧——即拒绝态连接响应（`ConnectToExternalDeviceResponse`，携带失败错误码、`state_type = Idle` 与完整 `config_json_str`，架构简称 `ConnectResponse` 拒绝帧）紧跟 `Idle` 状态同步帧（`UpdateDeviceStateEvent { state_type: Idle, config_json_string }`，架构简称 `ConnectStateResponse(Idle)`），随后槽位退回 `Ch1Idle`（保持底层 TCP 不断开）。
- `Authorized`：`disconnect_enabled = true`；触发断开时发送主动断开报文（`DisconnectFromPeerDeviceRequest` / `DisconnectRequest`），清理 `AuthorizedSession` 后槽位退回 `Ch1Idle`。

---

## 三、三级信任与通道授权门禁

为防止未授权局域网设备在握手完成前注入媒体帧、调用业务事件或篡改宿主机鉴权配置，系统从传输层、类型层和数据面执行三级隔离：

### 第 1 级：传输层动态 `ChannelTable`

- **TCP 刚建连时**：`ChannelTable` 仅登记 `0xFE`（`PRC1` 前导帧）与 `0x00`（`Ch0` 控制通道），其余所有通道均为未登记态，收到未登记通道的数据帧直接丢弃。
- **完成 Ch0 握手与通道分配后**：在完成 `ConnectPeerService(101)` 与 `AllocateSwitchChannelEvent(201)` 后，才将协商出的 `"PICOConnect"` 业务控制通道（实测通常为 `ch=1`）登记为控制通道，同时把头显侧占用的 `"PDC"` 通道（阶段 1 实测为 `ch=2`）写入 `reserved_channels` 保留集合。
- **媒体通道延迟绑定**：音频、视频与追踪等媒体通道初始全部为 `Unbound`。只有当 `ConnectionSlot` 进入 `Authorized` 状态后，才由控制面显式向传输层下发媒体通道绑定，且绑定时强制校验目标通道号既不是 `0x00` / `0xFE` / `"PICOConnect"`，也不在 `reserved_channels` 中。一旦退出 `Authorized`，所有媒体通道立即恢复 `Unbound`。

### 第 2 级：配置与 Ch1 事件的编译期类型隔离

- **宿主机配置物理拆分**：
  - `StreamingSettings`：完整保存线缆协商串流参数（宿主机 OpenXR 运行时偏好独立存储于 `HostConfigStore.openxr_preferred_runtime` 并经 `DaemonStateView.openxr_runtime` 单一状态源暴露），其中 `developer_mode: bool`、`alpha_enabled: bool` 与 `depth_enabled: bool` 作为相互独立的布尔字段无损存储（关闭开发者模式不会抹掉用户原本勾选的子开关；仅在通过 `encode_full_wire_config` 生成全量线缆 JSON 时计算 `"alpha_extension": streaming.developer_mode && streaming.alpha_enabled` 与 `"depth_extension": streaming.developer_mode && streaming.depth_enabled`）。
  - `HostConnectPolicy`：单独保存宿主机私有连接与鉴权策略（`verification_mode`、`account_user_id`、`confirm_wireless_connect`、`auto_connect`、`auto_km_reverse_control`）。
  - `PeerConfigPatch`：头显通过 `ChangeConfigEvent` 发来的增量 JSON 由 `parse_peer_config_json` 解析为 `(Vec<PeerConfigPatch>, IgnoredConnectFields)`。**`PeerConfigPatch` 枚举在类型定义上物理不包含任何 `connect.*` 变体**（包括 `autoConnect` 与 `autoKmReverseControl`）；远端 JSON 中出现的任何 `connect.*` 键一律记入 `IgnoredConnectFields` 供审计日志记录，不可能修改 `HostConnectPolicy`。
- **Ch1 事件按授权阶段拆分**：
  - `decode_ch1_event` 将 Ch1 报文直接解码分类为 `PreAuthCh1Event`（仅包含权限申请、连接请求、取消无线确认、断开通知等握手报文）与 `AuthCh1Event`（配置变更、剪贴板、虚拟屏、PCH 反控、动态命令、电量等业务报文）。
  - 所有处理 `AuthCh1Event` 的业务函数签名强制要求 `&mut AuthorizedSession` 参数；在非 `Authorized` 分支下既拿不到 `&mut AuthorizedSession`，也会在分发入口直接拦截并记录违规事件。

### 第 3 级：数据面 `MediaSessionGate` 双向原子世代门禁

- `MediaSessionGate` 内部维护 `authorized_gen: AtomicU64`（初始未授权值为 `0`）与单调递增的世代计数器 `next_gen: AtomicU64`。
- 每次构造 `AuthorizedSession` 时调用 `MediaSessionGate::grant()`，原子分配新的非零世代号 `g` 写入 `authorized_gen`，并返回携带 `g` 的 `MediaGrant` 守卫。
- **双向强制校验**：无论是下行桌面系统音频捕获（PC → 头显）还是上行头显麦克风虚拟源写入（头显 → PC），数据面工作单元都绑定创建时的非零 `frame_gen`，并在每次读写处理前原子读取 `authorized_gen`，强制满足 `frame_gen != 0 && frame_gen == authorized_gen` 才放行；一旦 `MediaGrant` 随会话断开被 `Drop`，`authorized_gen` 立即归零，双向音频流在当前帧边界瞬间切断。

---

## 四、强类型时钟域与 `PICOTRK2` 物理分槽共享内存

### 1. 三类强类型时钟新类型（仅在 `pico-ipc::time` 定义）

为杜绝把墙钟时间戳传给 OpenXR 或因系统 NTP 校时导致 RTT 跳变，全仓禁止裸用 `u64` / `i64` 表示时间，统一使用三个 8 字节 `#[repr(transparent)]` 新类型：

- `MonotonicNs(i64)`：全仓唯一调用 `libc::clock_gettime(libc::CLOCK_MONOTONIC, ...)` 的封装，与 Linux OpenXR `XrTime` 时钟域严格同源。用于 `PoseFrameData.sample_time`、`WaitFrame` 的 `predicted_display_time`、`EndFrame` 的 `display_time`，以及经 `as_us` / `as_non_negative_us` 换算后用于 Ch0 `ClockSync(3002)` 线缆报文中的 `t1..t4` 单调微秒时间戳交换，使 `PICOTRK2` 的 `ntp_offset_ns` 精确表示「头显单调时钟 − 本机单调时钟」；面向 GUI 的 `TrackingTelemetryView` 另记录相对每次连接首包同步基线的 `clock_synced` 与 `clock_drift_ns`（建连、重连或会话断开时重置），在无真实位姿帧或位姿失活超时（`> 1s`）时 `tracking_hz` 固定上报 `0.0`。
- `WallUnixUs(u64)`：微秒级 `CLOCK_REALTIME` 墙钟时间戳封装，绝不用于 Ch0 `ClockSync(3002)` 单调时钟域交换，亦绝不用两次 `WallUnixUs` 相减计算本机耗时或 RTT。
- `WallUnixMs(u64)`：毫秒级 `CLOCK_REALTIME` 墙钟时间戳，仅用于诊断日志批次时间戳与设备发现列表中头显最近活跃时间展示。

### 2. `PICOTRK2`（`abi_version = 3`）物理分槽布局与只读导出

`TrackingShmLayoutV2`（`#[repr(C)]`，魔数 `*b"PICOTRK2"`，`abi_version = 3`，编译期静态断言零隐式对齐填充）将低频遥测、动态光学参数与高频位姿彻底分槽隔离：

- **1Hz 低频链路与电量原子区 `LinkTelemetryAtomics`**：使用独立原子字段存放 `session_gen: AtomicU64`、`ntp_offset_ns: AtomicI64`、`rtt_us: AtomicU64`、`display_period_ns: AtomicU64` 以及头显和左右手柄的电量百分比与充电标志。后台每秒更新 `ClockSync` 或电量时，**只原子写入 `LinkTelemetryAtomics` 字段，绝不修改 `pose_slots`、位姿 `sample_time` 或 `published_pose_count`**。
- **动态光学参数槽 `optical: OpticalShmSlot`**：独立 SeqLock 槽位，承载头显 `FovChangedEvent` 直接上报并经视锥合法性校验后的 OpenXR 弧度左右眼 `EyeFovRad`、`IpdChangedEvent` 瞳距、`ViewLocationsEvent` 双目相对头显中心变换与 `UpdateLocalSpaceHeightEvent` 地面层高。更新光学参数绝不触碰 `pose_slots` 或递增 `published_pose_count`；`libopenxr_pico.so` 在 `xrLocateViews` 中无锁读取并回退默认光学初值。
- **90/120Hz 高频追踪双槽区 `pose_slots: [PoseShmSlot; 2]`**：采用 Ping-Pong 双缓冲配合奇数写中/偶数可读的 `seq: AtomicU64` SeqLock；槽内 `PoseFrameData`（含本机同源 `sample_time: MonotonicNs`、原始头显 `headset_timestamp_ns: u64`、HMD 6DoF、左右手柄、左右手 26 关节骨架、世界系眼动注视与 52 维 PICO 官方非字母序 `FacialSimulationState`）按 `[AtomicU64; POSE_FRAME_WORDS]` 逐 64 位原子词存取，彻底消除跨进程并发读写共享内存时构造 Rust 引用导致的未定义行为。每次写入新位姿都在非活跃槽完成后切换 `active_pose_slot: AtomicU64` 并递增 `published_pose_count: AtomicU64`。当 `session_gen == 0` 或 `published_pose_count == 0` 时，`TrackingShmReader::read_latest_pose()` 直接返回 `None`。
- **`memfd` 权限收紧、写封存与 `/proc/self/fd` 只读重开**：`TrackingShmWriter` 通过 `memfd_create` 创建匿名内存文件、`ftruncate` 到 `size_of::<TrackingShmLayoutV2>()` 并建立写端 `MAP_SHARED` 映射后，立即调用 `fchmod(0o400)` 清除 inode 写权限位并施加 `F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_FUTURE_WRITE | F_SEAL_SEAL`；在响应 OpenXR `Handshake` 导出 FD 前，通过 `/proc/self/fd/{memfd}` 以 `O_RDONLY | O_CLOEXEC` 重新打开只读文件描述符再经 `SCM_RIGHTS` 发送，确保客户端既无法通过 `/proc/self/fd` 以 `O_RDWR` 重开，也无法执行 `mmap(..., PROT_WRITE, MAP_SHARED, ...)`。

---

## 五、Control / Render `v2.0` 通信协议与服务端单向分配四态 Swapchain

### 1. `SCM_RIGHTS` 同步收发与零 FD 泄漏保护

- 发送端固定携带 `libc::MSG_NOSIGNAL`，防止对端异常退出时向宿主 VR 游戏进程触发 `SIGPIPE`；循环处理 `EINTR` 与流式分片。
- 接收端固定携带 `libc::MSG_CMSG_CLOEXEC`；`recvmsg` 返回后**第一时间遍历控制消息将所有收到的原始 FD 包装为 `OwnedFd`**，随后再检查 `msg_flags & libc::MSG_CTRUNC != 0`、载荷长度上限、流截断及 JSON/报文反序列化。一旦检测到 `MSG_CTRUNC` 或任何解码失败，函数返回错误的同时所有已包装的 `OwnedFd` 自动随作用域销毁关闭，保证零文件描述符泄漏。

### 2. Control `v2.0`（`$XDG_RUNTIME_DIR/pico-rs/gui.sock`）

- **自包含快照同步**：客户端完成 `v2.0` 握手后收到的首个 `HandshakeAck` 直接内嵌最新完整 `DaemonStateView`；后续每次状态变化通过 `StateSnapshot(DaemonStateView)` 推送完整快照。无线连接等待用户确认时，`DaemonStateView` 的连接状态变体直接内嵌 `PendingConfirmView { request_token, hmd_name, peer_ip, remaining_ms }`，即使 `pico-gui` 在请求到达数秒后才被 `GuiSupervisor` 拉起，首包即可准确渲染确认弹窗与剩余倒计时。
- **双工请求匹配与诊断分流**：前端发出的所有控制操作均携带 `request_id: u64`，后台以 `ControlResponse { request_id, result }` 精确匹配应答；高频日志批次与链路/追踪实时遥测走独立的 `DiagnosticFrame` 消息类型，后台发送队列满时直接丢弃新日志并累加下一批的 `dropped_logs: u64` 计数，绝不挤占或阻塞控制状态与命令通道。其中 Ch0 `ClockSyncResponse` 仅经 `PICOTRK2` 与 `TrackingTelemetry` 刷新 RTT 与时钟漂移，绝不向 `LinkTelemetry` 写入 `0` 码率；Ch1 `streaming_qos_sample` 仅在已授权且存在活跃视频推流会话时推送实时接收码率，无活跃流时按阶段 1 实测规则直接丢弃并记 `trace!` 日志；握手获得友好头显名称后按 `service_id`（优先）或同 `peer_ip` 回填 `discovered_headsets`，周期发现广播保留已回填名称且在 IP/端口/名称均无变化时不空刷 `revision`。
- **双重单实例保障**：后台 `GuiSupervisor` 维护唯一子进程句柄避免重复拉起；同时 `pico-gui` 进程启动入口立即对 `$XDG_RUNTIME_DIR/pico-rs/gui.lock` 执行非阻塞 `SingleInstanceLock::acquire`，用户手动重复执行 `pico-gui` 时也会立即检测到已运行并干净退出。
- **`pico-gui` 一键启动与优雅停止独立 `pico-agent` 链路**：
  - **可执行文件查找顺序与测试覆盖环境变量**：优先读取可选环境变量 `PICO_RS_AGENT_BIN`；当 `PICO_RS_AGENT_BIN` 非空时**仅**校验并执行该指定路径（文件缺失、非普通文件或缺少当前用户执行权限时直接报错，绝不静默回退，便于黑盒测试稳定验证异常路径）；当 `PICO_RS_AGENT_BIN` 未设置或为空时，先查找当前 `pico-gui` 可执行文件（`std::env::current_exe()`）同目录下的 `pico-agent`，再按 `$PATH` 查找可执行文件。
  - **隔离环境透传与彻底脱离生命周期启动**：启动子进程时显式透传当前有效运行目录 `PICO_RS_RUNTIME_DIR` 并继承 `XDG_RUNTIME_DIR`、`XDG_CONFIG_HOME`、`RUST_LOG` 等隔离环境变量，不触碰或调用任何 `systemd` 单元；将 `stdin/stdout/stderr` 全部重定向为 `Stdio::null()`（防止 `pico-gui` 退出后触发 `SIGPIPE`）；在子进程 `pre_exec` 中调用 `libc::setsid()` 脱离控制终端与进程组，保证关闭或退出 `pico-gui` 后 `pico-agent` 继续独立常驻，并保留 `pico-agent` 原有的 `0o700` 运行目录校验与 `agent.lock` 非阻塞单实例锁；父进程侧立即将 `Child` 移交专用后台 `wait()` 回收线程，确保无论启动失败、单实例锁竞争退出还是后续点击停止退出均零 `<defunct>` 僵尸进程；拉起瞬间若外部已有 `pico-agent` 抢先持锁并随即建连 `gui.sock`，前端以建连在线为准不卡在报错态。
  - **经 `gui.sock` 优雅停止与防误点确认**：新增 `ControlCommand::ShutdownAgent`。前端在存在活跃头显连接（`Authorized` / `AwaitingWirelessConfirm` / `HandshakingCh0`）或活跃 OpenXR 会话（`openxr_active_sessions > 0`）时强制弹出中文风险确认弹窗（「确认停止」/「取消」，确认期间若后台离线自动收起），无活跃会话时直接发送 `ShutdownAgent` 并进入防重复点击的「正在停止…」态。`pico-agent` 收到 `ShutdownAgent` 后先将 `ControlServerMessage::Response { request_id, result: Ok(()) }` 完整写入并 `flush` 至 `gui.sock`，收到写完通知后再退出主循环，依次清理活跃头显会话、`MediaSessionGate`、`PICOTRK2` 共享内存世代、OpenXR 会话与 FD、系统托盘、`gui.sock`/`openxr.sock` 及 `agent.lock` 并以退出码 `0` 正常退出；`pico-gui` 将该断连识别为主动停止后的预期离线状态，不误报异常断线错误，并在四页与侧栏同步呈现离线/启动中/在线/停止中/已停止状态。

### 3. Render `v2.0`（`$XDG_RUNTIME_DIR/pico-rs/openxr.sock` 及 `$XDG_STATE_HOME/pico-rs/openxr.sock` 容器直通回退）与四态 Swapchain

- **双路径等效监听与 Steam Pressure Vessel 容器回退**：`pico-agent` 在维持原有 `$PICO_RS_RUNTIME_DIR/openxr.sock`（默认 `$XDG_RUNTIME_DIR/pico-rs/openxr.sock`）主监听不变的前提下，同时在 `$PICO_RS_STATE_DIR/openxr.sock`（默认 `$XDG_STATE_HOME/pico-rs/openxr.sock` / `~/.local/state/pico-rs/openxr.sock`，目录权限严格收紧为 `0o700`、拒绝软链、通过 `openxr_state.lock` 非阻塞排他锁防止隔离实例抢占或误删活跃实例套接字、停服时同步清理）提供共享同一 `client_id` 分配器与会话表的等效渲染 IPC 入口；当 `PICO_RS_RUNTIME_DIR` 显式指向非默认隔离目录且未设置 `PICO_RS_STATE_DIR`/`XDG_STATE_HOME` 时，服务端与 `libopenxr_pico.so` 均不隐式落入宿主机 `$HOME/.local/state/pico-rs`。`libopenxr_pico.so`（含 `RenderIpcPool` 附加连接池）在未显式设置 `PICO_OPENXR_SOCKET` 且主路径不可达（如隔离了 `/run/user/<uid>` 但共享 `$HOME` 的 Steam 容器）时自动回退直连该路径，并照常经 `SCM_RIGHTS` 接收只读 `PICOTRK2` 共享内存与 GPU/同步 FD。
- **OpenXR `active_runtime.json` 与 OpenVR `openvrpaths.vrpath`（`xrizer`）联动切换**：在「设置 -> 实验室 -> OpenXR 运行时」或头显 Ch1 `ChangeConfigEvent` 激活 `PICO XR` 时，除原子写入 `openxr_pico_manifest.json` 与 `active_runtime.json` 软链外，常驻后台按需动态探测本机有效 `xrizer`（按 `PICO_XRIZER_PATH` 覆盖或 `/opt/xrizer` 等标准路径），自动将原有 `~/.config/openvr/openvrpaths.vrpath` 持久化备份至同目录 `.pico-rs-backup` 并在同配置目录记录 `openvr_takeover_state.json` 接管元数据（重复激活或路径迁移均绝不覆写原始备份），随后指向 `xrizer`；切回「外部 SteamVR（停用 PICO XR）」时同步原子还原两份配置并清理备份与元数据（即便 `xrizer` 中途被卸载或迁移也能彻底清除残留死路径）；若本机未装 `xrizer`，不影响 `PICO XR` 自身 OpenXR 激活，并在「系统与诊断」只读呈现探测与接管状态。

- **编译期防吞错 `RenderRpc`**：每个渲染请求结构体实现关联类型特征 `pub trait RenderRpc { type OkPayload; ... }`。线缆响应统一编码为 `Result<RenderOkEnvelope, RenderRpcError>`，`RenderIpcClient::call<R: RenderRpc>` 内部将服务端返回的 `Err(rpc_err)` 直接转换为 `Err(RenderClientError::Server(rpc_err))` 返回，成功分支类型固定为 `(R::OkPayload, Vec<OwnedFd>)`，客户端代码在类型上无法忽略服务端业务错误。
- **后台单向分配 Swapchain**：`pico-openxr` 在 `CreateSession` 时上报宿主应用的 `vulkan_device_uuid`，在 `CreateSwapchain` 时请求尺寸、格式与图像用途；**只有 `pico-agent` 有权分配 Swapchain 后备存储**，返回 `SwapchainBacking`：
  - `SwapchainBacking::MetadataOnly { slot_count: u32 }`：阶段 1 骨架及无兼容 GPU 环境下的纯槽位元数据模式（不附带 GPU FD）；
  - `SwapchainBacking::ImportedGpuImages { images: Vec<ImportedGpuImageDesc>, has_sync_semaphore: bool }`：阶段 2 在同一物理 GPU 上由后台分配外部显存图像与同步信号量，并通过 `SCM_RIGHTS` 将 DMA-BUF / Opaque FD 下发给客户端导入。
- **统一四态槽位状态机 `SwapchainSlotTracker`**：无论后备存储是 `MetadataOnly` 还是 `ImportedGpuImages`，服务端对每个 Swapchain 的每个图像槽位统一执行以下四态流转：

```mermaid
stateDiagram-v2
    [*] --> Free
    Free --> AcquiredByApp : AcquireSwapchainImage
    AcquiredByApp --> ReleasedReady : ReleaseSwapchainImage
    ReleasedReady --> InFlightConsumer : EndFrame 提交消费
    ReleasedReady --> AcquiredByApp : 未提交新帧前被重新获取或覆盖回收
    InFlightConsumer --> Free : 消费完成且未被提前预约
    InFlightConsumer --> AcquiredByApp : 消费完成且已被提前 Acquire 预约
```

  - `AcquireSwapchainImage`（配合 `WaitSwapchainImage` 校验已就绪）：优先将空闲槽位从 `Free` 切换为 `AcquiredByApp`；当应用尚未持满全部槽位而剩余槽位均处于 `InFlightConsumer` 时，按提交 FIFO 预约最早的在途槽位索引并保持其 `InFlightConsumer` 状态，由 `WaitSwapchainImage` 按 `timeout_ns` 在服务端异步等待下游 `complete_consume` 归还后移交 `AcquiredByApp`（超时返回 `XR_TIMEOUT_EXPIRED`；仅当全部槽位均已被应用获取且尚未释放时才返回 `XR_ERROR_CALL_ORDER_INVALID`）。
  - `ReleaseSwapchainImage`：**只将 `AcquiredByApp` 槽位推进至 `ReleasedReady`**（标记为最新已渲染待提交图像），绝不在此刻直接退回 `Free`，防止应用在调用 `EndFrame` 前下一轮 `Acquire` 踩踏刚画完的图像。
  - `EndFrame`：先校验本帧引用的全部 Swapchain 均存在 `ReleasedReady` 槽位，再统一锁定为 `InFlightConsumer` 送入下游消费管线（若此前已有未被 `EndFrame` 消费的旧 `ReleasedReady` 槽位则将其回收回 `Free`）；待下游消费完成后显式调用 `complete_consume`，若该槽位已被提前 `Acquire` 预约则直接移交为 `AcquiredByApp`（并唤醒挂起的 `WaitSwapchainImage`），否则归还为 `Free`。

---

## 六、阶段 1 已实证范围与阶段 2（M2 / M3）扩展边界

### 1. 阶段 1 已实证与阶段 2 待实机补证的协议划分

| 划分 | 具体覆盖内容 |
| :--- | :--- |
| **阶段 1 已抓包实证（本阶段直接固化）** | 双端口监听与局域网三通道发现（UDP `61537` 广播、mDNS `_picoxrss2._tcp.local.`、19 字节手动 IP 探测）、反向 TCP 建连与 17 字节 `PRC1` 前导帧、`[ch:u8][len:be32]` 分帧、Ch0 控制命令与四时间戳 NTP 公式、双层保活模型、访客/同账号校验与无线确认 30s 状态机、19 组串流参数与 10 字段 `vstChromaKey` 精确换算、4 种 MIME 剪贴板同步、虚拟屏增删改三帧时序、PCH 键鼠反控非对称回显规则、`DynamicCommandEvent` 边界及默认双向 48kHz PCM 音频基线参数。 |
| **阶段 2 待有 GPU / 物理直连实机补证** | 活跃视频流下的 `SetStreamingSessionParamRequest` 完整桌面/VR 字段、`UdpProbeSession` 探针格式与 ABR 动态码率调节闭环、活跃流切分辨率触发的 `ChangeDisplayStreamingParamRequest` 时序、`lab.quic=true` QUIC 传输通道映射、USB CSP 透传与 DP 模式 457-bit 逐眼元数据校验、独立 OpenXR / 空间串流起流与 Alpha/Depth 图层编码打包细节。 |

### 2. M2-A 已落地架构与 M2-B / M3 通用接入落点

架构设计与代码契约不绑定任何特定显卡厂商或特定 Wayland 合成器，统一基于跨厂商 Linux 标准图形、视频与桌面协议在运行时动态探测能力，并通过 `DaemonStateView.host_capabilities`（`HostCapabilities`）如实向前端上报三大类标准能力（视频编码与显存共享能力、桌面采集与外设能力、有线直连显示能力）：

- **M2-A（已落地：真实物理屏探测 + 跨显卡零拷贝 Swapchain / `SYNC_FD` + 统一 GPU 预处理与 Vulkan Video 编码底座 + 路线 2 三级自适应桌面采集）**：
  - **真实物理显示器探测与无损串流切分辨率**（`crates/pico-agent/src/capabilities.rs`、`connection_slot.rs`）：通过 Wayland `wl_output (v1..v4)` 与 `/sys/class/drm/card*-*/modes` 融合探测本机真实物理显示器的当前分辨率、刷新率与去重降序模式列表，线缆 `DisplayInfo` 中所有分辨率项的 `scale` 恒填 `1.0`；无 Wayland 且无 DRM 连接器的纯无头环境保留确定性兜底。头显针对物理屏发送 `SetDisplayResolutionRequest` 时，**绝不修改宿主合成器的真实物理显示输出模式**，仅产出 `PhysicalStreamResize` 热更新预处理缩放目标与视频编码器分辨率，并严格按阶段 1 实证顺序回发 `SetDisplayResolutionResponse` 与 `UpdateDisplayLayoutEvent`。
  - **跨厂商 Vulkan 外部显存 3 槽 Swapchain 分配器与每帧 `VkQueue SYNC_FD` 显式同步**（`crates/pico-agent/src/gpu_vulkan.rs`、`crates/pico-openxr/src/vulkan.rs`）：
    - 服务端 `VulkanGpuContext` 按客户端在 `CreateSession` 上报的 `vulkan_device_uuid` 精确匹配物理 GPU（无头全零 UUID `[0u8; 16]` 保留元数据兜底）；单采样单图层（`sample_count == 1 && array_size == 1`）且硬件支持 DRM Format Modifier 时优先分配 `VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT` + `DMA_BUF_BIT_EXT` 导出 3 槽图像与 modifier/pitch 元数据；遇到 MSAA（`sample_count > 1`）、多图层（`array_size > 1`）或不支持 Modifier 时自动回退 `VK_IMAGE_TILING_OPTIMAL` + `OPAQUE_FD_BIT_KHR`。生产运行时默认采用 `Deferred` 槽位回收策略，在 GPU 读取完成后再归还 `InFlightConsumer -> Free`。
    - 客户端 `pico-openxr` 在 `xrEndFrame` 中通过宿主应用绑定的真实 `VkQueue` 异步提交具备 `VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT` 导出能力的二值 `VkSemaphore`，调用 `vkGetSemaphoreFdKHR` 导出 `SYNC_FD` 并经 `SCM_RIGHTS` 随 `EndFrameRequest` 发送给服务端，绝不在游戏渲染线程调用 `vkQueueWaitIdle`/`vkDeviceWaitIdle`，也不强开 Vulkan 1.2 `timelineSemaphore` feature；`pico-openxr` 依赖树继续保持零 `tokio` / 零 `pico-protocol` / 零 `gpui-kit` / 零 `wayland*` / 零 `zbus`，动态导出符号唯一为 `xrNegotiateLoaderRuntimeInterface`。
  - **统一 GPU 预处理 `FramePreprocessPass` 与通用硬件视频编码底座**（`crates/pico-agent/src/preprocess.rs`、`shaders/frame_preprocess.comp`、`video_encoder.rs`）：
    - `FramePreprocessPass` 直接加载经 `glslc` 编译并通过 `spirv-val` 校验入库的洁净室 SPIR-V 字节码（`frame_preprocess_nv12.spv`、`frame_preprocess_p010.spv`，零运行时着色器编译依赖）。处理 OpenXR 投影层时先经 `VK_KHR_external_semaphore_fd` 导入并等待客户端 `SYNC_FD`，再通过单次 2×2 宏块 Compute Dispatch 同时完成区域裁剪 / 双目 SBS 左右拼接、双线性缩放与 RGBA/BGRA → BT.709 limited-range `NV12`（8-bit）/ `P010`（10-bit 高位对齐）色彩转换并拷入下游编码器多平面源图，读取完成后立即回调归还上游 Swapchain 或抓屏缓冲槽位。
    - 通用 `VideoEncoderBackend` trait 统一提供热打 IDR（`request_idr`）、动态码率更新（`update_bitrate`）与动态分辨率重建（`reconfigure`）。跨厂商主后端 `VulkanVideoBackend` 基于 `VK_KHR_video_queue` / `VK_KHR_video_encode_queue` / `VK_KHR_video_encode_h264` / `VK_KHR_video_encode_h265` 动态查询队列族、DPB 布局与码率控制模式，完整支持 H.264 8-bit（`NV12`）、HEVC 8-bit（`NV12`）与 HEVC 10-bit（`P010`），输出标准 Annex-B 码流，并在集成测试辅助模块（`crates/pico-agent/tests/common/bitstream_verifier.rs`）中提供 `LocalBitstreamVerifierSink` 供端到端 `ffmpeg` 逐帧解码校验。
    - `capabilities.rs` 通过 `ash` 动态探测当前物理 GPU 的 Vulkan Video 编码队列族与扩展能力（`VK_KHR_video_encode_queue` / `VK_KHR_video_encode_h264` / `VK_KHR_video_encode_h265` 及 10-bit profile），如实上报 `VideoEncoderBackendKind::VulkanVideo` 与受支持的硬件编码规格（H.264 / HEVC / HEVC 10-bit），无兼容扩展或无头环境时优雅降级。
  - **路线 2 三级自适应桌面采集源 `DesktopCaptureSource` 与进程内 `zbus` Portal 探测**（`crates/pico-agent/src/desktop_capture.rs`、`capabilities.rs`、`crates/pico-ipc/src/control.rs`）：
    - 复用工作区已有锁定的 `wayland-client`、`wayland-protocols`、`wayland-protocols-wlr`、`zbus` 与 `pipewire`（仅 `pico-agent` 依赖，`Cargo.lock` 零新增外部第三方 crate）；`capabilities.rs` 基于 `wayland-client` 统一提供协议能力探测、物理显示器枚举与单连接事件驱动的虚拟输出就绪等待（零短连接轮询），`DesktopCaptureSource` 在单条 Wayland 连接上完成原生抓屏协议判别与会话复用，并以进程内 `zbus` 替代外部 `gdbus` 子进程，通过向后兼容的 `DesktopPortalCapabilities` 字段（`wayland_image_copy_capture`、`wayland_wlr_screencopy`，`#[serde(default)]` 保持 `pico-ipc v2.0` 兼容）如实上报原生 Wayland 与 Portal 抓屏可用性。
    - 运行时按协议探测结果自动选路（零合成器名称硬编码）：
      1. **第一优先级**：原生 Wayland `ext-image-copy-capture-v1` + `ext-image-capture-source-v1` + `zwp_linux_dmabuf_v1`，由服务端按合成器约束分配可导出 DMA-BUF `VkImage` 槽位池并封装为 `wl_buffer` 零拷贝填充（支持 `paint_cursors`、`CLOCK_MONOTONIC` 时间戳、脏区矩形提取及 `wl_shm` 兜底）；
      2. **第二优先级**：回退 `zwlr-screencopy-v1`（优先 `linux_dmabuf` 零拷贝，不支持时 `wl_shm` 兜底）；
      3. **第三优先级**：兜底 XDG Desktop Portal `org.freedesktop.portal.ScreenCast`（`CreateSession` → `SelectSources` + 可配置隔离路径 `RestoreTokenStore` → `Start` → `OpenPipeWireRemote`，并在整个抓屏生命周期保持创建会话的原 `zbus::Connection` 存活直至在同一 D-Bus 连接上完成 `Session.Close`）+ PipeWire 视频流（优先 `SPA_DATA_DmaBuf` 零拷贝导入 Vulkan，不支持时自动回退 `SPA_DATA_MemFd` / `SPA_DATA_MemPtr` 上传）。
    - `DesktopStreamPipeline` 将 `DesktopCaptureSource`、`FramePreprocessPass` 与 `VideoEncoderBackend` 串联，支持无损热更新目标串流分辨率。
- **M2-B（已落地：阶段 2 无线桌面出画、VR 双目出画、`"PUPB"` UDP 探针与 90 Hz 追踪闭环）**：
  - **数据流与通道总览**：
    ```mermaid
    flowchart LR
        CAP["DesktopCaptureSource (Wayland/Portal)"] --> PRE_D["FramePreprocessPass (HEVC 64px 高度对齐补黑)"]
        PRE_D --> ENC_D["VulkanVideoBackend (HEVC 无限 GOP)"]
        ENC_D --> HDR_D["60B 视频头 + TCP Ch 0x05/0x07 -> HMD"]

        OXR_APP["OpenXR 游戏 (libopenxr_pico.so)"] -- "EndFrame + SYNC_FD" --> PRE_VR["左右眼独立 FramePreprocessPass"]
        PRE_VR --> ENC_VR["左右眼独立 VulkanVideoBackend (默认 H.264 / 可配 HEVC)"]
        ENC_VR --> HDR_VR["60B 混合端序头 (-q / 逐眼注视点 / 头显时钟) -> Ch 0x05 / Ch 0x07"]

        HMD_TRK["HMD Ch 0x04 (0x20C9 90Hz 追踪与光学)"] --> ING["TrackingIngestor (pico-agent)"]
        ING -- "无锁写" --> SHM["PICOTRK2 SHM (位姿/手势/眼追/面捕 + 光学槽)"]
        SHM -- "只读无锁读" --> OXR_APP

        UDP["PUPB 单播 UDP 探针 (64B/1200B <-> 40B)"] --> CORE["DaemonCore (单任务零 Mutex)"]
        ING --> CORE
        CORE -- "StreamingTelemetryView + TrackingTelemetryView" --> GUI["pico-gui"]
    ```
  - **无线桌面出画**（`crates/pico-agent/src/wireless_stream.rs`、`daemon_core/wireless_control.rs`）：在已授权会话门控（`MediaSessionGate`）内响应 `StartDisplayStreamingRequest`、`ChangeDisplayStreamingParamRequest`、`SetDisplayResolutionRequest`、`CloseDisplayRequest` 与 `StopDisplayStreamingRequest`，通过 `ChannelTable` 动态避让 `0`/`0xFE`/`PICOConnect`/对端保留通道（如 `"PDC"`）分配 `AudioTrack[1]`（绑定为 `MediaChannelRole::HeadsetMicInbound`，受 `MediaSessionGate` 与 `audio_mic_enabled` 门控并严禁写入宿主机扬声器播放后端）、`ControlTrack` 与 1..N 条 `VideoFeedback(track_idx)` 通道（标准握手下保持 `2/3/4/5/6/7...`）。按 `display_id` 维护独立 `DesktopWirelessWorker` 集合（主物理屏走物理抓屏源，新增虚拟屏 `PICODisplay0` 等走轻量纯黑帧源建流即发初始 HEVC IDR 并响应按轨 `0xbd 0x01` 补发 IDR）；仅当该轨分辨率实际变化时重建编码器并归零该轨 `frame_index`，增删虚拟屏、同分辨率切帧率（`reconfigure` 透传新 `fps` 刷新码控 `frame_rate_numerator` 与 SPS/VUI `time_scale`）或 7 步切分辨率后续重协商均保持未改分辨率屏幕 `frame_index` 连续不归零；单屏停流或关屏仅清理目标轨并保留其余活跃轨不断流，全部停流后才发送 `Transition` 过渡态回 `Idle`；并行运行 10 Hz `"PUPB"` (`64 B` / `40 B`) UDP 探针、1 Hz `ControlTrack` `autoRatePanel` 与桌面统计回报解析。
  - **VR 双目出画与 ET-AADT 正向网格预压缩**（`crates/pico-agent/src/wireless_stream.rs`、`preprocess.rs`、`vr_pipeline`）：完整驱动 `GetSteamVRState` / `LaunchSteamVR` / `StartSteamVRStreaming` 及优雅退出 VR 切回桌面流的状态机（含 `action_type=0` 过渡态与 `action_type=2` VR 态非对称动态通道重协商）；默认首选编码格式对齐 `S10`/`S10b` 实测为 `H.264 / AVC`（`codec=1` / `"avc"`，支持显式配置切换 `HEVC` 并在显卡不支持 H.264 硬编时自动回退 HEVC）；将 OpenXR `EndFrame` 提交的双目投影层经 `SYNC_FD` GPU 同步等待后分别由左右眼独立 `FramePreprocessPass` + `VulkanVideoBackend` 编码，从头显响应分配的左眼 `Ch 0x05` / 右眼 `Ch 0x07` 推送（左右眼各自支持逆向 `0xbd 0x01` 按需 IDR）；60B 混合端序视频包头严格按 `S10` 规范成对回填头显世界系渲染头部位姿 `-q`、位置、与 GPU 预处理同帧冻结的逐眼 `1/256` 量化注视中心（`[0.375, 0.625]` 限幅与眨眼/丢追保持）及对应头显 `CLOCK_MONOTONIC` 纳秒时间戳；默认启用 `VrEncodeScalingMode::EtAadt`（按头显 `31x31` 双段 ET-AADT 展开网格的分段线性逆变换执行 GPU 正向预压缩，`<3000` 协商 `align64(src / 2)`、`>=3000` 协商 `align64(src * 5 / 12)`），同时保留 `LinearDirect`（`1:1` `coded == src` 直线编码）与 `ScaledHalfLinear`（半尺寸线性缩放）供基准测试使用。
  - **90 Hz 追踪写入 `PICOTRK2` 与实时状态回流 `pico-gui`**（`crates/pico-agent/src/tracking_ingest.rs`、`crates/pico-ipc/src/shm.rs`、`control.rs`、`crates/pico-openxr`、`crates/pico-gui`）：持续解析 `Ch 0x04`（`0x20 0xC9` 前缀）90 Hz `DevicePoseEvent`、`EyeTrackingDataEvent`（含 `EyeGazeData2D` NDC `[-1, 1]` 注视点映射）、`HandJointLocationsEvent`（`HandPosef` 四元数在 `tag 1`）、`FacialSimulationDataEvent`（PICO 官方非字母序 52 维 `BlendShapeIndex`）、`FovChangedEvent`（原生 OpenXR 弧度）、`IpdChangedEvent`、`ViewLocationsEvent`、`UpdateLocalSpaceHeightEvent` 与 `SyncManagerStatsEvent`（`fixed64` 刷新率），将头显单调时间戳按 `ClockSync` 折算至本机 `MonotonicNs` 同时保留原始头显纳秒时间戳写入 `PICOTRK2`，经 `libopenxr_pico.so` 无锁读取并输出动态 `XrFovf` 与双目视图位姿；无线出画模式、编码器、可见/编码分辨率、实推帧率/码率、`"PUPB"` UDP RTT/丢包、90 Hz 追踪帧率及手势/眼追/面捕活跃状态统一经 `pico-ipc` 回流至 `pico-gui` 清晰展示。
- **M3（标准 Wayland `wp_drm_lease_device_v1` 有线 DP-VR 直连）**：
  - 基于标准 Wayland `wp_drm_lease_device_v1` 协议在运行时探测可租用非桌面连接器，由 `pico-agent` 下游的 `DirectDpLeaseSink` 获取 DRM Lease Master 句柄后对处于 `InFlightConsumer` 状态的 Swapchain 图像执行 KMS 原子翻页（Atomic Page-Flip），垂直同步翻转完成后归还 `Free` 槽位并更新 `PICOTRK2` 中的 `display_period_ns`。

> 验证环境说明：架构与全仓代码保持跨显卡、跨 Wayland 合成器通用；M2-A 本机首批真机端到端验证已在独立隔离目录中实测通过物理屏探测、Vulkan Video 编码能力探测、OpenXR 跨进程零拷贝 `SYNC_FD` + `FramePreprocessPass` + `VulkanVideoBackend`（H.264 / HEVC 8-bit / HEVC 10-bit）`ffmpeg` 逐帧解码校验，以及原生 Wayland `ext-image-copy-capture-v1` 零拷贝桌面抓屏、无损切分辨率与 `zwlr-screencopy-v1` 路径。
