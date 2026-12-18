//! Compile-time exhaustive, zero-dependency i18n module for `pico-gui`.
//!
//! All user-facing strings in `pico-gui` are defined here with both Simplified Chinese
//! (`UiLocale::ZhCn`) and English (`UiLocale::En`) translations.

use pico_ipc::control::{
    ActiveStreamingMode, AudioOutputMode, ColorMode, DiagnosticLogLevel, FaceTrackingPreset,
    ManualPeerEndpointError, OpenXrRuntimeActivationView, OpenXrRuntimeChoice,
    UiLanguagePreference, UiLocale, VrCodecPreference, VrResolutionPreset,
};

use crate::agent_launcher::{AgentLaunchError, ENV_AGENT_BIN};
use crate::ipc_client::ControlClientError;
use crate::state::{
    ActiveHeadsetRisk, AgentNoticeKind, NavPage, PcNetworkKind, SettingsSubTab, StopAgentRiskInfo,
    SystemDiagSubTab, log_level_short,
};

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

// =============================================================================
// Enum & Domain Label Translators
// =============================================================================

pub const fn nav_page_title(locale: UiLocale, page: NavPage) -> &'static str {
    match locale {
        UiLocale::ZhCn => match page {
            NavPage::Device => "设备",
            NavPage::Settings => "设置",
            NavPage::Support => "帮助中心",
            NavPage::SystemDiag => "系统与诊断",
        },
        UiLocale::En => match page {
            NavPage::Device => "Device",
            NavPage::Settings => "Settings",
            NavPage::Support => "Help Center",
            NavPage::SystemDiag => "System & Diagnostics",
        },
    }
}

pub const fn settings_sub_tab_title(locale: UiLocale, tab: SettingsSubTab) -> &'static str {
    match locale {
        UiLocale::ZhCn => match tab {
            SettingsSubTab::DesktopDisplay => "桌面显示",
            SettingsSubTab::GameDisplay => "游戏显示",
            SettingsSubTab::Audio => "音频",
            SettingsSubTab::General => "通用",
            SettingsSubTab::Lab => "实验室",
        },
        UiLocale::En => match tab {
            SettingsSubTab::DesktopDisplay => "Desktop",
            SettingsSubTab::GameDisplay => "Game",
            SettingsSubTab::Audio => "Audio",
            SettingsSubTab::General => "General",
            SettingsSubTab::Lab => "Lab",
        },
    }
}

pub const fn system_diag_sub_tab_title(locale: UiLocale, tab: SystemDiagSubTab) -> &'static str {
    match locale {
        UiLocale::ZhCn => match tab {
            SystemDiagSubTab::ServiceHardware => "服务与硬件",
            SystemDiagSubTab::TrackingLink => "追踪与链路",
            SystemDiagSubTab::DiagnosticLogs => "诊断日志",
        },
        UiLocale::En => match tab {
            SystemDiagSubTab::ServiceHardware => "Service & Hardware",
            SystemDiagSubTab::TrackingLink => "Tracking & Link",
            SystemDiagSubTab::DiagnosticLogs => "Diagnostic Logs",
        },
    }
}

pub const fn log_level_label(locale: UiLocale, level: DiagnosticLogLevel) -> &'static str {
    match locale {
        UiLocale::ZhCn => match level {
            DiagnosticLogLevel::Error => "错误 (Error)",
            DiagnosticLogLevel::Warn => "警告 (Warn)",
            DiagnosticLogLevel::Info => "信息 (Info)",
            DiagnosticLogLevel::Debug => "调试 (Debug)",
            DiagnosticLogLevel::Trace => "跟踪 (Trace)",
        },
        UiLocale::En => match level {
            DiagnosticLogLevel::Error => "Error",
            DiagnosticLogLevel::Warn => "Warn",
            DiagnosticLogLevel::Info => "Info",
            DiagnosticLogLevel::Debug => "Debug",
            DiagnosticLogLevel::Trace => "Trace",
        },
    }
}

pub const fn vr_resolution_label(locale: UiLocale, preset: VrResolutionPreset) -> &'static str {
    match locale {
        UiLocale::ZhCn => match preset {
            VrResolutionPreset::Smooth => "流畅",
            VrResolutionPreset::Sd => "标清",
            VrResolutionPreset::Hd => "高清",
            VrResolutionPreset::Uhd => "超清",
            VrResolutionPreset::Ultra => "超高清",
            VrResolutionPreset::UltraPlus => "超高清+",
            VrResolutionPreset::Legend => "传奇",
            VrResolutionPreset::LegendPlus => "传奇+",
        },
        UiLocale::En => preset.label(),
    }
}

pub fn vr_resolution_gpu_subtitle(locale: UiLocale, preset: VrResolutionPreset) -> String {
    let gpu = preset.gpu_recommendation();
    match locale {
        UiLocale::ZhCn => format!("推荐 {gpu}"),
        UiLocale::En => format!("Recommended: {gpu}"),
    }
}

pub const fn color_mode_label(locale: UiLocale, mode: ColorMode) -> &'static str {
    match locale {
        UiLocale::ZhCn => match mode {
            ColorMode::None => "关闭",
            ColorMode::Default => "自然",
            ColorMode::Rec2020 => "生动",
            ColorMode::Hsv14 => "鲜艳",
        },
        UiLocale::En => match mode {
            ColorMode::None => "Off",
            ColorMode::Default => "Natural",
            ColorMode::Rec2020 => "Vivid",
            ColorMode::Hsv14 => "Vibrant",
        },
    }
}

pub const fn face_tracking_label(locale: UiLocale, preset: FaceTrackingPreset) -> &'static str {
    match locale {
        UiLocale::ZhCn => match preset {
            FaceTrackingPreset::Off => "关闭",
            FaceTrackingPreset::FaceOnly => "面部追踪（FT）",
            FaceTrackingPreset::HybridFtLipsync => "混合驱动（FT + Lipsync）",
            FaceTrackingPreset::VrcftCompat => "混合VRCFT模式",
        },
        UiLocale::En => match preset {
            FaceTrackingPreset::Off => "Off",
            FaceTrackingPreset::FaceOnly => "Face Tracking (FT)",
            FaceTrackingPreset::HybridFtLipsync => "Hybrid (FT + Lipsync)",
            FaceTrackingPreset::VrcftCompat => "Hybrid VRCFT Mode",
        },
    }
}

pub const fn face_tracking_subtitle(
    locale: UiLocale,
    preset: FaceTrackingPreset,
) -> Option<&'static str> {
    match locale {
        UiLocale::ZhCn => match preset {
            FaceTrackingPreset::HybridFtLipsync => {
                Some("面部追踪叠加语音口型驱动（语音口型待真机验证）")
            }
            FaceTrackingPreset::VrcftCompat => Some("兼容第三方 VRCFT 协议转发"),
            _ => None,
        },
        UiLocale::En => match preset {
            FaceTrackingPreset::HybridFtLipsync => Some(
                "Face tracking plus audio lipsync (audio lipsync pending hardware verification)",
            ),
            FaceTrackingPreset::VrcftCompat => Some("Compatible with third-party VRCFT forwarding"),
            _ => None,
        },
    }
}

