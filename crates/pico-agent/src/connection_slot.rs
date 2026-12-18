use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::sync::Arc;

use bytes::Bytes;
use pico_ipc::control::{
    AuthorizedSessionView, ConnectionStateView, PendingConfirmView, VirtualDisplayDesc,
};
use pico_ipc::shm::{BatteryTelemetryUpdate, TrackingShmWriter};
use pico_ipc::time::MonotonicNs;
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope, PreAuthCh1Event, encode_ch1_event};
use pico_protocol::messages::{
    AddVirtualDisplayRequest, AddVirtualDisplayResponse, BatteryDeviceType, CloseDisplayRequest,
    CloseDisplayResponse, ConnectToExternalDeviceResponse, ConnectionType,
    DesktopStreamingHmdEvent, DeviceInfo, DisplayInfo, DisplayResolution, DisplayType, HandSide,
    InputDeviceEvent, PchActiveEvent, PicoConnectState, RpcResult, SetDisplayResolutionRequest,
    SetDisplayResolutionResponse, UpdateDeviceStateEvent, UpdateDisplayEvent,
    UpdateDisplayLayoutEvent, UpdateGameEnvStateEvent,
};
use tokio::task::AbortHandle;

use crate::capabilities::{
    PhysicalDisplayInfo, VIRTUAL_DESKTOP_MAX_STREAM_FPS, probe_physical_displays,
    stable_virtual_display_id,
};
use crate::cursor_style::MultiDisplayCursorStyleTracker;
use crate::daemon_core::session_state::{SessionPchState, SessionWirelessState};
use crate::media_gate::MediaGrant;
use crate::tracking_ingest::TrackingIngestor;

pub const MAX_VIRTUAL_DISPLAYS: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ConnId(pub u64);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedPermission {
    pub device_id: String,
    pub hmd_name: String,
    pub hmd_device_info: Option<DeviceInfo>,
}

/// 虚拟屏生命周期清理钩子：在 `AuthorizedSession::drop` 或会话被新连接抢占时自动回收虚拟屏。
pub trait VirtualDisplayCleanup: Send + Sync + fmt::Debug {
    fn on_virtual_display_created(&self, desc: &VirtualDisplayDesc);
    fn on_virtual_display_closed(&self, display_id: &str);
    fn on_session_teardown(&self, display_ids: &[String]);
}

#[derive(Debug)]
pub struct PendingConfirmTimer {
    abort_handle: Option<AbortHandle>,
}

impl PendingConfirmTimer {
    pub const fn new(abort_handle: Option<AbortHandle>) -> Self {
        Self { abort_handle }
    }

    pub fn has_timer(&self) -> bool {
        self.abort_handle.is_some()
    }
}

impl Drop for PendingConfirmTimer {
    fn drop(&mut self) {
        if let Some(handle) = self.abort_handle.take() {
            handle.abort();
        }
    }
}

#[derive(Debug)]
pub struct PendingConfirmCtx {
    pub request_token: u64,
    pub hmd_name: String,
    pub peer_ip: String,
    pub deadline: MonotonicNs,
    pub pre_verified: Option<VerifiedPermission>,
    pub hmd_device_info: Option<DeviceInfo>,
    pub km_reverse_control_only: bool,
    _timer: PendingConfirmTimer,
}

impl PendingConfirmCtx {
    pub fn new(
        request_token: u64,
        hmd_name: String,
        peer_ip: String,
        deadline: MonotonicNs,
        pre_verified: Option<VerifiedPermission>,
        abort_handle: Option<AbortHandle>,
    ) -> Self {
        let hmd_device_info = pre_verified
            .as_ref()
            .and_then(|v| v.hmd_device_info.clone());
        Self {
            request_token,
            hmd_name,
            peer_ip,
            deadline,
            pre_verified,
            hmd_device_info,
            km_reverse_control_only: false,
            _timer: PendingConfirmTimer::new(abort_handle),
        }
    }

    pub fn with_hmd_device_info(mut self, info: Option<DeviceInfo>) -> Self {
        if info.is_some() {
            self.hmd_device_info = info;
        }
        self
    }

    pub fn with_km_reverse_control_only(mut self, km_only: bool) -> Self {
        self.km_reverse_control_only = km_only;
        self
    }

