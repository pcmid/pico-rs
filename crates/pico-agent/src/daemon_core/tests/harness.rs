use std::sync::Arc;
use std::time::{Duration, Instant};

use pico_ipc::shm::TrackingShmWriter;
use pico_protocol::ch1::Ch1EventEnvelope;
use pico_protocol::messages::InputDeviceEvent;

use super::super::*;
use crate::capabilities::PhysicalDisplayInfo;
use crate::connection_slot::{AuthorizedSession, ConnectionSlot};
use crate::desktop_input::{DesktopInputInjector, DisplayTargetGeometry};
use crate::host_input_capture::{HostInputCapture, HostInputCaptureEvent};
use crate::protocol_session::{ActiveTransportHandle, MockOutboundReceiver};

pub(super) static DAEMON_CORE_GPU_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(super) fn make_test_physical_display(id: &str, main_display: bool) -> PhysicalDisplayInfo {
    PhysicalDisplayInfo {
        display_id: id.to_owned(),
        connector_name: format!("DP-{id}"),
        display_name: format!("Monitor {id}"),
        native_width: 1920,
        native_height: 1080,
        logical_width: 1920,
        logical_height: 1080,
        stream_width: 1920,
        stream_height: 1080,
        refresh_hz: 60,
        origin_x: 0,
        origin_y: 0,
        rotation_clockwise_degree: 0,
        main_display,
        modes: Vec::new(),
    }
}

#[derive(Default)]
pub(super) struct StatefulMockCaptureLog {
    pub(super) edge_push_armed: bool,
    pub(super) active: bool,
    pub(super) kbd_forward: bool,
    pub(super) edge_push_history: Vec<bool>,
    pub(super) enter_calls: Vec<bool>,
    pub(super) exit_calls: Vec<bool>,
}

struct StatefulMockCaptureBackend {
    log: Arc<std::sync::Mutex<StatefulMockCaptureLog>>,
    held_btn: Option<InputDeviceEvent>,
    held_key: Option<InputDeviceEvent>,
}

impl crate::host_input_capture::CustomHostCaptureBackend for StatefulMockCaptureBackend {
    fn backend_name(&self) -> String {
        "Stateful Mock Evdev Capture".to_owned()
    }

    fn on_configure_edge_push(&mut self, enabled: bool) {
        let mut g = self.log.lock().unwrap();
        g.edge_push_armed = enabled;
        g.edge_push_history.push(enabled);
    }

    fn on_enter_pch(
        &mut self,
        keyboard_forward: bool,
        _sink: &dyn crate::host_input_capture::HostInputEventSink,
    ) {
        let mut g = self.log.lock().unwrap();
        g.active = true;
        g.kbd_forward = keyboard_forward;
        g.enter_calls.push(keyboard_forward);
    }

    fn on_set_keyboard_forward(
        &mut self,
        forward: bool,
        sink: &dyn crate::host_input_capture::HostInputEventSink,
    ) {
        let mut g = self.log.lock().unwrap();
        let was_on = g.kbd_forward;
        g.kbd_forward = forward;
        drop(g);
        if was_on && !forward {
            let mut released_keys = Vec::new();
            if let Some(key) = self.held_key.clone() {
                released_keys.push(key);
            }
            sink.emit(HostInputCaptureEvent::KeyboardForwardStopped { released_keys });
        }
    }

    fn on_exit_pch(
        &mut self,
        remote_initiated: bool,
        reason: crate::host_input_capture::HostCaptureDeactivateReason,
        sink: &dyn crate::host_input_capture::HostInputEventSink,
    ) {
        let mut g = self.log.lock().unwrap();
        let was_active = g.active;
        g.active = false;
        g.kbd_forward = false;
        g.exit_calls.push(remote_initiated);
        drop(g);
        if was_active {
            let mut released_buttons = Vec::new();
            let mut released_keys = Vec::new();
            if let Some(btn) = self.held_btn.clone() {
                released_buttons.push(btn);
            }
            if let Some(key) = self.held_key.clone() {
                released_keys.push(key);
            }
            sink.emit(HostInputCaptureEvent::Deactivated {
                reason,
                released_buttons,
                released_keys,
                emit_keyboard_reset: true,
                emit_pch_inactive: !remote_initiated,
            });
        }
    }
}

