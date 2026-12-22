use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::bitstream_and_openxr_helpers::*;
use crate::bitstream_verifier::LocalBitstreamVerifierSink;
use crate::harness::*;
use ash::vk;
use pico_agent::gpu_vulkan::VulkanGpuContext;
use pico_agent::preprocess::{
    FramePreprocessPass, PreprocessInputSource, PreprocessOutputFormat, PreprocessSourceRect,
    PreprocessTextureViewDesc, PreprocessWarpConfig, forward_et_aadt_mesh_1d,
};
use pico_agent::runtime::start_agent_runtime;
use pico_agent::video_encoder::{
    VideoCodecProfile, VideoEncoderBackend, VideoEncoderConfig, VulkanVideoBackend,
};
use pico_agent::wireless_stream::{VrEncodeScalingMode, VrStereoEncodeConfig};
use pico_ipc::runtime_dir::ENV_RUNTIME_DIR;
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope};
use pico_protocol::media::{VideoFrameHeader, split_video_frame_payload};
use pico_protocol::messages::{
    ConnectionType, ControlTrack, DEFAULT_SESSION_NAME, LaunchSteamVrRequest, SessionActionType,
    SessionParam, SetStreamingSessionParamResponse, StartSteamVrStreamingRequest, TrackDirection,
    TransportParam, VR_EYE_TRACK_LEFT, VR_EYE_TRACK_RIGHT, VideoTrack,
};
use pico_protocol::tracking::{
    BinocularGazeData, DevicePoseEvent, EYE_COMBINED_TRACKED, EYE_STATUS_FULL_TRACKED,
    EyeGazeData2D, EyeTrackingDataEvent, SessionControlEvent, SyncManagerStatsEvent,
    TrackedDevicePose, TrackedDeviceType, WireQuatf, WireVec3f, encode_session_control_mux_frame,
};