pub const fn runtime_choice_label(locale: UiLocale, choice: OpenXrRuntimeChoice) -> &'static str {
    match choice {
        OpenXrRuntimeChoice::SteamXr => match locale {
            UiLocale::ZhCn => "外部 SteamVR（停用 PICO XR）",
            UiLocale::En => "External SteamVR (Disable PICO XR)",
        },
        OpenXrRuntimeChoice::OpenXr => "PICO XR",
    }
}

pub const fn audio_output_label(locale: UiLocale, mode: AudioOutputMode) -> &'static str {
    match locale {
        UiLocale::ZhCn => match mode {
            AudioOutputMode::Hmd => "仅头戴发声",
            AudioOutputMode::Pc => "仅电脑发声",
            AudioOutputMode::Both => "头戴和电脑同时发声",
        },
        UiLocale::En => match mode {
            AudioOutputMode::Hmd => "Headset Only",
            AudioOutputMode::Pc => "PC Only",
            AudioOutputMode::Both => "Headset & PC",
        },
    }
}

pub const fn active_streaming_mode_label(
    locale: UiLocale,
    mode: ActiveStreamingMode,
) -> &'static str {
    match locale {
        UiLocale::ZhCn => match mode {
            ActiveStreamingMode::Idle => "空闲未串流",
            ActiveStreamingMode::Desktop => "桌面串流",
            ActiveStreamingMode::VrStereo => "VR 双目串流",
        },
        UiLocale::En => match mode {
            ActiveStreamingMode::Idle => "Idle",
            ActiveStreamingMode::Desktop => "Desktop Streaming",
            ActiveStreamingMode::VrStereo => "VR Stereo Streaming",
        },
    }
}

/// Language option label in the `Settings -> General -> Language` selector.
/// Note: `"简体中文"` intentionally uses its native script even in English mode so users
/// can always recognize and switch back to Chinese.
pub const fn language_pref_label(locale: UiLocale, pref: UiLanguagePreference) -> &'static str {
    match pref {
        UiLanguagePreference::Auto => match locale {
            UiLocale::ZhCn => "跟随系统",
            UiLocale::En => "Follow System",
        },
        UiLanguagePreference::ZhCn => "简体中文",
        UiLanguagePreference::En => "English",
    }
}

pub const fn pc_network_mode_label(locale: UiLocale, kind: PcNetworkKind) -> &'static str {
    match (locale, kind) {
        (UiLocale::ZhCn, PcNetworkKind::Wired) => "有线",
        (UiLocale::ZhCn, PcNetworkKind::Wireless) => "无线",
        (UiLocale::En, PcNetworkKind::Wired) => "Wired",
        (UiLocale::En, PcNetworkKind::Wireless) => "Wireless",
        (_, PcNetworkKind::Unknown) => "N/A",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VrCodecDisabledReason {
    GpuUnsupported(VrCodecPreference),
    Av1PipelineNotIntegrated,
    VulkanVideoBackendUnavailable,
    CapabilitiesPendingOrUnavailable,
}

pub const fn vr_codec_disabled_reason_detail(
    locale: UiLocale,
    reason: VrCodecDisabledReason,
) -> &'static str {
    match locale {
        UiLocale::ZhCn => match reason {
            VrCodecDisabledReason::GpuUnsupported(VrCodecPreference::Avc) => {
                "当前 GPU 未探测到 H.264 硬件编码能力"
            }
            VrCodecDisabledReason::GpuUnsupported(VrCodecPreference::Hevc) => {
                "当前 GPU 未探测到 HEVC (H.265) 硬件编码能力"
            }
            VrCodecDisabledReason::GpuUnsupported(VrCodecPreference::Hevc10Bit) => {
                "当前 GPU 不支持 HEVC 10-bit 硬件编码"
            }
            VrCodecDisabledReason::GpuUnsupported(VrCodecPreference::Av1) => {
                "当前 GPU 不支持 AV1 硬件编码"
            }
            VrCodecDisabledReason::Av1PipelineNotIntegrated => {
                "当前 Linux Vulkan Video 编码管线暂未接入 AV1"
            }
            VrCodecDisabledReason::VulkanVideoBackendUnavailable => {
                "当前显卡驱动未提供 Vulkan Video 硬件编码支持"
            }
            VrCodecDisabledReason::CapabilitiesPendingOrUnavailable => {
                "正在探测显卡编码能力或未检测到 Vulkan Video 硬件编码"
            }
        },
        UiLocale::En => match reason {
            VrCodecDisabledReason::GpuUnsupported(VrCodecPreference::Avc) => {
                "Current GPU does not report H.264 hardware encoding support"
            }
            VrCodecDisabledReason::GpuUnsupported(VrCodecPreference::Hevc) => {
                "Current GPU does not report HEVC (H.265) hardware encoding support"
            }
            VrCodecDisabledReason::GpuUnsupported(VrCodecPreference::Hevc10Bit) => {
                "Current GPU does not support HEVC 10-bit hardware encoding"
            }
            VrCodecDisabledReason::GpuUnsupported(VrCodecPreference::Av1) => {
                "Current GPU does not support AV1 hardware encoding"
            }
            VrCodecDisabledReason::Av1PipelineNotIntegrated => {
                "AV1 is not yet integrated into the Linux Vulkan Video encoding pipeline"
            }
            VrCodecDisabledReason::VulkanVideoBackendUnavailable => {
                "Current graphics driver does not expose Vulkan Video hardware encoding"
            }
            VrCodecDisabledReason::CapabilitiesPendingOrUnavailable => {
                "Probing GPU encoding capabilities or no Vulkan Video hardware encoder detected"
            }
        },
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapabilityMissingReason {
    ClipboardSync,
    AudioPipeline,
    HostInputCapture,
}

pub const fn capability_disabled_reason(
    locale: UiLocale,
    kind: CapabilityMissingReason,
) -> &'static str {
    match locale {
        UiLocale::ZhCn => match kind {
            CapabilityMissingReason::ClipboardSync => "当前 Wayland 合成器未提供剪贴板同步协议",
            CapabilityMissingReason::AudioPipeline => "当前系统未探测到 PipeWire 音频服务",
            CapabilityMissingReason::HostInputCapture => {
                "无 /dev/input/event* 读取权限：请将当前用户加入 input 组（如 sudo usermod -aG input $USER）并重新登录后启用"
            }
        },
        UiLocale::En => match kind {
            CapabilityMissingReason::ClipboardSync => {
                "Current Wayland compositor does not expose a clipboard sync protocol"
            }
            CapabilityMissingReason::AudioPipeline => {
                "PipeWire audio service not detected on this system"
            }
            CapabilityMissingReason::HostInputCapture => {
                "No /dev/input/event* read permission: add your user to the input group (e.g. sudo usermod -aG input $USER) and log back in to enable"
            }
        },
    }
}

pub const fn agent_notice_message(locale: UiLocale, kind: AgentNoticeKind) -> &'static str {
    match kind {
        AgentNoticeKind::StoppedGracefully => tr(locale, TextKey::AgentStoppedGracefullyNotice),
    }
}

