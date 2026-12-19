use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::{UnixListener as StdUnixListener, UnixStream as StdUnixStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::harness::count_fds_matching;
use pico_agent::audio::{
    AUDIO_PCM_10MS_BYTES, AudioBridge, AudioError, AudioGateDecision, AudioIoBackend,
    DownlinkCaptureMode, PcmFrame10ms, build_pipewire_48khz_s16le_pod,
};
use pico_agent::capabilities::{
    encode_wl_message, encode_wl_string, probe_host_capabilities, probe_wayland_socket,
};
use pico_agent::clipboard::{
    ClipboardBackend, ClipboardError, ClipboardSyncController, LocalClipboardOutcome,
    RemoteClipboardOutcome,
};
use pico_agent::discovery::{
    DiscoveryEvent, MdnsDiscoveryConfig, UdpDiscoveryConfig, build_mdns_service_info,
    convert_mdns_resolved, spawn_udp_discovery,
};
use pico_agent::media_gate::MediaSessionGate;
use pico_ipc::control::AudioOutputMode;
use pico_protocol::clipboard::{
    ClipboardMimeKind, MAX_CLIPBOARD_PAYLOAD_BYTES, NormalizedClipboard, RawClipboardCandidate,
};
use pico_protocol::discovery::encode_udp_discovery;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

// =============================================================================
// 4. PipeWire 48kHz 双向 PCM 音频 MediaSessionGate 世代门禁边界测试
// =============================================================================

#[derive(Debug, Default)]
struct ProbeAudioBackend {
    virtual_mic_frames: Arc<Mutex<Vec<Vec<u8>>>>,
    stops: Arc<Mutex<u32>>,
}

impl AudioIoBackend for ProbeAudioBackend {
    fn is_available(&self) -> bool {
        true
    }
    fn stop_streams(&mut self) {
        *self.stops.lock().unwrap() += 1;
    }
    fn push_virtual_mic_pcm(&mut self, pcm_s16le: &[u8]) -> Result<(), AudioError> {
        self.virtual_mic_frames
            .lock()
            .unwrap()
            .push(pcm_s16le.to_vec());
        Ok(())
    }
}

#[test]
fn pipewire_48khz_audio_bridge_enforces_bidirectional_media_session_gate() {
    // 校验真实 PipeWire SPA 48kHz/2ch/S16LE 格式 Pod 可正确序列化
    let pod_bytes = build_pipewire_48khz_s16le_pod().unwrap();
    assert!(!pod_bytes.is_empty());

    let gate = Arc::new(MediaSessionGate::new());
    let virtual_mic_frames = Arc::new(Mutex::new(Vec::new()));
    let stops = Arc::new(Mutex::new(0u32));
    let mut bridge = AudioBridge::new(
        Box::new(ProbeAudioBackend {
            virtual_mic_frames: Arc::clone(&virtual_mic_frames),
            stops: Arc::clone(&stops),
        }),
        Arc::clone(&gate),
    );
    assert_eq!(bridge.format().sample_rate_hz, 48_000);
    assert_eq!(bridge.format().channels, 2);
    assert_eq!(bridge.format().bits_per_sample, 16);

    let pcm_10ms = vec![0x11u8; AUDIO_PCM_10MS_BYTES];

    assert_eq!(
        bridge.ingest_headset_mic_pcm(0, &pcm_10ms).unwrap(),
        AudioGateDecision::BlockedUnauthorized
    );
    assert_eq!(
        bridge.ingest_headset_mic_pcm(1, &pcm_10ms).unwrap(),
        AudioGateDecision::BlockedUnauthorized
    );
    assert!(bridge.process_pc_downlink_capture(1, &pcm_10ms).is_empty());
    assert!(virtual_mic_frames.lock().unwrap().is_empty());

    let grant_1 = gate.grant();
    let g1 = grant_1.generation();
    bridge.set_streaming_active(true, None);
    assert!(bridge.ingest_headset_mic_pcm(g1, &[1, 2, 3]).is_err());
    assert_eq!(
        bridge.ingest_headset_mic_pcm(g1, &pcm_10ms).unwrap(),
        AudioGateDecision::Allowed
    );
    assert_eq!(virtual_mic_frames.lock().unwrap().len(), 1);
    let captured = bridge.process_pc_downlink_capture(g1, &pcm_10ms);
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].len(), AUDIO_PCM_10MS_BYTES);

    bridge.update_policy(AudioOutputMode::Pc, false);
    assert_eq!(
        bridge.ingest_headset_mic_pcm(g1, &pcm_10ms).unwrap(),
        AudioGateDecision::BlockedByPolicy
    );
    assert!(bridge.process_pc_downlink_capture(g1, &pcm_10ms).is_empty());

    bridge.update_policy(AudioOutputMode::Both, true);
    drop(grant_1);
    let stops_before = *stops.lock().unwrap();
    assert_eq!(
        bridge.ingest_headset_mic_pcm(g1, &pcm_10ms).unwrap(),
        AudioGateDecision::BlockedUnauthorized
    );
    assert!(bridge.process_pc_downlink_capture(g1, &pcm_10ms).is_empty());
    assert!(*stops.lock().unwrap() > stops_before);
}

