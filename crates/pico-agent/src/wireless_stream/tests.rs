use super::*;
use crate::preprocess::VideoColorRange;
use crate::video_encoder::bitstream_verifier::LocalBitstreamVerifierSink;
use crate::video_encoder::{EncodedVideoPacket, VideoEncoderError};
use pico_ipc::control::VideoEncoderBackendKind;
use pico_protocol::frame::MAX_FRAME_PAYLOAD_LEN;

struct MockVideoEncoder {
    cfg: VideoEncoderConfig,
    force_idr_next: bool,
    idr_requests: usize,
}

impl MockVideoEncoder {
    fn new() -> Self {
        Self {
            cfg: VideoEncoderConfig::new(VideoCodecProfile::Hevc8Bit, 640, 384, 90, 20_000_000),
            force_idr_next: false,
            idr_requests: 0,
        }
    }
}

impl VideoEncoderBackend for MockVideoEncoder {
    fn backend_kind(&self) -> VideoEncoderBackendKind {
        VideoEncoderBackendKind::VulkanVideo
    }

    fn config(&self) -> VideoEncoderConfig {
        self.cfg
    }

    fn request_idr(&mut self) {
        self.force_idr_next = true;
        self.idr_requests += 1;
    }

    fn update_bitrate(&mut self, bitrate_bps: u64) -> Result<(), VideoEncoderError> {
        self.cfg.bitrate_bps = bitrate_bps;
        Ok(())
    }

    fn reconfigure(&mut self, width: u32, height: u32, fps: u32) -> Result<(), VideoEncoderError> {
        self.cfg.width = width;
        self.cfg.height = height;
        self.cfg.fps = fps;
        Ok(())
    }

    fn prepare_input_target(&mut self) -> crate::preprocess::VideoPlaneCopyTarget {
        crate::preprocess::VideoPlaneCopyTarget {
            multiplanar_image: vk::Image::null(),
            direct_y_view: None,
            direct_uv_view: None,
            target_queue_family: 0,
            signal_semaphore: None,
        }
    }

    fn encode_prepared_frame(
        &mut self,
        _pts_ns: i64,
    ) -> Result<EncodedVideoPacket, VideoEncoderError> {
        Err(VideoEncoderError::Unsupported("mock".to_owned()))
    }
}

fn dummy_vr_header(frame_index: u32) -> VideoFrameHeader {
    VideoFrameHeader::vr_from_hmd_pose(
        frame_index,
        [0.0, 0.0, 0.0, 1.0],
        [0.0, 1.5, 0.0],
        [0.0, 0.0],
        1_000_000,
        1,
        2,
        3_000,
    )
}