pub fn agent_launch_error_message(locale: UiLocale, err: &AgentLaunchError) -> String {
    match locale {
        UiLocale::ZhCn => match err {
            AgentLaunchError::OverrideNotFound { path } => format!(
                "找不到环境变量 {ENV_AGENT_BIN} 指定的后台服务程序（{}），请检查路径是否正确。",
                path.display()
            ),
            AgentLaunchError::NotRegularFile { path } => format!(
                "后台服务程序路径无效（{} 不是可执行文件），请检查配置。",
                path.display()
            ),
            AgentLaunchError::PermissionDenied { path } => format!(
                "后台服务程序缺少执行权限（{}），请赋予可执行权限后重试。",
                path.display()
            ),
            AgentLaunchError::BinaryNotFound => {
                "未找到后台服务程序 pico-agent（已依次检查控制面板同目录与系统 PATH），请确认已正确安装。"
                    .to_owned()
            }
            AgentLaunchError::SpawnFailed { kind, os_code, .. } => match (kind, os_code) {
                (std::io::ErrorKind::NotFound, _) => {
                    "未能启动后台服务：可执行文件或脚本解释器不存在。".to_owned()
                }
                (std::io::ErrorKind::PermissionDenied, _) => {
                    "未能启动后台服务：缺少执行该程序的权限。".to_owned()
                }
                (_, Some(code)) if *code == libc::ENOEXEC => {
                    "未能启动后台服务：目标文件不是有效的可执行程序格式。".to_owned()
                }
                (_, Some(code)) => {
                    format!("启动后台服务进程失败（系统错误码 {code}），请检查运行环境后重试。")
                }
                _ => "启动后台服务进程失败，请检查运行环境后重试。".to_owned(),
            },
            AgentLaunchError::ExitedEarly {
                code: Some(code), ..
            } => format!(
                "后台服务启动后提前退出（退出码 {code}），未能建立控制连接，请检查运行目录权限或日志后重试。"
            ),
            AgentLaunchError::ExitedEarly {
                signal: Some(sig), ..
            } => format!("后台服务启动后被信号中断（信号 {sig}），未能建立控制连接，请重试。"),
            AgentLaunchError::ExitedEarly { .. } => {
                "后台服务启动后提前退出，未能建立控制连接，请重试。".to_owned()
            }
            AgentLaunchError::StartupTimeout { timeout } => format!(
                "后台服务启动超时（等待 {} 秒仍未建立控制连接），请检查运行环境后重试。",
                timeout.as_secs().max(1)
            ),
        },
        UiLocale::En => match err {
            AgentLaunchError::OverrideNotFound { path } => format!(
                "Background daemon binary specified by {ENV_AGENT_BIN} was not found ({}). Check the path and retry.",
                path.display()
            ),
            AgentLaunchError::NotRegularFile { path } => format!(
                "Background daemon path is invalid ({} is not a regular executable file).",
                path.display()
            ),
            AgentLaunchError::PermissionDenied { path } => format!(
                "Background daemon binary lacks execute permission ({}). Grant execute permission and retry.",
                path.display()
            ),
            AgentLaunchError::BinaryNotFound => {
                "Could not find pico-agent binary (checked next to pico-gui and in system PATH). Verify installation."
                    .to_owned()
            }
            AgentLaunchError::SpawnFailed { kind, os_code, .. } => match (kind, os_code) {
                (std::io::ErrorKind::NotFound, _) => {
                    "Failed to start background service: executable or interpreter not found."
                        .to_owned()
                }
                (std::io::ErrorKind::PermissionDenied, _) => {
                    "Failed to start background service: execute permission denied.".to_owned()
                }
                (_, Some(code)) if *code == libc::ENOEXEC => {
                    "Failed to start background service: target file is not a valid executable format."
                        .to_owned()
                }
                (_, Some(code)) => {
                    format!(
                        "Failed to start background service process (OS error {code}). Check environment and retry."
                    )
                }
                _ => "Failed to start background service process. Check environment and retry."
                    .to_owned(),
            },
            AgentLaunchError::ExitedEarly {
                code: Some(code), ..
            } => format!(
                "Background service exited early (exit code {code}) before the control socket became ready. Check runtime directory permissions or logs."
            ),
            AgentLaunchError::ExitedEarly {
                signal: Some(sig), ..
            } => format!(
                "Background service was terminated by signal {sig} before the control socket became ready."
            ),
            AgentLaunchError::ExitedEarly { .. } => {
                "Background service exited early before establishing the control connection."
                    .to_owned()
            }
            AgentLaunchError::StartupTimeout { timeout } => format!(
                "Background service startup timed out after {}s without opening the control socket.",
                timeout.as_secs().max(1)
            ),
        },
    }
}

pub fn localize_openxr_error_detail(locale: UiLocale, raw: &str) -> String {
    let mut stripped = raw.trim();
    loop {
        if let Some(rest) = stripped.strip_prefix("后台拒绝请求：") {
            stripped = rest.trim_start();
        } else if let Some(rest) = stripped.strip_prefix("Server rejected request: ") {
            stripped = rest.trim_start();
        } else if let Some(rest) =
            stripped.strip_prefix("failed to switch OpenXR runtime and rolled back: ")
        {
            stripped = rest.trim_start();
        } else {
            break;
        }
    }

    match locale {
        UiLocale::ZhCn => {
            if matches!(
                stripped,
                "OpenXR runtime validation failed: SteamVR OpenXR manifest path is not configured"
                    | "OpenXR runtime validation failed: SteamVR OpenXR runtime not detected and no previous active_runtime.json available to restore"
                    | "OpenXR runtime validation failed: SteamVR OpenXR runtime not detected"
            ) {
                return "本机未检测到已安装的 SteamVR 运行时，也无可还原的旧版系统 OpenXR 配置"
                    .to_owned();
            }
            if let Some(path) = stripped.strip_prefix(
                "OpenXR runtime validation failed: SteamVR OpenXR manifest does not exist: ",
            ) {
                return format!("未找到 SteamVR OpenXR 清单文件：{path}");
            }
            if let Some(path) = stripped.strip_prefix(
                "OpenXR runtime validation failed: OpenXR shared library does not exist: ",
            ) {
                return format!("未找到 OpenXR 运行时动态库文件：{path}");
            }
            if let Some(rest) = stripped
                .strip_prefix("OpenXR runtime validation failed: manifest library_path mismatch: ")
            {
                if let Some(after_exp) = rest.strip_prefix("expected ")
                    && let Some((exp, got)) = after_exp.split_once(", got ")
                {
                    return format!("OpenXR 清单动态库路径不匹配（期望 {exp}，实际为 {got}）");
                }
                return format!("OpenXR 清单动态库路径不匹配：{rest}");
            }
            if stripped == "OpenXR runtime validation failed: file_format_version must not be empty"
            {
                return "OpenXR 清单缺少 file_format_version 版本号字段".to_owned();
            }
            if let Some(dir) = stripped.strip_prefix(
                "OpenXR runtime validation failed: OpenVR openvrpaths.vrpath validation failed for xrizer directory: ",
            ) {
                return format!("OpenVR xrizer 路径配置（openvrpaths.vrpath）校验未通过：{dir}");
            }
            if let Some(rest) = stripped.strip_prefix("OpenXR runtime validation failed: ") {
                return format!("OpenXR 运行时校验未通过：{rest}");
            }
            if let Some(rest) = stripped.strip_prefix("OpenXR manifest JSON validation failed: ") {
                return format!("OpenXR 清单 JSON 格式无效：{rest}");
            }
            if let Some(rest) = stripped.strip_prefix("OpenXR runtime I/O error: ") {
                return format!("读写 OpenXR 运行时配置失败：{rest}");
            }
            raw.to_owned()
        }
        UiLocale::En => {
            if matches!(
                stripped,
                "OpenXR runtime validation failed: SteamVR OpenXR manifest path is not configured"
                    | "OpenXR runtime validation failed: SteamVR OpenXR runtime not detected and no previous active_runtime.json available to restore"
                    | "OpenXR runtime validation failed: SteamVR OpenXR runtime not detected"
            ) {
                return "SteamVR OpenXR runtime is not detected on this system, and no previous OpenXR runtime configuration is available to restore"
                    .to_owned();
            }
            stripped.to_owned()
        }
    }
}