// =============================================================================
// 5. Wayland 剪贴板 4-MIME 归一化与防回环死循环边界测试
// =============================================================================

#[derive(Debug, Default)]
struct MockClipboardBackend {
    candidates: Arc<Mutex<Vec<RawClipboardCandidate>>>,
    written: Arc<Mutex<Vec<NormalizedClipboard>>>,
}

impl ClipboardBackend for MockClipboardBackend {
    fn is_available(&self) -> bool {
        true
    }
    fn read_candidates(&self) -> Result<Vec<RawClipboardCandidate>, ClipboardError> {
        Ok(self.candidates.lock().unwrap().clone())
    }
    fn write_normalized(&self, content: &NormalizedClipboard) -> Result<(), ClipboardError> {
        self.written.lock().unwrap().push(content.clone());
        let echoed_mime = match content.kind {
            ClipboardMimeKind::ImagePng => "image/png",
            ClipboardMimeKind::ImageJpeg => "image/jpeg",
            ClipboardMimeKind::TextHtml => "text/html",
            ClipboardMimeKind::ApplicationRtf => "text/rtf",
            ClipboardMimeKind::TextPlain => "text/plain;charset=utf-8",
        };
        *self.candidates.lock().unwrap() = vec![RawClipboardCandidate {
            raw_mime: echoed_mime.to_owned(),
            plain_text: content.plain_text.clone(),
            payload_bytes: content.data.clone(),
        }];
        Ok(())
    }
}