#[derive(Debug, PartialEq)]
pub(super) enum RecordedTestDesktopOp {
    MotionAbs(String, i32, i32),
    MotionRel(i32, i32),
    Button(u32, bool),
    Scroll(i32, i32),
    ReleaseAll,
}

struct RecordingTestDesktopBackend {
    ops: Arc<std::sync::Mutex<Vec<RecordedTestDesktopOp>>>,
}

impl crate::desktop_input::DesktopInputBackend for RecordingTestDesktopBackend {
    fn tier(&self) -> crate::desktop_input::DesktopInputTier {
        crate::desktop_input::DesktopInputTier::Custom
    }
    fn update_displays(&mut self, _displays: &[DisplayTargetGeometry]) {}
    fn motion_absolute(
        &mut self,
        display_id: &str,
        norm_x: f32,
        norm_y: f32,
    ) -> Result<(), String> {
        self.ops
            .lock()
            .unwrap()
            .push(RecordedTestDesktopOp::MotionAbs(
                display_id.to_owned(),
                (norm_x * 1000.0).round() as i32,
                (norm_y * 1000.0).round() as i32,
            ));
        Ok(())
    }
    fn motion_relative(&mut self, dx: f32, dy: f32) -> Result<(), String> {
        self.ops
            .lock()
            .unwrap()
            .push(RecordedTestDesktopOp::MotionRel(
                dx.round() as i32,
                dy.round() as i32,
            ));
        Ok(())
    }
    fn pointer_button(&mut self, evdev_button: u32, pressed: bool) -> Result<(), String> {
        self.ops
            .lock()
            .unwrap()
            .push(RecordedTestDesktopOp::Button(evdev_button, pressed));
        Ok(())
    }
    fn pointer_scroll(&mut self, dx: f32, dy: f32) -> Result<(), String> {
        self.ops.lock().unwrap().push(RecordedTestDesktopOp::Scroll(
            (dx * 10.0).round() as i32,
            (dy * 10.0).round() as i32,
        ));
        Ok(())
    }
    fn key(&mut self, _evdev_key: u16, _pressed: bool) -> Result<(), String> {
        Ok(())
    }
    fn release_all(&mut self) -> Result<(), String> {
        self.ops
            .lock()
            .unwrap()
            .push(RecordedTestDesktopOp::ReleaseAll);
        Ok(())
    }
}

pub(super) fn drain_outbound_ch1_envelopes(rx: &mut MockOutboundReceiver) -> Vec<Ch1EventEnvelope> {
    let mut out = Vec::new();
    while let Ok(raw) = rx.try_recv() {
        let mut buf = bytes::BytesMut::from(raw.as_ref());
        if let Ok(Some(frame)) = pico_protocol::frame::try_decode_mux_frame(&mut buf)
            && frame.channel == 1
            && let Ok(env) = pico_protocol::ch1::decode_ch1_event(&frame.payload)
        {
            out.push(env);
        }
    }
    out
}

