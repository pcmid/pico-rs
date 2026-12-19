use pico_protocol::config::StreamingSettings;
use pico_protocol::frame::try_decode_mux_frame;
use pico_protocol::media::{
    ANNEX_B_START_CODE_4, IDR_REQUEST_PAYLOAD, PUPB_REQUEST_MTU_LEN, PUPB_REQUEST_SMALL_LEN,
    PUPB_RESPONSE_LEN, UdpProbeRequest, UdpProbeResponse, VIDEO_FRAME_HEADER_LEN, VideoFrameHeader,
    align_hevc_dim_64, align_hevc_height_64, compute_auto_rate_panel_qos_ratio,
    compute_desktop_bitrate_kbps, compute_udp_probe_loss_ratio, encode_audio_session_config_json,
    encode_auto_rate_panel_json, encode_desktop_session_config_json, encode_idr_request_mux_frame,
    encode_video_frame_payload, encode_video_mux_frame,
    encode_vr_game_session_config_json_with_bit_depth, is_idr_request_payload, negate_quat_xyzw,
    quantize_foveation_coord, snap_foveation_uv_for_render_dim, split_video_frame_payload,
};
use pico_protocol::messages::{VideoCodecKind, VideoCodecParam};
use prost::Message;

#[test]
fn desktop_hevc_alignment_bitrate_and_qos_ratio_match_s09_observations() {
    assert_eq!(align_hevc_height_64(2160), 2176);
    assert_eq!(align_hevc_height_64(1440), 1472);
    assert_eq!(align_hevc_height_64(1600), 1600);
    assert_eq!(align_hevc_height_64(1080), 1088);
    assert_eq!(align_hevc_dim_64(3440), 3456);
    assert_eq!(align_hevc_dim_64(1366), 1408);
    assert_eq!(align_hevc_dim_64(3840), 3840);

    assert_eq!(compute_desktop_bitrate_kbps(3840, 2160, 60), 81_920);
    assert_eq!(compute_desktop_bitrate_kbps(2560, 1600, 60), 40_454);
    assert_eq!(compute_desktop_bitrate_kbps(2560, 1440, 90), 54_613);
    assert_eq!(compute_desktop_bitrate_kbps(3840, 2160, 90), 122_880);

    let ratio = compute_auto_rate_panel_qos_ratio(264_614, 60);
    assert!((ratio - 4.410_233_333_333_333).abs() < 1e-12);
    let panel_json = encode_auto_rate_panel_json(false, ratio, 81_920);
    let parsed: serde_json::Value = serde_json::from_str(&panel_json).unwrap();
    assert_eq!(parsed["autoRatePanel"]["active"], false);
    assert_eq!(parsed["autoRatePanel"]["targetKbps"], 81_920);

    let settings = StreamingSettings::default();
    let desktop_json: serde_json::Value =
        serde_json::from_str(&encode_desktop_session_config_json(&settings).unwrap()).unwrap();
    assert_eq!(desktop_json["privacyMode"], false);
    let audio_json: serde_json::Value =
        serde_json::from_str(&encode_audio_session_config_json(&settings).unwrap()).unwrap();
    assert_eq!(audio_json["changeDefaultMic"], true);
    let vr_json: serde_json::Value = serde_json::from_str(
        &encode_vr_game_session_config_json_with_bit_depth(
            &settings, 1920, 1920, 60, 90.0, "avc", 8,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(vr_json["codec"], "avc");
    assert_eq!(vr_json["resolution"]["width"], 1920);
    assert_eq!(vr_json["resolution"]["height"], 1920);
    assert_eq!(vr_json["bitrateMbps"], 60);
}

#[test]
fn video_frame_header_60b_matches_s10_real_hex_sample_and_fake_start_code_trap() {
    // S10 Ch 0x07 右眼 fidx = 1 实测 60B 包头 + 5B Annex-B 起始字节
    #[rustfmt::skip]
    let raw_payload: Vec<u8> = vec![
        // 00..04 (frame_index = 1 -> 恰好为 00 00 00 01 伪起始码！)
        0x00, 0x00, 0x00, 0x01,
        // 04..20 (quat xyzw, f32 LE)
        0x83, 0x08, 0xd7, 0x3d,
        0x74, 0x9f, 0xb8, 0x3e,
        0xd4, 0x3b, 0xad, 0xbd,
        0xf4, 0x44, 0x6c, 0x3f,
        // 20..32 (pos xyz, f32 LE)
        0x95, 0xa8, 0x8e, 0x3c,
        0x15, 0x11, 0x9e, 0x3f,
        0x49, 0x4d, 0x0f, 0x3e,
        // 32..40 (foveation uv, f32 LE)
        0xa0, 0xf9, 0xca, 0x3e,
        0xe7, 0x5c, 0x04, 0x3f,
        // 40..48 (pose_timestamp_ns, u64 BE)
        0x00, 0x00, 0x61, 0x14, 0x2e, 0x93, 0x18, 0xb9,
        // 48..60 (pose_age_ms=3, encode_duration_ms=2, render_duration_ns=1812504, u32 BE)
        0x00, 0x00, 0x00, 0x03,
        0x00, 0x00, 0x00, 0x02,
        0x00, 0x1b, 0xa8, 0x18,
        // 60..65 (Annex-B H.264 Non-IDR P-Slice)
        0x00, 0x00, 0x00, 0x01, 0x61,
    ];

    let (hdr, bitstream) = split_video_frame_payload(&raw_payload).unwrap();
    assert_eq!(hdr.frame_index, 1);
    assert!((hdr.pose_quat_xyzw[0] - 0.105_00).abs() < 1e-4);
    assert!((hdr.pose_quat_xyzw[1] - 0.360_59).abs() < 1e-4);
    assert!((hdr.pose_quat_xyzw[2] - (-0.084_59)).abs() < 1e-4);
    assert!((hdr.pose_quat_xyzw[3] - 0.922_93).abs() < 1e-4);
    assert!((hdr.pose_pos_xyz[0] - 0.017_41).abs() < 1e-4);
    assert!((hdr.pose_pos_xyz[1] - 1.234_90).abs() < 1e-4);
    assert!((hdr.pose_pos_xyz[2] - 0.139_94).abs() < 1e-4);
    assert!((hdr.foveation_uv[0] - 0.396_44).abs() < 1e-4);
    assert!((hdr.foveation_uv[1] - 0.517_04).abs() < 1e-4);
    assert_eq!(hdr.timestamp_ns, 106_739_308_632_249);
    assert_eq!(hdr.send_ts_or_pose_age_ms, 3);
    assert_eq!(hdr.encode_duration_ms, 2);
    assert_eq!(hdr.render_duration_ms, 1_812_504);
    assert_eq!(bitstream, &[0x00, 0x00, 0x00, 0x01, 0x61]);

    // 精确回编码字节级一致
    let reencoded = encode_video_frame_payload(&hdr, bitstream);
    assert_eq!(reencoded.as_ref(), raw_payload.as_slice());

    // 验证 encode_duration_ms == 1 时偏移 [52..56] 同样出现 00 00 00 01 伪起始码而不影响 60B 固定切分
    let desktop_hdr = VideoFrameHeader::desktop(1, 983_324_678_600, 983_325, 1);
    let raw_desktop = desktop_hdr.encode();
    assert_eq!(&raw_desktop[0..4], &ANNEX_B_START_CODE_4);
    assert_eq!(&raw_desktop[4..40], &[0u8; 36]);
    assert_eq!(&raw_desktop[52..56], &ANNEX_B_START_CODE_4);
    assert_eq!(&raw_desktop[56..60], &[0u8; 4]);

    let mux =
        encode_video_mux_frame(0x05, &desktop_hdr, &[0x00, 0x00, 0x00, 0x01, 0x40, 0x01]).unwrap();
    let mut rx = bytes::BytesMut::from(mux.as_ref());
    let frame = try_decode_mux_frame(&mut rx).unwrap().unwrap();
    assert_eq!(frame.channel, 0x05);
    assert_eq!(frame.payload.len(), VIDEO_FRAME_HEADER_LEN + 6);
    let (dec_hdr, dec_bs) = split_video_frame_payload(&frame.payload).unwrap();
    assert_eq!(dec_hdr, desktop_hdr);
    assert_eq!(dec_bs, &[0x00, 0x00, 0x00, 0x01, 0x40, 0x01]);

    // 验证 vr_from_hmd_pose 原样正号 +q 与透传调用方按当前分辨率色度网格对齐后的注视点坐标
    let q = [0.1, -0.2, 0.3, 0.927_361_85];
    let snapped_1920 = [
        snap_foveation_uv_for_render_dim(0.624, 1920),
        snap_foveation_uv_for_render_dim(0.501, 1920),
    ];
    assert!((snapped_1920[0] - 160.0 / 256.0).abs() < 1e-6);
    assert!((snapped_1920[1] - 128.0 / 256.0).abs() < 1e-6);
    assert_eq!(quantize_foveation_coord(0.624), 160.0 / 256.0);
    // 验证 8 档典型分辨率按整数编码像素网格对齐：高清核左边界 coded_w * outer_slope * (u - 0.1875) 为精确整数像素
    for (render_dim, coded_w, outer_slope) in [
        (1920u32, 960.0f32, 0.8f32),
        (2208, 1104.0, 0.8),
        (2592, 1296.0, 0.8),
        (3120, 1300.0, 0.64),
        (4320, 1800.0, 0.64),
        (5184, 2160.0, 0.64),
    ] {
        for raw_u in [0.25f32, 0.5, 0.624, 0.78] {
            let snapped = snap_foveation_uv_for_render_dim(raw_u, render_dim);
            let lo_px = coded_w * outer_slope * (snapped - 0.1875);
            assert!(
                (lo_px - lo_px.round()).abs() < 1e-2,
                "dim={render_dim} raw_u={raw_u} snapped={snapped} lo_px={lo_px} must align to integer coded pixel"
            );
        }
    }
    let snapped_2208 = snap_foveation_uv_for_render_dim(0.624, 2208);
    let vr_hdr = VideoFrameHeader::vr_from_hmd_pose(
        42,
        q,
        [0.01, 1.52, -0.05],
        [snapped_2208, snapped_1920[1]],
        106_739_308_632_249,
        4,
        2,
        3,
    );
    assert_eq!(vr_hdr.pose_quat_xyzw, q);
    assert_eq!(negate_quat_xyzw(q), [-q[0], -q[1], -q[2], -q[3]]);
    assert_eq!(vr_hdr.render_duration_ms, 3);
    assert_eq!(vr_hdr.foveation_uv[0], snapped_2208);
    assert!((vr_hdr.foveation_uv[1] - 0.5).abs() < 1e-6);
}

#[test]
fn idr_request_2b_and_pupb_udp_probe_roundtrip() {
    assert!(is_idr_request_payload(&IDR_REQUEST_PAYLOAD));
    assert!(!is_idr_request_payload(&[0xBD, 0x02]));
    let mux = encode_idr_request_mux_frame(0x05).unwrap();
    assert_eq!(mux.as_ref(), &[0x05, 0x00, 0x00, 0x00, 0x02, 0xBD, 0x01]);

    let req64 = UdpProbeRequest {
        probe_session_id: 0x796e_f1a3_4b13_5c0c,
        seq: 1,
        pc_send_ts_ms: 983_379,
        mtu_probe: false,
    };
    let bytes64 = req64.encode();
    assert_eq!(bytes64.len(), PUPB_REQUEST_SMALL_LEN);
    assert_eq!(
        &bytes64[0..8],
        &[0x50, 0x55, 0x50, 0x42, 0x01, 0x01, 0x00, 0x00]
    );
    assert!(bytes64[28..].iter().all(|&b| b == 0));
    assert_eq!(UdpProbeRequest::decode(&bytes64).unwrap(), req64);

    let req1200 = UdpProbeRequest {
        probe_session_id: 0x074b_b1e9_3233_0e8e,
        seq: 4,
        pc_send_ts_ms: 990_000,
        mtu_probe: true,
    };
    let bytes1200 = req1200.encode();
    assert_eq!(bytes1200.len(), PUPB_REQUEST_MTU_LEN);
    assert_eq!(
        &bytes1200[0..8],
        &[0x50, 0x55, 0x50, 0x42, 0x01, 0x01, 0x01, 0x00]
    );
    assert!(bytes1200[28..].iter().all(|&b| b == 0));
    assert_eq!(UdpProbeRequest::decode(&bytes1200).unwrap(), req1200);

    let resp = UdpProbeResponse {
        probe_session_id: 0x796e_f1a3_4b13_5c0c,
        echo_seq: 10,
        echo_pc_send_ts_ms: 984_279,
        rx_cumulative_bytes: 640,
        rx_cumulative_pkts: 10,
    };
    let resp_bytes = resp.encode();
    assert_eq!(resp_bytes.len(), PUPB_RESPONSE_LEN);
    assert_eq!(
        &resp_bytes[0..8],
        &[0x50, 0x55, 0x50, 0x42, 0x01, 0x02, 0x00, 0x00]
    );
    assert_eq!(UdpProbeResponse::decode(&resp_bytes).unwrap(), resp);

    assert_eq!(compute_udp_probe_loss_ratio(100, 100), 0.0);
    assert!((compute_udp_probe_loss_ratio(100, 95) - 0.05).abs() < 1e-6);
    assert_eq!(compute_udp_probe_loss_ratio(0, 0), 0.0);
}
#[test]
fn video_codec_param_10bit_tag8_and_official_preset_aliases_roundtrip() {
    use pico_protocol::config::VrResolutionPreset;
    use pico_protocol::messages::VideoBitDepthKind;

    let param_10bit = VideoCodecParam {
        codec: VideoCodecKind::Hevc.as_i32(),
        coded_width: 1152,
        coded_height: 1152,
        bitrate_kbps: 76_800,
        frame_rate: 90,
        slice_enabled: false,
        gop: 0,
        bit_depth: VideoBitDepthKind::Bit10.as_i32(),
    };
    let raw = param_10bit.encode_to_vec();
    // tag 8 varint = 0x40, value 1 = 0x01
    assert_eq!(&raw[raw.len() - 2..], &[0x40, 0x01]);
    let decoded = VideoCodecParam::decode(raw.as_slice()).unwrap();
    assert_eq!(decoded, param_10bit);
    assert_eq!(
        VideoBitDepthKind::from_i32(decoded.bit_depth),
        Some(VideoBitDepthKind::Bit10)
    );

    assert_eq!(VideoCodecKind::from_i32(3), Some(VideoCodecKind::Av1));
    assert_eq!(
        serde_json::from_str::<VrResolutionPreset>("\"uhdplus\"").unwrap(),
        VrResolutionPreset::UltraPlus
    );
    assert_eq!(
        serde_json::from_str::<VrResolutionPreset>("\"legendplus\"").unwrap(),
        VrResolutionPreset::LegendPlus
    );
    assert_eq!(VrResolutionPreset::UltraPlus.official_wire_key(), "uhdplus");
    assert_eq!(
        VrResolutionPreset::LegendPlus.official_wire_key(),
        "legendplus"
    );
    let actual_table: Vec<(&'static str, u32)> = VrResolutionPreset::ALL
        .into_iter()
        .map(|p| (p.official_wire_key(), p.eye_pixels()))
        .collect();
    assert_eq!(
        actual_table,
        vec![
            ("smooth", 1728),
            ("sd", 1920),
            ("hd", 2208),
            ("ultra", 2592),
            ("uhd", 3120),
            ("uhdplus", 3480),
            ("legend", 4320),
            ("legendplus", 5184),
        ]
    );
}