#[test]
fn wayland_clipboard_4_mime_anti_loopback_and_auth_gate_boundaries() {
    let gate = Arc::new(MediaSessionGate::new());
    let candidates = Arc::new(Mutex::new(Vec::new()));
    let written = Arc::new(Mutex::new(Vec::new()));
    let mut ctrl = ClipboardSyncController::new(
        Box::new(MockClipboardBackend {
            candidates: Arc::clone(&candidates),
            written: Arc::clone(&written),
        }),
        Arc::clone(&gate),
    );

    let grant = gate.grant();
    let g = grant.generation();

    let text_ev = NormalizedClipboard::normalize("text/plain", "hello", b"")
        .unwrap()
        .to_wire_event()
        .unwrap();
    assert_eq!(
        ctrl.on_remote_event(g, &text_ev).unwrap(),
        RemoteClipboardOutcome::Blocked
    );
    assert_eq!(
        ctrl.poll_local_change(g).unwrap(),
        LocalClipboardOutcome::Blocked
    );

    ctrl.set_enabled(true);

    // M7：本机外发路径严禁将非 PNG（如未转码 JPEG）伪装为 image/png 发送
    assert!(
        NormalizedClipboard::normalize("image/png", "", &[0xFF, 0xD8, 0xFF, 0xE0, 0, 16]).is_err()
    );
    assert!(
        NormalizedClipboard::normalize("image/jpeg", "", &[0xFF, 0xD8, 0xFF, 0xE0, 0, 16]).is_err()
    );

    // M7：头显入站（HMD -> PC）合法 JPEG（带 FF D8 FF SOI 魔数）必须正常验收写入并防重复，损坏魔数则拒收
    let bad_inbound_jpeg = pico_protocol::messages::ClipboardUpdateEvent {
        index: 0,
        mime_type: "image/jpeg".to_owned(),
        text: String::new(),
        data: vec![0x00, 0x11, 0x22, 0x33],
    };
    assert!(ctrl.on_remote_event(g, &bad_inbound_jpeg).is_err());

    let valid_inbound_jpeg = pico_protocol::messages::ClipboardUpdateEvent {
        index: 0,
        mime_type: "image/jpeg".to_owned(),
        text: String::new(),
        data: vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F'],
    };
    assert_eq!(
        ctrl.on_remote_event(g, &valid_inbound_jpeg).unwrap(),
        RemoteClipboardOutcome::Applied
    );
    assert_eq!(
        written.lock().unwrap().last().map(|w| w.kind),
        Some(ClipboardMimeKind::ImageJpeg)
    );
    assert_eq!(
        ctrl.on_remote_event(g, &valid_inbound_jpeg).unwrap(),
        RemoteClipboardOutcome::SuppressedDuplicate
    );
    // 写入宿主机 Wayland 的 image/jpeg 绝不会在本地轮询时被伪装成 image/png 回发给头显
    assert_eq!(
        ctrl.poll_local_change(g).unwrap(),
        LocalClipboardOutcome::Unchanged
    );

    let samples = [
        (
            "image/png",
            "",
            vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3],
        ),
        ("text/html", "hi", b"<b>hi</b>".to_vec()),
        ("application/rtf", "doc", b"{\\rtf1 doc}".to_vec()),
        ("text/plain", "plain-hello", Vec::new()),
    ];
    for (mime, text, data) in samples {
        let ev = NormalizedClipboard::normalize(mime, text, &data)
            .unwrap()
            .to_wire_event()
            .unwrap();
        assert_eq!(
            ctrl.on_remote_event(g, &ev).unwrap(),
            RemoteClipboardOutcome::Applied
        );
        assert_eq!(
            ctrl.poll_local_change(g).unwrap(),
            LocalClipboardOutcome::SuppressedLoopback
        );
        assert_eq!(
            ctrl.on_remote_event(g, &ev).unwrap(),
            RemoteClipboardOutcome::SuppressedDuplicate
        );
    }
    assert_eq!(ctrl.suppressed_loopback_count(), 4);

    *candidates.lock().unwrap() = vec![
        RawClipboardCandidate {
            raw_mime: "text/plain".to_owned(),
            plain_text: "fallback".to_owned(),
            payload_bytes: Vec::new(),
        },
        RawClipboardCandidate {
            raw_mime: "text/html".to_owned(),
            plain_text: "rich".to_owned(),
            payload_bytes: b"<i>rich</i>".to_vec(),
        },
    ];
    let emitted = match ctrl.poll_local_change(g).unwrap() {
        LocalClipboardOutcome::EmitToPeer(ev) => ev,
        other => panic!("期望 EmitToPeer, 实际: {other:?}"),
    };
    assert_eq!(emitted.index, 0);
    assert_eq!(emitted.mime_type, "text/html");
    assert_eq!(emitted.text, "rich");
    assert_eq!(emitted.data, b"<i>rich</i>");

    assert_eq!(
        ctrl.poll_local_change(g).unwrap(),
        LocalClipboardOutcome::Unchanged
    );
    assert_eq!(
        ctrl.on_remote_event(g, &emitted).unwrap(),
        RemoteClipboardOutcome::SuppressedDuplicate
    );

    let oversized_ev = pico_protocol::messages::ClipboardUpdateEvent {
        index: 0,
        mime_type: "image/png".to_owned(),
        text: String::new(),
        data: vec![0xAA; MAX_CLIPBOARD_PAYLOAD_BYTES],
    };
    assert!(ctrl.on_remote_event(g, &oversized_ev).is_err());

    drop(grant);
    assert_eq!(
        ctrl.on_remote_event(g, &text_ev).unwrap(),
        RemoteClipboardOutcome::Blocked
    );
    assert_eq!(
        ctrl.poll_local_change(g).unwrap(),
        LocalClipboardOutcome::Blocked
    );
}