#[test]
fn vr_dropped_frame_branches_request_idr_on_advanced_encoders() {
    // 1) 右眼 submit_frame_async / submit_prepared_frame 失败并回收左眼后：左眼必须请求 IDR
    let mut left = MockVideoEncoder::new();
    assert!(!left.force_idr_next);
    mark_vr_dropped_after_left_finish(&mut left);
    assert!(left.force_idr_next);
    assert_eq!(left.idr_requests, 1);

    // 2) 双目 finish_submitted_frame 后左失败右成功：右眼已推进 DPB 必须请求 IDR（双眼均恢复）
    let mut left = MockVideoEncoder::new();
    let mut right = MockVideoEncoder::new();
    let res = unwrap_vr_encoded_pair_or_request_idr::<u32, &str, _>(
        Err("left encode error"),
        Ok(42),
        &mut left,
        &mut right,
    );
    assert!(res.is_none());
    assert!(left.force_idr_next);
    assert!(right.force_idr_next);

    // 3) 双目 finish_submitted_frame 后左成功右失败：左眼已推进 DPB 必须请求 IDR（双眼均恢复）
    let mut left = MockVideoEncoder::new();
    let mut right = MockVideoEncoder::new();
    let res = unwrap_vr_encoded_pair_or_request_idr::<u32, &str, _>(
        Ok(42),
        Err("right encode error"),
        &mut left,
        &mut right,
    );
    assert!(res.is_none());
    assert!(left.force_idr_next);
    assert!(right.force_idr_next);

    // 4) 双目均成功但封装跳过（左眼或右眼超限失败）：左右双目必须同时请求 IDR
    let oversized = vec![0xAAu8; MAX_FRAME_PAYLOAD_LEN + 1];
    let small = [0u8, 0, 0, 1, 0x40];
    let hdr = dummy_vr_header(7);

    let mut left = MockVideoEncoder::new();
    let mut right = MockVideoEncoder::new();
    let mux_left_fail = encode_vr_pair_mux_or_request_idr(
        5, &hdr, &oversized, 7, &hdr, &small, &mut left, &mut right,
    );
    assert!(mux_left_fail.is_none());
    assert!(left.force_idr_next);
    assert!(right.force_idr_next);

    let mut left = MockVideoEncoder::new();
    let mut right = MockVideoEncoder::new();
    let mux_right_fail = encode_vr_pair_mux_or_request_idr(
        5, &hdr, &small, 7, &hdr, &oversized, &mut left, &mut right,
    );
    assert!(mux_right_fail.is_none());
    assert!(left.force_idr_next);
    assert!(right.force_idr_next);

    // 5) 桌面单路封装跳过：桌面编码器必须请求 IDR
    let mut desktop = MockVideoEncoder::new();
    let desktop_hdr = VideoFrameHeader::desktop(1, 1_000, 10, 2);
    assert!(encode_desktop_mux_or_request_idr(5, &desktop_hdr, &oversized, &mut desktop).is_none());
    assert!(desktop.force_idr_next);

    // 6) 发送通道满拥塞时 send_media_item_interruptible 必须原子返回 DroppedCongested（触发 IDR）并上报背压指标给 ABR；
    //    当通道仅剩 1 个空位时，StereoPair 必须左右眼原子成对入队，绝不出现“左发右丢”
    let gate = Arc::new(MediaSessionGate::new());
    let grant = gate.grant();
    let stop = AtomicBool::new(false);
    let metrics = SendQueueMetrics::new();
    let (tx, mut rx) = mpsc::channel::<MediaOutboundItem>(1);
    let pair_outcome = send_media_item_interruptible(
        &tx,
        Some(&metrics),
        MediaOutboundItem::StereoPair {
            media_epoch: 0,
            left_channel: 5,
            right_channel: 7,
            is_keyframe: true,
            left: Bytes::from_static(b"left-eye-0"),
            right: Bytes::from_static(b"right-eye-0"),
        },
        &stop,
        &gate,
        grant.generation(),
    );
    assert_eq!(pair_outcome, MuxSendOutcome::Sent);

    let congested_outcome = send_media_item_interruptible(
        &tx,
        Some(&metrics),
        MediaOutboundItem::StereoPair {
            media_epoch: 0,
            left_channel: 5,
            right_channel: 7,
            is_keyframe: false,
            left: Bytes::from_static(b"left-eye-1"),
            right: Bytes::from_static(b"right-eye-1"),
        },
        &stop,
        &gate,
        grant.generation(),
    );
    assert_eq!(congested_outcome, MuxSendOutcome::DroppedCongested);
    let snap = metrics.take_snapshot(1, 1);
    assert_eq!(snap.total_dropped_frames, 1);
    assert!(snap.max_wait_ms >= 50);

    match rx.try_recv().expect("must pop atomic stereo pair 0") {
        MediaOutboundItem::StereoPair { left, right, .. } => {
            assert_eq!(left, Bytes::from_static(b"left-eye-0"));
            assert_eq!(right, Bytes::from_static(b"right-eye-0"));
        }
        other => panic!("expected StereoPair, got {other:?}"),
    }
    assert!(
        rx.try_recv().is_err(),
        "dropped pair 1 must leave zero half-sent eye frames"
    );
}