pub fn control_client_error_message(locale: UiLocale, err: &ControlClientError) -> String {
    match locale {
        UiLocale::ZhCn => match err {
            ControlClientError::Offline => "后台守护进程当前离线，请等待自动重连后再试".to_owned(),
            ControlClientError::Disconnected => "控制连接已断开，请求未完成".to_owned(),
            ControlClientError::Detached => "控制面板正在退出，已取消请求".to_owned(),
            ControlClientError::ServerRejected(msg) => {
                let trimmed = msg.trim_start();
                if trimmed.starts_with("OpenXR ")
                    || trimmed.starts_with("failed to switch OpenXR runtime and rolled back: ")
                {
                    localize_openxr_error_detail(UiLocale::ZhCn, trimmed)
                } else {
                    format!("后台拒绝请求：{msg}")
                }
            }
            ControlClientError::Transport(msg) => format!("编码或通信错误：{msg}"),
        },
        UiLocale::En => err.to_string(),
    }
}

pub fn manual_peer_error_message(locale: UiLocale, err: &ManualPeerEndpointError) -> String {
    match locale {
        UiLocale::ZhCn => match err {
            ManualPeerEndpointError::Empty => {
                "请输入头显的局域网 IPv4 地址（例如 192.168.1.50 或 192.168.1.50:29345）".to_owned()
            }
            ManualPeerEndpointError::Ipv6OrExtraColon => {
                "仅支持 IPv4 地址（暂不支持 IPv6 或多余冒号）".to_owned()
            }
            ManualPeerEndpointError::InvalidIpv4(raw) => format!("无效的 IPv4 地址：{raw}"),
            ManualPeerEndpointError::EmptyPort => "端口不能为空，有效范围为 1..=65535".to_owned(),
            ManualPeerEndpointError::InvalidPortFormat(raw) => {
                format!("端口格式非法：{raw}（须为 1..=65535 的整数）")
            }
            ManualPeerEndpointError::PortOutOfRange(raw) => {
                format!("端口超出范围：{raw}（有效范围为 1..=65535）")
            }
            ManualPeerEndpointError::ZeroPort => "端口不能为 0，有效范围为 1..=65535".to_owned(),
        },
        UiLocale::En => err.to_string(),
    }
}

pub fn stop_agent_risk_lines(locale: UiLocale, risk: &StopAgentRiskInfo) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(headset) = &risk.active_headset {
        let label = match (locale, headset) {
            (UiLocale::ZhCn, ActiveHeadsetRisk::Authorized { hmd_name, peer_ip }) => {
                format!("{hmd_name}（{peer_ip}）")
            }
            (UiLocale::En, ActiveHeadsetRisk::Authorized { hmd_name, peer_ip }) => {
                format!("{hmd_name} ({peer_ip})")
            }
            (UiLocale::ZhCn, ActiveHeadsetRisk::AwaitingWirelessConfirm { hmd_name, peer_ip }) => {
                format!("{hmd_name}（{peer_ip}，等待无线确认）")
            }
            (UiLocale::En, ActiveHeadsetRisk::AwaitingWirelessConfirm { hmd_name, peer_ip }) => {
                format!("{hmd_name} ({peer_ip}, awaiting wireless confirmation)")
            }
            (UiLocale::ZhCn, ActiveHeadsetRisk::HandshakingCh0) => {
                "正在建立通道的头显设备".to_owned()
            }
            (UiLocale::En, ActiveHeadsetRisk::HandshakingCh0) => {
                "headset establishing control channel".to_owned()
            }
            (UiLocale::ZhCn, ActiveHeadsetRisk::ActiveStreamingSession) => {
                "当前正在进行的串流会话".to_owned()
            }
            (UiLocale::En, ActiveHeadsetRisk::ActiveStreamingSession) => {
                "active streaming session".to_owned()
            }
        };
        match locale {
            UiLocale::ZhCn => lines.push(format!(
                "当前存在活跃头显连接：{label}，继续操作将立即中断当前串流或连接。"
            )),
            UiLocale::En => lines.push(format!(
                "Active headset connection: {label}. Continuing will immediately interrupt the session."
            )),
        }
    }
    if risk.active_openxr_sessions > 0 {
        match locale {
            UiLocale::ZhCn => lines.push(format!(
                "当前有 {} 个活跃 OpenXR 会话，继续操作将导致正在运行的 VR 应用断开。",
                risk.active_openxr_sessions
            )),
            UiLocale::En => lines.push(format!(
                "{} active OpenXR session(s) detected. Continuing will disconnect running VR applications.",
                risk.active_openxr_sessions
            )),
        }
    }
    lines
}

// =============================================================================
// Parameterized UI Formatting Helpers
// =============================================================================

pub fn format_dp_connect_m3_note(locale: UiLocale, drm_lease_count: u32) -> String {
    match locale {
        UiLocale::ZhCn => format!("M3 阶段启用（本机 DRM Lease 接口: {drm_lease_count}）"),
        UiLocale::En => format!("Enabled in M3 (host DRM Lease connectors: {drm_lease_count})"),
    }
}

pub fn format_lab_dp_pcvr_sub(locale: UiLocale, drm_count: u32) -> String {
    match locale {
        UiLocale::ZhCn => {
            format!("有线 DP 直连将在 M3 阶段启用（本机 DRM Lease 可租用接口: {drm_count}）")
        }
        UiLocale::En => {
            format!(
                "Wired DP direct mode will be enabled in M3 (DRM Lease connectors: {drm_count})"
            )
        }
    }
}