// =============================================================================
// 6. UDP 61537 发现与 `mdns-sd` `_picoxrss2._tcp.local.` 服务注册/解析测试
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn udp_61537_and_mdns_sd_picoxrss2_discovery_roundtrip() {
    // 1) mdns-sd ServiceInfo 构造与 DNS-SD 解析校验（不依赖未实测 TXT 键）
    let mdns_cfg = MdnsDiscoveryConfig {
        local_service_id: "xre_6vD2Lu88".to_owned(),
        host_label: "pico-pc".to_owned(),
        advertise_ipv4: Ipv4Addr::new(192, 168, 50, 16),
        main_tcp_port: 52765,
    };
    let svc_info = build_mdns_service_info(&mdns_cfg).unwrap();
    assert_eq!(
        svc_info.get_fullname(),
        "xre_6vD2Lu88._picoxrss2._tcp.local."
    );
    assert_eq!(svc_info.get_port(), 52765);

    let resolved_ev = convert_mdns_resolved(
        "hmd_vKFJGVOr._picoxrss2._tcp.local.",
        33263,
        &[IpAddr::V4(Ipv4Addr::new(192, 168, 51, 16))],
        "xre_6vD2Lu88",
    )
    .expect("应识别头显 mDNS 服务实例");
    assert!(matches!(
        resolved_ev,
        DiscoveryEvent::HeadsetDiscovered {
            ref service_id,
            tcp_port: 33263,
            ..
        } if service_id == "hmd_vKFJGVOr"
    ));

    // 本机自身 service_id 必须被过滤忽略
    assert!(
        convert_mdns_resolved(
            "xre_6vD2Lu88._picoxrss2._tcp.local.",
            52765,
            &[IpAddr::V4(Ipv4Addr::new(192, 168, 50, 16))],
            "xre_6vD2Lu88",
        )
        .is_none()
    );

    // 2) 回环 UDP 61537 发现任务测试
    let (tx, mut rx) = mpsc::channel::<DiscoveryEvent>(16);
    let peer_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let peer_addr = peer_sock.local_addr().unwrap();

    let (udp_addr, udp_handle) = spawn_udp_discovery(
        UdpDiscoveryConfig {
            bind_addr: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)),
            broadcast_target: peer_addr,
            broadcast_interval: Duration::from_millis(50),
            local_service_id: "xre_6vD2Lu88".to_owned(),
            main_tcp_port: 52765,
        },
        tx,
    )
    .await
    .unwrap();

    let mut recv_buf = [0u8; 256];
    let (n, _) = tokio::time::timeout(Duration::from_secs(2), peer_sock.recv_from(&mut recv_buf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(n, 61);

    let hmd_udp = encode_udp_discovery("hmd_udp_peer", 44123).unwrap();
    peer_sock.send_to(&hmd_udp, udp_addr).await.unwrap();
    let ev = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        ev,
        DiscoveryEvent::HeadsetDiscovered {
            ref service_id,
            tcp_port: 44123,
            ..
        } if service_id == "hmd_udp_peer"
    ));

    udp_handle.abort();
}

// =============================================================================
// 7. 运行时动态能力探测（ash Vulkan + 标准 Wayland wp_drm_lease_device_v1 + Portal 解析）
// =============================================================================

#[test]
fn dynamic_capabilities_wayland_drm_lease_wire_probe_and_portal_parsers() {
    let tmp = tempfile::tempdir().unwrap();
    let wl_sock = tmp.path().join("mock-wayland-0");
    let listener = StdUnixListener::bind(&wl_sock).unwrap();

    let server_thread = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut req_buf = [0u8; 256];
        let n = stream.read(&mut req_buf).unwrap();
        assert!(n >= 24);

        let mut reply1 = Vec::new();
        for (name, iface, ver) in [
            (1u32, "wl_data_device_manager", 3u32),
            (7u32, "wp_drm_lease_device_v1", 1u32),
        ] {
            let mut body = Vec::new();
            body.extend_from_slice(&name.to_ne_bytes());
            encode_wl_string(&mut body, iface);
            body.extend_from_slice(&ver.to_ne_bytes());
            encode_wl_message(&mut reply1, 2, 0, &body);
        }
        encode_wl_message(&mut reply1, 3, 0, &0u32.to_ne_bytes());
        stream.write_all(&reply1).unwrap();

        let n2 = stream.read(&mut req_buf).unwrap();
        assert!(n2 >= 16);

        let memfd_raw = unsafe { libc::memfd_create(c"mock-drm-fd".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(memfd_raw >= 0);
        let mock_drm_fd = unsafe { OwnedFd::from_raw_fd(memfd_raw) };

        let mut drm_fd_msg = Vec::new();
        encode_wl_message(&mut drm_fd_msg, 4, 0, &[]);
        send_raw_with_one_fd(&stream, &drm_fd_msg, mock_drm_fd.as_raw_fd());

        let mut reply2 = Vec::new();
        encode_wl_message(&mut reply2, 4, 1, &0xff00_0000u32.to_ne_bytes());
        encode_wl_message(&mut reply2, 4, 1, &0xff00_0001u32.to_ne_bytes());
        encode_wl_message(&mut reply2, 4, 2, &[]);
        encode_wl_message(&mut reply2, 5, 0, &0u32.to_ne_bytes());
        stream.write_all(&reply2).unwrap();
    });

    assert_eq!(count_fds_matching("mock-drm-fd"), 0);
    let probed = probe_wayland_socket(&wl_sock);
    server_thread.join().unwrap();

    assert!(probed.connected);
    assert!(probed.has_clipboard_protocol);
    assert!(probed.drm_lease_available);
    assert_eq!(probed.leasable_connector_count, 2);
    assert_eq!(
        count_fds_matching("mock-drm-fd"),
        0,
        "Wayland drm_fd 探测绝不能泄漏文件描述符"
    );

    let _host_caps = probe_host_capabilities();
}