#[test]
fn duplicate_right_eye_sync_fd_fails_closed_when_dup_fails() {
    let none_res = duplicate_right_eye_sync_fd_with::<u32>(None, |_| Some(99));
    assert_eq!(none_res, Ok(None));

    let ok_res = duplicate_right_eye_sync_fd_with(Some(&7u32), |&v| Some(v + 1));
    assert_eq!(ok_res, Ok(Some(8)));

    let err_res = duplicate_right_eye_sync_fd_with(Some(&7u32), |_| None);
    assert_eq!(err_res, Err(()));
}

#[test]
fn vr_dropped_frame_real_gpu_encoder_recovers_reference_chain_with_idr() {
    let Ok(ctx) = VulkanGpuContext::new_default() else {
        eprintln!("[skip] no Vulkan GPU available");
        return;
    };
    if !ctx.supports_vulkan_video_h265() {
        eprintln!("[skip] Vulkan Video HEVC unsupported");
        return;
    }

    let width = 640u32;
    let height = 384u32;
    let mut cfg =
        VideoEncoderConfig::new(VideoCodecProfile::Hevc8Bit, width, height, 90, 10_000_000)
            .with_color_range(VideoColorRange::Limited);
    // 复现 VR 双目无限 GOP 配置
    cfg.gop_size = 0;

    let mut left_encoder =
        VulkanVideoBackend::new(Arc::clone(&ctx), cfg).expect("create left encoder");
    let mut right_encoder =
        VulkanVideoBackend::new(Arc::clone(&ctx), cfg).expect("create right encoder");
    let mut left_pre = FramePreprocessPass::new(
        Arc::clone(&ctx),
        width,
        height,
        PreprocessOutputFormat::Nv12,
    )
    .expect("create left preprocess");
    let mut right_pre = FramePreprocessPass::new(
        Arc::clone(&ctx),
        width,
        height,
        PreprocessOutputFormat::Nv12,
    )
    .expect("create right preprocess");

    let rgba = [120u8, 60, 200, 255].repeat((width * height) as usize);
    let uploaded = left_pre
        .upload_cpu_pixels(&rgba, width, height, width * 4, vk::Format::R8G8B8A8_UNORM)
        .expect("upload test texture");
    let input = PreprocessInputSource::Single {
        source: PreprocessTextureViewDesc {
            image: uploaded.image,
            cached_view: Some(uploaded.view),
            format: uploaded.format,
            array_layer: 0,
            src_rect: PreprocessSourceRect::FULL,
            current_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
        },
        swap_rb: false,
        flip_y: false,
    };

    let encode_pair = |pts_ns: i64,
                       le: &mut VulkanVideoBackend,
                       re: &mut VulkanVideoBackend,
                       lp: &mut FramePreprocessPass,
                       rp: &mut FramePreprocessPass| {
        let lt = le.prepare_input_target();
        let rt = re.prepare_input_target();
        let mut l_pend = lp
            .submit_frame_async(&input, None, None, Some(lt))
            .expect("left preprocess");
        let l_in = le.submit_prepared_frame(pts_ns).expect("left submit");
        let mut r_pend = rp
            .submit_frame_async(&input, None, None, Some(rt))
            .expect("right preprocess");
        let r_in = re.submit_prepared_frame(pts_ns).expect("right submit");
        let l_pkt = le.finish_submitted_frame(l_in).expect("left finish");
        l_pend.mark_gpu_completed();
        drop(l_pend);
        let r_pkt = re.finish_submitted_frame(r_in).expect("right finish");
        r_pend.mark_gpu_completed();
        drop(r_pend);
        (l_pkt, r_pkt)
    };

    // 帧 0：首帧双目 IDR（发送给头显）
    let (l0, r0) = encode_pair(
        0,
        &mut left_encoder,
        &mut right_encoder,
        &mut left_pre,
        &mut right_pre,
    );
    assert!(l0.is_keyframe && r0.is_keyframe);
    assert!(!left_encoder.is_force_idr_pending());
    assert!(!right_encoder.is_force_idr_pending());

    // 帧 1：无限 GOP 下的 P 帧，完成后因封装跳过被丢弃未发往头显
    let (l1, r1) = encode_pair(
        11_111_111,
        &mut left_encoder,
        &mut right_encoder,
        &mut left_pre,
        &mut right_pre,
    );
    assert!(!l1.is_keyframe && !r1.is_keyframe);
    let hdr = dummy_vr_header(1);
    let oversized = vec![0x55u8; MAX_FRAME_PAYLOAD_LEN + 1];
    assert!(
        encode_vr_pair_mux_or_request_idr(
            5,
            &hdr,
            &l1.annex_b_data,
            7,
            &hdr,
            &oversized,
            &mut left_encoder,
            &mut right_encoder,
        )
        .is_none()
    );
    assert!(
        left_encoder.is_force_idr_pending(),
        "left encoder must mark force_idr_next after dropped stereo pair"
    );
    assert!(
        right_encoder.is_force_idr_pending(),
        "right encoder must mark force_idr_next after dropped stereo pair"
    );

    // 帧 2：下一帧必须自动输出 IDR 重建参考链，丢弃帧 1 后 `[f0, f2]` 可独立解码无错
    let (l2, r2) = encode_pair(
        22_222_222,
        &mut left_encoder,
        &mut right_encoder,
        &mut left_pre,
        &mut right_pre,
    );
    assert!(l2.is_keyframe, "left eye frame after drop must be IDR");
    assert!(r2.is_keyframe, "right eye frame after drop must be IDR");

    if LocalBitstreamVerifierSink::ffmpeg_available() {
        for (eye_name, p0, p2) in [("left", l0, l2), ("right", r0, r2)] {
            let mut sink = LocalBitstreamVerifierSink::new();
            sink.push(p0);
            sink.push(p2);
            let decoded = sink
                .verify_with_ffmpeg()
                .unwrap_or_else(|e| panic!("{eye_name} stream failed to decode: {e}"));
            assert_eq!(decoded.frames.len(), 2);
            assert!(
                !decoded.ffmpeg_stderr.contains("[hevc @"),
                "{eye_name} ffmpeg reported HEVC error: {}",
                decoded.ffmpeg_stderr
            );
        }
    }
}

