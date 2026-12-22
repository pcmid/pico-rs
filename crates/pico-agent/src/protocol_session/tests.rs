use super::*;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use tokio::net::TcpListener;

fn get_sockopt_i32(fd: libc::c_int, level: libc::c_int, optname: libc::c_int) -> i32 {
    let mut val: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: `fd` is a valid open socket; `val` and `len` are valid initialized out-params.
    let rc = unsafe {
        libc::getsockopt(
            fd,
            level,
            optname,
            (&raw mut val).cast::<libc::c_void>(),
            &raw mut len,
        )
    };
    assert_eq!(
        rc,
        0,
        "getsockopt failed: {}",
        std::io::Error::last_os_error()
    );
    val
}

#[tokio::test]
async fn configure_tcp_socket_enables_keepalive_and_user_timeout() {
    let listener = TcpListener::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let client_fut = TcpStream::connect(addr);
    let (server_res, client_res) = tokio::join!(listener.accept(), client_fut);
    let (_server, _) = server_res.unwrap();
    let client = client_res.unwrap();

    configure_tcp_socket(&client);
    let fd = client.as_raw_fd();
    assert_eq!(
        get_sockopt_i32(fd, libc::IPPROTO_IP, libc::IP_TOS),
        STREAMING_TCP_DSCP_AF41_TOS
    );
    assert_ne!(get_sockopt_i32(fd, libc::SOL_SOCKET, libc::SO_KEEPALIVE), 0);
    #[cfg(target_os = "linux")]
    {
        assert_eq!(
            get_sockopt_i32(fd, libc::IPPROTO_TCP, libc::TCP_KEEPIDLE),
            DEFAULT_TCP_KEEPIDLE_SECS
        );
        assert_eq!(
            get_sockopt_i32(fd, libc::IPPROTO_TCP, libc::TCP_KEEPINTVL),
            DEFAULT_TCP_KEEPINTVL_SECS
        );
        assert_eq!(
            get_sockopt_i32(fd, libc::IPPROTO_TCP, libc::TCP_KEEPCNT),
            DEFAULT_TCP_KEEPCNT
        );
        assert_eq!(
            get_sockopt_i32(fd, libc::IPPROTO_TCP, libc::TCP_USER_TIMEOUT),
            DEFAULT_TCP_USER_TIMEOUT_MS
        );
    }
}