fn send_raw_with_one_fd(stream: &StdUnixStream, bytes: &[u8], fd: i32) {
    let mut iov = libc::iovec {
        iov_base: bytes.as_ptr().cast::<libc::c_void>().cast_mut(),
        iov_len: bytes.len(),
    };
    let cmsg_space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<i32>() as u32) as usize };
    let mut cmsg_buf = vec![0u64; cmsg_space.div_ceil(std::mem::size_of::<u64>())];
    let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
    hdr.msg_iov = &raw mut iov;
    hdr.msg_iovlen = 1;
    hdr.msg_control = cmsg_buf.as_mut_ptr().cast::<libc::c_void>();
    hdr.msg_controllen = cmsg_space;
    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&raw const hdr);
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<i32>() as u32) as usize;
        std::ptr::copy_nonoverlapping(
            (&raw const fd).cast::<u8>(),
            libc::CMSG_DATA(cmsg),
            std::mem::size_of::<i32>(),
        );
        let rc = libc::sendmsg(stream.as_raw_fd(), &raw const hdr, libc::MSG_NOSIGNAL);
        assert!(rc > 0);
    }
}

#[derive(Debug, Default)]
struct CaptureLifecycleProbeBackend {
    downlink_modes: Arc<Mutex<Vec<DownlinkCaptureMode>>>,
    virtual_mic_configs: Arc<Mutex<Vec<(bool, bool)>>>,
    virtual_mic_frames: Arc<Mutex<Vec<Vec<u8>>>>,
    virtual_mic_flushes: Arc<Mutex<u32>>,
    full_stops: Arc<Mutex<u32>>,
}

impl AudioIoBackend for CaptureLifecycleProbeBackend {
    fn is_available(&self) -> bool {
        true
    }

    fn stop_streams(&mut self) {
        *self.full_stops.lock().unwrap() += 1;
    }

    fn configure_downlink_capture(
        &mut self,
        mode: DownlinkCaptureMode,
        _pcm_tx: Option<mpsc::Sender<PcmFrame10ms>>,
    ) -> Result<(), AudioError> {
        self.downlink_modes.lock().unwrap().push(mode);
        Ok(())
    }

    fn configure_virtual_mic(&mut self, active: bool, muted: bool) -> Result<(), AudioError> {
        self.virtual_mic_configs
            .lock()
            .unwrap()
            .push((active, muted));
        Ok(())
    }

    fn push_virtual_mic_pcm(&mut self, pcm_s16le: &[u8]) -> Result<(), AudioError> {
        self.virtual_mic_frames
            .lock()
            .unwrap()
            .push(pcm_s16le.to_vec());
        Ok(())
    }

    fn flush_virtual_mic(&mut self) {
        *self.virtual_mic_flushes.lock().unwrap() += 1;
    }
}