#[test]
fn vr_worker_draining_flushes_queued_tail_frames_before_exit_frames_and_honors_cancel_flag() {
    use pico_ipc::render::{ProjectionLayerDesc, ProjectionViewDesc, SwapchainSubImageRect};

    let Ok(ctx) = VulkanGpuContext::new_default() else {
        eprintln!("[skip] no Vulkan GPU available");
        return;
    };
    if !ctx.supports_vulkan_video_h264() {
        eprintln!("[skip] Vulkan Video H.264 unsupported");
        return;
    }

    let sc_imgs = Arc::new(
        ctx.allocate_swapchain(
            320,
            320,
            vk::Format::R8G8B8A8_UNORM.as_raw() as u32,
            1,
            1,
            0x10,
            3,
        )
        .expect("allocate test swapchain"),
    );
    let make_frame = |slot_idx: u32, ts_ns: i64| SubmittedOpenXrFrame {
        session_id: 1,
        display_time: MonotonicNs::from_raw_ns(ts_ns),
        layers: vec![ProjectionLayerDesc {
            views: vec![
                ProjectionViewDesc {
                    sub_image: SwapchainSubImageRect {
                        swapchain_id: 10,
                        x: 0,
                        y: 0,
                        width: 320,
                        height: 320,
                        array_index: 0,
                    },
                    orientation_xyzw: [0.0, 0.0, 0.0, 1.0],
                    position_xyz: [-0.032, 1.6, 0.0],
                    fov_radians: [-0.8, 0.8, 0.8, -0.8],
                },
                ProjectionViewDesc {
                    sub_image: SwapchainSubImageRect {
                        swapchain_id: 10,
                        x: 0,
                        y: 0,
                        width: 320,
                        height: 320,
                        array_index: 0,
                    },
                    orientation_xyzw: [0.0, 0.0, 0.0, 1.0],
                    position_xyz: [0.032, 1.6, 0.0],
                    fov_radians: [-0.8, 0.8, 0.8, -0.8],
                },
            ],
            render_head_pose: None,
        }],
        in_flight_slots: vec![(10, slot_idx)],
        vulkan_slots: vec![(10, slot_idx, Arc::clone(&sc_imgs))],
        sync_fd: None,
    };

    // 1) 队列中积压 3 帧尾帧时立即 finish_draining_nonblocking：
    //    3 对左右眼视频帧（共 6 个 MuxFrame）必须全部先于退出拆轨控制帧写入 outbound_tx
    let gate = Arc::new(MediaSessionGate::new());
    let grant = gate.grant();
    let (outbound_tx, mut outbound_rx) = mpsc::channel::<MediaOutboundItem>(64);
    let (_pose_tx, pose_rx) = watch::channel(VrRenderPoseSnapshot::default());
    let (complete_tx, mut complete_rx) = mpsc::channel(32);
    let (tele_tx, _tele_rx) = mpsc::channel(16);

    let params = VrStereoWorkerParams {
        session_gen: grant.generation(),
        media_epoch: 0,
        left_hmd_channel: 5,
        right_hmd_channel: 7,
        encode_config: VrStereoEncodeConfig {
            src_eye_width: 320,
            src_eye_height: 320,
            refresh_rate: 90,
            total_bitrate_mbps: 20,
            preferred_codec: VideoCodecProfile::H264,
            ..VrStereoEncodeConfig::default()
        },
        resolved_codec: VideoCodecProfile::H264,
    };

    let worker = VrStereoWirelessWorker::start(
        Arc::clone(&ctx),
        params,
        Arc::clone(&gate),
        outbound_tx,
        None,
        pose_rx.clone(),
        complete_tx.clone(),
        tele_tx.clone(),
    )
    .expect("start VR worker");

    for i in 0..3u32 {
        assert!(
            worker
                .try_submit_frame(make_frame(i, i64::from(i + 1) * 11_111_111))
                .is_ok()
        );
    }
    let exit_tr = Bytes::from_static(b"EXIT_TRANSITION_CH1");
    let exit_st = Bytes::from_static(b"EXIT_STANDBY_CH1");
    let (cancel_flag, handle) =
        worker.finish_draining_nonblocking(vec![exit_tr.clone(), exit_st.clone()]);
    assert!(
        !cancel_flag.load(Ordering::Acquire),
        "finish_draining_nonblocking must not trip stop_flag on Drop"
    );
    handle.expect("worker join handle").join().unwrap();

    let flatten_item = |item: MediaOutboundItem, out: &mut Vec<Bytes>| match item {
        MediaOutboundItem::Single { frame, .. } => out.push(frame),
        MediaOutboundItem::VideoSingle { frame, .. } => out.push(frame),
        MediaOutboundItem::StereoPair { left, right, .. } => {
            out.push(left);
            out.push(right);
        }
        MediaOutboundItem::ExitControlFrames { frames, .. } => out.extend(frames),
    };
    let mut drained = Vec::new();
    while let Ok(item) = outbound_rx.try_recv() {
        flatten_item(item, &mut drained);
    }
    assert_eq!(
        drained.len(),
        8,
        "3 stereo pairs (6 video frames) + 2 exit Ch1 frames must all flush in exact order"
    );
    assert_eq!(drained[6], exit_tr);
    assert_eq!(drained[7], exit_st);
    for (idx, video_pkt) in drained[..6].iter().enumerate() {
        let expected_ch = if idx % 2 == 0 { 5u8 } else { 7u8 };
        assert_eq!(
            video_pkt[0], expected_ch,
            "video frame #{idx} must arrive on channel {expected_ch} before exit Transition"
        );
    }

    // 2) 取消句柄置 true 时（模拟桌面流立即复用 Ch 0x05 启动），后台排空线程必须被截断且不补发旧退出帧，
    //    同时未编码残留尾帧的 in_flight_slots 也必须全部通过 complete_tx 归还
    let mut completed_part1 = Vec::new();
    while let Ok(done) = complete_rx.try_recv() {
        completed_part1.extend(done.in_flight_slots);
    }
    assert_eq!(
        completed_part1,
        vec![(10, 0), (10, 1), (10, 2)],
        "graceful draining must return all 3 encoded slots"
    );

    let (outbound_tx2, mut outbound_rx2) = mpsc::channel::<MediaOutboundItem>(64);
    let worker2 = VrStereoWirelessWorker::start(
        Arc::clone(&ctx),
        params,
        Arc::clone(&gate),
        outbound_tx2,
        None,
        pose_rx.clone(),
        complete_tx.clone(),
        tele_tx.clone(),
    )
    .expect("start VR worker 2");
    for i in 0..3u32 {
        let _ = worker2.try_submit_frame(make_frame(i, i64::from(i + 1) * 11_111_111));
    }
    let stale_exit = Bytes::from_static(b"STALE_EXIT_MUST_NOT_SEND");
    let (cancel_flag2, handle2) = worker2.finish_draining_nonblocking(vec![stale_exit.clone()]);
    cancel_flag2.store(true, Ordering::Release);
    handle2.expect("worker2 join handle").join().unwrap();

    let mut drained2 = Vec::new();
    while let Ok(item) = outbound_rx2.try_recv() {
        flatten_item(item, &mut drained2);
    }
    assert!(
        !drained2.contains(&stale_exit),
        "cancelled draining worker must never emit stale exit frames"
    );
    let mut completed_part2 = Vec::new();
    while let Ok(done) = complete_rx.try_recv() {
        completed_part2.extend(done.in_flight_slots);
    }
    assert_eq!(
        completed_part2,
        vec![(10, 0), (10, 1), (10, 2)],
        "cancelled draining worker must still return every queued frame's in_flight_slots"
    );

    // 3) 直接 stop() 以及会话授权世代撤销退出时，队列中未取出的残留帧也必须 100% 归还 in_flight_slots，
    //    且线程退出后迟到的 try_submit_frame 必须返回 Err(frame) 交调用方立即释放
    let (outbound_tx3, _outbound_rx3) = mpsc::channel::<MediaOutboundItem>(64);
    let worker3 = VrStereoWirelessWorker::start(
        Arc::clone(&ctx),
        params,
        Arc::clone(&gate),
        outbound_tx3,
        None,
        pose_rx.clone(),
        complete_tx.clone(),
        tele_tx.clone(),
    )
    .expect("start VR worker 3");
    for i in 0..3u32 {
        assert!(
            worker3
                .try_submit_frame(make_frame(i, i64::from(i + 1) * 11_111_111))
                .is_ok()
        );
    }
    worker3.stop();
    let mut completed_part3 = Vec::new();
    while let Ok(done) = complete_rx.try_recv() {
        completed_part3.extend(done.in_flight_slots);
    }
    assert_eq!(
        completed_part3,
        vec![(10, 0), (10, 1), (10, 2)],
        "worker.stop() must return all queued frames' in_flight_slots"
    );

    let (outbound_tx4, _outbound_rx4) = mpsc::channel::<MediaOutboundItem>(64);
    let worker4 = VrStereoWirelessWorker::start(
        Arc::clone(&ctx),
        params,
        Arc::clone(&gate),
        outbound_tx4,
        None,
        pose_rx,
        complete_tx,
        tele_tx,
    )
    .expect("start VR worker 4");
    let mut accounted_part4 = Vec::new();
    drop(grant);
    for i in 0..3u32 {
        if let Err(rejected) =
            worker4.try_submit_frame(make_frame(i, i64::from(i + 1) * 11_111_111))
        {
            accounted_part4.extend(rejected.in_flight_slots);
        }
    }
    let deadline = Instant::now() + Duration::from_secs(1);
    while accounted_part4.len() < 3 && Instant::now() < deadline {
        if let Ok(done) = complete_rx.try_recv() {
            accounted_part4.extend(done.in_flight_slots);
        } else {
            thread::sleep(Duration::from_millis(5));
        }
    }
    accounted_part4.sort_unstable();
    assert_eq!(
        accounted_part4,
        vec![(10, 0), (10, 1), (10, 2)],
        "grant revocation alone must drain all accepted frames without calling stop()"
    );
    // 工作线程因授权撤销自行退出后，即便调用方尚未调用 stop()，后续 try_submit_frame 也必须原样退回 Err(frame)
    let late_rejected = worker4
        .try_submit_frame(make_frame(9, 99_999_999))
        .expect_err("exited worker must reject late frame submission");
    assert_eq!(late_rejected.in_flight_slots, vec![(10, 9)]);
    worker4.stop();
}