    pub fn remaining_ms(&self, now: MonotonicNs) -> u64 {
        let diff_ns = self.deadline.saturating_sub_ns(now);
        if diff_ns <= 0 {
            0
        } else {
            (diff_ns as u64) / 1_000_000
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VirtualDisplayMeta {
    pub display_name: String,
    pub output_name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VirtualDisplayRecord {
    pub desc: VirtualDisplayDesc,
    pub display_name: String,
}

impl VirtualDisplayRecord {
    pub fn to_wire_display_info(&self) -> DisplayInfo {
        let current = DisplayResolution {
            width: self.desc.width as f32,
            height: self.desc.height as f32,
            scale: 1.0,
        };
        let resolution_list = vec![
            DisplayResolution {
                width: 3840.0,
                height: 2160.0,
                scale: 1.0,
            },
            DisplayResolution {
                width: 3200.0,
                height: 1800.0,
                scale: 1.0,
            },
            DisplayResolution {
                width: 2880.0,
                height: 1620.0,
                scale: 1.0,
            },
            DisplayResolution {
                width: 2560.0,
                height: 1440.0,
                scale: 1.0,
            },
        ];
        DisplayInfo {
            display_id: self.desc.display_id.clone(),
            display_type: DisplayType::PicoVirtual.as_i32(),
            display_name: self.display_name.clone(),
            refresh_rate_khz: self.desc.frame_rate,
            main_display: false,
            connected: true,
            capturable: true,
            origin_x: self.desc.position_x as f32,
            origin_y: self.desc.position_y as f32,
            current_resolution: Some(current),
            resolution_list,
            rotation_clockwise_degree: self.desc.rotation as i32,
        }
    }
}

/// 物理屏无损串流分辨率切换事件（绝不改动宿主合成器物理输出模式，仅热更新预处理与硬件编码器目标尺寸）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhysicalStreamResize {
    pub display_id: String,
    pub width: u32,
    pub height: u32,
}

/// 从头显 `DesktopStreamingHmdEvent` 解析出的无线/有线链路遥测信息。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HmdLinkTelemetry {
    pub wired_bandwidth: Option<String>,
    pub wifi_band: Option<String>,
    pub wifi_channel: Option<String>,
    pub wifi_link_speed: Option<String>,
    pub wifi_rssi_dbm: Option<i32>,
    pub wifi_rssi_raw: Option<String>,
}

fn is_meaningless_telemetry_token(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "0" | "-1" | "none" | "null" | "unknown" | "n/a" | "na" | "--"
    )
}

fn format_wifi_band(raw_freq: &str) -> Option<String> {
    let trimmed = raw_freq.trim();
    if is_meaningless_telemetry_token(trimmed) {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let numeric_part = lower.trim_end_matches("mhz").trim_end_matches("ghz").trim();
    if lower.ends_with("ghz") || lower.ends_with('g') {
        let g = lower.trim_end_matches("ghz").trim_end_matches('g').trim();
        if g == "2.4" {
            return Some("2.4 GHz".to_owned());
        }
        if g == "5" || g == "5.0" {
            return Some("5 GHz".to_owned());
        }
        if g == "6" || g == "6.0" {
            return Some("6 GHz".to_owned());
        }
    }
    if let Ok(mhz) = numeric_part.parse::<u32>() {
        return match mhz {
            2400..=2500 => Some("2.4 GHz".to_owned()),
            4900..=5900 => Some("5 GHz".to_owned()),
            5925..=7125 => Some("6 GHz".to_owned()),
            0 => None,
            other => Some(format!("{other} MHz")),
        };
    }
    Some(trimmed.to_owned())
}

fn format_wifi_link_speed(raw_speed: &str) -> Option<String> {
    let trimmed = raw_speed.trim();
    if is_meaningless_telemetry_token(trimmed) {
        return None;
    }
    if let Ok(mbps) = trimmed.parse::<u32>() {
        return (mbps > 0).then(|| format!("{mbps} Mbps"));
    }
    if let Ok(mbps_f) = trimmed.parse::<f32>()
        && mbps_f.is_finite()
        && mbps_f > 0.0
    {
        return Some(format!("{:.0} Mbps", mbps_f.round()));
    }
    Some(trimmed.to_owned())
}

fn parse_wifi_rssi(raw_rssi: &str) -> (Option<i32>, Option<String>) {
    let trimmed = raw_rssi.trim();
    if is_meaningless_telemetry_token(trimmed) {
        return (None, None);
    }
    let lower = trimmed.to_ascii_lowercase();
    let num_str = lower.trim_end_matches("dbm").trim();
    if let Ok(dbm) = num_str.parse::<i32>() {
        // Android WifiInfo 无效 RSSI 常为 -127 或 0；有效 Wi-Fi 信号范围通常为 -120..=-1 dBm
        if (-120..=-1).contains(&dbm) {
            return (Some(dbm), Some(format!("{dbm} dBm")));
        }
        return (None, None);
    }
    (None, Some(trimmed.to_owned()))
}

fn format_wired_bandwidth(usb_type: &str, usb_speed: &str) -> Option<String> {
    let t = (!is_meaningless_telemetry_token(usb_type)).then(|| usb_type.trim().to_owned());
    let s = (!is_meaningless_telemetry_token(usb_speed)).then(|| {
        let trimmed = usb_speed.trim();
        if let Ok(mbps) = trimmed.parse::<u32>() {
            if mbps >= 1000 && mbps.is_multiple_of(1000) {
                format!("{} Gbps", mbps / 1000)
            } else if mbps >= 1000 {
                format!("{:.1} Gbps", f64::from(mbps) / 1000.0)
            } else {
                format!("{mbps} Mbps")
            }
        } else {
            trimmed.to_owned()
        }
    });
    match (t, s) {
        (Some(kind), Some(speed)) => Some(format!("{kind} · {speed}")),
        (None, Some(speed)) => Some(speed),
        (Some(kind), None) => Some(kind),
        (None, None) => None,
    }
}

/// 解析头显上报的 `DesktopStreamingHmdEvent`（Wi-Fi 频段、信道、速率、RSSI 与 USB 有线带宽）。
pub fn parse_hmd_link_telemetry(ev: &DesktopStreamingHmdEvent) -> HmdLinkTelemetry {
    let wifi_band = format_wifi_band(&ev.wireless_frequency);
    let wifi_channel = (!is_meaningless_telemetry_token(&ev.wireless_channel))
        .then(|| ev.wireless_channel.trim().to_owned());
    let wifi_link_speed = format_wifi_link_speed(&ev.wireless_speed);
    let (wifi_rssi_dbm, wifi_rssi_raw) = parse_wifi_rssi(&ev.wireless_rssi);
    let wired_bandwidth = format_wired_bandwidth(&ev.usb_type, &ev.usb_speed);
    HmdLinkTelemetry {
        wired_bandwidth,
        wifi_band,
        wifi_channel,
        wifi_link_speed,
        wifi_rssi_dbm,
        wifi_rssi_raw,
    }
}

/// 仅在鉴权通过或用户同意连接后存活的已授权会话对象。
///
/// `Drop` 时自动：
/// 1. 非阻塞通知会话内所有无线桌面/VR 编码推流线程退出并停止 `"PUPB"` UDP 探针；
/// 2. 通过 `VirtualDisplayCleanup` 回收所有存活的虚拟屏；
/// 3. 通过 `TrackingShmWriter::clear_session_if_gen` 按世代 CAS 清零 `PICOTRK2` 的 `session_gen`；
/// 4. 释放 `MediaGrant`（按世代 CAS 清零 `MediaSessionGate` 原子世代，瞬间切断双向音频与剪贴板）。
pub struct AuthorizedSession {
    pub hmd_name: String,
    pub peer_ip: String,
    pub hmd_device_info: Option<DeviceInfo>,
    pub physical_displays: Vec<PhysicalDisplayInfo>,
    pub virtual_displays: Vec<VirtualDisplayDesc>,
    pub virtual_display_meta: BTreeMap<String, VirtualDisplayMeta>,
    pub pch_active: bool,
    pub km_reverse_control_only: bool,
    pub kbd_forward_on: bool,
    pub hmd_battery_percent: Option<u8>,
    pub left_controller_battery_percent: Option<u8>,
    pub right_controller_battery_percent: Option<u8>,
    pub battery_telemetry: BatteryTelemetryUpdate,
    pub hmd_link_telemetry: HmdLinkTelemetry,
    pub is_dp_vr: bool,
    pub video_streaming_active: bool,
    pub active_streaming_displays: BTreeSet<String>,
    pub(crate) wireless: SessionWirelessState,
    pub(crate) pch: SessionPchState,
    pub(crate) tracking_ingestor: TrackingIngestor,
    pub(crate) cursor_style_tracker: MultiDisplayCursorStyleTracker,
    pub(crate) in_flight_vdisp_creates: BTreeSet<String>,
    pub(crate) in_flight_vdisp_resizes: BTreeSet<String>,
    pub(crate) pending_remote_clipboard_writes:
        VecDeque<pico_protocol::clipboard::NormalizedClipboard>,
    next_virtual_display_seq: u32,
    vdisp_cleanup: Option<Arc<dyn VirtualDisplayCleanup>>,
    media_grant: MediaGrant,
    shm_writer: Arc<TrackingShmWriter>,
}

impl AuthorizedSession {
    pub fn new(
        hmd_name: String,
        peer_ip: String,
        media_grant: MediaGrant,
        shm_writer: Arc<TrackingShmWriter>,
    ) -> Self {
        Self::new_with_physical_displays(
            hmd_name,
            peer_ip,
            media_grant,
            shm_writer,
            probe_physical_displays(),
        )
    }

    pub fn new_with_physical_displays(
        hmd_name: String,
        peer_ip: String,
        media_grant: MediaGrant,
        shm_writer: Arc<TrackingShmWriter>,
        physical_displays: Vec<PhysicalDisplayInfo>,
    ) -> Self {
        shm_writer.set_session_gen(media_grant.generation());
        shm_writer.update_battery(&BatteryTelemetryUpdate::default());
        let (tracking_ingestor, _initial_vr_pose_rx) = TrackingIngestor::new();
        Self {
            hmd_name,
            peer_ip,
            hmd_device_info: None,
            physical_displays,
            virtual_displays: Vec::new(),
            virtual_display_meta: BTreeMap::new(),
            pch_active: false,
            km_reverse_control_only: false,
            kbd_forward_on: false,
            hmd_battery_percent: None,
            left_controller_battery_percent: None,
            right_controller_battery_percent: None,
            battery_telemetry: BatteryTelemetryUpdate::default(),
            hmd_link_telemetry: HmdLinkTelemetry::default(),
            is_dp_vr: false,
            video_streaming_active: false,
            active_streaming_displays: BTreeSet::new(),
            wireless: SessionWirelessState::new(),
            pch: SessionPchState::default(),
            tracking_ingestor,
            cursor_style_tracker: MultiDisplayCursorStyleTracker::new(),
            in_flight_vdisp_creates: BTreeSet::new(),
            in_flight_vdisp_resizes: BTreeSet::new(),
            pending_remote_clipboard_writes: VecDeque::new(),
            next_virtual_display_seq: 0,
            vdisp_cleanup: None,
            media_grant,
            shm_writer,
        }
    }

    pub(crate) fn set_retiring_worker_sink(
        &mut self,
        tx: Option<tokio::sync::mpsc::UnboundedSender<std::thread::JoinHandle<()>>>,
    ) {
        self.wireless.retiring_worker_tx = tx;
    }

    pub fn with_hmd_device_info(mut self, info: Option<DeviceInfo>) -> Self {
        self.hmd_device_info = info;
        self
    }

    pub fn with_km_reverse_control_only(mut self, km_only: bool) -> Self {
        self.km_reverse_control_only = km_only;
        self
    }

    pub fn with_virtual_display_cleanup(
        mut self,
        cleanup: Option<Arc<dyn VirtualDisplayCleanup>>,
    ) -> Self {
        self.vdisp_cleanup = cleanup;
        self
    }

    pub fn with_physical_displays(mut self, displays: Vec<PhysicalDisplayInfo>) -> Self {
        if !displays.is_empty() {
            self.physical_displays = displays;
        }
        self
    }

    pub fn media_generation(&self) -> u64 {
        self.media_grant.generation()
    }

    pub fn has_active_video_stream(&self) -> bool {
        self.video_streaming_active || !self.active_streaming_displays.is_empty()
    }

    pub fn mark_display_streaming_started(&mut self, display_ids: &[String]) {
        for id in display_ids {
            if !id.is_empty() {
                self.active_streaming_displays.insert(id.clone());
            }
        }
        self.video_streaming_active = !self.active_streaming_displays.is_empty();
    }

    pub fn mark_display_streaming_stopped(&mut self, display_id: &str) -> bool {
        if display_id.is_empty() {
            self.active_streaming_displays.clear();
        } else {
            self.active_streaming_displays.remove(display_id);
        }
        self.video_streaming_active = !self.active_streaming_displays.is_empty();
        !self.video_streaming_active
    }

    pub fn set_video_streaming_active(&mut self, active: bool) {
        self.video_streaming_active = active;
        if !active {
            self.active_streaming_displays.clear();
        }
    }

    /// Allocate the next monotonic `(display_id, requested_name, suggested_origin_x, frame_rate)`
    /// tuple for a standard virtual display creation request.
    pub fn allocate_virtual_display_slot(
        &mut self,
        requested_fps: u32,
    ) -> (String, String, i32, u32) {
        let seq = self.next_virtual_display_seq;
        self.next_virtual_display_seq = self.next_virtual_display_seq.saturating_add(1);
        let frame_rate = if requested_fps == 0 {
            VIRTUAL_DESKTOP_MAX_STREAM_FPS
        } else {
            requested_fps.clamp(30, VIRTUAL_DESKTOP_MAX_STREAM_FPS)
        };
        let mut used_ids: BTreeSet<String> = self
            .physical_displays
            .iter()
            .map(|d| d.display_id.clone())
            .chain(self.virtual_displays.iter().map(|d| d.display_id.clone()))
            .collect();
        for existing in self.virtual_display_meta.keys() {
            used_ids.insert(existing.clone());
        }
        let display_id = stable_virtual_display_id(self.media_grant.generation(), seq, &used_ids);
        let requested_name = format!("PICODisplay{seq}");
        let mut right_edge = 0i32;
        for phys in &self.physical_displays {
            let edge = phys
                .origin_x
                .saturating_add(phys.effective_logical_width() as i32);
            if edge > right_edge {
                right_edge = edge;
            }
        }
        for vdisp in &self.virtual_displays {
            let edge = vdisp.position_x.saturating_add(vdisp.width as i32);
            if edge > right_edge {
                right_edge = edge;
            }
        }
        let origin_x = if right_edge > 0 {
            right_edge
        } else {
            1280 + (seq as i32) * 2560
        };
        (display_id, requested_name, origin_x, frame_rate)
    }

    pub fn virtual_display_name_for(&self, display_id: &str, fallback_idx: usize) -> String {
        if let Some(meta) = self.virtual_display_meta.get(display_id) {
            return meta.display_name.clone();
        }
        if display_id.starts_with("pico_vdisp_")
            && let Some(seq_str) = display_id.rsplit('_').next()
            && seq_str.parse::<u32>().is_ok()
        {
            return format!("PICODisplay{seq_str}");
        }
        format!("PICODisplay{fallback_idx}")
    }

    pub fn virtual_display_output_name_for(&self, display_id: &str) -> Option<&str> {
        self.virtual_display_meta
            .get(display_id)
            .map(|m| m.output_name.as_str())
    }

    /// Build an explicit Stage 1/2 failure `AddVirtualDisplayResponse` without creating any fake display.
    pub fn reject_add_virtual_display(
        request_id: &str,
        reason: impl Into<String>,
    ) -> Ch1EventEnvelope {
        Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayResponse(
            AddVirtualDisplayResponse {
                request_id: request_id.to_owned(),
                result: Some(RpcResult::new(-1, reason)),
                display_info: None,
            },
        ))
    }

    /// Register a real compositor-backed virtual display and emit the Stage 1/2 wire pair:
    /// ① `AddVirtualDisplayResponse(Success)` -> ② `UpdateDisplayEvent(add_flag=true)`.
    pub fn register_virtual_display(
        &mut self,
        request_id: &str,
        desc: VirtualDisplayDesc,
        display_name: String,
        output_name: String,
    ) -> Vec<Ch1EventEnvelope> {
        let record = VirtualDisplayRecord {
            desc: desc.clone(),
            display_name: display_name.clone(),
        };
        let wire_info = record.to_wire_display_info();
        if let Some(cleanup) = &self.vdisp_cleanup {
            cleanup.on_virtual_display_created(&desc);
        }
        self.virtual_display_meta.insert(
            desc.display_id.clone(),
            VirtualDisplayMeta {
                display_name,
                output_name,
            },
        );
        self.virtual_displays.push(desc);

        // 严格按阶段 1/2 实证顺序：① AddVirtualDisplayResponse -> ② UpdateDisplayEvent(add_flag=true)
        vec![
            Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayResponse(
                AddVirtualDisplayResponse {
                    request_id: request_id.to_owned(),
                    result: Some(RpcResult::success()),
                    display_info: Some(wire_info.clone()),
                },
            )),
            Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDisplay(UpdateDisplayEvent {
                add_flag: true,
                display_info: Some(wire_info),
            })),
        ]
    }

    /// Apply real applied virtual display geometry returned by `VirtualDisplayManager::resize_display`
    /// and emit ① `SetDisplayResolutionResponse(Success)` -> ② `UpdateDisplayLayoutEvent`.
    pub fn apply_virtual_display_resolution(
        &mut self,
        request_id: &str,
        display_id: &str,
        width: u32,
        height: u32,
        origin_x: i32,
        origin_y: i32,
    ) -> Option<Vec<Ch1EventEnvelope>> {
        let pos = self
            .virtual_displays
            .iter()
            .position(|d| d.display_id == display_id)?;
        let updated_desc = {
            let vdisp = &mut self.virtual_displays[pos];
            vdisp.width = width;
            vdisp.height = height;
            vdisp.position_x = origin_x;
            vdisp.position_y = origin_y;
            vdisp.clone()
        };
        let display_name = self.virtual_display_name_for(display_id, pos);
        let record = VirtualDisplayRecord {
            desc: updated_desc,
            display_name,
        };
        let wire_info = record.to_wire_display_info();
        let applied_res = DisplayResolution {
            width: width as f32,
            height: height as f32,
            scale: 1.0,
        };

        Some(vec![
            Ch1EventEnvelope::Auth(AuthCh1Event::SetDisplayResolutionResponse(
                SetDisplayResolutionResponse {
                    request_id: request_id.to_owned(),
                    result: Some(RpcResult::success()),
                    display_id: display_id.to_owned(),
                    resolution: Some(applied_res),
                },
            )),
            Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDisplayLayout(
                UpdateDisplayLayoutEvent {
                    display_info: vec![wire_info],
                },
            )),
        ])
    }

    pub fn handle_add_virtual_display(
        &mut self,
        req: &AddVirtualDisplayRequest,
    ) -> Vec<Ch1EventEnvelope> {
        // Never fabricate a fake virtual display without a real standard virtual output backend.
        vec![Self::reject_add_virtual_display(
            &req.request_id,
            "Virtual display creation is not supported in the current desktop environment",
        )]
    }

    pub fn handle_set_display_resolution(
        &mut self,
        req: &SetDisplayResolutionRequest,
    ) -> (Vec<Ch1EventEnvelope>, Option<PhysicalStreamResize>) {
        let Some(res) = &req.resolution else {
            return (
                vec![Ch1EventEnvelope::Auth(
                    AuthCh1Event::SetDisplayResolutionResponse(SetDisplayResolutionResponse {
                        request_id: req.request_id.clone(),
                        result: Some(RpcResult::failed()),
                        display_id: req.display_id.clone(),
                        resolution: None,
                    }),
                )],
                None,
            );
        };
        let width = res.width.round().max(1.0) as u32;
        let height = res.height.round().max(1.0) as u32;
        let normalized_res = DisplayResolution {
            width: width as f32,
            height: height as f32,
            scale: 1.0,
        };

        // 1) 物理显示器无损串流分辨率切换：绝不触碰宿主合成器真实物理输出模式，
        //    仅热更新该物理屏的串流目标分辨率并通知管线重建缩放与编码器。
        if let Some(phys) = self
            .physical_displays
            .iter_mut()
            .find(|d| d.display_id == req.display_id)
        {
            phys.stream_width = width;
            phys.stream_height = height;
            let wire_info = phys.to_wire_display_info();
            let resize = PhysicalStreamResize {
                display_id: phys.display_id.clone(),
                width,
                height,
            };
            return (
                vec![
                    Ch1EventEnvelope::Auth(AuthCh1Event::SetDisplayResolutionResponse(
                        SetDisplayResolutionResponse {
                            request_id: req.request_id.clone(),
                            result: Some(RpcResult::success()),
                            display_id: req.display_id.clone(),
                            resolution: Some(normalized_res),
                        },
                    )),
                    Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDisplayLayout(
                        UpdateDisplayLayoutEvent {
                            display_info: vec![wire_info],
                        },
                    )),
                ],
                Some(resize),
            );
        }

        // 2) 虚拟显示器分辨率切换
        let Some(idx) = self
            .virtual_displays
            .iter()
            .position(|d| d.display_id == req.display_id)
        else {
            return (
                vec![Ch1EventEnvelope::Auth(
                    AuthCh1Event::SetDisplayResolutionResponse(SetDisplayResolutionResponse {
                        request_id: req.request_id.clone(),
                        result: Some(RpcResult::new(-1, "Display not found")),
                        display_id: req.display_id.clone(),
                        resolution: Some(normalized_res),
                    }),
                )],
                None,
            );
        };

        let display_name = self.virtual_display_name_for(&req.display_id, idx);
        let vdisp_desc = {
            let vdisp = &mut self.virtual_displays[idx];
            vdisp.width = width;
            vdisp.height = height;
            vdisp.clone()
        };
        let record = VirtualDisplayRecord {
            desc: vdisp_desc,
            display_name,
        };
        let wire_info = record.to_wire_display_info();

        // 严格按阶段 1 实证顺序：① SetDisplayResolutionResponse -> ② UpdateDisplayLayoutEvent
        (
            vec![
                Ch1EventEnvelope::Auth(AuthCh1Event::SetDisplayResolutionResponse(
                    SetDisplayResolutionResponse {
                        request_id: req.request_id.clone(),
                        result: Some(RpcResult::success()),
                        display_id: req.display_id.clone(),
                        resolution: Some(normalized_res),
                    },
                )),
                Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDisplayLayout(
                    UpdateDisplayLayoutEvent {
                        display_info: vec![wire_info],
                    },
                )),
            ],
            None,
        )
    }

    pub fn handle_close_display(
        &mut self,
        req: &CloseDisplayRequest,
    ) -> (Vec<Ch1EventEnvelope>, bool) {
        let had_display_stream = !self.active_streaming_displays.is_empty();
        let mut closed_records = Vec::new();
        for target_id in &req.display_id {
            self.active_streaming_displays.remove(target_id);
            if let Some(pos) = self
                .virtual_displays
                .iter()
                .position(|d| &d.display_id == target_id)
            {
                let removed = self.virtual_displays.remove(pos);
                let display_name = self
                    .virtual_display_meta
                    .remove(&removed.display_id)
                    .map(|m| m.display_name)
                    .unwrap_or_else(|| self.virtual_display_name_for(&removed.display_id, pos));
                if let Some(cleanup) = &self.vdisp_cleanup {
                    cleanup.on_virtual_display_closed(&removed.display_id);
                }
                closed_records.push(VirtualDisplayRecord {
                    desc: removed,
                    display_name,
                });
            }
        }
        let stopped_streaming = had_display_stream && self.active_streaming_displays.is_empty();
        if stopped_streaming {
            self.video_streaming_active = false;
        }

        // 严格按阶段 1 实证顺序：① CloseDisplayResponse -> ② UpdateDisplayEvent(add_flag=false)
        let mut out = vec![Ch1EventEnvelope::Auth(AuthCh1Event::CloseDisplayResponse(
            CloseDisplayResponse {
                request_id: req.request_id.clone(),
                result: Some(RpcResult::success()),
                display_id: req.display_id.clone(),
            },
        ))];
        for rec in closed_records {
            let mut info = rec.to_wire_display_info();
            info.connected = false;
            out.push(Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDisplay(
                UpdateDisplayEvent {
                    add_flag: false,
                    display_info: Some(info),
                },
            )));
        }
        (out, stopped_streaming)
    }

    pub fn all_wire_display_infos(&self) -> Vec<DisplayInfo> {
        let mut infos: Vec<DisplayInfo> = if self.physical_displays.is_empty() {
            vec![PhysicalDisplayInfo::headless_fallback().to_wire_display_info()]
        } else {
            self.physical_displays
                .iter()
                .map(PhysicalDisplayInfo::to_wire_display_info)
                .collect()
        };
        for (idx, desc) in self.virtual_displays.iter().enumerate() {
            infos.push(
                VirtualDisplayRecord {
                    desc: desc.clone(),
                    display_name: self.virtual_display_name_for(&desc.display_id, idx),
                }
                .to_wire_display_info(),
            );
        }
        infos
    }

    pub fn apply_battery_event(
        &mut self,
        volumes: &[pico_protocol::messages::DeviceBatteryVolume],
    ) {
        for item in volumes {
            let pct = item.battery_percent.min(100) as u8;
            match BatteryDeviceType::from_i32(item.device_type) {
                Some(BatteryDeviceType::Head) => {
                    self.hmd_battery_percent = Some(pct);
                    self.battery_telemetry.hmd_percent = pct;
                    self.battery_telemetry.hmd_charging = item.active;
                }
                Some(BatteryDeviceType::HandController) => match HandSide::from_i32(item.hand_side)
                {
                    Some(HandSide::Left) => {
                        self.left_controller_battery_percent = Some(pct);
                        self.battery_telemetry.left_controller_percent = pct;
                        self.battery_telemetry.left_controller_charging = item.active;
                    }
                    Some(HandSide::Right) => {
                        self.right_controller_battery_percent = Some(pct);
                        self.battery_telemetry.right_controller_percent = pct;
                        self.battery_telemetry.right_controller_charging = item.active;
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        self.shm_writer.update_battery(&self.battery_telemetry);
    }
}

impl Drop for AuthorizedSession {
    fn drop(&mut self) {
        self.wireless.shutdown_on_drop();
        if let Some(cleanup) = &self.vdisp_cleanup
            && !self.virtual_displays.is_empty()
        {
            let ids: Vec<String> = self
                .virtual_displays
                .iter()
                .map(|d| d.display_id.clone())
                .collect();
            cleanup.on_session_teardown(&ids);
        }
        self.virtual_displays.clear();
        self.virtual_display_meta.clear();
        self.in_flight_vdisp_creates.clear();
        self.in_flight_vdisp_resizes.clear();
        self.pending_remote_clipboard_writes.clear();
        self.video_streaming_active = false;
        self.active_streaming_displays.clear();
        let _ = self
            .shm_writer
            .clear_session_if_gen(self.media_grant.generation());
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DisconnectWireAction {
    /// 挂起等待无线确认时拒绝：按阶段 1 实测发送失败 `ConnectToExternalDeviceResponse(Idle)` + `UpdateDeviceStateEvent(Idle)`。
    RejectPendingWirelessConfirm,
    /// 已授权会话主动断开：发送 `DisconnectFromPeerDeviceRequest` 并退回 `Ch1Idle`。
    DisconnectAuthorizedSession,
}

impl DisconnectWireAction {
    pub fn build_ch1_payloads(&self, full_wire_config_json: &str) -> Vec<Bytes> {
        self.build_ch1_envelopes(full_wire_config_json, None, None)
            .iter()
            .map(encode_ch1_event)
            .collect()
    }

    pub fn build_ch1_envelopes(
        &self,
        full_wire_config_json: &str,
        hmd_device_info: Option<DeviceInfo>,
        external_device_info: Option<DeviceInfo>,
    ) -> Vec<Ch1EventEnvelope> {
        match self {
            Self::RejectPendingWirelessConfirm => {
                let resp = Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectResponse(Box::new(
                    ConnectToExternalDeviceResponse {
                        result: Some(RpcResult::failed()),
                        hmd_device_info: hmd_device_info.clone(),
                        external_device_info: external_device_info.clone(),
                        connection_type: ConnectionType::Tcp.as_i32(),
                        state_type: PicoConnectState::Idle.as_i32(),
                        config_json_str: full_wire_config_json.to_owned(),
                    },
                )));
                let state_ev = Ch1EventEnvelope::PreAuth(PreAuthCh1Event::UpdateDeviceState(
                    Box::new(UpdateDeviceStateEvent {
                        hmd_device_info,
                        external_device_info,
                        connection_type: ConnectionType::Tcp.as_i32(),
                        state_type: PicoConnectState::Idle.as_i32(),
                        config_json_string: full_wire_config_json.to_owned(),
                    }),
                ));
                vec![resp, state_ev]
            }
            Self::DisconnectAuthorizedSession => {
                let req = Ch1EventEnvelope::PreAuth(PreAuthCh1Event::DisconnectRequest(Box::new(
                    pico_protocol::messages::DisconnectFromPeerDeviceRequest {
                        hmd_device_info,
                        external_device_info,
                        connection_type: ConnectionType::Tcp.as_i32(),
                        reason: Some(RpcResult::new(0, "Disconnect")),
                    },
                )));
                vec![req]
            }
        }
    }
}

/// 构造同意无线连接时需按序发出的两帧 Ch1 报文：
/// ① `ConnectToExternalDeviceResponse(Success, Connected, full_wire_config)`
/// ② `UpdateGameEnvStateEvent(Success | Failed)`（按本机 Vulkan Video VR 编码能力如实上报）
pub fn build_accept_connect_envelopes(
    full_wire_config_json: &str,
    hmd_device_info: Option<DeviceInfo>,
    external_device_info: Option<DeviceInfo>,
    vr_game_env_ready: bool,
) -> Vec<Ch1EventEnvelope> {
    let env_result = if vr_game_env_ready {
        RpcResult::success()
    } else {
        RpcResult::failed()
    };
    vec![
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectResponse(Box::new(
            ConnectToExternalDeviceResponse {
                result: Some(RpcResult::success()),
                hmd_device_info,
                external_device_info,
                connection_type: ConnectionType::Tcp.as_i32(),
                state_type: PicoConnectState::Connected.as_i32(),
                config_json_str: full_wire_config_json.to_owned(),
            },
        ))),
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::UpdateGameEnvState(
            UpdateGameEnvStateEvent {
                result: Some(env_result),
            },
        )),
    ]
}

/// 五态 RAII 连接槽位。
#[allow(clippy::large_enum_variant)]
pub enum ConnectionSlot {
    Disconnected,
    HandshakingCh0 {
        conn_id: ConnId,
        peer_ip: String,
    },
    Ch1Idle {
        conn_id: ConnId,
        peer_ip: String,
        pre_verified: Option<VerifiedPermission>,
    },
    AwaitingWirelessConfirm {
        conn_id: ConnId,
        pending: PendingConfirmCtx,
    },
    Authorized {
        conn_id: ConnId,
        session: AuthorizedSession,
    },
}

impl ConnectionSlot {
    pub const fn conn_id(&self) -> Option<ConnId> {
        match self {
            Self::Disconnected => None,
            Self::HandshakingCh0 { conn_id, .. }
            | Self::Ch1Idle { conn_id, .. }
            | Self::AwaitingWirelessConfirm { conn_id, .. }
            | Self::Authorized { conn_id, .. } => Some(*conn_id),
        }
    }

    pub fn peer_ip(&self) -> Option<&str> {
        match self {
            Self::Disconnected => None,
            Self::HandshakingCh0 { peer_ip, .. } | Self::Ch1Idle { peer_ip, .. } => {
                Some(peer_ip.as_str())
            }
            Self::AwaitingWirelessConfirm { pending, .. } => Some(pending.peer_ip.as_str()),
            Self::Authorized { session, .. } => Some(session.peer_ip.as_str()),
        }
    }

    /// `disconnect_enabled` 与断开线缆报文由同一状态方法同源派生。
    pub const fn disconnect_action(&self) -> Option<DisconnectWireAction> {
        match self {
            Self::Disconnected | Self::HandshakingCh0 { .. } | Self::Ch1Idle { .. } => None,
            Self::AwaitingWirelessConfirm { .. } => {
                Some(DisconnectWireAction::RejectPendingWirelessConfirm)
            }
            Self::Authorized { .. } => Some(DisconnectWireAction::DisconnectAuthorizedSession),
        }
    }

    pub const fn disconnect_enabled(&self) -> bool {
        self.disconnect_action().is_some()
    }

    pub fn to_state_view(&self, now: MonotonicNs) -> ConnectionStateView {
        match self {
            Self::Disconnected => ConnectionStateView::Disconnected,
            Self::HandshakingCh0 { .. } => ConnectionStateView::HandshakingCh0,
            Self::Ch1Idle { .. } => ConnectionStateView::Ch1Idle,
            Self::AwaitingWirelessConfirm { pending, .. } => {
                ConnectionStateView::AwaitingWirelessConfirm(PendingConfirmView {
                    request_token: pending.request_token,
                    hmd_name: pending.hmd_name.clone(),
                    peer_ip: pending.peer_ip.clone(),
                    remaining_ms: pending.remaining_ms(now),
                })
            }
            Self::Authorized { session, .. } => {
                ConnectionStateView::Authorized(AuthorizedSessionView {
                    hmd_name: session.hmd_name.clone(),
                    peer_ip: session.peer_ip.clone(),
                    hmd_battery_percent: session.hmd_battery_percent,
                    left_controller_battery_percent: session.left_controller_battery_percent,
                    right_controller_battery_percent: session.right_controller_battery_percent,
                    is_dp_vr: session.is_dp_vr,
                })
            }
        }
    }

    /// 传输层 EOF 清理：校验 `ConnId` 一致才清理，防止旧连接延迟 EOF 误清已抢占的新连接。
    pub fn clear_on_transport_eof(&mut self, closed_conn: ConnId) -> bool {
        if self.conn_id() == Some(closed_conn) {
            *self = Self::Disconnected;
            true
        } else {
            false
        }
    }

    /// 主动断开或拒绝确认：退回 `Ch1Idle`（保持底层 TCP 与 Ch0 保活不断开）并返回需发送的 Ch1 报文。
    pub fn trigger_user_disconnect(&mut self, full_wire_config_json: &str) -> Option<Vec<Bytes>> {
        let envelopes = self.trigger_user_disconnect_envelopes(full_wire_config_json, None)?;
        Some(envelopes.iter().map(encode_ch1_event).collect())
    }

    /// 生成主动断开或拒绝确认的线缆报文与目标 `Ch1Idle` 槽位（供 `DaemonCore::replace_connection` 统一切换与清理）。
    pub fn prepare_user_disconnect_envelopes(
        &self,
        full_wire_config_json: &str,
        external_device_info: Option<DeviceInfo>,
    ) -> Option<(Vec<Ch1EventEnvelope>, Self)> {
        let action = self.disconnect_action()?;
        let (hmd_device_info, next_slot) = match self {
            Self::AwaitingWirelessConfirm {
                conn_id, pending, ..
            } => (
                pending.hmd_device_info.clone(),
                Self::Ch1Idle {
                    conn_id: *conn_id,
                    peer_ip: pending.peer_ip.clone(),
                    pre_verified: pending.pre_verified.clone(),
                },
            ),
            Self::Authorized {
                conn_id, session, ..
            } => (
                session.hmd_device_info.clone(),
                Self::Ch1Idle {
                    conn_id: *conn_id,
                    peer_ip: session.peer_ip.clone(),
                    pre_verified: None,
                },
            ),
            _ => return None,
        };
        let frames = action.build_ch1_envelopes(
            full_wire_config_json,
            hmd_device_info,
            external_device_info,
        );
        Some((frames, next_slot))
    }

    pub fn trigger_user_disconnect_envelopes(
        &mut self,
        full_wire_config_json: &str,
        external_device_info: Option<DeviceInfo>,
    ) -> Option<Vec<Ch1EventEnvelope>> {
        let (frames, next) =
            self.prepare_user_disconnect_envelopes(full_wire_config_json, external_device_info)?;
        *self = next;
        Some(frames)
    }

    /// 应用层收到头显 `DisconnectFromPeerDeviceRequest` 后退回 `Ch1Idle`，保持底层 TCP 与 Ch0 保活不断开。
    pub fn transition_authorized_to_ch1_idle(&mut self) -> Option<Option<DeviceInfo>> {
        if !matches!(self, Self::Authorized { .. }) {
            return None;
        }
        let prev = std::mem::replace(self, Self::Disconnected);
        if let Self::Authorized { conn_id, session } = prev {
            let peer_ip = session.peer_ip.clone();
            let hmd_info = session.hmd_device_info.clone();
            // `session` 在此作用域退出时 Drop：清零 MediaSessionGate、清理虚拟屏与 SHM session_gen
            drop(session);
            *self = Self::Ch1Idle {
                conn_id,
                peer_ip,
                pre_verified: None,
            };
            Some(hmd_info)
        } else {
            None
        }
    }
}

/// 授权后业务事件分发结果（签名强制要求 `&mut AuthorizedSession`，编译期隔离未授权访问）。
#[derive(Clone, Debug, Default)]
pub struct AuthCh1DispatchResult {
    pub outbound_ch1: Vec<Ch1EventEnvelope>,
    pub qos_rx_kbps: Option<u32>,
    pub hmd_link_telemetry: Option<HmdLinkTelemetry>,
    pub state_changed: bool,
    pub video_streaming_stopped: bool,
    pub closed_display_ids: Vec<String>,
    pub physical_stream_resize: Option<PhysicalStreamResize>,
    pub virtual_stream_resize: Option<(String, u32, u32)>,
}

/// 授权后业务事件分发入口：签名强制要求 `&mut AuthorizedSession`，编译期隔离未授权访问。
pub fn dispatch_authorized_ch1_event(
    session: &mut AuthorizedSession,
    event: &AuthCh1Event,
) -> AuthCh1DispatchResult {
    let mut out = AuthCh1DispatchResult::default();
    match event {
        AuthCh1Event::PchActive(pch) => {
            session.pch_active = pch.active;
            out.state_changed = true;
            // 阶段 1 非对称规则：active=true 原样回显 PCHActiveEvent，active=false 不回显
            if pch.active {
                out.outbound_ch1
                    .push(Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(
                        PchActiveEvent {
                            active: true,
                            show_cursor: pch.show_cursor,
                        },
                    )));
            }
        }
        AuthCh1Event::DynamicCommand(cmd) => {
            if cmd.command == "kbd_forward_on" {
                session.kbd_forward_on = true;
            } else if cmd.command == "kbd_forward_off" {
                let was_on = session.kbd_forward_on;
                session.kbd_forward_on = false;
                // 仅在 on -> off 边沿发送 4 字节重置键盘帧
                if was_on {
                    out.outbound_ch1
                        .push(Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(
                            InputDeviceEvent::keyboard_reset(),
                        )));
                }
            } else if cmd.command.starts_with('{')
                && let Ok(val) = serde_json::from_str::<serde_json::Value>(&cmd.command)
                && val.get("command").and_then(|v| v.as_str()) == Some("streaming_qos_sample")
                && let Some(rx) = val.get("final_rx_kbps").and_then(|v| v.as_u64())
            {
                out.qos_rx_kbps = Some(rx.min(u64::from(u32::MAX)) as u32);
            }
        }
        AuthCh1Event::AddVirtualDisplayRequest(req) => {
            out.outbound_ch1
                .extend(session.handle_add_virtual_display(req));
            out.state_changed = true;
        }
        AuthCh1Event::SetDisplayResolutionRequest(req) => {
            let (frames, phys_resize) = session.handle_set_display_resolution(req);
            if phys_resize.is_none()
                && let Some(res) = &req.resolution
                && session
                    .virtual_displays
                    .iter()
                    .any(|d| d.display_id == req.display_id)
            {
                let width = res.width.round().max(1.0) as u32;
                let height = res.height.round().max(1.0) as u32;
                out.virtual_stream_resize = Some((req.display_id.clone(), width, height));
            }
            out.outbound_ch1.extend(frames);
            out.physical_stream_resize = phys_resize;
            out.state_changed = true;
        }
        AuthCh1Event::CloseDisplayRequest(req) => {
            let (frames, stopped_streaming) = session.handle_close_display(req);
            out.outbound_ch1.extend(frames);
            out.closed_display_ids = req.display_id.clone();
            out.state_changed = true;
            out.video_streaming_stopped = stopped_streaming;
        }
        AuthCh1Event::StartDisplayDetectRequest(req) => {
            out.outbound_ch1.push(Ch1EventEnvelope::Auth(
                AuthCh1Event::StartDisplayDetectResponse(
                    pico_protocol::messages::StartDisplayDetectResponse {
                        request_id: req.request_id.clone(),
                        result: Some(RpcResult::success()),
                        display_infos: session.all_wire_display_infos(),
                    },
                ),
            ));
        }
        AuthCh1Event::DeviceBatteryVolumes(bat) => {
            session.apply_battery_event(&bat.device_battery_volume);
            out.state_changed = true;
        }
        AuthCh1Event::DesktopStreamingHmd(ev) => {
            let parsed = parse_hmd_link_telemetry(ev);
            tracing::debug!(
                wifi_band = ?parsed.wifi_band,
                wifi_channel = ?parsed.wifi_channel,
                wifi_link_speed = ?parsed.wifi_link_speed,
                wifi_rssi_dbm = ?parsed.wifi_rssi_dbm,
                wired_bandwidth = ?parsed.wired_bandwidth,
                "parsed DesktopStreamingHmdEvent link telemetry"
            );
            session.hmd_link_telemetry = parsed.clone();
            out.hmd_link_telemetry = Some(parsed);
            out.state_changed = true;
        }
        AuthCh1Event::GetSteamVrStateRequest(req) => {
            out.outbound_ch1.push(Ch1EventEnvelope::Auth(
                AuthCh1Event::GetSteamVrStateResponse(
                    pico_protocol::messages::GetSteamVrStateResponse {
                        request_id: req.request_id.clone(),
                        result: Some(RpcResult::success()),
                        state: 0,
                    },
                ),
            ));
        }
        _ => {}
    }
    out
}