#[test]
fn clock_sync_tracker_extreme_i64_min_max_timestamps_never_panic_or_pollute_window() {
    let mut tracker = ClockSyncTracker::new();
    let baseline_offset_us = 1_000_000u64; // +1.0s
    let expected_baseline_ns = 1_000_000_000i64;

    // 1) Establish a clean monotonic baseline (+1.0s offset, 2ms RTT).
    for seq in 1..=3 {
        let t1 = 10_000_000u64 + u64::from(seq) * 1_000_000;
        let t2 = t1 + baseline_offset_us + 1_000;
        let t3 = t2 + 200;
        let t4 = t1 + 2_200;
        tracker.record_outbound_with_seq_and_t1(seq, t1);
        let m = tracker
            .complete_inbound_at_t4(seq, t1, t2, t3, t4)
            .expect("baseline sample must complete");
        assert_eq!(m.aligned_offset_ns, expected_baseline_ns);
    }

    // 2) Corrupt sample whose NTP offset clamps to i64::MIN -> `i64::MIN.saturating_sub(cur_aligned)`
    //    would saturate to `i64::MIN` and panic on `.abs()` in debug builds (or wrap negative in release).
    let huge_t = u64::MAX / 2;
    tracker.record_outbound_with_seq_and_t1(4, huge_t);
    let min_spike = tracker
        .complete_inbound_at_t4(4, huge_t, 0, 0, huge_t)
        .expect("i64::MIN corrupt sample must complete without panic");
    assert_eq!(min_spike.ntp_offset_ns, i64::MIN);
    assert_eq!(
        min_spike.aligned_offset_ns, expected_baseline_ns,
        "single i64::MIN outlier must not re-anchor or pollute sliding window"
    );
    assert_eq!(tracker.aligned_offset_ns(), Some(expected_baseline_ns));

    // 3) Alternating corrupt sample clamping to i64::MAX followed by another i64::MIN exercises
    //    the `prev_off` step-jump consistency comparison with `i64::MIN` / `i64::MAX` difference.
    tracker.record_outbound_with_seq_and_t1(5, 0);
    let max_spike = tracker
        .complete_inbound_at_t4(5, 0, huge_t, huge_t, 0)
        .expect("i64::MAX corrupt sample must complete without panic");
    assert_eq!(max_spike.ntp_offset_ns, i64::MAX);
    assert_eq!(max_spike.aligned_offset_ns, expected_baseline_ns);

    tracker.record_outbound_with_seq_and_t1(6, huge_t);
    let min_spike_2 = tracker
        .complete_inbound_at_t4(6, huge_t, 0, 0, huge_t)
        .expect("second i64::MIN sample after i64::MAX prev_off must not panic");
    assert_eq!(min_spike_2.ntp_offset_ns, i64::MIN);
    assert_eq!(min_spike_2.aligned_offset_ns, expected_baseline_ns);

    // 4) Subsequent normal sample confirms the sliding window stayed completely unpolluted.
    let t1 = 20_000_000u64;
    let t2 = t1 + baseline_offset_us + 1_000;
    let t3 = t2 + 200;
    let t4 = t1 + 2_200;
    tracker.record_outbound_with_seq_and_t1(7, t1);
    let recovered = tracker
        .complete_inbound_at_t4(7, t1, t2, t3, t4)
        .expect("normal sample after corrupt spikes must complete");
    assert_eq!(recovered.aligned_offset_ns, expected_baseline_ns);
    assert_eq!(recovered.residual_offset_ns, 0);
    assert_eq!(tracker.aligned_offset_ns(), Some(expected_baseline_ns));

    // 5) Direct extreme-baseline test: starting from i64::MAX baseline and receiving i64::MIN.
    let mut extreme = ClockSyncTracker::new();
    extreme.record_outbound_with_seq_and_t1(1, 0);
    let first = extreme
        .complete_inbound_at_t4(1, 0, huge_t, huge_t, 0)
        .expect("first i64::MAX sample");
    assert_eq!(first.aligned_offset_ns, i64::MAX);
    extreme.record_outbound_with_seq_and_t1(2, huge_t);
    let second = extreme
        .complete_inbound_at_t4(2, huge_t, 0, 0, huge_t)
        .expect("i64::MIN against i64::MAX baseline must not panic");
    assert_eq!(second.aligned_offset_ns, i64::MAX);
}

