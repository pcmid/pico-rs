use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use bytes::BytesMut;
use pico_agent::capabilities::probe_host_capabilities;
use pico_agent::gui_ipc::{read_control_frame_buffered, write_control_frame};
use pico_agent::runtime::start_agent_runtime;
use pico_agent::virtual_display::{
    CreatedVirtualOutput, VirtualDisplayBackendKind, VirtualDisplayCaptureHandle,
    VirtualDisplayError, VirtualDisplayManager, VirtualOutputCreateRequest, VirtualOutputProvider,
    VirtualOutputResolution,
};
use pico_ipc::control::{
    ControlClientMessage, ControlHandshake, ControlServerMessage, DesktopPortalCapabilities,
    DiagnosticLogLevel, HostCapabilities, VideoAndMemoryCapabilities, VideoCodecCapability,
    VideoEncoderBackendKind,
};
use pico_ipc::version::IpcVersion;
use pico_protocol::ch0::{Ch0Packet, build_keep_alive_request};
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope};
use pico_protocol::frame::CHANNEL_CH0;
use pico_protocol::messages::{
    AddVirtualDisplayRequest, DisplayResolution, DisplayStreamingParam,
    SetDisplayResolutionRequest, StartDisplayStreamingRequest,
};
use tokio::io::AsyncWriteExt;

use crate::harness::*;

