use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use bytes::Bytes;
use pico_ipc::control::{ActiveStreamingMode, StreamingTelemetryView, VirtualDisplayDesc};
use pico_protocol::messages::{
    AudioCodecParam, AudioTrack, ConnectionType, ControlTrack, DEFAULT_STREAM_FRAMING_MODE,
    InputDeviceEvent, SteamVrState, StreamFramingParam, TrackDirection, TransportParam,
};
use rand::RngCore;
use tokio::sync::mpsc;

use crate::abr::AbrController;
use crate::channel_table::{ChannelTable, DEFAULT_PDC_RESERVED_CHANNEL};
use crate::connection_slot::VirtualDisplayCleanup;
use crate::udp_probe::UdpProbeHandle;
use crate::video_encoder::VideoCodecProfile;
use crate::virtual_display::VirtualDisplayManager;
use crate::wireless_stream::{DesktopWirelessWorker, VrStereoWirelessWorker};

/// 绑定在 `AuthorizedSession` 上的 PCH 键鼠反控运行态（随会话枚举替换自动归零，零跨会话残留）。
#[derive(Debug, Default)]
pub(crate) struct SessionPchState {
    pub(crate) host_input_capture_active: bool,
    pub(crate) requested_by_pc: bool,
    pub(crate) handover_requested_at: Option<Instant>,
    pub(crate) handover_queue: VecDeque<InputDeviceEvent>,
    pub(crate) exit_cooldown_until: Option<Instant>,
    pub(crate) last_screen_id: Option<u64>,
    pub(crate) in_desktop_window: bool,
    pub(crate) auto_entered: bool,
    pub(crate) pending_deactivate_notify: Option<bool>,
    pub(crate) pending_kbd_forward_off_reset: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct NegotiatedDesktopTrack {
    pub(crate) track_id: String,
    pub(crate) display_id: String,
    pub(crate) is_virtual: bool,
    pub(crate) visible_width: u32,
    pub(crate) visible_height: u32,
    pub(crate) coded_width: u32,
    pub(crate) coded_height: u32,
    pub(crate) frame_rate: u32,
    pub(crate) bitrate_kbps: u32,
    pub(crate) pc_feedback_channel: u8,
    pub(crate) hmd_video_channel: Option<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Stage2LocalChannels {
    pub(crate) audio_speaker_send_ch: u8,
    pub(crate) audio_mic_recv_ch: u8,
    pub(crate) control_ch: u8,
    pub(crate) video_feedback_channels: Vec<u8>,
}

/// 绑定在 `AuthorizedSession` 上的阶段 2 无线串流会话运行态：
/// 每次新建已授权会话都会自动获得全新的线缆 `session_id` / `track_id` 与空白遥测，
/// 并在 `AuthorizedSession::drop` 时自动通知推流工作线程非阻塞退出、销毁 `"PUPB"` UDP 探针。
pub(crate) struct SessionWirelessState {
    pub(crate) session_id: String,
    pub(crate) audio_speaker_track_id: String,
    pub(crate) audio_mic_track_id: String,
    pub(crate) control_track_id: String,
    pub(crate) vr_left_track_id: String,
    pub(crate) vr_right_track_id: String,
    pub(crate) pc_audio_speaker_channel: u8,
    pub(crate) pc_audio_mic_channel: u8,
    pub(crate) pc_control_channel: u8,
    pub(crate) pc_vr_left_feedback_channel: u8,
    pub(crate) pc_vr_right_feedback_channel: u8,
    pub(crate) steamvr_state: SteamVrState,
    pub(crate) active_mode: ActiveStreamingMode,
    /// 头显侧通过 `LaunchSteamVRRequest` 显式主动进入 VR 模式（尚未被 OpenXR 会话接管）的标记；
    /// 一旦任意 OpenXR 会话建立、或退出 VR / 收到 `StopSteamVRStreamingRequest`，立即清零交回 OpenXR 生命周期托管。
    pub(crate) hmd_launched_vr: bool,
    pub(crate) desktop_tracks: Vec<NegotiatedDesktopTrack>,
    pub(crate) desktop_codec: VideoCodecProfile,
    pub(crate) hmd_audio_downlink_channel: Option<u8>,
    pub(crate) hmd_control_channel: Option<u8>,
    pub(crate) hmd_vr_left_channel: Option<u8>,
    pub(crate) hmd_vr_right_channel: Option<u8>,
    pub(crate) last_qos_rx_kbps: u32,
    pub(crate) last_hmd_desktop_fps: u32,
    pub(crate) abr: AbrController,
    pub(crate) abr_last_dropped_frames: u64,
    pub(crate) abr_last_window_loss_ratio: f32,
    pub(crate) desktop_workers: BTreeMap<String, DesktopWirelessWorker>,
    pub(crate) desktop_track_pushed_frames: BTreeMap<String, u64>,
    pub(crate) desktop_track_live_fps: BTreeMap<String, f32>,
    pub(crate) desktop_track_last_frame_at: BTreeMap<String, Instant>,
    pub(crate) vr_worker: Option<VrStereoWirelessWorker>,
    pub(crate) draining_vr_cancel_flags: Vec<Arc<AtomicBool>>,
    pub(crate) retiring_worker_tx: Option<mpsc::UnboundedSender<std::thread::JoinHandle<()>>>,
    pub(crate) last_stream_frame_at: Option<Instant>,
    pub(crate) udp_probe: Option<UdpProbeHandle>,
    pub(crate) streaming_telemetry: StreamingTelemetryView,
    pub(crate) last_tracking_push_at: Option<Instant>,
    pub(crate) latest_session_param_req_id: Option<String>,
    /// 发出 `SetStreamingSessionParamRequest` 后暂存的目标入站通道表；
    /// 在收到头显匹配的 `SetStreamingSessionParamResponse` 后再提交以卸载旧通道，避免切流在途包 `DropUnregistered`。
    pub(crate) pending_inbound_channel_table: Option<ChannelTable>,
}

impl SessionWirelessState {
    pub(crate) fn new() -> Self {
        Self {
            session_id: generate_short_wire_id(),
            audio_speaker_track_id: generate_short_wire_id(),
            audio_mic_track_id: generate_short_wire_id(),
            control_track_id: generate_short_wire_id(),
            vr_left_track_id: generate_short_wire_id(),
            vr_right_track_id: generate_short_wire_id(),
            pc_audio_speaker_channel: DEFAULT_PDC_RESERVED_CHANNEL,
            pc_audio_mic_channel: 3,
            pc_control_channel: 4,
            pc_vr_left_feedback_channel: 5,
            pc_vr_right_feedback_channel: 6,
            steamvr_state: SteamVrState::Standby,
            active_mode: ActiveStreamingMode::Idle,
            hmd_launched_vr: false,
            desktop_tracks: Vec::new(),
            desktop_codec: VideoCodecProfile::Hevc8Bit,
            hmd_audio_downlink_channel: None,
            hmd_control_channel: None,
            hmd_vr_left_channel: None,
            hmd_vr_right_channel: None,
            last_qos_rx_kbps: 0,
            last_hmd_desktop_fps: 0,
            abr: AbrController::default(),
            abr_last_dropped_frames: 0,
            abr_last_window_loss_ratio: 0.0,
            desktop_workers: BTreeMap::new(),
            desktop_track_pushed_frames: BTreeMap::new(),
            desktop_track_live_fps: BTreeMap::new(),
            desktop_track_last_frame_at: BTreeMap::new(),
            vr_worker: None,
            draining_vr_cancel_flags: Vec::new(),
            retiring_worker_tx: None,
            last_stream_frame_at: None,
            udp_probe: None,
            streaming_telemetry: StreamingTelemetryView::default(),
            last_tracking_push_at: None,
            latest_session_param_req_id: None,
            pending_inbound_channel_table: None,
        }
    }

    pub(crate) fn retire_join_handle(&mut self, handle: Option<std::thread::JoinHandle<()>>) {
        let Some(handle) = handle else {
            return;
        };
        if handle.is_finished() {
            let _ = handle.join();
            return;
        }
        if let Some(tx) = &self.retiring_worker_tx {
            match tx.send(handle) {
                Ok(()) => return,
                Err(err) => {
                    spawn_detached_join_reaper(err.0);
                    return;
                }
            }
        }
        spawn_detached_join_reaper(handle);
    }

    pub(crate) fn retire_desktop_worker(&mut self, worker: DesktopWirelessWorker) {
        let handle = worker.stop_nonblocking();
        self.retire_join_handle(handle);
    }

    pub(crate) fn has_draining_vr_workers(&self) -> bool {
        !self.draining_vr_cancel_flags.is_empty()
    }

    pub(crate) fn cancel_draining_vr_workers(&mut self) {
        for flag in self.draining_vr_cancel_flags.drain(..) {
            flag.store(true, Ordering::Release);
        }
    }

    pub(crate) fn retire_vr_worker(&mut self, worker: VrStereoWirelessWorker) {
        let handle = worker.stop_nonblocking();
        self.retire_join_handle(handle);
    }

    pub(crate) fn retire_vr_worker_draining(
        &mut self,
        worker: VrStereoWirelessWorker,
        exit_frames: Vec<Bytes>,
    ) {
        let (cancel_flag, handle) = worker.finish_draining_nonblocking(exit_frames);
        self.draining_vr_cancel_flags.push(cancel_flag);
        self.retire_join_handle(handle);
    }

    pub(crate) fn retire_all_desktop_workers(&mut self) {
        for (_, worker) in std::mem::take(&mut self.desktop_workers) {
            self.retire_desktop_worker(worker);
        }
        self.desktop_track_pushed_frames.clear();
        self.desktop_track_live_fps.clear();
        self.desktop_track_last_frame_at.clear();
    }

    /// `AuthorizedSession::drop` 期间非阻塞停止所有捕获/编码工作线程并回收 `"PUPB"` UDP 探针。
    pub(crate) fn shutdown_on_drop(&mut self) {
        self.cancel_draining_vr_workers();
        self.retire_all_desktop_workers();
        if let Some(worker) = self.vr_worker.take() {
            self.retire_vr_worker(worker);
        }
        self.udp_probe = None;
        self.last_stream_frame_at = None;
        self.active_mode = ActiveStreamingMode::Idle;
    }

    pub(crate) fn base_audio_tracks(&self) -> Vec<AudioTrack> {
        vec![
            AudioTrack {
                track_id: self.audio_speaker_track_id.clone(),
                codec_param: Some(AudioCodecParam::default_pcm_48k_stereo()),
                transport: Some(TransportParam {
                    connection_type: ConnectionType::Tcp.as_i32(),
                    direction: TrackDirection::Send.as_i32(),
                    channel_id: u32::from(self.pc_audio_speaker_channel),
                }),
                framing: Some(StreamFramingParam {
                    mode: DEFAULT_STREAM_FRAMING_MODE,
                }),
            },
            AudioTrack {
                track_id: self.audio_mic_track_id.clone(),
                codec_param: Some(AudioCodecParam::default_pcm_48k_stereo()),
                transport: Some(TransportParam {
                    connection_type: ConnectionType::Tcp.as_i32(),
                    direction: TrackDirection::Recv.as_i32(),
                    channel_id: u32::from(self.pc_audio_mic_channel),
                }),
                framing: Some(StreamFramingParam {
                    mode: DEFAULT_STREAM_FRAMING_MODE,
                }),
            },
        ]
    }

    pub(crate) fn base_control_track(&self) -> ControlTrack {
        ControlTrack {
            track_id: self.control_track_id.clone(),
            transport: Some(TransportParam {
                connection_type: ConnectionType::Tcp.as_i32(),
                direction: TrackDirection::Duplex.as_i32(),
                channel_id: u32::from(self.pc_control_channel),
            }),
        }
    }
}

fn spawn_detached_join_reaper(handle: std::thread::JoinHandle<()>) {
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        rt.spawn_blocking(move || {
            let _ = handle.join();
        });
    } else {
        let _ = std::thread::Builder::new()
            .name("pico-retire-reap".to_owned())
            .spawn(move || {
                let _ = handle.join();
            });
    }
}

pub(crate) fn generate_short_wire_id() -> String {
    const ALPHABET: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let mut bytes = [0u8; 8];
    rand::rng().fill_bytes(&mut bytes);
    bytes
        .iter()
        .map(|&b| ALPHABET[(b as usize) % ALPHABET.len()] as char)
        .collect()
}

#[derive(Debug)]
pub(crate) struct SessionVirtualDisplayTeardown {
    pub(crate) manager: Arc<VirtualDisplayManager>,
    pub(crate) extra_hook: Option<Arc<dyn VirtualDisplayCleanup>>,
}

impl VirtualDisplayCleanup for SessionVirtualDisplayTeardown {
    fn on_virtual_display_created(&self, desc: &VirtualDisplayDesc) {
        if let Some(hook) = &self.extra_hook {
            hook.on_virtual_display_created(desc);
        }
    }

    fn on_virtual_display_closed(&self, display_id: &str) {
        if let Some(hook) = &self.extra_hook {
            hook.on_virtual_display_closed(display_id);
        }
    }

    fn on_session_teardown(&self, display_ids: &[String]) {
        for display_id in display_ids {
            if let Err(err) = self.manager.close_display(display_id) {
                tracing::warn!(
                    %display_id,
                    %err,
                    "failed to destroy virtual display during authorized session teardown"
                );
            }
        }
        if let Some(hook) = &self.extra_hook {
            hook.on_session_teardown(display_ids);
        }
    }
}