pub fn format_bitrate_subtitle(
    locale: UiLocale,
    min_mbps: u16,
    max_mbps: u16,
    rec_mbps: u16,
    show_600_tick: bool,
) -> String {
    match (locale, show_600_tick) {
        (UiLocale::ZhCn, true) => {
            format!("范围 {min_mbps}..{max_mbps} Mbps · 推荐 {rec_mbps} Mbps · 无线 600 Mbps 刻度")
        }
        (UiLocale::ZhCn, false) => {
            format!("范围 {min_mbps}..{max_mbps} Mbps · 推荐 {rec_mbps} Mbps")
        }
        (UiLocale::En, true) => {
            format!(
                "Range {min_mbps}..{max_mbps} Mbps · Recommended {rec_mbps} Mbps · 600 Mbps wireless mark"
            )
        }
        (UiLocale::En, false) => {
            format!("Range {min_mbps}..{max_mbps} Mbps · Recommended {rec_mbps} Mbps")
        }
    }
}

pub fn format_bitrate_recommended_chip(locale: UiLocale, rec_mbps: u16) -> String {
    match locale {
        UiLocale::ZhCn => format!("推荐 {rec_mbps}M"),
        UiLocale::En => format!("Rec {rec_mbps}M"),
    }
}

pub fn format_disabled_reason(locale: UiLocale, reason: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("已禁用：{reason}"),
        UiLocale::En => format!("Disabled: {reason}"),
    }
}

pub fn format_remaining_secs(locale: UiLocale, secs: u64) -> String {
    match locale {
        UiLocale::ZhCn => format!("剩余 {secs}s"),
        UiLocale::En => format!("{secs}s left"),
    }
}

pub fn format_wireless_connect_body(locale: UiLocale, hmd_name: &str) -> String {
    match locale {
        UiLocale::ZhCn => {
            format!("{hmd_name} 正在尝试连接至本电脑，连接成功后将开启屏幕共享。")
        }
        UiLocale::En => {
            format!(
                "{hmd_name} is requesting to connect to this PC. Accepting will enable screen sharing."
            )
        }
    }
}

pub fn format_submit_failed(locale: UiLocale, err: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("提交失败：{err}"),
        UiLocale::En => format!("Submission failed: {err}"),
    }
}

pub fn format_high_quality_body(locale: UiLocale, preset: VrResolutionPreset) -> String {
    let label = vr_resolution_label(locale, preset);
    let side = preset.eye_pixels();
    let gpu = preset.gpu_recommendation();
    match locale {
        UiLocale::ZhCn => format!(
            "您已选择「{label}」（{side}×{side}，推荐 {gpu}）。高分辨率会显著增加 GPU 渲染与编码负载，可能导致帧率下降或延迟升高，确定要切换吗？"
        ),
        UiLocale::En => format!(
            "You selected \"{label}\" ({side}x{side}, recommended GPU: {gpu}). High resolution significantly increases GPU rendering and encoding load and may reduce frame rate or increase latency. Switch anyway?"
        ),
    }
}

pub fn format_high_bitrate_body(locale: UiLocale, mbps: u16, rec: u16) -> String {
    match locale {
        UiLocale::ZhCn => format!(
            "当前码率（{mbps} Mbps）高于当前清晰度推荐码率（{rec} Mbps），过高码率可能导致无线网络抖动、画面卡顿或延时增大。如需稳定高码率，建议优化 5G/6G 无线环境。"
        ),
        UiLocale::En => format!(
            "Current bitrate ({mbps} Mbps) exceeds the recommended bitrate ({rec} Mbps) for this resolution preset. Excess bitrate may cause wireless jitter, stutter, or higher latency. Optimize your 5 GHz / 6 GHz Wi-Fi environment for stable streaming."
        ),
    }
}

pub fn format_ultra_bitrate_body(locale: UiLocale, mbps: u16) -> String {
    match locale {
        UiLocale::ZhCn => format!(
            "当前码率已设为 {mbps} Mbps（超过 600 Mbps）。超高码率仅适合极限带宽场景，无线连接下可能会触发自动降码率至 600 Mbps 以内，且容易引发严重延迟与掉帧。"
        ),
        UiLocale::En => format!(
            "Bitrate is set to {mbps} Mbps (above 600 Mbps). Ultra-high bitrates are only suitable for extreme-bandwidth links; wireless connections may auto-cap below 600 Mbps and experience severe latency or frame drops."
        ),
    }
}

pub fn format_got_it_countdown(locale: UiLocale, secs: u8) -> String {
    if secs > 0 {
        match locale {
            UiLocale::ZhCn => format!("我知道了（{secs}s）"),
            UiLocale::En => format!("Got It ({secs}s)"),
        }
    } else {
        tr(locale, TextKey::BtnGotIt).to_owned()
    }
}

pub fn format_openxr_failed_body(locale: UiLocale, detail: &str) -> String {
    let localized = localize_openxr_error_detail(locale, detail);
    match locale {
        UiLocale::ZhCn => {
            format!("系统 OpenXR 运行时切换未能完成，已自动保持原选项。原因：{localized}")
        }
        UiLocale::En => format!(
            "Failed to switch system OpenXR active_runtime.json; previous runtime has been restored. Reason: {localized}"
        ),
    }
}

pub fn format_current_direct_endpoint(locale: UiLocale, ep: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("当前直连端点：{ep}"),
        UiLocale::En => format!("Current direct endpoint: {ep}"),
    }
}

pub fn format_nic_kind(locale: UiLocale, is_wireless: bool) -> &'static str {
    match (locale, is_wireless) {
        (UiLocale::ZhCn, true) => "无线网卡",
        (UiLocale::ZhCn, false) => "有线网卡",
        (UiLocale::En, true) => "Wi-Fi Adapter",
        (UiLocale::En, false) => "Ethernet Adapter",
    }
}

pub fn format_discovered_devices_count(locale: UiLocale, count: usize) -> String {
    match locale {
        UiLocale::ZhCn => format!("局域网已发现设备（{count} 台）"),
        UiLocale::En => format!("Discovered LAN Devices ({count})"),
    }
}

pub fn format_docs_dir_label(locale: UiLocale, path_text: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("文档目录：{path_text}"),
        UiLocale::En => format!("Docs folder: {path_text}"),
    }
}

pub fn format_log_export_desc(locale: UiLocale, buffered_count: usize) -> String {
    match locale {
        UiLocale::ZhCn => format!(
            "将应用内存日志（已缓冲 {buffered_count} 条）与完整服务状态快照一键保存到电脑桌面。"
        ),
        UiLocale::En => format!(
            "Save buffered logs ({buffered_count} entries) and daemon state snapshot to Desktop."
        ),
    }
}

pub fn format_app_version_badge(locale: UiLocale, version: &str) -> String {
    format!("{} V{version}", tr(locale, TextKey::AppTitle))
}

pub fn format_snapshot_rev(locale: UiLocale, rev: u64) -> String {
    match locale {
        UiLocale::ZhCn => format!("快照 #{rev}"),
        UiLocale::En => format!("Snapshot #{rev}"),
    }
}

pub fn format_openxr_dropdown_trigger_label(
    locale: UiLocale,
    online: bool,
    oxr: &OpenXrRuntimeActivationView,
) -> &'static str {
    if !online {
        let fallback = oxr
            .preferred_runtime
            .unwrap_or(OpenXrRuntimeChoice::SteamXr);
        return runtime_choice_label(locale, fallback);
    }
    if oxr.is_unconfigured_display(true) {
        tr(locale, TextKey::OpenXrRuntimeUnset)
    } else {
        let effective = oxr
            .effective_active_or_preferred()
            .unwrap_or(OpenXrRuntimeChoice::SteamXr);
        runtime_choice_label(locale, effective)
    }
}

