use pico_ipc::control::UiLocale;

macro_rules! define_text_keys {
    ($( $variant:ident => ($zh:literal, $en:literal) ),* $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum TextKey {
            $( $variant, )*
        }

        pub const ALL_TEXT_KEYS: &[TextKey] = &[
            $( TextKey::$variant, )*
        ];

        pub const fn tr(locale: UiLocale, key: TextKey) -> &'static str {
            match locale {
                UiLocale::ZhCn => match key {
                    $( TextKey::$variant => $zh, )*
                },
                UiLocale::En => match key {
                    $( TextKey::$variant => $en, )*
                },
            }
        }
    };
}

define_text_keys! {
    // Global shell & chrome
    AppTitle => ("PICO 互联", "PICO Connect"),
    GuestModeLabel => ("访客模式（免登录直连）", "Guest Mode (Local Direct)"),
    GuestModeTooltip => (
        "Linux 端免登录直连：默认使用本地局域网访客模式，配合 30 秒连接确认弹窗保障安全，无需登录外部账号。",
        "Login-free Linux direct connect: uses local LAN guest mode with a 30-second confirmation prompt for security, no external account required."
    ),
    TooltipMinimize => ("最小化", "Minimize"),
    TooltipClose => ("关闭", "Close"),
    ManualIpPlaceholder => (
        "输入头显 IPv4，例如 192.168.1.50…",
        "Enter headset IPv4, e.g. 192.168.1.50…"
    ),
    LogSearchPlaceholder => (
        "按关键字或模块名检索日志…",
        "Search logs by keyword or module…"
    ),

    // Shared status / link / service labels
    AgentStarting => ("正在启动后台…", "Starting daemon…"),
    AgentStopping => ("正在停止后台…", "Stopping daemon…"),
    AgentStopped => ("后台已停止", "Daemon Stopped"),
    AgentOffline => ("后台离线", "Daemon Offline"),
    AgentStoppedGracefullyNotice => (
        "后台服务已优雅停止，可随时点击「启动后台服务」重新开启。",
        "Background service stopped cleanly. Click \"Start Background Service\" anytime to restart it."
    ),
    AgentStopWaitTimeout => (
        "已发送停止指令，但后台服务尚未断开，请稍后重试。",
        "Stop command sent, but the background service has not disconnected yet. Please try again shortly."
    ),

    // Device page
    ConnWaiting => ("等待一体机接入", "Waiting for Headset"),
    OfflineStartingTitle => ("正在启动 PICO 互联后台服务…", "Starting PICO Connect Background Service…"),
    OfflineStartingBody => (
        "正在拉起常驻后台进程并建立本地控制通道，就绪后自动进入等待接入界面。",
        "Launching the background daemon and establishing the local control channel. Ready view will open automatically."
    ),
    OfflineStoppingTitle => ("正在停止后台服务…", "Stopping Background Service…"),
    OfflineStoppingBody => (
        "正在安全断开会话并清理本地控制套接字与共享内存。",
        "Safely closing active sessions and cleaning up local control sockets and shared memory."
    ),
    OfflineStoppedTitle => ("PICO 互联后台服务已停止", "PICO Connect Background Service Stopped"),
    OfflineStoppedBody => (
        "后台服务当前未运行。点击下方按钮启动独立后台服务即可等待头显接入。",
        "The background service is not running. Click below to start it and wait for headset connections."
    ),
    OfflineNotStartedTitle => ("PICO 互联后台服务未启动", "PICO Connect Background Service Not Running"),
    OfflineNotStartedBody => (
        "启动后台服务后即可通过 Wi-Fi 自动发现或手动 IP 接入 PICO 一体机。",
        "Start the background service to connect your PICO headset via Wi-Fi discovery or manual IP."
    ),
    BtnStarting => ("正在启动…", "Starting…"),
    BtnStopping => ("正在停止…", "Stopping…"),
    BtnRetryStartAgent => ("重试启动后台服务", "Retry Starting Service"),
    BtnStartAgent => ("启动后台服务", "Start Background Service"),
    FetchingLocalIp => ("获取本机地址中…", "Detecting local IP…"),
    LanLabel => ("局域网", "LAN"),
    WaitingSubHandshaking => (
        "检测到一体机正在握手接入，请稍候…",
        "Headset handshake detected. Please wait…"
    ),
    WaitingSubCh1Idle => (
        "底层连接通道已就绪，请在头戴端互联 App 发起连接，或点击下方主动连接头显 IP",
        "Control channel ready. Initiate a connection from the PICO Connect headset app or connect manually by IP below."
    ),
    WaitingSubAwaitingConfirm => (
        "收到来自一体机的无线连接请求，请在确认弹窗中选择同意或拒绝",
        "Wireless connection request received from headset. Accept or reject it in the confirmation dialog."
    ),
    WaitingSubDefault => (
        "请打开头戴端互联 App 并发起连接（免登录局域网直连，确保与电脑在同一网络下）",
        "Open PICO Connect on your headset to connect (login-free local LAN direct connect; keep headset and PC on the same network)."
    ),
    ConnectMethodsHeading => (
        "可以通过以下方式连接一体机和电脑",
        "Connect your headset and PC using one of the following methods"
    ),
    WifiConnectTitle => ("Wi-Fi 连接", "Wi-Fi Connection"),
    WifiConnectDesc => (
        "需要将一体机与电脑连接至同一 5G Wi-Fi 下",
        "Connect both your headset and PC to the same 5 GHz Wi-Fi network"
    ),
    ViewIpAddresses => ("查看 IP 地址", "View IP Addresses"),
    ConnectHeadsetIpLink => ("主动连接头显 IP ›", "Connect to Headset IP ›"),
    DpConnectTitle => ("DP 连接", "DP Connection"),
    DpConnectDesc => (
        "需要将头戴与电脑通过 DP 全功能线或 DP+USB 组合线连接",
        "Connect your headset and PC via a full-featured DisplayPort or DP+USB cable"
    ),
    UsbConnectTitle => ("USB 连接", "USB Connection"),
    UsbConnectDesc => (
        "需要将一体机与电脑通过 USB 3.0 线缆连接",
        "Connect your headset and PC using a USB 3.0 cable"
    ),
    UsbConnectM3Note => (
        "M3 阶段启用（当前用 Wi-Fi）",
        "Enabled in M3 (use Wi-Fi for now)"
    ),
    ConnTypeDp => ("DP 连接", "DisplayPort"),
    ConnTypeWifi => ("Wi-Fi 连接", "Wi-Fi"),
    BtnDisconnecting => ("断开中…", "Disconnecting…"),
    BtnDisconnect => ("断开", "Disconnect"),
    BtnReject => ("拒绝", "Reject"),
    LeftController => ("左手柄", "Left Controller"),
    Headset => ("头戴", "Headset"),
    RightController => ("右手柄", "Right Controller"),
    GamePerfPanelToggle => ("游戏串流性能面板", "Game Streaming Performance Overlay"),
    DesktopPerfPanelTitle => ("桌面串流性能面板", "Desktop Streaming Performance"),
    PerfCurrentBitrate => ("当前码率", "Current Bitrate"),
    PerfMaxBitrate => ("码率上限", "Max Bitrate"),
    PerfWiredBandwidth => ("有线带宽", "Wired Bandwidth"),
    PerfWifiBand => ("无线频段", "Wi-Fi Band"),
    PerfWifiBandwidth => ("无线带宽", "Wi-Fi Bandwidth"),
    PerfNetworkStrength => ("网络强度", "Signal"),
    PerfPcNetworkMode => ("PC 联网方式", "PC Network"),
    PerfGpuModel => ("显卡型号", "GPU Model"),
    DesktopScreenParamsTitle => ("桌面串流屏幕参数", "Desktop Streaming Displays"),
    NonePlaceholder => ("无", "None"),

    // Disconnect control hints
    DisconnectHintOffline => (
        "后台服务离线，暂无法执行断开操作",
        "Background service is offline; cannot disconnect right now"
    ),
    DisconnectHintAuthorized => (
        "断开应用层串流会话，底层通道将回到空闲保活状态",
        "Disconnect the active streaming session and return the control channel to idle keep-alive"
    ),
    DisconnectHintPendingConfirm => (
        "拒绝本次无线连接请求并退回空闲保活状态",
        "Reject this wireless connection request and return to idle keep-alive"
    ),
    DisconnectHintCh1Idle => (
        "当前无活跃串流会话（底层通道正处于空闲保活期）",
        "No active streaming session (control channel is in idle keep-alive)"
    ),
    DisconnectHintHandshaking => (
        "正在建立基础控制通道，请稍候",
        "Establishing the control channel, please wait"
    ),
    DisconnectHintDisconnected => (
        "当前尚未连接任何头显设备",
        "No headset is currently connected"
    ),

    // Settings page
    SettingsOfflineBanner => (
        "后台服务当前未在线，串流配置将在启动后台服务后可修改并实时同步（本地托盘与语言偏好不受影响）。",
        "Background service is offline. Streaming settings can be edited and synced once the service starts (local tray and language preferences still work)."
    ),
    AudioMicSub => (
        "通过 PipeWire 创建 PICO Headset Microphone，不改动系统默认输入",
        "Exposes a PipeWire virtual microphone (PICO Headset Microphone) without changing your system default input"
    ),
    AudioMicVolumeGainHint => (
        "0% 静音 · 50% 原音量（1.0x）· 100% 放大（2.0x），内置防溢出限幅",
        "0% mute · 50% unity (1.0x) · 100% boost (2.0x) with saturation protection"
    ),
    AudioMicVolumeMutedHint => (
        "开启「一体机麦克风」后可实时调节虚拟麦克风增益",
        "Enable Headset Microphone above to adjust virtual microphone gain"
    ),
    AudioMicDenoiseDisabledSub => (
        "后台暂未内置软件降噪处理，建议使用系统 PipeWire / EasyEffects 降噪模块",
        "Built-in noise suppression is not yet available in the daemon; use system PipeWire / EasyEffects filters instead"
    ),
    AudioAutoSwitchMicDisabledSub => (
        "暂不自动切换宿主机默认麦克风，请在录音或通话应用中手动选择 PICO Headset Microphone",
        "Automatic default-microphone switching is not enabled; select \"PICO Headset Microphone\" in your recording or call app"
    ),
    DesktopTextSharpenTitle => ("文字锐化", "Text Sharpening"),
    DesktopTextSharpenSub => (
        "增强文字内容边缘，使文字更清晰，注意可能对图像内容造成锯齿影响",
        "Enhances text edges for better legibility; may introduce aliasing on images"
    ),
    DesktopTextSharpenA11y => ("桌面文字锐化", "Desktop text sharpening"),
    DesktopAntiFlickerTitle => ("抗闪烁强度", "Anti-Flicker Strength"),
    DesktopAntiFlickerSub => (
        "提高抗闪烁强度可减少文字闪烁现象，但可能会带来边缘模糊增加（推荐值 -0.25）",
        "Reduces text shimmer at the cost of slightly softer edges (recommended: -0.25)"
    ),
    DesktopClipboardTitle => ("跨端剪贴板", "Cross-Device Clipboard"),
    DesktopClipboardSub => (
        "开启后，电脑和头戴端的剪贴板将默认互相同步以及更新覆盖",
        "Automatically synchronizes clipboard contents between your PC and headset"
    ),
    SteamVrRestartNotice => (
        "SteamVR 显示设置 (以下两项设置更改后需重启生效)",
        "SteamVR Display Settings (Restart required after changing the two settings below)"
    ),
    GameResolutionTitle => ("清晰度", "Video Resolution"),
    GameResolutionSub => (
        "选择单眼逻辑渲染分辨率档位（高画质档位需高阶显卡）",
        "Select per-eye logical render resolution preset (higher tiers require high-end GPUs)"
    ),
    GameBitrateTitle => ("码率", "Bitrate"),
    GameBitrateA11y => ("游戏串流码率", "Game streaming bitrate"),
    GameCodecTitle => ("编码方式", "Video Codec"),
    GameCodecSub => (
        "依据本机 GPU 硬件编码探测结果自动过滤不可用格式",
        "Automatically filters unavailable codecs based on detected host GPU hardware capabilities"
    ),
    GameMotionSmoothTitle => ("插帧", "SpaceWarp / Frame Interpolation"),
    GameMotionSmoothSub => (
        "降低渲染和传输性能要求，提高帧率表现，建议低显卡配置及弱网情况下使用",
        "Reduces rendering and bandwidth load to improve frame pacing; recommended for lower-end GPUs or weak networks"
    ),
    GameColorEnhanceTitle => ("色彩增强", "Color Enhancement"),
    GameColorEnhanceSub => (
        "调整游戏画面色彩风格（选择「关闭」将自动联动伽马值为 1.11）",
        "Adjust game color style (selecting \"Off\" automatically sets Gamma to 1.11)"
    ),
    GameFrameBufferTitle => ("帧缓冲", "Video Buffering"),
    GameFrameBufferSub => (
        "开启后会提高帧率，但在网络较差时会增加延时",
        "Improves frame pacing stability at the cost of higher latency on poor networks"
    ),
    GameImageSharpenTitle => ("图像锐化", "Image Sharpening"),
    GameImageSharpenSub => (
        "补偿图像轮廓，增强图像边缘及灰度跳变，使图像变得清晰",
        "Enhances contours and edges to produce a sharper image"
    ),
    GameVideoSuperResTitle => ("视频超分", "Super Resolution"),
    GameVideoSuperResSub => (
        "对低分辨率画面进行超分处理，增强画面细节显示",
        "Upscales lower-resolution frames to enhance perceived detail"
    ),
    GameGammaTitle => ("伽马值", "Gamma"),
    GameVstTitle => ("VST 环境透视模式", "VST Passthrough Chroma Key"),
    GameVstSub => (
        "开启后，可识别游戏场景中的颜色，并替换为物理环境透出，会有一定耗电上升",
        "Replaces a chosen color in VR scenes with real-world passthrough; increases headset power draw"
    ),
    GameVstCustomLink => ("自定义 ›", "Custom ›"),
    GameFaceTrackingTitle => ("表情模拟", "Face Tracking"),
    GameFaceTrackingSub => (
        "选择面部表情追踪传输模式（混合驱动中的语音口型待真机验证）",
        "Choose face tracking transmission mode (audio lipsync in hybrid mode is pending hardware verification)"
    ),
    GameControllerSensTitle => ("手柄灵敏度", "Controller Sensitivity"),
    GameControllerSensSub => (
        "提升手柄响应速度，如果发生过冲现象，建议降低至合适的灵敏度",
        "Increases controller responsiveness; lower this if you notice overshoot"
    ),
    GameHandTrackingTitle => ("手势追踪", "Hand Tracking"),
    GameHandTrackingSub => (
        "关闭后游戏中将不再传输手追数据，建议使用三方手追设备混搭时关闭",
        "Disable to stop sending hand tracking data to VR apps (useful with third-party tracking setups)"
    ),
    BtnResetSettings => ("重置设置", "Reset Settings"),
    AudioMicTitle => ("一体机麦克风", "Headset Microphone"),
    AudioMicVolumeLabel => ("麦克风音量", "Microphone Volume"),
    AudioMicVolumeA11y => ("一体机麦克风音量", "Headset microphone volume"),
    AudioMicDenoiseTitle => ("一体机麦克风降噪", "Microphone Noise Suppression"),
    AudioAutoSwitchMicTitle => (
        "串流连接后自动切换至一体机麦克风",
        "Auto-Switch to Headset Microphone on Connect"
    ),
    AudioDesktopSpatialTitle => (
        "桌面串流 Head-locked 空间音频",
        "Desktop Streaming Head-Locked Spatial Audio"
    ),
    AudioDesktopSpatialSub => (
        "关闭后，头戴端将以原始音频播放双声道，不做额外后处理",
        "When disabled, the headset plays raw stereo audio without spatial post-processing"
    ),
    AudioOutputTitle => ("声音输出", "Audio Output"),
    BtnResetAudioSettings => ("重置音频设置", "Reset Audio Settings"),
    GeneralAutoBitrateTitle => ("自动码率", "Auto Bitrate"),
    GeneralAutoBitrateSub => (
        "码率会根据网络状态动态调整，上限为上面“码率”已设置的值。",
        "Dynamically adjusts bitrate based on network conditions up to the configured maximum bitrate."
    ),
    GeneralConfirmWirelessTitle => ("无线连接时电脑端确认", "Confirm Wireless Connections on PC"),
    GeneralConfirmWirelessSub => (
        "关闭后，无需电脑端确认即可发起连接",
        "When disabled, wireless headsets can connect without a PC confirmation prompt"
    ),
    GeneralAutoKmTitle => ("自动接入键鼠反控", "Auto-Enable Keyboard & Mouse Control"),
    GeneralAutoKmSub => (
        "发现电脑时，自动接入键鼠反控但不显示串流桌面。可通过 Ctrl + Alt + K 快捷断开。",
        "Automatically enables keyboard/mouse control on discovery without showing desktop video. Press Ctrl + Alt + K to disconnect."
    ),
    GeneralAutostartTitle => ("开机自动运行", "Launch at Login"),
    GeneralAutostartSub => (
        "请通过桌面环境 XDG Autostart 配置 pico-agent",
        "Configure pico-agent via your desktop environment's XDG Autostart"
    ),
    GeneralCloseToTrayTitle => ("关闭应用时最小化到托盘", "Minimize to System Tray on Close"),
    GeneralCloseToTraySub => (
        "开启后关闭窗口仅收起面板并保持后台服务与系统托盘运行",
        "Closing the window hides the control panel while keeping the background service and tray running"
    ),
    GeneralLanguageTitle => ("语言", "Language"),
    GeneralLanguageSub => (
        "跟随系统或手动切换简体中文与 English，立即生效并同步托盘",
        "Follows your system locale by default, or switch immediately between Simplified Chinese and English (also updates the system tray)"
    ),
    GeneralSoftwareVersionTitle => ("软件版本", "Software Version"),
    LabDpPcvrTitle => ("DP-PCVR 模式", "DP-PCVR Mode"),
    LabOpenXrRuntimeTitle => ("OpenXR 运行时", "OpenXR Runtime"),
    LabOpenXrRuntimeSub => (
        "保持 PICO XR 运行本机 OpenXR（已装 xrizer 时含 OpenVR）；切至外部 SteamVR 将停用并还原配置",
        "Keep PICO XR for OpenXR (and OpenVR via xrizer); External SteamVR disables PICO XR and restores configs."
    ),
    OpenXrSteamVrNotDetected => ("未检测到已安装的外部 SteamVR", "External SteamVR not detected"),
    SwitchingEllipsis => ("切换中…", "Switching…"),
    LabDevModeTitle => ("PICOXR 开发者模式", "PICOXR Developer Mode"),
    LabDevModeSub => (
        "开启后可控制 Alpha 通道与 Depth 通道扩展数据（关闭时保留子开关记录）",
        "Enables Alpha and Depth channel toggles for extended XR data (sub-toggles are preserved when turned off)"
    ),
    LabAlphaChannel => ("Alpha 通道", "Alpha Channel"),
    LabDepthChannel => ("Depth 通道", "Depth Channel"),

    // Modals & VST Color Picker
    ModalConnectRequestTitle => ("连接请求", "Connection Request"),
    LabelHeadsetDevice => ("头显设备", "Headset"),
    LabelSourceIp => ("来源 IP", "Source IP"),
    BtnProcessing => ("处理中…", "Processing…"),
    BtnConfirming => ("正在确认…", "Confirming…"),
    BtnAcceptConnect => ("同意连接", "Accept"),
    ModalHighQualityTitle => ("高画质风险提示", "High Resolution Notice"),
    BtnCancel => ("取消", "Cancel"),
    BtnConfirm => ("确定", "Confirm"),
    ModalHighBitrateTitle => ("高码率风险提示", "High Bitrate Notice"),
    BtnGotIt => ("我知道了", "Got It"),
    ModalUltraBitrateTitle => ("超高码率风险警示", "Ultra-High Bitrate Warning"),
    ModalDevModeTitle => ("PICOXR 开发者模式", "PICOXR Developer Mode"),
    ModalDevModeBody => (
        "开发者模式下包含更多拓展信息（Alpha 通道与 Depth 通道），可能会提高传输与编解码负载，请谨慎开启。",
        "Developer Mode enables extended channel data (Alpha and Depth), which can increase bandwidth and encoding load. Enable with caution."
    ),
    BtnEnable => ("开启", "Enable"),
    ModalOpenXrFailedTitle => ("运行时切换失败", "Runtime Switch Failed"),
    BtnHelpCenter => ("帮助中心", "Help Center"),
    ModalResetGameTitle => ("是否重置当前设置项", "Reset Game Display Settings?"),
    ModalResetGameBody => (
        "将恢复「游戏显示」全部 13 项参数及 8 档清晰度各自记忆的码率为默认值，不影响桌面显示、音频与通用配置。",
        "Resets all 13 Game Display settings and per-preset remembered bitrates to defaults. Desktop Display, Audio, and General settings are not affected."
    ),
    BtnDiscard => ("放弃", "Cancel"),
    BtnReset => ("重置", "Reset"),
    ModalResetAudioTitle => ("是否重置当前音频设置项", "Reset Audio Settings?"),
    ModalResetAudioBody => (
        "将恢复「音频」页的一体机麦克风、麦克风音量、桌面空间音频与声音输出选项为默认值。",
        "Resets Headset Microphone, Microphone Volume, Desktop Spatial Audio, and Audio Output to their default values."
    ),
    ModalCloseTrayTitle => ("关闭应用时，将应用最小化到系统托盘", "Minimize to System Tray on Close?"),
    ModalCloseTrayBody => (
        "最小化到托盘会关闭控制窗口并保留后台服务与系统托盘运行；选择「直接退出」将同时停止后台服务。后续可在「设置 -> 通用」中随时修改。",
        "Minimizing to tray closes the window while keeping the background service and tray active. Choosing \"Quit Directly\" stops the background service as well. You can change this anytime in Settings -> General."
    ),
    BtnQuitDirectly => ("直接退出", "Quit Directly"),
    BtnMinimizeToTray => ("最小化到托盘", "Minimize to Tray"),
    ModalStreamingQuitTitle => ("串流进行中，是否结束串流并退出？", "Streaming in Progress — End Session and Quit?"),
    BtnQuit => ("退出", "Quit"),
    ModalStopAgentTitle => ("确认停止后台服务？", "Stop Background Service?"),
    ModalStopAgentBody => (
        "后台服务停止后将自动清理会话、共享内存与本地套接字；你可随时重新启动。",
        "Stopping the background service cleans up active sessions, shared memory, and local sockets. You can restart it at any time."
    ),
    BtnConfirmStop => ("确认停止", "Stop Service"),
    ModalViewIpTitle => ("查看 IP 地址", "Local IP Addresses"),
    ModalViewIpBody => (
        "在头戴端互联 App 的「手动输入 IP」中填入与头显同一局域网段的电脑 IP 地址：",
        "Enter the PC IP address on the same LAN subnet under \"Manual IP\" in the headset PICO Connect app:"
    ),
    NoLocalIpv4Detected => (
        "暂未探测到本机局域网 IPv4 地址",
        "No local LAN IPv4 address detected"
    ),
    ModalManualPeerTitle => ("主动连接头显 IP", "Connect to Headset IP"),
    ModalManualPeerBody => (
        "输入头显局域网 IPv4 地址（可选附加 :端口），或直接点选下方已发现设备：",
        "Enter your headset's LAN IPv4 address (optionally with :port), or select a discovered headset below:"
    ),
    BtnProbing => ("探测中…", "Probing…"),
    BtnConnect => ("连接", "Connect"),
    NoDiscoveredDevicesHint => (
        "暂未扫描到广播中的头显，请确认头戴端互联 App 已打开且处于同一局域网。",
        "No broadcasting headsets found yet. Make sure PICO Connect is open on your headset on the same LAN."
    ),
    BtnConnected => ("已连接", "Connected"),
    BtnClickToConnect => ("点选连接", "Connect"),
    VstPickerTitle => ("VST 透视抠像颜色设置", "VST Chroma Key Color Settings"),
    VstHistoryAndPresets => ("历史与预设颜色", "Recent & Preset Colors"),
    VstTolerance => ("容差", "Tolerance"),
    VstToleranceA11y => ("抠像容差", "Chroma key tolerance"),
    VstSmooth => ("平滑", "Smoothness"),
    VstSmoothA11y => ("抠像平滑", "Chroma key smoothness"),
    BtnApplyConfirm => ("确认", "Confirm"),

    // Support page
    SupportTitle => ("帮助中心", "Help Center"),
    SupportSubtitle => (
        "查看本地使用说明与协议文档，或一键导出本地诊断日志与完整服务状态快照。",
        "Browse local docs and protocol specs, or export diagnostic logs and daemon state."
    ),
    SupportLocalDocsTitle => ("本地使用帮助与协议文档", "Local Documentation & Protocol Specs"),
    SupportLocalDocsFallback => (
        "docs/（架构说明与阶段 1 / 2 协议规格）",
        "docs/ (Architecture & Protocol Specs)"
    ),
    BtnOpenDocsDir => ("打开文档目录", "Open Docs Folder"),
    SupportLogExportTitle => ("本地日志导出", "Local Diagnostic Log Export"),
    BtnPreparingLogs => ("正在整理日志…", "Preparing logs…"),
    BtnExport => ("导出", "Export"),
    SupportPrivacyTitle => ("连接与本地诊断说明", "Connection & Local Diagnostics"),
    SupportPrivacyBody => (
        "Linux 客户端采用免登录局域网直连，所有连接与串流均在本地局域网内完成；若遇到问题可点击上方「导出」获取完整本地诊断日志与状态快照，或在「系统与诊断」中查看硬件能力探测与实时日志。",
        "The Linux client connects directly over your local LAN without requiring an account. If you encounter an issue, click \"Export\" above to save full local diagnostic logs and daemon state, or inspect hardware capabilities and live logs under System & Diagnostics."
    ),

    // System & Diagnostics — Service & Hardware
    ServiceRunningBadge => ("运行中", "Running"),
    ServiceRunningDesc => (
        "pico-agent 已常驻运行，关闭控制窗口不会中断头显与 OpenXR 会话。",
        "pico-agent is running in the background. Closing this window will not interrupt headset or OpenXR sessions."
    ),
    ServiceStartingBadge => ("正在启动…", "Starting…"),
    ServiceStartingDesc => (
        "正在拉起独立后台守护进程并建立本地控制通道…",
        "Launching the standalone background daemon and opening the local control channel…"
    ),
    ServiceStoppingBadge => ("正在停止…", "Stopping…"),
    ServiceStoppingDesc => (
        "正在清理活跃会话、共享内存与本地套接字…",
        "Cleaning up active sessions, shared memory, and local sockets…"
    ),
    ServiceStoppedBadge => ("已停止", "Stopped"),
    ServiceStoppedDesc => (
        "后台服务已优雅停止，可随时点击右侧按钮重新开启。",
        "The background service stopped cleanly. Click the button on the right to start it again."
    ),
    ServiceNotRunningBadge => ("未运行", "Not Running"),
    ServiceNotRunningDesc => (
        "当前未连上后台服务，点击右侧按钮即可一键启动独立后台。",
        "Not connected to the background service. Click the button on the right to launch it."
    ),
    ServiceDaemonTitle => ("pico-agent 后台守护进程", "pico-agent Background Daemon"),
    BtnStopAgent => ("停止后台", "Stop Service"),
    BtnRetryStartShort => ("重试启动", "Retry Start"),
    BtnStartAgentShort => ("启动后台", "Start Service"),
    OpenXrCardTitle => ("系统 OpenXR active_runtime.json 状态", "System OpenXR active_runtime.json Status"),
    ManifestPathMissing => (
        "未检测到已配置的 active_runtime.json 清单路径",
        "No configured active_runtime.json manifest path detected"
    ),
    OpenXrRuntimeUnset => ("未设置", "Not Set"),
    BtnRepairOpenXr => ("重新写入修复", "Rewrite Runtime"),
    BtnRepairingOpenXr => ("正在写入…", "Rewriting…"),
    OpenXrBadgeOffline => ("后台离线 · 状态待同步", "Daemon Offline · Pending Sync"),
    OpenXrBadgeStopped => ("后台已停止 · 状态待同步", "Daemon Stopped · Pending Sync"),
    OpenXrBadgeActive => ("已激活 PICO OpenXR", "PICO OpenXR Active"),
    OpenXrBadgeInactive => ("未激活 PICO OpenXR", "PICO OpenXR Inactive"),
    CapsCardTitle => ("本机硬件与合成器能力探测（HostCapabilities）", "Host Hardware & Compositor Capabilities (HostCapabilities)"),
    GpuNotDetected => ("未探测到 Vulkan GPU", "No Vulkan GPU detected"),
    BtnCollapseDetails => ("收起详情", "Collapse"),
    BtnExpandMatrix => ("展开探测矩阵", "Show Capability Matrix"),
    CapPrimaryVulkanGpu => ("主 Vulkan GPU", "Primary Vulkan GPU"),
    CapHwVideoBackends => ("硬件视频编码后端", "Hardware Video Encoder Backends"),
    CapSupportedCodecs => ("支持硬件编码格式", "Supported Hardware Codecs"),
    CapVulkanDmaBuf => ("Vulkan DMA-BUF 外部显存", "Vulkan DMA-BUF External Memory"),
    CapVulkanOpaqueFd => ("Vulkan Opaque FD 外部显存", "Vulkan Opaque FD External Memory"),
    CapVulkanSyncFd => ("Vulkan SYNC_FD 外部信号量", "Vulkan SYNC_FD External Semaphore"),
    CapWaylandImageCopy => ("Wayland ext-image-copy-capture-v1", "Wayland ext-image-copy-capture-v1"),
    CapWaylandWlrScreencopy => ("Wayland zwlr-screencopy-v1", "Wayland zwlr-screencopy-v1"),
    CapPortalScreenCast => (
        "Portal ScreenCast（显示器 / 窗口 / 虚拟 / 多路）",
        "Portal ScreenCast (Monitor / Window / Virtual / Multi)"
    ),
    CapPortalRemoteInput => (
        "Portal RemoteDesktop 远程控制",
        "Portal RemoteDesktop Control"
    ),
    CapDesktopInputInjection => (
        "头显反控桌面键鼠注入",
        "Headset-to-Desktop Input Injection"
    ),
    CapWaylandVirtualInput => (
        "Wayland 虚拟指针 / 键盘协议",
        "Wayland Virtual Pointer / Keyboard"
    ),
    CapUinputFallback => (
        "/dev/uinput 虚拟输入兜底",
        "/dev/uinput Virtual Input Fallback"
    ),
    CapHostInputCapture => (
        "电脑键鼠反控头显捕获",
        "PC-to-Headset Input Capture"
    ),
    CapHostInputCaptureBackend => (
        "主机键鼠捕获后端",
        "Host Input Capture Backend"
    ),
    HostInputBackendPending => (
        "待后台服务初始化",
        "Pending background initialization"
    ),
    HostInputBackendNoPermission => (
        "无 /dev/input 读取权限",
        "No /dev/input read access"
    ),
    CapEvdevInputCapture => (
        "/dev/input evdev 按需捕获",
        "/dev/input evdev On-Demand Capture"
    ),
    CapEvdevPermissionHint => (
        "提示：当前用户缺少 /dev/input/event* 读取权限，执行 sudo usermod -aG input $USER 并重新登录后即可启用键鼠反控。",
        "Tip: Missing /dev/input/event* read permission. Run sudo usermod -aG input $USER and log back in to enable keyboard & mouse control."
    ),
    CapVirtualDisplay => (
        "标准动态虚拟扩展屏",
        "Dynamic Virtual Extended Display"
    ),
    CapVirtualDisplayBackend => (
        "虚拟扩展屏后端",
        "Virtual Display Backend"
    ),
    CapPipewireAudio => ("PipeWire 音频管线", "PipeWire Audio Pipeline"),
    CapWaylandClipboard => ("Wayland 跨端剪贴板", "Wayland Cross-Device Clipboard"),
    CapWaylandDrmLease => ("Wayland DRM Lease 直连", "Wayland DRM Lease Direct Display"),
    CapNotProvided => ("当前会话未提供", "Unavailable in current session"),
    CapSupported => ("支持", "Supported"),
    CapUnavailable => ("不可用", "Unavailable"),
    NotDetected => ("未探测到", "Not detected"),
    Yes => ("是", "Yes"),
    No => ("否", "No"),

    // System & Diagnostics — Tracking & Link
    TrackingBadgeWaiting => ("等待位姿遥测", "Waiting for Pose Telemetry"),
    DeviceOnline => ("在线", "Online"),
    DeviceOffline => ("离线", "Offline"),
    StreamModeBadgeIdle => ("空闲", "Idle"),
    StreamModeBadgeDesktop => ("桌面串流中", "Desktop Streaming"),
    StreamModeBadgeVr => ("VR 双目串流中", "VR Stereo Streaming"),
    StreamCardTitle => ("无线推流与 UDP 探针状态", "Wireless Streaming & UDP Probe Status"),
    MetricBackendCodec => ("编码后端与格式", "Encoder Backend & Codec"),
    MetricResolution => ("可见与编码分辨率", "Visible & Coded Resolution"),
    MetricFpsBitrate => ("推流帧率与实时码率", "Push FPS & Live Bitrate"),
    MetricUdpProbe => ("\"PUPB\" UDP 探针 RTT / 丢包", "\"PUPB\" UDP Probe RTT / Loss"),
    MetricTargetBitrate => ("目标码率 / 上限", "Target / Ceiling Bitrate"),
    MetricAutoBitrateStatus => ("自动码率（ABR）", "Auto Bitrate (ABR)"),
    AbrBadgeActive => ("ABR 调节中", "ABR Active"),
    AbrStatusDisabled => ("已关闭（固定上限）", "Off (Fixed Ceiling)"),
    AbrStatusStandby => ("已开启 · 满速运行", "Enabled · Full Rate"),
    AbrStatusActive => ("调节中（降码率保护）", "Active (Throttling)"),
    NoActiveEncodedStream => ("暂无活跃编码流", "No active encoded stream"),
    TrackingCardTitle => ("90 Hz 追踪与单调时钟同步", "90 Hz Tracking & Monotonic Clock Sync"),
    MetricTrackingHz => ("追踪帧率", "Tracking Rate"),
    MetricLinkRtt => ("链路 RTT", "Link RTT"),
    MetricClockOffset => ("时钟偏移", "Clock Offset"),
    MetricClockDrift => ("同步漂移", "Sync Drift"),
    EmptyPoseTitle => ("暂无实时位姿遥测数据", "No Live Pose Telemetry Yet"),
    EmptyPoseDescOnline => (
        "授权连接头显并进入追踪会话后，将在此实时更新 6DoF 位姿、手柄电量与扩展追踪状态。",
        "Once a headset is authorized and enters a tracking session, 6DoF pose, controller battery, and extended tracking telemetry appear here live."
    ),
    EmptyPoseDescOffline => (
        "后台服务离线，启动后台服务后自动恢复遥测。",
        "Background service is offline. Start it to resume telemetry."
    ),
    LeftControllerStatusBattery => ("左手柄状态 / 电量", "Left Controller Status / Battery"),
    RightControllerStatusBattery => ("右手柄状态 / 电量", "Right Controller Status / Battery"),
    FeatureHandTracking => ("26 关节手势追踪", "26-Joint Hand Tracking"),
    FeatureEyeTracking => ("眼动追踪", "Eye Tracking"),
    FeatureFaceTracking => ("52 维面部表情", "52-Channel Face Tracking"),
    FeatureActive => ("活跃", "Active"),
    FeatureInactive => ("未激活", "Inactive"),

    // System & Diagnostics — Diagnostic Logs
    LogsBadgeOffline => ("后台离线 · 暂停订阅", "Daemon Offline · Subscription Paused"),
    LogsBadgeStopped => ("后台已停止 · 暂停订阅", "Daemon Stopped · Subscription Paused"),
    LogsDropBannerTitle => ("部分高频诊断日志已按背压策略丢弃", "High-frequency diagnostic logs dropped under backpressure"),
    BtnClear => ("清空", "Clear"),
    BtnExporting => ("导出中…", "Exporting…"),
    BtnExportLogs => ("导出日志", "Export Logs"),
    EmptyLogsNoDataTitle => ("暂未收到后台诊断日志", "No Diagnostic Logs Received Yet"),
    EmptyLogsNoMatchTitle => ("当前筛选条件下无匹配日志", "No Logs Match Current Filters"),
    EmptyLogsNoDataDesc => (
        "默认订阅 Warn 及以上日志；如需详细追踪日志，请切换至 Info / Debug / Trace。",
        "Defaults to Warn and above. Switch to Info / Debug / Trace for verbose diagnostics."
    ),
    EmptyLogsNoMatchDesc => (
        "可清空关键字或点击「重置」恢复默认筛选视图。",
        "Clear the search query or click \"Reset\" to restore default filters."
    ),

    // Feedback & Toast static messages
    DisconnectSentNotice => (
        "已发送断开指令，等待后台更新会话状态。",
        "Disconnect command sent; waiting for daemon session update."
    ),
    DocsDirNotFoundToast => (
        "未定位到本地 docs/ 文档目录，可在源码仓库内查看 docs/ARCHITECTURE.md。",
        "Local docs/ directory not found; view docs/ARCHITECTURE.md in the source repository."
    ),
}