#[test]
fn vr_frame_queue_drains_unpopped_frames_and_rejects_late_pushes_atomically() {
    let queue = VrFrameQueue::new();
    let make_stub_frame = |slot_idx: u32| SubmittedOpenXrFrame {
        session_id: 77,
        display_time: MonotonicNs::from_raw_ns(1_000_000),
        layers: Vec::new(),
        in_flight_slots: vec![(10, slot_idx), (11, slot_idx)],
        vulkan_slots: Vec::new(),
        sync_fd: None,
    };

    for slot_idx in 0..4u32 {
        assert!(queue.try_push(make_stub_frame(slot_idx)).is_ok());
    }
    // 容量上限 4，第 5 帧原样退回
    let overflow = queue.try_push(make_stub_frame(99)).unwrap_err();
    assert_eq!(overflow.in_flight_slots, vec![(10, 99), (11, 99)]);

    // 取出第 0 帧后模拟工作线程退出并 close_receiver_and_drain
    let first = queue.recv_timeout(Duration::from_millis(5)).unwrap();
    assert_eq!(first.in_flight_slots, vec![(10, 0), (11, 0)]);

    let (complete_tx, mut complete_rx) = mpsc::channel(8);
    for rem in queue.close_receiver_and_drain() {
        emit_completed_openxr_consume(&complete_tx, rem.session_id, rem.in_flight_slots);
    }

    // 关闭接收端后任何并发/迟到 try_push 必须原子返回 Err(frame)，绝不滞留队列
    let late = queue.try_push(make_stub_frame(88)).unwrap_err();
    assert_eq!(late.in_flight_slots, vec![(10, 88), (11, 88)]);

    let mut returned = Vec::new();
    while let Ok(done) = complete_rx.try_recv() {
        assert_eq!(done.session_id, 77);
        returned.push(done.in_flight_slots);
    }
    assert_eq!(
        returned,
        vec![
            vec![(10, 1), (11, 1)],
            vec![(10, 2), (11, 2)],
            vec![(10, 3), (11, 3)],
        ]
    );
}