pub fn format_openxr_summary(
    locale: UiLocale,
    online: bool,
    oxr: &OpenXrRuntimeActivationView,
) -> String {
    let runtime = format_openxr_dropdown_trigger_label(locale, online, oxr);
    let rollback = tr(
        locale,
        if oxr.can_rollback {
            TextKey::Yes
        } else {
            TextKey::No
        },
    );
    match locale {
        UiLocale::ZhCn => format!("当前默认选项：{runtime} · 支持一键回滚：{rollback}"),
        UiLocale::En => format!("Current default: {runtime} · Rollback available: {rollback}"),
    }
}

pub fn format_openxr_mismatch_notice(
    locale: UiLocale,
    oxr: &OpenXrRuntimeActivationView,
) -> String {
    let configured_choice = oxr
        .preferred_runtime
        .or_else(|| oxr.effective_active_or_preferred())
        .unwrap_or(OpenXrRuntimeChoice::SteamXr);
    if configured_choice == OpenXrRuntimeChoice::OpenXr
        && oxr.is_pico_active
        && oxr.xrizer_detected_path.is_some()
        && !oxr.is_xrizer_active
    {
        return match locale {
            UiLocale::ZhCn => {
                "当前 active_runtime.json 已指向 PICO XR，但 openvrpaths.vrpath 尚未指向已检测到的 xrizer。"
                    .to_owned()
            }
            UiLocale::En => {
                "active_runtime.json points to PICO XR, but openvrpaths.vrpath does not point to detected xrizer yet."
                    .to_owned()
            }
        };
    }
    if configured_choice == OpenXrRuntimeChoice::SteamXr
        && !oxr.is_pico_active
        && oxr.is_steamvr_active
        && (oxr.is_xrizer_active || oxr.has_pending_openvr_restore)
    {
        return match locale {
            UiLocale::ZhCn => {
                "当前 active_runtime.json 已指向外部 SteamVR，但 openvrpaths.vrpath 仍有尚未还原的 xrizer 接管配置或备份。"
                    .to_owned()
            }
            UiLocale::En => {
                "active_runtime.json points to external SteamVR, but openvrpaths.vrpath still has an unrestored xrizer takeover or backup."
                    .to_owned()
            }
        };
    }
    if configured_choice == OpenXrRuntimeChoice::SteamXr && oxr.is_pico_active && !oxr.can_rollback
    {
        return match locale {
            UiLocale::ZhCn => {
                "配置项「外部 SteamVR（停用 PICO XR）」本机未安装，磁盘当前已指向 PICO XR。"
                    .to_owned()
            }
            UiLocale::En => {
                "Configured External SteamVR (Disable PICO XR) is not detected; disk currently points to PICO XR."
                    .to_owned()
            }
        };
    }
    let configured = runtime_choice_label(locale, configured_choice);
    match locale {
        UiLocale::ZhCn => format!("磁盘清单指向与当前配置（{configured}）不一致。"),
        UiLocale::En => {
            format!("Disk active_runtime.json does not match configured runtime ({configured}).")
        }
    }
}

pub fn format_xrizer_compat_status(
    locale: UiLocale,
    online: bool,
    oxr: &OpenXrRuntimeActivationView,
) -> String {
    if !online {
        return match locale {
            UiLocale::ZhCn => "OpenVR 兼容层（xrizer）：后台离线，待连接后同步".to_owned(),
            UiLocale::En => "OpenVR compat layer (xrizer): Daemon offline, pending sync".to_owned(),
        };
    }
    match oxr.xrizer_detected_path.as_deref() {
        None if oxr.has_pending_openvr_restore => match locale {
            UiLocale::ZhCn => {
                "OpenVR 兼容层（xrizer）：未检测到，但存在尚未还原的 openvrpaths.vrpath 接管配置或备份"
                    .to_owned()
            }
            UiLocale::En => {
                "OpenVR compat layer (xrizer): Not detected, but an unrestored openvrpaths.vrpath takeover/backup remains"
                    .to_owned()
            }
        },
        None => match locale {
            UiLocale::ZhCn => {
                "OpenVR 兼容层（xrizer）：未检测到（仅启用 OpenXR，不影响原生 OpenXR 应用）"
                    .to_owned()
            }
            UiLocale::En => {
                "OpenVR compat layer (xrizer): Not detected (OpenXR-only; native OpenXR apps unaffected)"
                    .to_owned()
            }
        },
        Some(xdir) if oxr.is_xrizer_active => match locale {
            UiLocale::ZhCn => format!("OpenVR 兼容层（xrizer）：已自动接管（{xdir}）"),
            UiLocale::En => format!("OpenVR compat layer (xrizer): Active ({xdir})"),
        },
        Some(xdir) => match oxr.openvr_active_runtime_path.as_deref() {
            Some(current) => match locale {
                UiLocale::ZhCn => {
                    format!(
                        "OpenVR 兼容层（xrizer）：已检测到（{xdir}），当前 openvrpaths.vrpath 指向 {current}"
                    )
                }
                UiLocale::En => {
                    format!(
                        "OpenVR compat layer (xrizer): Detected ({xdir}); openvrpaths.vrpath points to {current}"
                    )
                }
            },
            None => match locale {
                UiLocale::ZhCn => {
                    format!(
                        "OpenVR 兼容层（xrizer）：已检测到（{xdir}），当前未接管 openvrpaths.vrpath"
                    )
                }
                UiLocale::En => {
                    format!(
                        "OpenVR compat layer (xrizer): Detected ({xdir}); openvrpaths.vrpath not taken over"
                    )
                }
            },
        },
    }
}

pub fn format_manifest_path(locale: UiLocale, path: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("当前清单路径：{path}"),
        UiLocale::En => format!("Active manifest path: {path}"),
    }
}

pub fn format_last_switch_error(locale: UiLocale, err: &str) -> String {
    let localized = localize_openxr_error_detail(locale, err);
    match locale {
        UiLocale::ZhCn => format!("最近一次切换报错：{localized}"),
        UiLocale::En => format!("Last switch error: {localized}"),
    }
}

pub fn format_gpu_summary(locale: UiLocale, gpu_display: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("显卡：{gpu_display}"),
        UiLocale::En => format!("GPU: {gpu_display}"),
    }
}

pub fn format_drm_lease_available(locale: UiLocale, count: u32) -> String {
    match locale {
        UiLocale::ZhCn => format!("可用（可租用接口 {count} 个）"),
        UiLocale::En => format!("Available ({count} leasable connector(s))"),
    }
}

pub fn format_tracking_live_badge(locale: UiLocale, count: u64) -> String {
    match locale {
        UiLocale::ZhCn => format!("实时遥测中 · 累计 {count} 帧"),
        UiLocale::En => format!("Live Telemetry · {count} frames"),
    }
}