#[tokio::test(flavor = "current_thread")]
async fn high_priority_control_clock_sync_preempts_queued_media_and_samples_pre_write_t1() {
    use pico_protocol::ch0::Ch0Packet;
    use pico_protocol::frame::encode_mux_frame_bytes;
    use prost::Message as _;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind local listener");
    let addr = listener.local_addr().unwrap();
    let (client_res, accept_res) = tokio::join!(TcpStream::connect(addr), listener.accept());
    let mut peer = client_res.unwrap();
    let (server_stream, peer_addr) = accept_res.unwrap();

    let conn_id = ConnId(42);
    let (inbound_tx, mut inbound_rx) = mpsc::channel::<TransportInboundEvent>(32);
    let transport = attach_tcp_stream(
        conn_id,
        server_stream,
        peer_addr,
        [0x33; 8],
        false,
        Duration::from_secs(60),
        inbound_tx,
    );
    let media_tx = transport.clone_media_sender().unwrap();

    // Queue a stereo pair + several media frames, AND a high-priority ClockSyncRequest.
    let left_frame = encode_mux_frame_bytes(5, &[0xAA; 128]).unwrap();
    let right_frame = encode_mux_frame_bytes(7, &[0xBB; 128]).unwrap();
    media_tx
        .try_send(MediaOutboundItem::StereoPair {
            media_epoch: 0,
            left_channel: 5,
            right_channel: 7,
            is_keyframe: true,
            left: left_frame,
            right: right_frame,
        })
        .unwrap();
    for _ in 0..4 {
        let audio_frame = encode_mux_frame_bytes(3, &[0x11; 64]).unwrap();
        media_tx
            .try_send(MediaOutboundItem::Single {
                media_epoch: 0,
                frame: audio_frame,
            })
            .unwrap();
    }

    let before_send_us = MonotonicNs::now_non_negative_us();
    assert!(transport.try_send_clock_sync_request(77));

    // Writer must emit ClockSyncSent with a pre-write t1 >= before_send_us
    let sent_ev = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(TransportInboundEvent::ClockSyncSent {
                conn_id: cid,
                seq,
                t1_mono_us,
                ..
            }) = inbound_rx.recv().await
            {
                return (cid, seq, t1_mono_us);
            }
        }
    })
    .await
    .expect("must receive ClockSyncSent notification");
    let after_write_us = MonotonicNs::now_non_negative_us();
    assert_eq!(sent_ev.0, conn_id);
    assert_eq!(sent_ev.1, 77);
    assert!(
        sent_ev.2 >= before_send_us && sent_ev.2 <= after_write_us,
        "pre-write t1={} must lie within [{before_send_us}, {after_write_us}]",
        sent_ev.2
    );

    // Read back frames from peer: verify StereoPair (ch=5 followed immediately by ch=7) AND Ch0 ClockSyncRequest(seq=77, client_send_us == sent_ev.2)
    let mut rx_buf = BytesMut::new();
    let mut tmp = [0u8; 2048];
    let mut decoded_channels = Vec::new();
    let mut saw_wire_t1 = None;
    while decoded_channels.len() < 7 {
        let n = tokio::time::timeout(Duration::from_secs(2), peer.read(&mut tmp))
            .await
            .unwrap()
            .unwrap();
        assert!(n > 0);
        rx_buf.extend_from_slice(&tmp[..n]);
        while let Some(mux) = try_decode_mux_frame(&mut rx_buf).unwrap() {
            decoded_channels.push(mux.channel);
            if mux.channel == 0
                && let Ok(Ch0Packet::Request { seq, payload, .. }) = Ch0Packet::decode(&mux.payload)
                && seq == 77
            {
                let req = ClockSyncRequest::decode(payload.as_ref()).unwrap();
                saw_wire_t1 = Some(req.client_send_us);
            }
        }
    }
    assert_eq!(saw_wire_t1, Some(sent_ev.2));
    let left_pos = decoded_channels
        .iter()
        .position(|&c| c == 5)
        .expect("must receive left VR eye frame");
    assert_eq!(
        decoded_channels.get(left_pos + 1).copied(),
        Some(7),
        "StereoPair must write left (ch=5) and right (ch=7) atomically back-to-back; got {decoded_channels:?}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn connect_headset_tcp_with_timeout_rejects_zero_and_enforces_deadline() {
    let err_zero =
        connect_headset_tcp_with_timeout(SocketAddr::from(([127, 0, 0, 1], 1)), Duration::ZERO)
            .await
            .unwrap_err();
    assert_eq!(err_zero.kind(), std::io::ErrorKind::TimedOut);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (dial_res, accept_res) = tokio::join!(
        connect_headset_tcp_with_timeout(addr, Duration::from_secs(1)),
        listener.accept()
    );
    let stream = dial_res.expect("dial with valid timeout must connect");
    assert!(stream.nodelay().unwrap());
    let _ = accept_res.expect("listener must accept dial");
}

#[test]
fn clock_sync_tracker_bursts_initial_samples_then_paces_at_10s_steady_interval() {
    let mut tracker = ClockSyncTracker::new();
    let t0 = Instant::now();
    assert!(tracker.should_send_outbound(t0));

    for seq in 1..=CLOCK_SYNC_INITIAL_BURST_SAMPLES as u32 {
        let sent = t0 + Duration::from_secs(u64::from(seq));
        assert!(
            tracker.should_send_outbound(sent),
            "initial burst sample {seq} should be permitted immediately"
        );
        tracker.record_outbound_with_seq_and_timestamps(seq, sent, 1_000_000 * u64::from(seq));
        let m = tracker
            .complete_inbound_at_t4(
                seq,
                1_000_000 * u64::from(seq),
                1_000_000 * u64::from(seq) + 5_000,
                1_000_000 * u64::from(seq) + 5_020,
                1_000_000 * u64::from(seq) + 400,
            )
            .expect("sample must complete");
        assert_eq!(m.seq, seq);
    }

    // 第 3 次样本完成后进入稳态 10s 周期：第 3 次发送在 t0+3s，9.9s 后仍应跳过，满 10s 放行
    let third_sent = t0 + Duration::from_secs(CLOCK_SYNC_INITIAL_BURST_SAMPLES);
    assert!(!tracker.should_send_outbound(third_sent + Duration::from_millis(9_999)));
    assert!(tracker.should_send_outbound(third_sent + CLOCK_SYNC_STEADY_INTERVAL));
}

