use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use bytes::BytesMut;
use pico_agent::capabilities::PhysicalDisplayInfo;
use pico_agent::connection_slot::ConnId;
use pico_agent::daemon_core::DaemonCore;
use pico_agent::desktop_input::{
    DesktopInputBackend, DesktopInputInjector, DesktopInputTier, DisplayTargetGeometry,
};
use pico_agent::host_input_capture::{
    CustomHostCaptureBackend, HostCaptureDeactivateReason, HostInputCapture, HostInputCaptureEvent,
    HostInputEventSink,
};
use pico_agent::protocol_session::{TransportInboundEvent, attach_tcp_stream, generate_prc1_token};
use pico_ipc::control::{
    ConnectionStateView, ControlCommand, DesktopPortalCapabilities, HostCapabilities,
    VideoCodecCapability, VideoEncoderBackendKind,
};
use pico_ipc::shm::TrackingShmWriter;
use pico_protocol::ch0::{
    SWITCH_NAME_PICO_CONNECT, build_allocate_switch_channel_request,
    build_connect_peer_service_request,
};
use pico_protocol::ch1::{
    AuthCh1Event, Ch1EventEnvelope, PreAuthCh1Event, decode_ch1_event, encode_ch1_mux_frame,
};
use pico_protocol::frame::{encode_mux_frame_bytes, try_decode_mux_frame};
use pico_protocol::messages::{
    ApplyConnectPermissionRequest, ConnectPeerServiceRequest, ConnectToExternalDeviceRequest,
    ConnectionType, DeviceInfo, InputDeviceEvent, ServiceInfo, ServiceType,
};
use tokio::io::AsyncReadExt as _;

// =============================================================================
// Shared DaemonCore Harness Helpers for End-to-End S09 Lifecycle Tests
// =============================================================================

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum DesktopOp {
    MotionAbs(String, i32, i32),
    MotionRel(i32, i32),
    Button(u32, bool),
    Scroll(i32, i32),
    Key(u16, bool),
    ReleaseAll,
}

pub(crate) struct RecordingDesktopBackend {
    pub(crate) ops: Arc<Mutex<Vec<DesktopOp>>>,
}