pub fn format_stream_card_subtitle(
    locale: UiLocale,
    service_online: bool,
    mode: ActiveStreamingMode,
    endpoint: Option<&str>,
) -> String {
    let mode_text = active_streaming_mode_label(locale, mode);
    let tail = if service_online {
        endpoint.unwrap_or("--")
    } else {
        tr(locale, TextKey::AgentOffline)
    };
    match locale {
        UiLocale::ZhCn => format!("模式：{mode_text} · {tail}"),
        UiLocale::En => format!("Mode: {mode_text} · {tail}"),
    }
}

pub fn format_resolution_coded(locale: UiLocale, w: u32, h: u32, cw: u32, ch: u32) -> String {
    match locale {
        UiLocale::ZhCn => format!("{w}×{h}（编码 {cw}×{ch}）"),
        UiLocale::En => format!("{w}x{h} (coded {cw}x{ch})"),
    }
}

pub fn format_target_pushed_frames(locale: UiLocale, target_br: &str, frames: u64) -> String {
    match locale {
        UiLocale::ZhCn => format!("目标 {target_br} · 已推 {frames} 帧"),
        UiLocale::En => format!("Target {target_br} · {frames} frames sent"),
    }
}

pub fn format_wifi_signal_strength(locale: UiLocale, rssi_dbm: i32) -> String {
    let quality = match (locale, rssi_dbm) {
        (UiLocale::ZhCn, -55..=0) => "极佳",
        (UiLocale::ZhCn, -67..=-56) => "良好",
        (UiLocale::ZhCn, -78..=-68) => "一般",
        (UiLocale::ZhCn, _) => "较弱",
        (UiLocale::En, -55..=0) => "Excellent",
        (UiLocale::En, -67..=-56) => "Good",
        (UiLocale::En, -78..=-68) => "Fair",
        (UiLocale::En, _) => "Weak",
    };
    format!("{rssi_dbm} dBm · {quality}")
}

pub fn format_stream_fps_summary(
    locale: UiLocale,
    push_fps: f32,
    target_fps: u32,
    hmd_reported_fps: u32,
    push_bitrate: &str,
) -> String {
    let fps_part = if target_fps > 0 {
        format!("{push_fps:.1} / {target_fps} fps")
    } else {
        format!("{push_fps:.1} fps")
    };
    if hmd_reported_fps > 0 {
        match locale {
            UiLocale::ZhCn => format!("{fps_part} · 头显 {hmd_reported_fps} fps · {push_bitrate}"),
            UiLocale::En => format!("{fps_part} · HMD {hmd_reported_fps} fps · {push_bitrate}"),
        }
    } else {
        format!("{fps_part} · {push_bitrate}")
    }
}

pub fn format_desktop_fps_badge(
    locale: UiLocale,
    push_fps: f32,
    target_fps: u32,
    hmd_reported_fps: u32,
) -> String {
    let base = if target_fps > 0 {
        match locale {
            UiLocale::ZhCn => format!("推送 {push_fps:.1} / 目标 {target_fps} fps"),
            UiLocale::En => format!("Push {push_fps:.1} / Target {target_fps} fps"),
        }
    } else {
        match locale {
            UiLocale::ZhCn => format!("推送 {push_fps:.1} fps"),
            UiLocale::En => format!("Push {push_fps:.1} fps"),
        }
    };
    if hmd_reported_fps > 0 {
        match locale {
            UiLocale::ZhCn => format!("{base} · 头显 {hmd_reported_fps} fps"),
            UiLocale::En => format!("{base} · HMD {hmd_reported_fps} fps"),
        }
    } else {
        base
    }
}

pub fn format_udp_probe_stats(locale: UiLocale, rtt_ms: f64, loss_pct: f32) -> String {
    match locale {
        UiLocale::ZhCn => format!("{rtt_ms:.2} ms · 丢包 {loss_pct:.1}%"),
        UiLocale::En => format!("{rtt_ms:.2} ms · loss {loss_pct:.1}%"),
    }
}

pub fn format_abr_status_summary(
    locale: UiLocale,
    enabled: bool,
    abr_active: bool,
    qos_ratio: f64,
) -> String {
    if !enabled {
        return tr(locale, TextKey::AbrStatusDisabled).to_owned();
    }
    if abr_active {
        if qos_ratio.is_finite() && qos_ratio > 0.0 {
            let qos_pct = (qos_ratio * 100.0).clamp(0.0, 999.0);
            return match locale {
                UiLocale::ZhCn => format!("调节中 · QoS {qos_pct:.0}%"),
                UiLocale::En => format!("Active · QoS {qos_pct:.0}%"),
            };
        }
        return tr(locale, TextKey::AbrStatusActive).to_owned();
    }
    tr(locale, TextKey::AbrStatusStandby).to_owned()
}

pub fn format_tracking_card_subtitle(
    locale: UiLocale,
    openxr_sessions: u32,
    session_gen: u64,
) -> String {
    match locale {
        UiLocale::ZhCn => format!("活跃 OpenXR 会话：{openxr_sessions} · 追踪世代 #{session_gen}"),
        UiLocale::En => {
            format!("Active OpenXR sessions: {openxr_sessions} · Tracking gen #{session_gen}")
        }
    }
}

pub fn format_hmd_pose_title(locale: UiLocale, bat_text: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("头显 6DoF 位姿（电量 {bat_text}）"),
        UiLocale::En => format!("Headset 6DoF Pose (Battery {bat_text})"),
    }
}

pub fn format_pose_position(locale: UiLocale, x: f32, y: f32, z: f32) -> String {
    match locale {
        UiLocale::ZhCn => format!("位置: ({x:+.3}, {y:+.3}, {z:+.3}) m"),
        UiLocale::En => format!("Position: ({x:+.3}, {y:+.3}, {z:+.3}) m"),
    }
}

pub fn format_pose_orientation(locale: UiLocale, x: f32, y: f32, z: f32, w: f32) -> String {
    match locale {
        UiLocale::ZhCn => format!("四元数: ({x:+.3}, {y:+.3}, {z:+.3}, {w:+.3})"),
        UiLocale::En => format!("Quaternion: ({x:+.3}, {y:+.3}, {z:+.3}, {w:+.3})"),
    }
}

pub fn format_logs_sub_badge(locale: UiLocale, level: DiagnosticLogLevel) -> String {
    let short = log_level_short(level);
    match locale {
        UiLocale::ZhCn => format!("当前订阅级别：{short}"),
        UiLocale::En => format!("Subscribed level: {short}"),
    }
}

pub fn format_logs_drop_banner_body(
    locale: UiLocale,
    total: u64,
    server: u64,
    client: u64,
) -> String {
    match locale {
        UiLocale::ZhCn => format!(
            "累计丢弃 {total} 条低优先级日志（服务端 {server} 条，面板队列 {client} 条），控制状态与命令响应未受影响。"
        ),
        UiLocale::En => format!(
            "Dropped {total} low-priority logs ({server} server-side, {client} UI queue). Control state and commands were not affected."
        ),
    }
}

pub fn format_logs_count_hint(locale: UiLocale, matched: usize, total: usize) -> String {
    match locale {
        UiLocale::ZhCn => format!("匹配 {matched} / 已缓冲 {total} 条（离开此页自动恢复 Warn）"),
        UiLocale::En => {
            format!("Showing {matched} / {total} buffered (resets to Warn when leaving this view)")
        }
    }
}