#[tokio::test(flavor = "current_thread")]
async fn writer_task_drops_queued_stale_delta_frames_while_awaiting_idr_without_dropping_audio_or_exit_frames()
 {
    use pico_protocol::frame::encode_mux_frame_bytes;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (peer_res, accept_res) = tokio::join!(TcpStream::connect(addr), listener.accept());
    let mut peer = peer_res.unwrap();
    let (server_stream, peer_addr) = accept_res.unwrap();

    let (inbound_tx, _inbound_rx) = mpsc::channel::<TransportInboundEvent>(32);
    let transport = attach_tcp_stream(
        ConnId(99),
        server_stream,
        peer_addr,
        [0x44; 8],
        false,
        Duration::from_secs(60),
        inbound_tx,
    );
    let media_tx = transport.clone_media_sender().unwrap();
    let metrics = transport.clone_queue_metrics();

    // 在 writer_task 调度消费前（current_thread），预先标记桌面通道 5 与 VR 双目通道 6/7 进入 awaiting_idr，
    // 并一次性排入旧 P 帧、音频帧、新 IDR 帧与退出控制帧。
    transport.mark_video_channel_awaiting_idr(5);
    transport.mark_video_channel_awaiting_idr(6);
    transport.mark_video_channel_awaiting_idr(7);

    let desk_p = encode_mux_frame_bytes(5, b"desk-stale-p").unwrap();
    let audio_pkt = encode_mux_frame_bytes(3, b"audio-10ms").unwrap();
    let desk_idr = encode_mux_frame_bytes(5, b"desk-fresh-idr").unwrap();
    let desk_p_after = encode_mux_frame_bytes(5, b"desk-p-after-idr").unwrap();
    let vr_p_l = encode_mux_frame_bytes(6, b"vr-stale-p-l").unwrap();
    let vr_p_r = encode_mux_frame_bytes(7, b"vr-stale-p-r").unwrap();
    let vr_idr_l = encode_mux_frame_bytes(6, b"vr-fresh-idr-l").unwrap();
    let vr_idr_r = encode_mux_frame_bytes(7, b"vr-fresh-idr-r").unwrap();
    let exit_ctrl = encode_mux_frame_bytes(1, b"exit-ctrl").unwrap();

    for _ in 0..3 {
        media_tx
            .try_send(MediaOutboundItem::VideoSingle {
                media_epoch: 0,
                channel: 5,
                is_keyframe: false,
                frame: desk_p.clone(),
            })
            .unwrap();
    }
    media_tx
        .try_send(MediaOutboundItem::Single {
            media_epoch: 0,
            frame: audio_pkt,
        })
        .unwrap();
    media_tx
        .try_send(MediaOutboundItem::VideoSingle {
            media_epoch: 0,
            channel: 5,
            is_keyframe: true,
            frame: desk_idr,
        })
        .unwrap();
    media_tx
        .try_send(MediaOutboundItem::VideoSingle {
            media_epoch: 0,
            channel: 5,
            is_keyframe: false,
            frame: desk_p_after,
        })
        .unwrap();
    for _ in 0..2 {
        media_tx
            .try_send(MediaOutboundItem::StereoPair {
                media_epoch: 0,
                left_channel: 6,
                right_channel: 7,
                is_keyframe: false,
                left: vr_p_l.clone(),
                right: vr_p_r.clone(),
            })
            .unwrap();
    }
    media_tx
        .try_send(MediaOutboundItem::StereoPair {
            media_epoch: 0,
            left_channel: 6,
            right_channel: 7,
            is_keyframe: true,
            left: vr_idr_l,
            right: vr_idr_r,
        })
        .unwrap();
    media_tx
        .try_send(MediaOutboundItem::ExitControlFrames {
            media_epoch: 0,
            frames: vec![exit_ctrl],
        })
        .unwrap();

    let mut rx_buf = BytesMut::new();
    let mut tmp = [0u8; 2048];
    let mut received = Vec::<(u8, Vec<u8>)>::new();
    while received.len() < 6 {
        let n = tokio::time::timeout(Duration::from_secs(2), peer.read(&mut tmp))
            .await
            .unwrap()
            .unwrap();
        assert!(n > 0);
        rx_buf.extend_from_slice(&tmp[..n]);
        while let Some(mux) = try_decode_mux_frame(&mut rx_buf).unwrap() {
            received.push((mux.channel, mux.payload.to_vec()));
        }
    }
    assert_eq!(
        received,
        vec![
            (3, b"audio-10ms".to_vec()),
            (5, b"desk-fresh-idr".to_vec()),
            (5, b"desk-p-after-idr".to_vec()),
            (6, b"vr-fresh-idr-l".to_vec()),
            (7, b"vr-fresh-idr-r".to_vec()),
            (1, b"exit-ctrl".to_vec()),
        ]
    );
    assert_eq!(metrics.dropped_stale_delta_frames(), 5);
    assert!(!metrics.is_channel_awaiting_idr(5));
    assert!(!metrics.is_channel_awaiting_idr(6));
    assert!(!metrics.is_channel_awaiting_idr(7));
}