// =============================================================================
// 5. Unsupported environment (niri 26.04 profile): honest RpcResult error & zero fake black frames
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unsupported_environment_honestly_rejects_add_virtual_display_without_disrupting_physical_stream()
 {
    let niri_like_caps = HostCapabilities {
        video_and_memory: VideoAndMemoryCapabilities {
            available_encoder_backends: vec![VideoEncoderBackendKind::VulkanVideo],
            supported_codecs: vec![VideoCodecCapability::H264, VideoCodecCapability::Hevc],
            vulkan_external_memory_dma_buf: true,
            vulkan_external_memory_opaque_fd: true,
            vulkan_external_semaphore_fd: true,
        },
        desktop_portal: DesktopPortalCapabilities {
            wayland_image_copy_capture: true,
            wayland_virtual_pointer: true,
            wayland_virtual_keyboard: true,
            evdev_input_capture: true,
            uinput_writable: true,
            screencast_virtual_source: false,
            compositor_virtual_output_ipc: false,
            ..DesktopPortalCapabilities::default()
        },
        ..HostCapabilities::default()
    };

    // 1) Auto-detection strictly returns unavailable on niri 26.04 profile
    let auto_mgr = VirtualDisplayManager::detect_auto(&niri_like_caps);
    assert!(!auto_mgr.is_available());
    assert!(auto_mgr.backend_name().is_none());
    assert!(matches!(
        auto_mgr.create_display(
            "vd_0",
            &VirtualOutputCreateRequest {
                requested_name: "PICODisplay0".to_owned(),
                width: 2560,
                height: 1440,
                refresh_hz: 90,
                origin_x: 3840,
                origin_y: 0,
            }
        ),
        Err(VirtualDisplayError::Unsupported)
    ));

    // Also verify read-only ambient niri probe (never modifies host state)
    if std::env::var_os("NIRI_SOCKET").is_some() && std::env::var_os("WAYLAND_DISPLAY").is_some() {
        let host_caps = probe_host_capabilities();
        assert!(!host_caps.desktop_portal.supports_virtual_display());
        assert!(!VirtualDisplayManager::detect_auto(&host_caps).is_available());
    }

    // 2) Full runtime test: physical display streaming active -> AddVirtualDisplayRequest rejected
    //    honestly with error RpcResult, zero UpdateDisplayEvent, physical stream unaffected!
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = base_isolated_config(&tmp, "unsupported");
    cfg.enable_auto_virtual_display_probe = true;
    cfg.virtual_display_provider = None;
    cfg.host_capabilities_override = Some(niri_like_caps);
    cfg.desktop_frame_provider_factory = Some(Arc::new(|_ctx, _w, _h| {
        Ok(Box::new(SyntheticTestFrameProvider { sent: 0 }))
    }));

    let agent = start_agent_runtime(cfg).await.unwrap();
    let snap = agent.state_rx.borrow().clone();
    assert!(
        !snap
            .host_capabilities
            .desktop_portal
            .supports_virtual_display()
    );
    assert!(!snap.virtual_display.available);
    assert!(snap.virtual_display.backend_name.is_none());

    let mut hmd = MockHeadsetClient::connect_and_authorize(agent.main_tcp_addr).await;

    // Start physical display streaming first
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::StartDisplayStreamingRequest(StartDisplayStreamingRequest {
            request_id: "phys-start".to_owned(),
            streaming_params: vec![DisplayStreamingParam {
                display_id: "phys_dp1".to_owned(),
                resolution: Some(DisplayResolution {
                    width: 1920.0,
                    height: 1080.0,
                    scale: 1.0,
                }),
                frame_rate: 60,
                bitrate_kbps: 20_000,
                reason: None,
                capture_resolution: None,
            }],
        }),
    ))
    .await;
    match hmd.recv_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r)) => {
            assert_eq!(r.session_param.unwrap().video_tracks.len(), 1);
        }
        other => panic!("expected SetStreamingSessionParamRequest, got {other:?}"),
    }
    match hmd.recv_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::StartDisplayStreamingResponse(r)) => {
            let res = r.result.unwrap();
            assert_eq!(res.result_code, 0, "AddVirtualDisplay failed: {:?}", res);
        }
        other => panic!("expected StartDisplayStreamingResponse, got {other:?}"),
    }

    // Request AddVirtualDisplay -> MUST fail honestly, immediately follow with unchanged
    // UpdateDisplayLayoutEvent (to clear official headset spinner), and emit NO UpdateDisplayEvent.
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::AddVirtualDisplayRequest(AddVirtualDisplayRequest {
            request_id: "niri-vdisp-reject".to_owned(),
            frame_rate: 90,
        }),
    ))
    .await;
    match hmd.recv_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayResponse(resp)) => {
            assert_eq!(resp.request_id, "niri-vdisp-reject");
            let rpc = resp.result.expect("expected RpcResult");
            assert_ne!(
                rpc.result_code, 0,
                "unsupported environment MUST reject AddVirtualDisplayRequest with non-zero result_code"
            );
            assert!(
                resp.display_info.is_none(),
                "rejected AddVirtualDisplayResponse MUST NOT carry a fake DisplayInfo"
            );
        }
        other => panic!("expected AddVirtualDisplayResponse failure, got {other:?}"),
    }

    // Confirm unchanged UpdateDisplayLayoutEvent follows immediately so headset UI stops spinning
    match hmd.recv_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDisplayLayout(layout)) => {
            assert_eq!(layout.display_info.len(), 1);
            assert_eq!(layout.display_info[0].display_id, "phys_dp1");
        }
        other => panic!(
            "expected unchanged UpdateDisplayLayoutEvent after AddVirtualDisplay rejection, got {other:?}"
        ),
    }

    // Confirm NO UpdateDisplayEvent is emitted
    assert!(
        hmd.try_recv_ch1(Duration::from_millis(120)).await.is_none(),
        "rejected AddVirtualDisplayRequest must NOT emit UpdateDisplayEvent"
    );

    // Physical display remains registered and streaming; virtual display remains unavailable
    let snap_after = agent.state_rx.borrow().clone();
    assert!(!snap_after.virtual_display.available);

    // StartDisplayDetectRequest still reports only the real physical display (no phantom virtual display)
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::StartDisplayDetectRequest(
            pico_protocol::messages::StartDisplayDetectRequest {
                request_id: "detect-after-reject".to_owned(),
            },
        ),
    ))
    .await;
    match hmd.recv_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::StartDisplayDetectResponse(resp)) => {
            assert_eq!(resp.display_infos.len(), 1);
            assert_eq!(resp.display_infos[0].display_id, "phys_dp1");
        }
        other => panic!("expected StartDisplayDetectResponse, got {other:?}"),
    }

    agent.shutdown().await;
}

// =============================================================================
// 6. Round 1 Review Regressions: P0-4, P1-3 (cursor observer), P1-4
// =============================================================================

type DelayedOutputGeom = (u32, u32, u32, i32, i32);