pub fn format_discovered_headset_fallback(locale: UiLocale, sid: &str) -> String {
    match (locale, sid.is_empty()) {
        (UiLocale::ZhCn, true) => "PICO 头显".to_owned(),
        (UiLocale::ZhCn, false) => format!("PICO 头显 ({sid})"),
        (UiLocale::En, true) => "PICO Headset".to_owned(),
        (UiLocale::En, false) => format!("PICO Headset ({sid})"),
    }
}

pub fn format_log_level_switch_err(locale: UiLocale, err: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("切换后台日志订阅级别失败：{err}"),
        UiLocale::En => format!("Failed to switch daemon log level: {err}"),
    }
}

pub fn format_policy_update_err(locale: UiLocale, err: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("更新连接策略失败：{err}"),
        UiLocale::En => format!("Failed to update connection policy: {err}"),
    }
}

pub fn format_settings_apply_err(locale: UiLocale, err: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("应用设置失败：{err}"),
        UiLocale::En => format!("Failed to apply settings: {err}"),
    }
}

pub fn format_settings_validation_err(locale: UiLocale, err: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("参数校验未通过：{err}"),
        UiLocale::En => format!("Settings validation failed: {err}"),
    }
}

pub fn format_vst_param_invalid(locale: UiLocale, err: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("VST 参数无效：{err}"),
        UiLocale::En => format!("Invalid VST chroma parameter: {err}"),
    }
}

pub fn format_save_tray_pref_err(locale: UiLocale, err: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("保存本地托盘偏好失败：{err}"),
        UiLocale::En => format!("Failed to save local tray preference: {err}"),
    }
}

pub fn format_save_language_pref_err(locale: UiLocale, err: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("保存界面语言偏好失败：{err}"),
        UiLocale::En => format!("Failed to save UI language preference: {err}"),
    }
}

pub fn format_stop_agent_err(locale: UiLocale, err: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("停止后台服务失败：{err}"),
        UiLocale::En => format!("Failed to stop background service: {err}"),
    }
}

pub fn format_manual_probe_sent(locale: UiLocale, target: &str) -> String {
    match locale {
        UiLocale::ZhCn => {
            format!("已向 {target} 发起探测连接，请留意头显端响应或无线确认弹窗。")
        }
        UiLocale::En => {
            format!(
                "Probe sent to {target}. Check your headset or the wireless confirmation dialog."
            )
        }
    }
}

pub fn format_manual_probe_err(locale: UiLocale, err: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("发起探测连接失败：{err}"),
        UiLocale::En => format!("Failed to probe headset: {err}"),
    }
}

pub fn format_disconnect_err(locale: UiLocale, err: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("断开连接失败：{err}"),
        UiLocale::En => format!("Failed to disconnect: {err}"),
    }
}

pub fn format_wireless_confirm_action_err(locale: UiLocale, accept: bool, err: &str) -> String {
    match (locale, accept) {
        (UiLocale::ZhCn, true) => format!("同意连接失败：{err}"),
        (UiLocale::ZhCn, false) => format!("拒绝连接失败：{err}"),
        (UiLocale::En, true) => format!("Failed to accept connection: {err}"),
        (UiLocale::En, false) => format!("Failed to reject connection: {err}"),
    }
}

pub fn format_docs_dir_opened_toast(locale: UiLocale, path: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("已调用系统文件管理器打开文档目录：{path}"),
        UiLocale::En => format!("Opened docs folder in file manager: {path}"),
    }
}

pub fn format_docs_dir_open_err_toast(locale: UiLocale, path: &str, err: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("打开本地文档目录失败（{path}）：{err}"),
        UiLocale::En => format!("Failed to open docs folder ({path}): {err}"),
    }
}

pub fn format_log_exported_toast(locale: UiLocale, path: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("本地诊断日志已导出至：{path}"),
        UiLocale::En => format!("Diagnostic logs exported to: {path}"),
    }
}

pub fn format_log_export_err_toast(locale: UiLocale, err: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("日志导出失败：{err}"),
        UiLocale::En => format!("Failed to export logs: {err}"),
    }
}

pub fn format_monotonic_baseline_aligned_notice(locale: UiLocale, delta_text: &str) -> String {
    match locale {
        UiLocale::ZhCn => format!("单调基线已对齐（开机差 {delta_text}）"),
        UiLocale::En => format!("Monotonic baseline aligned (Δ {delta_text})"),
    }
}

pub fn format_host_input_backend_name(locale: UiLocale, raw_backend_name: &str) -> String {
    let lower = raw_backend_name.trim().to_ascii_lowercase();
    if lower.contains("evdev") || lower.contains("/dev/input") {
        return match locale {
            UiLocale::ZhCn => "Linux evdev (/dev/input)".to_owned(),
            UiLocale::En => "Linux evdev (/dev/input)".to_owned(),
        };
    }
    match locale {
        UiLocale::ZhCn => "自定义输入捕获".to_owned(),
        UiLocale::En => "Custom Input Capture".to_owned(),
    }
}

pub fn format_host_input_backend_value(
    locale: UiLocale,
    backend_name: Option<&str>,
    supported: bool,
) -> String {
    if let Some(raw) = backend_name.map(str::trim).filter(|s| !s.is_empty()) {
        return format_host_input_backend_name(locale, raw);
    }
    if supported {
        tr(locale, TextKey::HostInputBackendPending).to_owned()
    } else {
        tr(locale, TextKey::HostInputBackendNoPermission).to_owned()
    }
}

pub fn format_virtual_display_backend_value(
    locale: UiLocale,
    backend_name: Option<&str>,
    screencast_virtual: bool,
    compositor_ipc: bool,
) -> String {
    if let Some(raw) = backend_name {
        let lower = raw.to_ascii_lowercase();
        if lower.contains("portal") || lower.contains("screencast") {
            return match locale {
                UiLocale::ZhCn => "桌面门户虚拟屏幕".to_owned(),
                UiLocale::En => "Desktop Portal Virtual Screen".to_owned(),
            };
        }
        if lower.contains("headless") || lower.contains("ipc") {
            return match locale {
                UiLocale::ZhCn => "桌面合成器原生虚拟输出".to_owned(),
                UiLocale::En => "Compositor Native Virtual Output".to_owned(),
            };
        }
        return match locale {
            UiLocale::ZhCn => "标准虚拟输出提供者".to_owned(),
            UiLocale::En => "Standard Virtual Output Provider".to_owned(),
        };
    }
    if screencast_virtual {
        return match locale {
            UiLocale::ZhCn => "桌面门户虚拟屏幕".to_owned(),
            UiLocale::En => "Desktop Portal Virtual Screen".to_owned(),
        };
    }
    if compositor_ipc {
        return match locale {
            UiLocale::ZhCn => "桌面合成器原生虚拟输出".to_owned(),
            UiLocale::En => "Compositor Native Virtual Output".to_owned(),
        };
    }
    tr(locale, TextKey::CapNotProvided).to_owned()
}