pub(super) async fn wait_outbound_ch1_envelopes_matching(
    rx: &mut MockOutboundReceiver,
    timeout: Duration,
    mut ready: impl FnMut(&[Ch1EventEnvelope]) -> bool,
) -> Vec<Ch1EventEnvelope> {
    let mut out = Vec::new();
    let deadline = Instant::now() + timeout;
    loop {
        out.extend(drain_outbound_ch1_envelopes(rx));
        if ready(&out) || Instant::now() >= deadline {
            return out;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

pub(super) async fn pump_capture_events(
    core: &mut DaemonCore,
    rx: &std::sync::mpsc::Receiver<HostInputCaptureEvent>,
    wait: Duration,
) {
    let deadline = Instant::now() + wait;
    while Instant::now() < deadline {
        let mut processed = false;
        while let Ok(ev) = rx.try_recv() {
            core.handle_host_input_capture_event(ev);
            processed = true;
        }
        if processed {
            tokio::time::sleep(Duration::from_millis(15)).await;
            while let Ok(ev) = rx.try_recv() {
                core.handle_host_input_capture_event(ev);
            }
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

pub(super) async fn wait_mock_capture_cond(
    cap_log: &Arc<std::sync::Mutex<StatefulMockCaptureLog>>,
    pred: impl Fn(&StatefulMockCaptureLog) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if pred(&cap_log.lock().unwrap()) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

pub(super) struct PchTestHarness {
    pub(super) core: DaemonCore,
    pub(super) out_rx: MockOutboundReceiver,
    pub(super) cap_log: Arc<std::sync::Mutex<StatefulMockCaptureLog>>,
    pub(super) sink_rx: std::sync::mpsc::Receiver<HostInputCaptureEvent>,
    pub(super) desktop_ops: Arc<std::sync::Mutex<Vec<RecordedTestDesktopOp>>>,
}

pub(super) fn setup_authorized_core_for_pch_test(
    tag: &str,
    auto_km_reverse_control: bool,
    held_btn: Option<InputDeviceEvent>,
    held_key: Option<InputDeviceEvent>,
) -> PchTestHarness {
    let shm_writer = Arc::new(
        TrackingShmWriter::create(&format!("pico-{tag}-{}", std::process::id()))
            .expect("create test tracking shm"),
    );
    let (mut core, _state_rx) = DaemonCore::new(Arc::clone(&shm_writer));
    core.config_store.connect_policy.auto_km_reverse_control = auto_km_reverse_control;
    core.host_capabilities
        .video_and_memory
        .available_encoder_backends
        .push(pico_ipc::control::VideoEncoderBackendKind::VulkanVideo);
    core.host_capabilities.video_and_memory.supported_codecs = vec![
        pico_ipc::control::VideoCodecCapability::H264,
        pico_ipc::control::VideoCodecCapability::Hevc,
    ];
    let desktop_ops = Arc::new(std::sync::Mutex::new(Vec::new()));
    core.set_desktop_input_injector(DesktopInputInjector::with_backend(Box::new(
        RecordingTestDesktopBackend {
            ops: Arc::clone(&desktop_ops),
        },
    )));

    let cap_log = Arc::new(std::sync::Mutex::new(StatefulMockCaptureLog::default()));
    let (sink_tx, sink_rx) = std::sync::mpsc::channel::<HostInputCaptureEvent>();
    let capture = HostInputCapture::spawn_custom(
        Box::new(StatefulMockCaptureBackend {
            log: Arc::clone(&cap_log),
            held_btn,
            held_key,
        }),
        Arc::new(sink_tx),
    )
    .expect("spawn stateful mock capture");
    core.set_host_input_capture(Some(capture));

    let conn_id = core.allocate_conn_id();
    let (transport, out_rx) = ActiveTransportHandle::mock_for_test(conn_id);
    core.active_transport = Some(transport);
    core.channel_table
        .register_switch_control(1, &[2])
        .expect("register ch1 control");
    let grant = core.media_gate.grant();
    let mut session = AuthorizedSession::new(
        "HMD-PCH-Unit".to_owned(),
        "127.0.0.1".to_owned(),
        grant,
        Arc::clone(&shm_writer),
    );
    session.physical_displays = vec![make_test_physical_display("123456789", true)];
    core.replace_connection(ConnectionSlot::Authorized { conn_id, session });
    PchTestHarness {
        core,
        out_rx,
        cap_log,
        sink_rx,
        desktop_ops,
    }
}

#[derive(Debug)]
pub(super) struct SharedTestAudioBackend {
    pub(super) captured_tx: Arc<std::sync::Mutex<Option<mpsc::Sender<crate::audio::PcmFrame10ms>>>>,
}

impl crate::audio::AudioIoBackend for SharedTestAudioBackend {
    fn is_available(&self) -> bool {
        true
    }

    fn stop_streams(&mut self) {
        *self.captured_tx.lock().unwrap() = None;
    }

    fn configure_downlink_capture(
        &mut self,
        _mode: crate::audio::DownlinkCaptureMode,
        pcm_tx: Option<mpsc::Sender<crate::audio::PcmFrame10ms>>,
    ) -> Result<(), crate::audio::AudioError> {
        *self.captured_tx.lock().unwrap() = pcm_tx;
        Ok(())
    }
}