impl DesktopInputBackend for RecordingDesktopBackend {
    fn tier(&self) -> DesktopInputTier {
        DesktopInputTier::Custom
    }
    fn update_displays(&mut self, _displays: &[DisplayTargetGeometry]) {}
    fn motion_absolute(
        &mut self,
        display_id: &str,
        norm_x: f32,
        norm_y: f32,
    ) -> Result<(), String> {
        self.ops.lock().unwrap().push(DesktopOp::MotionAbs(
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
            .push(DesktopOp::MotionRel(dx.round() as i32, dy.round() as i32));
        Ok(())
    }
    fn pointer_button(&mut self, evdev_button: u32, pressed: bool) -> Result<(), String> {
        self.ops
            .lock()
            .unwrap()
            .push(DesktopOp::Button(evdev_button, pressed));
        Ok(())
    }
    fn pointer_scroll(&mut self, dx: f32, dy: f32) -> Result<(), String> {
        self.ops.lock().unwrap().push(DesktopOp::Scroll(
            (dx * 100.0).round() as i32,
            (dy * 100.0).round() as i32,
        ));
        Ok(())
    }
    fn key(&mut self, evdev_key: u16, pressed: bool) -> Result<(), String> {
        self.ops
            .lock()
            .unwrap()
            .push(DesktopOp::Key(evdev_key, pressed));
        Ok(())
    }
    fn release_all(&mut self) -> Result<(), String> {
        self.ops.lock().unwrap().push(DesktopOp::ReleaseAll);
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct MockCaptureState {
    pub(crate) edge_push_enabled: bool,
    pub(crate) pch_active: bool,
    pub(crate) kbd_forward: bool,
    pub(crate) exit_calls: usize,
    pub(crate) held_keys: Vec<u16>,
    pub(crate) sink: Option<Arc<dyn HostInputEventSink>>,
}

pub(crate) struct MockEvdevCaptureBackend {
    pub(crate) state: Arc<Mutex<MockCaptureState>>,
}

impl CustomHostCaptureBackend for MockEvdevCaptureBackend {
    fn backend_name(&self) -> String {
        "Linux evdev (/dev/input)".to_owned()
    }

    fn on_attach_sink(&mut self, sink: Arc<dyn HostInputEventSink>) {
        self.state.lock().unwrap().sink = Some(sink);
    }

    fn on_configure_edge_push(&mut self, enabled: bool) {
        self.state.lock().unwrap().edge_push_enabled = enabled;
    }

    fn on_enter_pch(&mut self, keyboard_forward: bool, _sink: &dyn HostInputEventSink) {
        let mut g = self.state.lock().unwrap();
        g.pch_active = true;
        g.kbd_forward = keyboard_forward;
    }

    fn on_set_keyboard_forward(&mut self, forward: bool, sink: &dyn HostInputEventSink) {
        let mut g = self.state.lock().unwrap();
        let was_on = g.kbd_forward;
        g.kbd_forward = forward;
        let released_keys: Vec<InputDeviceEvent> = if was_on && !forward {
            std::mem::take(&mut g.held_keys)
                .into_iter()
                .map(|k| InputDeviceEvent::keyboard_uinput(k, false))
                .collect()
        } else {
            Vec::new()
        };
        drop(g);
        if was_on && !forward {
            sink.emit(HostInputCaptureEvent::KeyboardForwardStopped { released_keys });
        }
    }

    fn on_exit_pch(
        &mut self,
        remote_initiated: bool,
        reason: HostCaptureDeactivateReason,
        sink: &dyn HostInputEventSink,
    ) {
        let mut g = self.state.lock().unwrap();
        let was_active = g.pch_active;
        g.pch_active = false;
        g.kbd_forward = false;
        g.exit_calls += 1;
        let released_keys: Vec<InputDeviceEvent> = std::mem::take(&mut g.held_keys)
            .into_iter()
            .map(|k| InputDeviceEvent::keyboard_uinput(k, false))
            .collect();
        drop(g);
        if was_active {
            sink.emit(HostInputCaptureEvent::Deactivated {
                reason,
                released_buttons: Vec::new(),
                released_keys,
                emit_keyboard_reset: true,
                emit_pch_inactive: !remote_initiated,
            });
        }
    }
}

pub(crate) struct LoopbackPeer {
    pub(crate) conn_id: ConnId,
    pub(crate) stream: tokio::net::TcpStream,
    pub(crate) buf: BytesMut,
}

impl LoopbackPeer {
    pub(crate) fn send_ch0(&self, core: &mut DaemonCore, pkt: &pico_protocol::ch0::Ch0Packet) {
        let payload = pkt.encode().unwrap();
        let raw = encode_mux_frame_bytes(0, payload.as_ref()).unwrap();
        let mut buf = BytesMut::from(raw.as_ref());
        let frame = try_decode_mux_frame(&mut buf).unwrap().unwrap();
        core.handle_transport_event(TransportInboundEvent::Frame {
            conn_id: self.conn_id,
            frame,
        });
    }

    pub(crate) fn send_auth(&self, core: &mut DaemonCore, ev: AuthCh1Event) {
        let raw = encode_ch1_mux_frame(1, &Ch1EventEnvelope::Auth(ev)).unwrap();
        let mut buf = BytesMut::from(raw.as_ref());
        let frame = try_decode_mux_frame(&mut buf).unwrap().unwrap();
        core.handle_transport_event(TransportInboundEvent::Frame {
            conn_id: self.conn_id,
            frame,
        });
    }

    pub(crate) fn send_pre_auth(&self, core: &mut DaemonCore, ev: PreAuthCh1Event) {
        let raw = encode_ch1_mux_frame(1, &Ch1EventEnvelope::PreAuth(ev)).unwrap();
        let mut buf = BytesMut::from(raw.as_ref());
        let frame = try_decode_mux_frame(&mut buf).unwrap().unwrap();
        core.handle_transport_event(TransportInboundEvent::Frame {
            conn_id: self.conn_id,
            frame,
        });
    }

    pub(crate) async fn drain_ch1(&mut self, wait: Duration) -> Vec<Ch1EventEnvelope> {
        let deadline = Instant::now() + wait;
        let mut out = Vec::new();
        loop {
            while let Ok(Some(frame)) = try_decode_mux_frame(&mut self.buf) {
                if frame.channel == 1
                    && let Ok(env) = decode_ch1_event(&frame.payload)
                {
                    out.push(env);
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let mut tmp = [0u8; 4096];
            match tokio::time::timeout(
                remaining.min(Duration::from_millis(20)),
                self.stream.read(&mut tmp),
            )
            .await
            {
                Ok(Ok(n)) if n > 0 => {
                    self.buf.extend_from_slice(&tmp[..n]);
                }
                _ => {
                    if !out.is_empty() {
                        break;
                    }
                }
            }
        }
        out
    }
}

pub(crate) async fn pump_cap_rx(
    core: &mut DaemonCore,
    rx: &mpsc::Receiver<HostInputCaptureEvent>,
    wait: Duration,
) {
    let deadline = Instant::now() + wait;
    while Instant::now() < deadline {
        let mut any = false;
        while let Ok(ev) = rx.try_recv() {
            core.handle_host_input_capture_event(ev);
            any = true;
        }
        if any {
            tokio::time::sleep(Duration::from_millis(15)).await;
            while let Ok(ev) = rx.try_recv() {
                core.handle_host_input_capture_event(ev);
            }
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

pub(crate) async fn make_authorized_core(
    tag: &str,
    auto_km: bool,
    km_only: bool,
) -> (
    DaemonCore,
    LoopbackPeer,
    Arc<Mutex<MockCaptureState>>,
    mpsc::Receiver<HostInputCaptureEvent>,
    Arc<Mutex<Vec<DesktopOp>>>,
) {
    let shm = Arc::new(
        TrackingShmWriter::create(&format!("pico-stageb-{tag}-{}", std::process::id())).unwrap(),
    );
    let (mut core, _state_rx) = DaemonCore::new(Arc::clone(&shm));
    core.set_host_capabilities(HostCapabilities {
        video_and_memory: pico_ipc::control::VideoAndMemoryCapabilities {
            available_encoder_backends: vec![VideoEncoderBackendKind::VulkanVideo],
            supported_codecs: vec![VideoCodecCapability::H264, VideoCodecCapability::Hevc],
            ..Default::default()
        },
        desktop_portal: DesktopPortalCapabilities {
            wayland_image_copy_capture: true,
            wayland_virtual_pointer: true,
            wayland_virtual_keyboard: true,
            evdev_input_capture: true,
            ..Default::default()
        },
        ..Default::default()
    });
    let mut phys = PhysicalDisplayInfo::headless_fallback();
    phys.display_id = "123456789".to_owned();
    phys.connector_name = "DP-1".to_owned();
    phys.native_width = 1920;
    phys.native_height = 1080;
    phys.stream_width = 1920;
    phys.stream_height = 1080;
    phys.refresh_hz = 60;
    phys.origin_x = 0;
    phys.origin_y = 0;
    core.set_physical_displays_override(Some(vec![phys]));

    let desktop_ops = Arc::new(Mutex::new(Vec::new()));
    core.set_desktop_input_injector(DesktopInputInjector::with_backend(Box::new(
        RecordingDesktopBackend {
            ops: Arc::clone(&desktop_ops),
        },
    )));

    let cap_state = Arc::new(Mutex::new(MockCaptureState::default()));
    let (cap_tx, cap_rx) = mpsc::channel();
    let capture = HostInputCapture::spawn_custom(
        Box::new(MockEvdevCaptureBackend {
            state: Arc::clone(&cap_state),
        }),
        Arc::new(cap_tx),
    )
    .unwrap();
    core.set_host_input_capture(Some(capture));

    core.execute_control_command(
        None,
        ControlCommand::UpdateConnectPolicy {
            confirm_wireless_connect: false,
            auto_connect: false,
            auto_km_reverse_control: auto_km,
        },
    )
    .unwrap();

    let ready_ev = cap_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("custom mock capture backend must emit BackendReady");
    core.handle_host_input_capture_event(ready_ev);
    while let Ok(ev) = cap_rx.try_recv() {
        core.handle_host_input_capture_event(ev);
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (peer_stream, (agent_stream, peer_addr)) =
        tokio::try_join!(tokio::net::TcpStream::connect(addr), listener.accept()).unwrap();
    let (inbound_tx, _inbound_rx) = tokio::sync::mpsc::channel(64);
    let conn_id = core.allocate_conn_id();
    core.attach_new_transport(attach_tcp_stream(
        conn_id,
        agent_stream,
        peer_addr,
        generate_prc1_token(),
        false,
        Duration::from_secs(60),
        inbound_tx,
    ));
    core.channel_table.register_switch_control(1, &[2]).unwrap();

    let peer = LoopbackPeer {
        conn_id,
        stream: peer_stream,
        buf: BytesMut::new(),
    };
    peer.send_ch0(
        &mut core,
        &build_connect_peer_service_request(
            1,
            &ConnectPeerServiceRequest {
                device_info: Some(DeviceInfo {
                    device_id: "hmd-test-1".to_owned(),
                    device_name: "PICO 4 Ultra".to_owned(),
                    device_os_type: "Android".to_owned(),
                    device_version: "6.3.1".to_owned(),
                }),
                service_info: Some(ServiceInfo {
                    service_id: "hmd-svc-1".to_owned(),
                    service_name: "PICO".to_owned(),
                    service_version: "2.5.6.7".to_owned(),
                    service_type: ServiceType::StreamingServiceMrExternal.as_i32(),
                }),
                connection_id: "conn_stageb".to_owned(),
                session_token: String::new(),
            },
        ),
    );
    peer.send_ch0(
        &mut core,
        &build_allocate_switch_channel_request(2, SWITCH_NAME_PICO_CONNECT, 1),
    );
    peer.send_pre_auth(
        &mut core,
        PreAuthCh1Event::ApplyConnectPermissionRequest(ApplyConnectPermissionRequest {
            device_info: Some(DeviceInfo {
                device_id: "hmd-test-1".to_owned(),
                device_name: "PICO 4 Ultra".to_owned(),
                device_os_type: "android".to_owned(),
                device_version: "5.12.0".to_owned(),
            }),
            connection_type: ConnectionType::Tcp.as_i32(),
            token: String::new(),
        }),
    );
    peer.send_pre_auth(
        &mut core,
        PreAuthCh1Event::ConnectRequest(Box::new(ConnectToExternalDeviceRequest {
            external_device_info: None,
            connection_type: ConnectionType::Tcp.as_i32(),
            local_address: "127.0.0.1".to_owned(),
            peer_address: "127.0.0.1".to_owned(),
            is_only_km_reverse_control: km_only,
            hmd_device_info: Some(DeviceInfo {
                device_id: "hmd-test-1".to_owned(),
                device_name: "PICO 4 Ultra".to_owned(),
                device_os_type: "android".to_owned(),
                device_version: "5.12.0".to_owned(),
            }),
            app_info: None,
        })),
    );
    assert!(
        matches!(
            core.build_current_state_view().connection_state,
            ConnectionStateView::Authorized(_)
        ),
        "make_authorized_core must reach Authorized state, got {:?}",
        core.build_current_state_view().connection_state
    );

    (core, peer, cap_state, cap_rx, desktop_ops)
}