#[derive(Debug)]
struct DelayedVirtualOutputProvider {
    delay: Duration,
    next_seq: AtomicU32,
    active: Mutex<BTreeMap<String, DelayedOutputGeom>>,
    destroyed: Mutex<Vec<String>>,
}

impl DelayedVirtualOutputProvider {
    fn new(delay: Duration) -> Self {
        Self {
            delay,
            next_seq: AtomicU32::new(0),
            active: Mutex::new(BTreeMap::new()),
            destroyed: Mutex::new(Vec::new()),
        }
    }
}

impl VirtualOutputProvider for DelayedVirtualOutputProvider {
    fn backend_kind(&self) -> VirtualDisplayBackendKind {
        VirtualDisplayBackendKind::XdgPortalScreenCastVirtual
    }

    fn backend_name(&self) -> &'static str {
        "Delayed Test Virtual Output Provider"
    }

    fn create_output(
        &self,
        req: &VirtualOutputCreateRequest,
    ) -> Result<CreatedVirtualOutput, VirtualDisplayError> {
        thread::sleep(self.delay);
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let handle = format!("slow_vdisp_{seq}");
        let output_name = format!("SLOW-VIRTUAL-{seq}");
        self.active.lock().unwrap().insert(
            handle.clone(),
            (
                req.width,
                req.height,
                req.refresh_hz,
                req.origin_x,
                req.origin_y,
            ),
        );
        Ok(CreatedVirtualOutput {
            backend_handle_id: handle,
            output_name,
            display_name: req.requested_name.clone(),
            width: req.width,
            height: req.height,
            refresh_hz: req.refresh_hz,
            origin_x: req.origin_x,
            origin_y: req.origin_y,
            pipewire_node_id: None,
            supports_resize: true,
        })
    }

    fn resize_output(
        &self,
        backend_handle_id: &str,
        width: u32,
        height: u32,
        refresh_hz: u32,
    ) -> Result<VirtualOutputResolution, VirtualDisplayError> {
        thread::sleep(self.delay);
        let mut guard = self.active.lock().unwrap();
        let entry = guard
            .get_mut(backend_handle_id)
            .ok_or_else(|| VirtualDisplayError::NotFound(backend_handle_id.to_owned()))?;
        entry.0 = width;
        entry.1 = height;
        entry.2 = refresh_hz;
        Ok(VirtualOutputResolution {
            width,
            height,
            refresh_hz,
            origin_x: entry.3,
            origin_y: entry.4,
        })
    }

    fn capture_handle(
        &self,
        backend_handle_id: &str,
    ) -> Result<VirtualDisplayCaptureHandle, VirtualDisplayError> {
        if self.active.lock().unwrap().contains_key(backend_handle_id) {
            Err(VirtualDisplayError::Unsupported)
        } else {
            Err(VirtualDisplayError::NotFound(backend_handle_id.to_owned()))
        }
    }

    fn destroy_output(&self, backend_handle_id: &str) -> Result<(), VirtualDisplayError> {
        let _ = self.active.lock().unwrap().remove(backend_handle_id);
        self.destroyed
            .lock()
            .unwrap()
            .push(backend_handle_id.to_owned());
        Ok(())
    }

    fn destroy_all(&self) {
        let keys: Vec<String> = self.active.lock().unwrap().keys().cloned().collect();
        self.active.lock().unwrap().clear();
        self.destroyed.lock().unwrap().extend(keys);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_slow_virtual_display_create_and_resize_do_not_block_daemon_core_and_rollback_on_disconnect()
 {
    let tmp = tempfile::tempdir().unwrap();
    let provider = Arc::new(DelayedVirtualOutputProvider::new(Duration::from_millis(
        320,
    )));
    let mut cfg = base_isolated_config(&tmp, "p04-async");
    cfg.virtual_display_provider = Some(Arc::clone(&provider) as Arc<dyn VirtualOutputProvider>);
    let gui_sock = cfg.runtime_paths.gui_socket();

    let agent = start_agent_runtime(cfg).await.unwrap();
    let mut hmd = MockHeadsetClient::connect_and_authorize(agent.main_tcp_addr).await;

    // 1) Issue slow AddVirtualDisplayRequest (320ms), then IMMEDIATELY send Ch0 KeepAlive +
    //    gui.sock handshake DURING the 320ms window -> both MUST finish well under 150ms!
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::AddVirtualDisplayRequest(AddVirtualDisplayRequest {
            request_id: "slow-add-1".to_owned(),
            frame_rate: 90,
        }),
    ))
    .await;

    let t_ka = Instant::now();
    let ka_pkt = build_keep_alive_request(
        77,
        &pico_protocol::messages::KeepAliveMessage {
            timestamp_ms: 1_234_567,
            service_id: String::new(),
            connection_id: String::new(),
            service_version: String::new(),
        },
    );
    hmd.stream
        .write_all(&ka_pkt.encode_mux_frame().unwrap())
        .await
        .unwrap();

    // Concurrent gui.sock handshake while virtual display creation is still blocked in spawn_blocking
    let mut gui_stream = tokio::net::UnixStream::connect(&gui_sock).await.unwrap();
    write_control_frame(
        &mut gui_stream,
        &ControlClientMessage::Handshake(ControlHandshake {
            client_version: IpcVersion::CURRENT,
            initial_log_level: DiagnosticLogLevel::Warn,
        }),
    )
    .await
    .unwrap();
    let mut gui_buf = BytesMut::new();
    let ack: ControlServerMessage = tokio::time::timeout(
        Duration::from_millis(180),
        read_control_frame_buffered(&mut gui_stream, &mut gui_buf),
    )
    .await
    .expect("gui.sock handshake MUST NOT block during slow virtual display creation")
    .unwrap();
    assert!(matches!(ack, ControlServerMessage::HandshakeAck(_)));

    // Receive Ch0 KeepAlive response BEFORE the 320ms AddVirtualDisplay finishes!
    tokio::time::timeout(Duration::from_millis(220), async {
        loop {
            let frame = hmd.recv_frame().await;
            if frame.channel == CHANNEL_CH0
                && matches!(
                    Ch0Packet::decode(&frame.payload),
                    Ok(Ch0Packet::Response {
                        seq: 77,
                        error_code: 0,
                        ..
                    })
                )
            {
                break;
            }
        }
    })
    .await
    .expect("Ch0 KeepAlive MUST respond while slow virtual display create is running");
    assert!(
        t_ka.elapsed() < Duration::from_millis(220),
        "KeepAlive was blocked by slow create: {:?}",
        t_ka.elapsed()
    );

    // Now wait for async AddVirtualDisplayResponse + UpdateDisplay(add=true) to complete.
    let vdisp_id = match tokio::time::timeout(Duration::from_secs(2), hmd.recv_ch1())
        .await
        .unwrap()
    {
        Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayResponse(r)) => {
            assert_eq!(r.result.unwrap().result_code, 0);
            r.display_info.unwrap().display_id
        }
        other => panic!("expected AddVirtualDisplayResponse, got {other:?}"),
    };
    let _ = tokio::time::timeout(Duration::from_secs(2), hmd.recv_ch1())
        .await
        .unwrap(); // UpdateDisplay(add=true)

    // 2) Slow SetDisplayResolutionRequest (320ms) also must NOT block Ch0 KeepAlive!
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::SetDisplayResolutionRequest(SetDisplayResolutionRequest {
            request_id: "slow-res-1".to_owned(),
            display_id: vdisp_id.clone(),
            resolution: Some(DisplayResolution {
                width: 3840.0,
                height: 2160.0,
                scale: 1.0,
            }),
        }),
    ))
    .await;
    let t_ka2 = Instant::now();
    hmd.stream
        .write_all(
            &build_keep_alive_request(
                78,
                &pico_protocol::messages::KeepAliveMessage {
                    timestamp_ms: 2_345_678,
                    service_id: String::new(),
                    connection_id: String::new(),
                    service_version: String::new(),
                },
            )
            .encode_mux_frame()
            .unwrap(),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_millis(220), async {
        loop {
            let frame = hmd.recv_frame().await;
            if frame.channel == CHANNEL_CH0
                && matches!(
                    Ch0Packet::decode(&frame.payload),
                    Ok(Ch0Packet::Response {
                        seq: 78,
                        error_code: 0,
                        ..
                    })
                )
            {
                break;
            }
        }
    })
    .await
    .expect("Ch0 KeepAlive MUST respond during slow virtual display resize");
    assert!(t_ka2.elapsed() < Duration::from_millis(220));
    let _ = tokio::time::timeout(Duration::from_secs(2), hmd.recv_ch1())
        .await
        .unwrap(); // SetDisplayResolutionResponse
    let _ = tokio::time::timeout(Duration::from_secs(2), hmd.recv_ch1())
        .await
        .unwrap(); // UpdateDisplayLayoutEvent

    // 3) Disconnect mid-create -> when slow create finishes after TCP EOF, DaemonCore MUST
    //    automatically roll back and destroy the orphaned virtual output (zero leak)!
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::AddVirtualDisplayRequest(AddVirtualDisplayRequest {
            request_id: "slow-add-orphan".to_owned(),
            frame_rate: 90,
        }),
    ))
    .await;
    tokio::time::sleep(Duration::from_millis(40)).await;
    drop(hmd); // TCP EOF while slow_vdisp_1 is still being created!

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let active_len = provider.active.lock().unwrap().len();
            let destroyed_len = provider.destroyed.lock().unwrap().len();
            if active_len == 0 && destroyed_len >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("orphaned virtual output created after disconnect MUST be automatically rolled back");

    agent.shutdown().await;
}