#[tokio::test(flavor = "current_thread")]
async fn writer_task_drops_stale_media_epoch_items_after_control_teardown() {
    use pico_protocol::frame::encode_mux_frame_bytes;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let client_fut = TcpStream::connect(addr);
    let accept_fut = listener.accept();
    let (client_res, accept_res) = tokio::join!(client_fut, accept_fut);
    let mut peer = client_res.unwrap();
    let (server_stream, peer_addr) = accept_res.unwrap();

    let (inbound_tx, _inbound_rx) = mpsc::channel::<TransportInboundEvent>(16);
    let transport = attach_tcp_stream(
        ConnId(99),
        server_stream,
        peer_addr,
        [0x55; 8],
        false,
        Duration::from_secs(60),
        inbound_tx,
    );
    let media_tx = transport.clone_media_sender().unwrap();
    let metrics = transport.clone_queue_metrics();
    let old_epoch = transport.current_media_epoch();

    // 在 current_thread 下 writer_task 尚未调度前，先向 media_rx 塞入旧世代的 VR 双目/桌面/音频/排空控制帧
    media_tx
        .try_send(MediaOutboundItem::StereoPair {
            media_epoch: old_epoch,
            left_channel: 5,
            right_channel: 7,
            is_keyframe: true,
            left: encode_mux_frame_bytes(5, b"stale-vr-l").unwrap(),
            right: encode_mux_frame_bytes(7, b"stale-vr-r").unwrap(),
        })
        .unwrap();
    media_tx
        .try_send(MediaOutboundItem::Single {
            media_epoch: old_epoch,
            frame: encode_mux_frame_bytes(3, b"stale-audio").unwrap(),
        })
        .unwrap();
    media_tx
        .try_send(MediaOutboundItem::VideoSingle {
            media_epoch: old_epoch,
            channel: 5,
            is_keyframe: true,
            frame: encode_mux_frame_bytes(5, b"stale-desk").unwrap(),
        })
        .unwrap();
    media_tx
        .try_send(MediaOutboundItem::ExitControlFrames {
            media_epoch: old_epoch,
            frames: vec![encode_mux_frame_bytes(1, b"stale-exit-t1").unwrap()],
        })
        .unwrap();

    // 模拟拆轨或断开回 Ch1Idle：先递增媒体世代，再由高优 control_tx 发送拆轨/断开帧，随后入队新世代媒体帧验证通道仍可用
    let new_epoch = transport.advance_media_epoch();
    assert_ne!(new_epoch, old_epoch);
    assert!(transport.try_send_control_raw(encode_mux_frame_bytes(1, b"ctrl-transition").unwrap()));
    assert!(transport.try_send_control_raw(encode_mux_frame_bytes(1, b"ctrl-disconnect").unwrap()));
    media_tx
        .try_send(MediaOutboundItem::Single {
            media_epoch: new_epoch,
            frame: encode_mux_frame_bytes(3, b"fresh-epoch-audio").unwrap(),
        })
        .unwrap();

    let mut rx_buf = BytesMut::new();
    let mut tmp = [0u8; 2048];
    let mut received = Vec::<(u8, Vec<u8>)>::new();
    while received.len() < 3 {
        let n = tokio::time::timeout(Duration::from_secs(2), peer.read(&mut tmp))
            .await
            .unwrap()
            .unwrap();
        assert!(n > 0);
        rx_buf.extend_from_slice(&tmp[..n]);
        while let Some(mux) = try_decode_mux_frame(&mut rx_buf).unwrap() {
            received.push((mux.channel, mux.payload.to_vec()));
        }
    }
    assert_eq!(
        received,
        vec![
            (1, b"ctrl-transition".to_vec()),
            (1, b"ctrl-disconnect".to_vec()),
            (3, b"fresh-epoch-audio".to_vec()),
        ]
    );
    assert_eq!(metrics.dropped_stale_epoch_items(), 4);
}