#[test]
fn awaiting_idr_drops_delta_frames_until_keyframe_or_safety_window() {
    let t0 = Instant::now();
    let mut awaiting: Option<Instant> = None;

    // 正常状态不丢非关键帧
    assert!(!should_drop_non_keyframe_while_awaiting_idr(
        &mut awaiting,
        false,
        t0
    ));

    // 收到 IDR 请求进入 awaiting_idr：丢弃在途旧 Delta P 帧
    awaiting = Some(t0);
    assert!(should_drop_non_keyframe_while_awaiting_idr(
        &mut awaiting,
        false,
        t0 + Duration::from_millis(20)
    ));
    assert!(awaiting.is_some());

    // 关键帧到达：放行并立刻清除 awaiting_idr 标志
    assert!(!should_drop_non_keyframe_while_awaiting_idr(
        &mut awaiting,
        true,
        t0 + Duration::from_millis(35)
    ));
    assert!(awaiting.is_none());

    // 后续普通 P 帧恢复正常放行
    assert!(!should_drop_non_keyframe_while_awaiting_idr(
        &mut awaiting,
        false,
        t0 + Duration::from_millis(45)
    ));

    // 极端兜底：若驱动未标记关键帧超过 1s 保护窗口，自动放行防永久断流
    awaiting = Some(t0);
    assert!(!should_drop_non_keyframe_while_awaiting_idr(
        &mut awaiting,
        false,
        t0 + AWAITING_IDR_MAX_DROP_WINDOW
    ));
    assert!(awaiting.is_none());
}
