use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use pico_ipc::control::VirtualDisplayDesc;
use pico_ipc::shm::{BatteryTelemetryUpdate, TrackingShmWriter};
use pico_protocol::messages::{BatteryDeviceType, DeviceInfo, HandSide};

use super::link_telemetry::HmdLinkTelemetry;
use super::virtual_display::{VirtualDisplayCleanup, VirtualDisplayMeta};
use crate::capabilities::{PhysicalDisplayInfo, probe_physical_displays};
use crate::cursor_style::MultiDisplayCursorStyleTracker;
use crate::daemon_core::session_state::{SessionPchState, SessionWirelessState};
use crate::media_gate::MediaGrant;
use crate::tracking_ingest::TrackingIngestor;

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
    pub(super) next_virtual_display_seq: u32,
    pub(super) vdisp_cleanup: Option<Arc<dyn VirtualDisplayCleanup>>,
    pub(super) media_grant: MediaGrant,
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