#[test]
fn pipewire_capture_is_on_demand_and_inbound_headset_mic_routes_cleanly() {
    use pico_agent::audio::PipeWireAudioBackend;
    use pico_agent::channel_table::MediaChannelRole;
    use pico_agent::connection_slot::{AuthorizedSession, ConnectionSlot};
    use pico_agent::daemon_core::DaemonCore;
    use pico_agent::protocol_session::TransportInboundEvent;
    use pico_ipc::shm::TrackingShmWriter;
    use pico_protocol::frame::MuxFrame;

    // 1) PipeWireAudioBackend 初始化惰性无副作用，未起流时 stop_streams() 不启动任何后台线程
    let pw_gate = Arc::new(MediaSessionGate::new());
    let mut pw_backend = PipeWireAudioBackend::new(Arc::clone(&pw_gate));
    pw_backend.stop_streams();

    // 2) AudioBridge 未激活串流时不主动拉起下行采集或虚拟麦；关闭麦克风仅静音/冲刷虚拟麦，不影响下行音频切帧
    let downlink_modes = Arc::new(Mutex::new(Vec::new()));
    let virtual_mic_configs = Arc::new(Mutex::new(Vec::new()));
    let virtual_mic_flushes = Arc::new(Mutex::new(0u32));
    let full_stops = Arc::new(Mutex::new(0u32));

    let gate = Arc::new(MediaSessionGate::new());
    let mut bridge = AudioBridge::new(
        Box::new(CaptureLifecycleProbeBackend {
            downlink_modes: Arc::clone(&downlink_modes),
            virtual_mic_configs: Arc::clone(&virtual_mic_configs),
            virtual_mic_flushes: Arc::clone(&virtual_mic_flushes),
            full_stops: Arc::clone(&full_stops),
            ..CaptureLifecycleProbeBackend::default()
        }),
        Arc::clone(&gate),
    );
    assert!(downlink_modes.lock().unwrap().is_empty());
    assert!(virtual_mic_configs.lock().unwrap().is_empty());

    let grant = gate.grant();
    let g = grant.generation();
    let pcm = vec![0x55u8; AUDIO_PCM_10MS_BYTES];

    bridge.set_streaming_active(true, None);
    assert_eq!(
        downlink_modes.lock().unwrap().as_slice(),
        &[DownlinkCaptureMode::MonitorDefaultSink]
    );
    assert_eq!(
        virtual_mic_configs.lock().unwrap().as_slice(),
        &[(true, false)]
    );

    bridge.update_policy(AudioOutputMode::Both, false);
    assert_eq!(*virtual_mic_flushes.lock().unwrap(), 1);
    assert_eq!(*full_stops.lock().unwrap(), 0);
    assert_eq!(
        virtual_mic_configs.lock().unwrap().last().copied(),
        Some((true, true))
    );
    assert_eq!(bridge.process_pc_downlink_capture(g, &pcm).len(), 1);

    // 3) DaemonCore 入站 handle_media_frame：HeadsetMicInbound 路由至虚拟麦克风源，未绑定通道严格忽略
    let shm = Arc::new(TrackingShmWriter::create("pico-audio-role-test").unwrap());
    let (mut core, _rx) = DaemonCore::new(Arc::clone(&shm));
    let core_mic_frames = Arc::new(Mutex::new(Vec::new()));
    core.audio_bridge = AudioBridge::new(
        Box::new(CaptureLifecycleProbeBackend {
            virtual_mic_frames: Arc::clone(&core_mic_frames),
            ..CaptureLifecycleProbeBackend::default()
        }),
        Arc::clone(&core.media_gate),
    );

    let conn_id = core.allocate_conn_id();
    let core_grant = core.media_gate.grant();
    let session = AuthorizedSession::new(
        "PICO Test".to_owned(),
        "127.0.0.1".to_owned(),
        core_grant,
        Arc::clone(&shm),
    );
    core.replace_connection(ConnectionSlot::Authorized { conn_id, session });
    core.channel_table.register_switch_control(1, &[2]).unwrap();
    let mic_ch = core
        .channel_table
        .allocate_authorized_media_channel(MediaChannelRole::HeadsetMicInbound)
        .unwrap();

    // 入站 HeadsetMicInbound -> 送入虚拟麦克风
    core.handle_transport_event(TransportInboundEvent::Frame {
        conn_id,
        frame: MuxFrame {
            channel: mic_ch,
            payload: bytes::Bytes::from(pcm.clone()),
        },
    });
    assert_eq!(core_mic_frames.lock().unwrap().len(), 1);
    assert_eq!(core.audio_bridge.stats().headset_mic_allowed_frames, 1);

    // 未绑定通道帧 -> 严格拒收，不写入虚拟麦克风
    core.handle_transport_event(TransportInboundEvent::Frame {
        conn_id,
        frame: MuxFrame {
            channel: mic_ch + 1,
            payload: bytes::Bytes::from(pcm),
        },
    });
    assert_eq!(core_mic_frames.lock().unwrap().len(), 1);
    assert_eq!(core.audio_bridge.stats().headset_mic_allowed_frames, 1);
}