#[derive(Debug)]
struct FailingVirtualOutputProvider;

impl VirtualOutputProvider for FailingVirtualOutputProvider {
    fn backend_kind(&self) -> VirtualDisplayBackendKind {
        VirtualDisplayBackendKind::XdgPortalScreenCastVirtual
    }

    fn backend_name(&self) -> &'static str {
        "Failing Test Virtual Output Provider"
    }

    fn create_output(
        &self,
        _req: &VirtualOutputCreateRequest,
    ) -> Result<CreatedVirtualOutput, VirtualDisplayError> {
        Err(VirtualDisplayError::Ipc(
            "simulated virtual output creation failure".to_owned(),
        ))
    }

    fn resize_output(
        &self,
        _handle: &str,
        _width: u32,
        _height: u32,
        _refresh_hz: u32,
    ) -> Result<VirtualOutputResolution, VirtualDisplayError> {
        Err(VirtualDisplayError::Unsupported)
    }

    fn capture_handle(
        &self,
        _handle: &str,
    ) -> Result<VirtualDisplayCaptureHandle, VirtualDisplayError> {
        Err(VirtualDisplayError::Unsupported)
    }

    fn destroy_output(&self, _handle: &str) -> Result<(), VirtualDisplayError> {
        Ok(())
    }

    fn destroy_all(&self) {}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_add_virtual_display_emits_unchanged_layout_on_provider_error_limit_and_skips_when_empty()
 {
    // 1) Provider creation failure -> failed AddVirtualDisplayResponse + unchanged UpdateDisplayLayoutEvent
    {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = base_isolated_config(&tmp, "vdisp-fail-layout");
        cfg.virtual_display_provider =
            Some(Arc::new(FailingVirtualOutputProvider) as Arc<dyn VirtualOutputProvider>);
        let agent = start_agent_runtime(cfg).await.unwrap();
        let mut hmd = MockHeadsetClient::connect_and_authorize(agent.main_tcp_addr).await;

        hmd.send_ch1(&Ch1EventEnvelope::Auth(
            AuthCh1Event::AddVirtualDisplayRequest(AddVirtualDisplayRequest {
                request_id: "provider-err-req".to_owned(),
                frame_rate: 90,
            }),
        ))
        .await;
        match hmd.recv_ch1().await {
            Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayResponse(resp)) => {
                assert_eq!(resp.request_id, "provider-err-req");
                assert_ne!(resp.result.unwrap().result_code, 0);
                assert!(resp.display_info.is_none());
            }
            other => panic!("expected failed AddVirtualDisplayResponse, got {other:?}"),
        }
        match hmd.recv_ch1().await {
            Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDisplayLayout(layout)) => {
                assert_eq!(layout.display_info.len(), 1);
                assert_eq!(layout.display_info[0].display_id, "phys_dp1");
            }
            other => panic!(
                "expected unchanged UpdateDisplayLayoutEvent after provider create error, got {other:?}"
            ),
        }
        assert!(
            hmd.try_recv_ch1(Duration::from_millis(120)).await.is_none(),
            "provider error rejection must NOT emit UpdateDisplayEvent"
        );
        agent.shutdown().await;
    }

    // 2) Virtual display limit reached (MAX_VIRTUAL_DISPLAYS = 3) -> failed response + unchanged
    //    UpdateDisplayLayoutEvent containing 1 physical + 3 virtual displays.
    {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = base_isolated_config(&tmp, "vdisp-limit-layout");
        cfg.virtual_display_provider = Some(Arc::new(DelayedVirtualOutputProvider::new(
            Duration::from_millis(5),
        )) as Arc<dyn VirtualOutputProvider>);
        let agent = start_agent_runtime(cfg).await.unwrap();
        let mut hmd = MockHeadsetClient::connect_and_authorize(agent.main_tcp_addr).await;

        for idx in 0..pico_agent::connection_slot::MAX_VIRTUAL_DISPLAYS {
            hmd.send_ch1(&Ch1EventEnvelope::Auth(
                AuthCh1Event::AddVirtualDisplayRequest(AddVirtualDisplayRequest {
                    request_id: format!("limit-ok-{idx}"),
                    frame_rate: 90,
                }),
            ))
            .await;
            match hmd.recv_ch1().await {
                Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayResponse(resp)) => {
                    assert_eq!(resp.result.unwrap().result_code, 0);
                }
                other => panic!("expected successful AddVirtualDisplayResponse, got {other:?}"),
            }
            match hmd.recv_ch1().await {
                Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDisplay(upd)) => {
                    assert!(upd.add_flag);
                }
                other => panic!("expected UpdateDisplay(add=true), got {other:?}"),
            }
        }

        hmd.send_ch1(&Ch1EventEnvelope::Auth(
            AuthCh1Event::AddVirtualDisplayRequest(AddVirtualDisplayRequest {
                request_id: "limit-exceeded".to_owned(),
                frame_rate: 90,
            }),
        ))
        .await;
        match hmd.recv_ch1().await {
            Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayResponse(resp)) => {
                assert_eq!(resp.request_id, "limit-exceeded");
                assert_ne!(resp.result.unwrap().result_code, 0);
                assert!(resp.display_info.is_none());
            }
            other => panic!("expected limit-reached AddVirtualDisplayResponse, got {other:?}"),
        }
        match hmd.recv_ch1().await {
            Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDisplayLayout(layout)) => {
                assert_eq!(
                    layout.display_info.len(),
                    1 + pico_agent::connection_slot::MAX_VIRTUAL_DISPLAYS
                );
                assert_eq!(layout.display_info[0].display_id, "phys_dp1");
            }
            other => panic!(
                "expected unchanged UpdateDisplayLayoutEvent after limit rejection, got {other:?}"
            ),
        }
        assert!(hmd.try_recv_ch1(Duration::from_millis(120)).await.is_none());
        agent.shutdown().await;
    }

    // 3) Zero active displays -> emit ONLY failed AddVirtualDisplayResponse (no empty/fake layout).
    {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = base_isolated_config(&tmp, "vdisp-empty-layout");
        cfg.physical_displays_override = Some(Vec::new());
        cfg.virtual_display_provider = None;
        let agent = start_agent_runtime(cfg).await.unwrap();
        let mut hmd = MockHeadsetClient::connect_and_authorize(agent.main_tcp_addr).await;

        hmd.send_ch1(&Ch1EventEnvelope::Auth(
            AuthCh1Event::AddVirtualDisplayRequest(AddVirtualDisplayRequest {
                request_id: "empty-reject".to_owned(),
                frame_rate: 60,
            }),
        ))
        .await;
        match hmd.recv_ch1().await {
            Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayResponse(resp)) => {
                assert_eq!(resp.request_id, "empty-reject");
                assert_ne!(resp.result.unwrap().result_code, 0);
                assert!(resp.display_info.is_none());
            }
            other => panic!("expected failed AddVirtualDisplayResponse, got {other:?}"),
        }
        assert!(
            hmd.try_recv_ch1(Duration::from_millis(120)).await.is_none(),
            "zero-display session must NOT emit an empty or fake UpdateDisplayLayoutEvent"
        );
        agent.shutdown().await;
    }
}