// =============================================================================
// 测试 9 [item:130 回归]：GPU ET-AADT 网格预压缩 + 实解反展开 1:1 长宽比还原 +
// 真实 /usr/bin/hello_xr -g Vulkan2 双目 H.264 编码解码与 60B ATW 位姿/时间戳同帧配对验证
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn m2b_et_aadt_gpu_aspect_roundtrip_and_hello_xr_vulkan2_stereo_60b_header_e2e() {
    let _gpu_guard = M2B_GPU_LOCK.lock().await;

    // 1) 校验全分辨率档位 ET-AADT 协商尺寸契约
    assert_eq!(
        VrStereoEncodeConfig::default().scaling_mode,
        VrEncodeScalingMode::EtAadt
    );
    // 严格核验全 8 档官方 (src -> effective -> coded = align_up_64(effective)) 分辨率契约
    let official_tiers = [
        (1728, 864, 896),
        (1920, 960, 960),
        (2208, 1104, 1152),
        (2592, 1296, 1344),
        (3120, 1300, 1344),
        (3480, 1450, 1472),
        (4320, 1800, 1856),
        (5184, 2160, 2176),
    ];
    for (src, eff, coded) in official_tiers {
        assert_eq!(
            VrEncodeScalingMode::EtAadt.compute_effective_extent(src, src),
            (eff, eff),
            "official effective extent mismatch for src={src}"
        );
        assert_eq!(
            VrEncodeScalingMode::EtAadt.compute_coded_extent(src, src),
            (coded, coded),
            "official 64-aligned coded extent mismatch for src={src}"
        );
    }

    let probe_ctx = match VulkanGpuContext::new_default() {
        Ok(ctx) => ctx,
        Err(err) => {
            eprintln!("[skip] 无可用 Vulkan GPU: {err}");
            return;
        }
    };
    if !probe_ctx.supports_vulkan_video_h264() || !LocalBitstreamVerifierSink::ffmpeg_available() {
        eprintln!("[skip] 当前环境缺少 Vulkan Video H.264 编码或 ffmpeg");
        return;
    }

    // 2) GPU Compute ET-AADT 正向预压缩 + Vulkan Video 硬编 + ffmpeg 实解 + 头显网格反展开 1:1 比例回归：
    //    输入 1280x1280 纯黑背景上的居中 1:1 纯白正方框 [0.38, 0.62] x [0.38, 0.62]，
    //    以偏心非对称注视点 (0.60, 0.40) 预压缩编码至 640x640，验证：
    //    (a) 640x640 编码帧围绕 (0.60, 0.40) 发生了注视中心放大（0.24 -> ~0.43）与非对称移位；
    //    (b) 按同帧注视点 (0.60, 0.40) 执行头显 31x31 网格正向展开后，白框四边精确回到 [0.38, 0.62]，长宽比保持 1:1。
    {
        let src_dim = 1280u32;
        let coded_dim = 640u32;
        let mut rgba = vec![0u8; (src_dim * src_dim * 4) as usize];
        let lo_px = (src_dim as f32 * 0.38).round() as u32;
        let hi_px = (src_dim as f32 * 0.62).round() as u32;
        for y in 0..src_dim {
            for x in 0..src_dim {
                let off = ((y * src_dim + x) * 4) as usize;
                let inside = x >= lo_px && x < hi_px && y >= lo_px && y < hi_px;
                let val = if inside { 255u8 } else { 0u8 };
                rgba[off] = val;
                rgba[off + 1] = val;
                rgba[off + 2] = val;
                rgba[off + 3] = 255;
            }
        }

        let mut pass = FramePreprocessPass::new(
            Arc::clone(&probe_ctx),
            coded_dim,
            coded_dim,
            PreprocessOutputFormat::Nv12,
        )
        .expect("初始化 ET-AADT 测试 FramePreprocessPass 失败");
        let uploaded = pass
            .upload_cpu_pixels(
                &rgba,
                src_dim,
                src_dim,
                src_dim * 4,
                vk::Format::R8G8B8A8_UNORM,
            )
            .expect("上传校准图失败");
        let mut enc_cfg = VideoEncoderConfig::new(
            VideoCodecProfile::H264,
            coded_dim,
            coded_dim,
            90,
            40_000_000,
        );
        enc_cfg.gop_size = 0;
        let mut enc = VulkanVideoBackend::new(Arc::clone(&probe_ctx), enc_cfg)
            .expect("初始化 H.264 编码器失败");

        // 覆盖中心附近偏心点 [0.60, 0.40] 以及超出旧 [0.375, 0.625] 区间的官方边界注视中心 [0.20, 0.80] 与 [0.8125, 0.1875]
        for (case_idx, gaze_uv) in [
            [0.60_f32, 0.40_f32],
            [0.20_f32, 0.80_f32],
            [0.8125_f32, 0.1875_f32],
        ]
        .into_iter()
        .enumerate()
        {
            enc.request_idr();
            let target = enc.prepare_input_target();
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
            pass.process_frame_with_warp(
                &input,
                None,
                PreprocessWarpConfig::EtAadt {
                    center_uv: gaze_uv,
                    large_size: false,
                    src_extent: Some((uploaded.width, uploaded.height)),
                },
                None,
                Some(target),
                || {},
            )
            .expect("执行 GPU ET-AADT 预处理失败");
            let pkt = enc
                .encode_prepared_frame((case_idx as i64 + 1) * 11_111_111)
                .expect("编码 ET-AADT 校准帧失败");
            let decoded_rgb = verify_bitstream_with_ffprobe_and_ffmpeg(
                &pkt.annex_b_data,
                "h264",
                "h264",
                coded_dim,
                coded_dim,
                1,
            );

            let sample_coded_luma = |u: f32, v: f32| -> f32 {
                let px = ((u.clamp(0.0, 1.0) * (coded_dim - 1) as f32).round() as usize)
                    .min((coded_dim - 1) as usize);
                let py = ((v.clamp(0.0, 1.0) * (coded_dim - 1) as f32).round() as usize)
                    .min((coded_dim - 1) as usize);
                let off = (py * (coded_dim as usize) + px) * 3;
                (f32::from(decoded_rgb[off])
                    + f32::from(decoded_rgb[off + 1])
                    + f32::from(decoded_rgb[off + 2]))
                    / 3.0
            };

            let mid_v = forward_et_aadt_mesh_1d(0.50, gaze_uv[1], false);
            let mid_u = forward_et_aadt_mesh_1d(0.50, gaze_uv[0], false);
            if case_idx == 0 {
                let mut coded_x_min = 1.0_f32;
                let mut coded_x_max = 0.0_f32;
                for step in 0..coded_dim {
                    let u = (step as f32 + 0.5) / coded_dim as f32;
                    if sample_coded_luma(u, mid_v) > 128.0 {
                        coded_x_min = coded_x_min.min(u);
                        coded_x_max = coded_x_max.max(u);
                    }
                }
                let coded_span_x = coded_x_max - coded_x_min;
                let coded_center_x = 0.5 * (coded_x_min + coded_x_max);
                assert!(
                    coded_span_x > 0.40 && coded_center_x < 0.482,
                    "GPU ET-AADT 编码帧在 g_x=0.60 下应将 0.24 白框扩展至 ~0.43 并左移中心至 ~0.471，实际 span={coded_span_x:.4}, center={coded_center_x:.4}"
                );
            }

            // 按头显同帧 31x31 网格反展开回屏幕空间 [0, 1]^2 后，测量白框四条边界与 1:1 长宽比
            let mut screen_x_min = 1.0_f32;
            let mut screen_x_max = 0.0_f32;
            let mut screen_y_min = 1.0_f32;
            let mut screen_y_max = 0.0_f32;
            let n_samples = 640u32;
            for i in 0..n_samples {
                let s = (i as f32 + 0.5) / n_samples as f32;
                let wu = forward_et_aadt_mesh_1d(s, gaze_uv[0], false);
                if sample_coded_luma(wu, mid_v) > 128.0 {
                    screen_x_min = screen_x_min.min(s);
                    screen_x_max = screen_x_max.max(s);
                }
                let wv = forward_et_aadt_mesh_1d(s, gaze_uv[1], false);
                if sample_coded_luma(mid_u, wv) > 128.0 {
                    screen_y_min = screen_y_min.min(s);
                    screen_y_max = screen_y_max.max(s);
                }
            }
            let width_span = screen_x_max - screen_x_min;
            let height_span = screen_y_max - screen_y_min;
            let aspect_ratio = width_span / height_span.max(1e-5);
            assert!(
                (screen_x_min - 0.38).abs() < 0.015
                    && (screen_x_max - 0.62).abs() < 0.015
                    && (screen_y_min - 0.38).abs() < 0.015
                    && (screen_y_max - 0.62).abs() < 0.015,
                "gaze={gaze_uv:?} 头显网格反展开后白框边界必须回到 [0.38, 0.62]^2: X=[{screen_x_min:.4}, {screen_x_max:.4}], Y=[{screen_y_min:.4}, {screen_y_max:.4}]"
            );
            assert!(
                (aspect_ratio - 1.0).abs() < 0.03,
                "gaze={gaze_uv:?} 头显反展开后正方形长宽比必须保持 1:1，实际 aspect_ratio={aspect_ratio:.4}"
            );
        }

        // 同时验证 P010 (10-bit) 着色器在 HD 档 (effective=1104, coded=1152) + Full Range + [0.8125, 0.1875] 极值注视中心下的精确几何还原与 48px 黑边裁剪契约
        let mut p010_pass = FramePreprocessPass::new(
            Arc::clone(&probe_ctx),
            1152,
            1152,
            PreprocessOutputFormat::P010,
        )
        .expect("初始化 P010 FramePreprocessPass 失败");
        p010_pass.set_color_range(pico_agent::preprocess::VideoColorRange::Full);
        let p010_gaze = [0.8125_f32, 0.1875_f32];
        let p010_input = PreprocessInputSource::Single {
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
        let (y_bytes, _uv_bytes) = p010_pass
            .process_frame_with_warp(
                &p010_input,
                Some((1104, 1104)),
                PreprocessWarpConfig::EtAadt {
                    center_uv: p010_gaze,
                    large_size: false,
                    src_extent: Some((uploaded.width, uploaded.height)),
                },
                None,
                None,
                || {},
            )
            .and_then(|()| p010_pass.readback_planes_cpu())
            .expect("执行 P010 ET-AADT 预处理与回读失败");
        let read_p010_y10 = |px: usize, py: usize| -> u16 {
            let off = (py * 1152 + px) * 2;
            u16::from_le_bytes([y_bytes[off], y_bytes[off + 1]]) >> 6
        };
        // 右侧与底部 48px 对齐填充边在 Full Range P010 下 Y 恒为 0
        assert_eq!(read_p010_y10(1120, 500), 0);
        assert_eq!(read_p010_y10(500, 1120), 0);

        let sample_eff_y10 = |u_eff: f32, v_eff: f32| -> u16 {
            let px = ((u_eff.clamp(0.0, 1.0) * 1103.0).round() as usize).min(1103);
            let py = ((v_eff.clamp(0.0, 1.0) * 1103.0).round() as usize).min(1103);
            read_p010_y10(px, py)
        };
        let mid_v10 = forward_et_aadt_mesh_1d(0.50, p010_gaze[1], false);
        let mid_u10 = forward_et_aadt_mesh_1d(0.50, p010_gaze[0], false);
        let (mut sx_min, mut sx_max, mut sy_min, mut sy_max) = (1.0_f32, 0.0_f32, 1.0_f32, 0.0_f32);
        for i in 0..1104u32 {
            let s = (i as f32 + 0.5) / 1104.0;
            if sample_eff_y10(forward_et_aadt_mesh_1d(s, p010_gaze[0], false), mid_v10) > 512 {
                sx_min = sx_min.min(s);
                sx_max = sx_max.max(s);
            }
            if sample_eff_y10(mid_u10, forward_et_aadt_mesh_1d(s, p010_gaze[1], false)) > 512 {
                sy_min = sy_min.min(s);
                sy_max = sy_max.max(s);
            }
        }
        assert!(
            (sx_min - 0.38).abs() < 0.015
                && (sx_max - 0.62).abs() < 0.015
                && (sy_min - 0.38).abs() < 0.015
                && (sy_max - 0.62).abs() < 0.015,
            "P010 HD (1104/1152) gaze=[0.8125, 0.1875] 反展开后白框必须回到 [0.38, 0.62]^2: X=[{sx_min:.4}, {sx_max:.4}], Y=[{sy_min:.4}, {sy_max:.4}]"
        );
    }
    drop(probe_ctx);

    // 3) 真实 /usr/bin/hello_xr -g Vulkan2 接入隔离 pico-agent 默认 ET-AADT (1920->960) 全链路验证
    let hello_xr_bin = Path::new("/usr/bin/hello_xr");
    if !hello_xr_bin.is_file() {
        eprintln!("[skip] 未安装 /usr/bin/hello_xr，跳过真实 hello_xr -g Vulkan2 VR 推流解码验证");
        return;
    }
    let cdylib_path = locate_or_build_cdylib();
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = build_isolated_agent_config(&tmp, "hello-xr-et-aadt");
    // 使用默认 VrStereoEncodeConfig (1920x1920 -> EtAadt 960x960, H.264 60Mbps @ 90Hz)
    cfg.vr_encode_config = VrStereoEncodeConfig::default();
    let runtime_paths = cfg.runtime_paths.clone();
    let isolated_cfg_home = tmp.path().join("xdg-config");
    fs::create_dir_all(&isolated_cfg_home).unwrap();
    let manifest_path = tmp.path().join("openxr_pico_manifest.json");
    let manifest_json = serde_json::json!({
        "file_format_version": "1.0.0",
        "runtime": {
            "name": "pico-rs",
            "library_path": cdylib_path.to_str().expect("cdylib 路径非 UTF-8"),
        }
    });
    fs::write(
        &manifest_path,
        serde_json::to_vec_pretty(&manifest_json).unwrap(),
    )
    .unwrap();

    let agent = start_agent_runtime(cfg).await.unwrap();
    let mut hmd = MockHeadsetTcp::connect_and_authorize(agent.main_tcp_addr).await;

    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::LaunchSteamVrRequest(
        LaunchSteamVrRequest {
            request_id: "hello-xr-vr-launch-1".to_owned(),
        },
    )))
    .await;
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::StartSteamVrStreamingRequest(StartSteamVrStreamingRequest {
            request_id: "hello-xr-vr-1".to_owned(),
        }),
    ))
    .await;

    let mut vr_session_req = None;
    let mut got_vr_start_resp = false;
    while !(vr_session_req.is_some() && got_vr_start_resp) {
        match hmd.recv_next_ch1().await {
            Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r))
                if r.action_type == SessionActionType::SteamVr.as_i32() =>
            {
                vr_session_req = Some(*r);
            }
            Ch1EventEnvelope::Auth(AuthCh1Event::StartSteamVrStreamingResponse(r)) => {
                assert_eq!(r.result.unwrap().result_code, 0);
                got_vr_start_resp = true;
            }
            _ => {}
        }
    }
    let vr_req = vr_session_req.unwrap();
    let vr_sp = vr_req.session_param.as_ref().unwrap();
    assert_eq!(vr_sp.video_tracks.len(), 2);
    for vt in &vr_sp.video_tracks {
        assert_eq!(vt.src_width, 1920);
        assert_eq!(vt.src_height, 1920);
        assert_eq!(vt.display_width, 960);
        assert_eq!(vt.display_height, 960);
        let cp = vt.codec_param.as_ref().unwrap();
        assert_eq!(cp.coded_width, 960);
        assert_eq!(cp.coded_height, 960);
    }

    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::SetStreamingSessionParamResponse(Box::new(
            SetStreamingSessionParamResponse {
                request_id: vr_req.request_id.clone(),
                action_type: SessionActionType::SteamVr.as_i32(),
                session_param: Some(SessionParam {
                    session_id: vr_sp.session_id.clone(),
                    session_name: DEFAULT_SESSION_NAME.to_owned(),
                    audio_tracks: Vec::new(),
                    video_tracks: vec![
                        VideoTrack {
                            track_id: vr_sp.video_tracks[0].track_id.clone(),
                            display_or_eye_name: VR_EYE_TRACK_LEFT.to_owned(),
                            codec_param: vr_sp.video_tracks[0].codec_param.clone(),
                            transport: Some(TransportParam {
                                connection_type: ConnectionType::Tcp.as_i32(),
                                direction: TrackDirection::Recv.as_i32(),
                                channel_id: 5,
                            }),
                            framing: vr_sp.video_tracks[0].framing.clone(),
                            src_width: 1920,
                            src_height: 1920,
                            display_width: 960,
                            display_height: 960,
                        },
                        VideoTrack {
                            track_id: vr_sp.video_tracks[1].track_id.clone(),
                            display_or_eye_name: VR_EYE_TRACK_RIGHT.to_owned(),
                            codec_param: vr_sp.video_tracks[1].codec_param.clone(),
                            transport: Some(TransportParam {
                                connection_type: ConnectionType::Tcp.as_i32(),
                                direction: TrackDirection::Recv.as_i32(),
                                channel_id: 7,
                            }),
                            framing: vr_sp.video_tracks[1].framing.clone(),
                            src_width: 1920,
                            src_height: 1920,
                            display_width: 960,
                            display_height: 960,
                        },
                    ],
                    control_track: Some(ControlTrack {
                        track_id: vr_sp.control_track.as_ref().unwrap().track_id.clone(),
                        transport: Some(TransportParam {
                            connection_type: ConnectionType::Tcp.as_i32(),
                            direction: TrackDirection::Duplex.as_i32(),
                            channel_id: 6,
                        }),
                    }),
                    udp_probe: None,
                }),
            },
        )),
    ))
    .await;

    const HELLO_HMD_TS_NS: u64 = 208_500_123_456_789;
    let world_q_raw = [0.0850_f32, -0.2450_f32, 0.0420_f32, 0.9648_f32];
    let qn = (world_q_raw
        .iter()
        .map(|v| f64::from(*v).powi(2))
        .sum::<f64>())
    .sqrt() as f32;
    let world_q = [
        world_q_raw[0] / qn,
        world_q_raw[1] / qn,
        world_q_raw[2] / qn,
        world_q_raw[3] / qn,
    ];
    let world_pos = [-0.125_f32, 1.585_f32, 0.210_f32];

    let sync_mux = encode_session_control_mux_frame(
        0x04,
        &SessionControlEvent::SyncManagerStats(SyncManagerStatsEvent {
            hmd_vsync_timestamp_ns: HELLO_HMD_TS_NS + 24_000_000,
            estimated_refresh_hz: 90.0,
            vsync_phase_or_interval_ns: 24_000_000,
        }),
    )
    .unwrap();
    let pose_mux = encode_session_control_mux_frame(
        0x04,
        &SessionControlEvent::DevicePose(DevicePoseEvent {
            poses: vec![TrackedDevicePose {
                device_type: TrackedDeviceType::HmdPrimary.as_i32(),
                sub_index: 0,
                is_valid: true,
                timestamp_ns: HELLO_HMD_TS_NS,
                position_m: Some(WireVec3f {
                    x: world_pos[0],
                    y: world_pos[1],
                    z: world_pos[2],
                }),
                orientation_xyzw: Some(WireQuatf {
                    qx: world_q[0],
                    qy: world_q[1],
                    qz: world_q[2],
                    qw: world_q[3],
                }),
                linear: None,
                angular: None,
                location_flags: 0,
            }],
        }),
    )
    .unwrap();
    // 故意发送超界正切角验证官方第一级 u 空间 [0.1875, 0.8125] 限幅，再发眨眼帧验证注视保持
    let eye_extreme_mux = encode_session_control_mux_frame(
        0x04,
        &SessionControlEvent::EyeTrackingData(Box::new(EyeTrackingDataEvent {
            timestamp_ns: HELLO_HMD_TS_NS,
            et_khr_available: true,
            et_khr: None,
            eye_tracking_active: true,
            binocular_gaze_data: Some(BinocularGazeData {
                left_eye_status_mask: EYE_STATUS_FULL_TRACKED,
                right_eye_status_mask: EYE_STATUS_FULL_TRACKED,
                combined_status_mask: EYE_COMBINED_TRACKED,
                left_gaze_origin_m: None,
                right_gaze_origin_m: None,
                combined_gaze_origin_m: None,
                left_gaze_dir: None,
                right_gaze_dir: None,
                combined_gaze_dir: None,
                left_eye_openness: 1.0,
                right_eye_openness: 1.0,
                left_pupil_diameter_mm: 3.5,
                right_pupil_diameter_mm: 3.5,
                reserved_14: Vec::new(),
                reserved_15: Vec::new(),
                legacy_lhs_gaze_dir: None,
                legacy_gaze_valid: false,
                left_pupil_sensor_uv: None,
                right_pupil_sensor_uv: None,
            }),
            eye_gaze_2d: Some(EyeGazeData2D {
                left_gaze_x: 1.8,
                left_gaze_y: 0.08,
                right_gaze_x: -1.8,
                right_gaze_y: -0.08,
            }),
        })),
    )
    .unwrap();
    let eye_blink_mux = encode_session_control_mux_frame(
        0x04,
        &SessionControlEvent::EyeTrackingData(Box::new(EyeTrackingDataEvent {
            timestamp_ns: HELLO_HMD_TS_NS + 11_111_111,
            et_khr_available: true,
            et_khr: None,
            eye_tracking_active: true,
            binocular_gaze_data: Some(BinocularGazeData {
                left_eye_status_mask: 0,
                right_eye_status_mask: 0,
                combined_status_mask: 0,
                left_gaze_origin_m: None,
                right_gaze_origin_m: None,
                combined_gaze_origin_m: None,
                left_gaze_dir: None,
                right_gaze_dir: None,
                combined_gaze_dir: None,
                left_eye_openness: 0.0,
                right_eye_openness: 0.0,
                left_pupil_diameter_mm: 0.0,
                right_pupil_diameter_mm: 0.0,
                reserved_14: Vec::new(),
                reserved_15: Vec::new(),
                legacy_lhs_gaze_dir: None,
                legacy_gaze_valid: false,
                left_pupil_sensor_uv: None,
                right_pupil_sensor_uv: None,
            }),
            eye_gaze_2d: Some(EyeGazeData2D {
                left_gaze_x: -2.0,
                left_gaze_y: -2.0,
                right_gaze_x: 2.0,
                right_gaze_y: 2.0,
            }),
        })),
    )
    .unwrap();
    hmd.send_raw(&sync_mux).await;
    hmd.send_raw(&pose_mux).await;
    hmd.send_raw(&eye_extreme_mux).await;
    hmd.send_raw(&eye_blink_mux).await;
    tokio::time::sleep(Duration::from_millis(80)).await;

    let mut child = Command::new(hello_xr_bin)
        .args(["-g", "Vulkan2"])
        .env("XR_RUNTIME_JSON", &manifest_path)
        .env(ENV_RUNTIME_DIR, runtime_paths.base_dir())
        .env("XDG_CONFIG_HOME", &isolated_cfg_home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("启动隔离 /usr/bin/hello_xr -g Vulkan2 失败");

    let target_pairs = 10usize;
    let mut left_headers = Vec::<VideoFrameHeader>::new();
    let mut right_headers = Vec::<VideoFrameHeader>::new();
    let mut left_bs = Vec::<u8>::new();
    let mut right_bs = Vec::<u8>::new();
    let collect_deadline = Instant::now() + Duration::from_secs(12);
    while Instant::now() < collect_deadline
        && (left_headers.len() < target_pairs || right_headers.len() < target_pairs)
    {
        if let Some(status) = child.try_wait().expect("检查 hello_xr 进程失败") {
            panic!("hello_xr -g Vulkan2 在推满双目帧前提前退出: {status}");
        }
        let f = hmd.recv_mux().await;
        if f.channel == 0x05 {
            let (hdr, bs) = split_video_frame_payload(&f.payload).unwrap();
            left_headers.push(hdr);
            left_bs.extend_from_slice(bs);
        } else if f.channel == 0x07 {
            let (hdr, bs) = split_video_frame_payload(&f.payload).unwrap();
            right_headers.push(hdr);
            right_bs.extend_from_slice(bs);
        }
    }

    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write as _;
        let _ = stdin.write_all(b"\n");
        let _ = stdin.flush();
    }
    let hello_out = tokio::task::spawn_blocking(move || child.wait_with_output())
        .await
        .unwrap()
        .expect("等待 hello_xr 退出失败");
    assert!(
        hello_out.status.success(),
        "hello_xr -g Vulkan2 退出码非零: {}\n{}",
        hello_out.status,
        String::from_utf8_lossy(&hello_out.stderr)
    );
    assert!(
        left_headers.len() >= target_pairs && right_headers.len() >= target_pairs,
        "hello_xr 实推帧数不足: left={}, right={}",
        left_headers.len(),
        right_headers.len()
    );

    for idx in 0..target_pairs {
        let lh = left_headers[idx];
        let rh = right_headers[idx];
        assert_eq!(lh.frame_index, idx as u32);
        assert_eq!(rh.frame_index, idx as u32);
        assert_eq!(
            lh.timestamp_ns, HELLO_HMD_TS_NS,
            "左眼 60B 包头 [40..48] 必须精确透传渲染帧配对的头显时间戳"
        );
        assert_eq!(
            rh.timestamp_ns, HELLO_HMD_TS_NS,
            "右眼 60B 包头 [40..48] 必须精确透传渲染帧配对的头显时间戳"
        );
        for c in 0..4 {
            assert!(
                (lh.pose_quat_xyzw[c] - world_q[c]).abs() < 1e-3,
                "左眼 60B 包头必须回填还原回世界系后的正号 +q: got {:?}, expected {:?}",
                lh.pose_quat_xyzw,
                world_q
            );
            assert!(
                (rh.pose_quat_xyzw[c] - world_q[c]).abs() < 1e-3,
                "右眼 60B 包头必须回填还原回世界系后的正号 +q: got {:?}, expected {:?}",
                rh.pose_quat_xyzw,
                world_q
            );
        }
        for c in 0..3 {
            assert!(
                (lh.pose_pos_xyz[c] - world_pos[c]).abs() < 1e-3,
                "60B 包头位置必须消去单眼瞳距并精确还原头显中心世界位置: got {:?}, expected {:?}",
                lh.pose_pos_xyz,
                world_pos
            );
            assert!((rh.pose_pos_xyz[c] - world_pos[c]).abs() < 1e-3);
        }
        // 验证官方 [0.1875, 0.8125] 限幅与眨眼保持生效：左眼 u 钳制在 0.8125（未被眨眼帧 (-2,-2) 拉回），右眼 u 钳制在 0.1875
        assert_eq!(lh.foveation_uv[0], 0.8125);
        assert_eq!(rh.foveation_uv[0], 0.1875);
        assert!((0.1875..=0.8125).contains(&lh.foveation_uv[1]));
        assert!((0.1875..=0.8125).contains(&rh.foveation_uv[1]));
    }

    // 4) ffprobe + ffmpeg 严格实解 hello_xr 双目 960x960 H.264 码流，并确认渲染出真实非全黑 3D 场景像素
    let left_rgb =
        verify_bitstream_with_ffprobe_and_ffmpeg(&left_bs, "h264", "h264", 960, 960, target_pairs);
    let right_rgb =
        verify_bitstream_with_ffprobe_and_ffmpeg(&right_bs, "h264", "h264", 960, 960, target_pairs);
    let max_l = left_rgb.iter().copied().max().unwrap_or(0);
    let max_r = right_rgb.iter().copied().max().unwrap_or(0);
    assert!(
        max_l > 32 && max_r > 32,
        "hello_xr -g Vulkan2 编码解码后的双目 960x960 画面必须包含非黑 3D 场景内容: max_l={max_l}, max_r={max_r}"
    );

    agent.shutdown().await;
}
