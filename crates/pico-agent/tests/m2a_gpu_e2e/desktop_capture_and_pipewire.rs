use std::fs;
use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;

use ash::vk;
use pico_agent::capabilities::{
    PhysicalDisplayInfo, probe_physical_displays, probe_physical_displays_from,
};
use pico_agent::connection_slot::{AuthorizedSession, VirtualDisplayRecord};
use pico_agent::desktop_capture::{
    DRM_FORMAT_ARGB8888, DRM_FORMAT_XBGR8888, DRM_FORMAT_XRGB8888, DesktopCaptureConfig,
    DesktopCaptureSource, DesktopCaptureTier, DesktopStreamPipeline, PipeWireFormatOffer,
    RestoreTokenStore, build_pipewire_buffers_param_pod, build_pipewire_enum_format_pods,
    map_drm_fourcc_to_vk_format, parse_pipewire_negotiated_format_pod,
    probe_wayland_capture_tiers_from_env,
};
use pico_agent::gpu_vulkan::VulkanGpuContext;
use pico_agent::media_gate::MediaSessionGate;
use pico_agent::preprocess::FramePreprocessPass;
use pico_agent::video_encoder::{VideoCodecProfile, VideoEncoderConfig, VulkanVideoBackend};
use pico_ipc::control::VirtualDisplayDesc;
use pico_ipc::shm::TrackingShmWriter;
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope, decode_ch1_event, encode_ch1_event};
use pico_protocol::messages::{DisplayResolution, SetDisplayResolutionRequest};

use crate::bitstream_verifier::LocalBitstreamVerifierSink;
use crate::harness::*;

// =============================================================================
// 测试 5：本机原生 Wayland `ext-image-copy-capture-v1` 零拷贝抓屏 + 缩放硬编 +
//         物理屏无损切分辨率（严禁改动宿主真实物理显示模式）+ `ffmpeg` 解码校验
// =============================================================================

#[test]
fn real_wayland_ext_image_copy_capture_lossless_resize_encode_e2e() {
    let _gpu_guard = GPU_E2E_LOCK.blocking_lock();
    if std::env::var_os("WAYLAND_DISPLAY").is_none() {
        eprintln!("[skip] 未检测到 $WAYLAND_DISPLAY，跳过 Wayland 桌面采集端到端测试");
        return;
    }
    let Ok(ctx) = VulkanGpuContext::new_default() else {
        eprintln!("[skip] 无可用 Vulkan GPU，跳过 Wayland 零拷贝编码端到端测试");
        return;
    };
    if ctx.video_encode_queue_family().is_none() {
        eprintln!("[skip] 当前 GPU 缺少 Vulkan Video 编码队列族");
        return;
    }
    if !LocalBitstreamVerifierSink::ffmpeg_available() {
        eprintln!("[skip] 缺少 ffmpeg，跳过解码校验");
        return;
    }

    let available_tiers = probe_wayland_capture_tiers_from_env();
    eprintln!("[wayland_capture] probed tiers={available_tiers:?}");
    if !available_tiers.contains(&DesktopCaptureTier::ExtImageCopyCapture) {
        eprintln!("[skip] 当前 Wayland 合成器未暴露 ext-image-copy-capture-v1");
        return;
    }

    // 1) 记录测试前真实宿主物理显示器状态，结束后严格核验全程未被篡改
    let before_displays = probe_physical_displays();
    assert!(!before_displays.is_empty());
    let primary_before = &before_displays[0];

    // 2) 自动选路打开 DesktopCaptureSource -> 必须命中 Tier 1 ext-image-copy-capture-v1 零拷贝
    let cap_cfg = DesktopCaptureConfig {
        connector_name: Some(primary_before.connector_name.clone()),
        strict_connector_match: false,
        paint_cursors: true,
        restore_token_path: None,
        slot_count: 2,
        cursor_observer: None,
    };
    let capture = DesktopCaptureSource::open_auto(ctx.clone(), &cap_cfg)
        .expect("自动选路打开原生 Wayland 桌面采集源失败");
    assert_eq!(
        capture.tier(),
        DesktopCaptureTier::ExtImageCopyCapture,
        "支持 ext-image-copy-capture-v1 的合成器必须第一优先命中 Tier 1"
    );

    let init_w = 1280u32;
    let init_h = 720u32;
    let preprocess = FramePreprocessPass::new(
        ctx.clone(),
        init_w,
        init_h,
        VideoCodecProfile::H264.required_input_format(),
    )
    .expect("创建桌面采集 FramePreprocessPass 失败");
    let encoder = VulkanVideoBackend::new(
        ctx.clone(),
        VideoEncoderConfig::new(VideoCodecProfile::H264, init_w, init_h, 60, 8_000_000),
    )
    .expect("创建桌面采集 VulkanVideoBackend 失败");
    let mut pipeline = DesktopStreamPipeline::new(capture, preprocess, Box::new(encoder));

    // 3) 抓取真实桌面帧并经 GPU 缩放编码至 1280x720 -> ffmpeg 解码核验
    let mut sink_initial = LocalBitstreamVerifierSink::new();
    let (meta1, pkt1) = pipeline
        .capture_and_encode_next(Duration::from_secs(3))
        .expect("Tier 1 首次桌面抓屏+硬编失败")
        .expect("Tier 1 首帧抓屏不应超时");
    assert_eq!(meta1.tier, DesktopCaptureTier::ExtImageCopyCapture);
    assert!(
        meta1.zero_copy,
        "ext-image-copy-capture-v1 应命中 DMA-BUF 零拷贝路径"
    );
    assert!(
        meta1.timestamp_ns.as_ns() > 0,
        "应提取有效 CLOCK_MONOTONIC 时间戳"
    );
    assert_eq!(meta1.source_width, primary_before.native_width);
    assert_eq!(meta1.source_height, primary_before.native_height);
    assert!(pkt1.is_keyframe);
    sink_initial.push(pkt1);

    // 尝试继续抓取第二帧（若静止桌面 300ms 内无像素更新，不阻塞，以首帧已验证解码）
    if let Ok(Some((_, pkt2))) = pipeline.capture_and_encode_next(Duration::from_millis(300)) {
        sink_initial.push(pkt2);
    }

    let decoded_init = sink_initial
        .verify_with_ffmpeg()
        .expect("初始 1280x720 桌面码流 ffmpeg 解码失败");
    eprintln!(
        "[wayland_ext_capture] initial source={}x{} zero_copy={} damage_rects={} -> encoded={} pkts ({} bytes), decoded={} frames {}x{} pix_fmt={}",
        meta1.source_width,
        meta1.source_height,
        meta1.zero_copy,
        meta1.damage_rects.len(),
        sink_initial.packet_count(),
        sink_initial.total_bytes(),
        decoded_init.frames.len(),
        decoded_init.decoded_width,
        decoded_init.decoded_height,
        decoded_init.decoded_pix_fmt
    );
    assert_eq!(decoded_init.decoded_width, init_w);
    assert_eq!(decoded_init.decoded_height, init_h);
    assert_non_blank_desktop_frame(&decoded_init.frames[0], "wayland-ext-1280x720");

    // 4) 触发真实 Ch1 线缆 SetDisplayResolutionRequest 切到 960x540 -> 验证三帧时序、scale=1.0 与热更新编码
    let resized_w = 960u32;
    let resized_h = 540u32;
    let gate = Arc::new(MediaSessionGate::new());
    let grant = gate.grant();
    let shm_writer = Arc::new(
        TrackingShmWriter::create(&format!("pico-m2a-wl-resize-{}", std::process::id())).unwrap(),
    );
    let mut auth_session = AuthorizedSession::new(
        "M2A-Test-HMD".to_owned(),
        "127.0.0.1".to_owned(),
        grant,
        shm_writer,
    )
    .with_physical_displays(before_displays.clone());
    let req = SetDisplayResolutionRequest {
        request_id: "m2a-phys-resize-01".to_owned(),
        display_id: primary_before.display_id.clone(),
        resolution: Some(DisplayResolution {
            width: resized_w as f32,
            height: resized_h as f32,
            scale: 2.0, // 客户端即使传非 1.0，服务端线缆规范仍须规范化为 1.0
        }),
    };
    let (wire_events, resize_opt) = auth_session.handle_set_display_resolution(&req);
    assert_eq!(
        wire_events.len(),
        2,
        "物理屏切分辨率必须发出 SetDisplayResolutionResponse + UpdateDisplayLayoutEvent"
    );

    // 经过真实 Ch1 线缆编解码验证契约零偏差
    let encoded_resp = encode_ch1_event(&wire_events[0]);
    let decoded_resp = decode_ch1_event(&encoded_resp).unwrap();
    match decoded_resp {
        Ch1EventEnvelope::Auth(AuthCh1Event::SetDisplayResolutionResponse(r)) => {
            assert_eq!(r.request_id, "m2a-phys-resize-01");
            assert_eq!(r.result.unwrap().result_code, 0);
            let res = r.resolution.unwrap();
            assert_eq!(res.width as u32, resized_w);
            assert_eq!(res.height as u32, resized_h);
            assert!((res.scale - 1.0).abs() < f64::EPSILON);
        }
        other => panic!("首帧期望 SetDisplayResolutionResponse，实际={other:?}"),
    }

    let encoded_layout = encode_ch1_event(&wire_events[1]);
    let decoded_layout = decode_ch1_event(&encoded_layout).unwrap();
    match decoded_layout {
        Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDisplayLayout(ev)) => {
            assert_eq!(ev.display_info.len(), 1);
            let cur = ev.display_info[0].current_resolution.as_ref().unwrap();
            assert_eq!(cur.width as u32, resized_w);
            assert_eq!(cur.height as u32, resized_h);
            assert!((cur.scale - 1.0).abs() < f64::EPSILON);
        }
        other => panic!("次帧期望 UpdateDisplayLayoutEvent，实际={other:?}"),
    }

    let resize = resize_opt.expect("物理屏切分辨率必须产出 PhysicalStreamResize 管线事件");
    assert_eq!(resize.display_id, primary_before.display_id);
    assert_eq!((resize.width, resize.height), (resized_w, resized_h));

    // 热更新管线目标分辨率（绝不修改宿主合成器物理输出！）并重新抓帧编码
    // 为了在静止桌面下稳定拿到新会话首帧，重新打开 Tier 1 采集源绑定到新分辨率的预处理与编码器
    pipeline
        .reconfigure_stream_resolution(resize.width, resize.height)
        .expect("无损串流切分辨率热更新失败");
    assert_eq!(pipeline.stream_resolution(), (resized_w, resized_h));

    let fresh_cap = DesktopCaptureSource::open_tier(
        ctx.clone(),
        DesktopCaptureTier::ExtImageCopyCapture,
        &cap_cfg,
    )
    .expect("切分辨率后重新拉取首帧失败");
    let mut fresh_cap = fresh_cap;
    let frame_after = fresh_cap
        .capture_next_frame(Duration::from_secs(3))
        .expect("切分辨率后抓屏失败")
        .expect("切分辨率后首帧不应超时");
    assert!(frame_after.is_zero_copy());
    let pkt_resized = pipeline
        .encode_captured_frame(frame_after)
        .expect("切分辨率后硬编失败");
    assert!(pkt_resized.is_keyframe);
    let mut sink_resized = LocalBitstreamVerifierSink::new();
    sink_resized.push(pkt_resized);
    let decoded_resized = sink_resized
        .verify_with_ffmpeg()
        .expect("热更新 960x540 后 ffmpeg 解码失败");
    assert_eq!(decoded_resized.decoded_width, resized_w);
    assert_eq!(decoded_resized.decoded_height, resized_h);
    assert_non_blank_desktop_frame(&decoded_resized.frames[0], "wayland-ext-960x540");

    // 5) 顺带验证第二优先级 `zwlr-screencopy-v1` 在本机也能正常工作
    if available_tiers.contains(&DesktopCaptureTier::WlrScreencopy) {
        let mut wlr_cap = DesktopCaptureSource::open_tier(
            ctx.clone(),
            DesktopCaptureTier::WlrScreencopy,
            &cap_cfg,
        )
        .expect("Tier 2 zwlr-screencopy-v1 打开失败");
        let wlr_frame = wlr_cap
            .capture_next_frame(Duration::from_secs(3))
            .expect("Tier 2 抓帧失败")
            .expect("Tier 2 抓帧不应超时");
        eprintln!(
            "[wayland_wlr_screencopy] captured {}x{} zero_copy={} ts={}",
            wlr_frame.width,
            wlr_frame.height,
            wlr_frame.is_zero_copy(),
            wlr_frame.timestamp_ns.as_ns()
        );
        assert_eq!(wlr_frame.width, primary_before.native_width);
        assert_eq!(wlr_frame.height, primary_before.native_height);
    }

    // 6) 最终严格核验宿主真实物理显示器模式全程未被篡改！
    let after_displays = probe_physical_displays();
    assert_eq!(after_displays.len(), before_displays.len());
    assert_eq!(after_displays[0].native_width, primary_before.native_width);
    assert_eq!(
        after_displays[0].native_height,
        primary_before.native_height
    );
    assert_eq!(after_displays[0].refresh_hz, primary_before.refresh_hz);
    eprintln!(
        "[host_display_integrity] verified physical output unchanged: {}x{}@{}Hz",
        after_displays[0].native_width,
        after_displays[0].native_height,
        after_displays[0].refresh_hz
    );
}

// =============================================================================
// 测试 6：无 GPU / 无 Wayland 隔离降级与单元测试
// =============================================================================

#[test]
fn isolated_headless_physical_display_virtual_dedup_and_restore_token_tests() {
    // 1) 纯无头环境（无 Wayland、无 DRM 目录）物理显示器安全确定性兜底
    let empty_dir = tempfile::tempdir().unwrap();
    let headless = probe_physical_displays_from(None, empty_dir.path());
    assert_eq!(headless.len(), 1);
    assert_eq!(headless[0], PhysicalDisplayInfo::headless_fallback());
    let wire_h = headless[0].to_wire_display_info();
    assert!((wire_h.current_resolution.as_ref().unwrap().scale - 1.0).abs() < f64::EPSILON);

    // 2) 模拟 DRM sysfs 目录去重降序解析（仅 DRM，无 Wayland）
    let drm_dir = empty_dir.path().join("drm");
    let dp1 = drm_dir.join("card0-DP-1");
    fs::create_dir_all(&dp1).unwrap();
    fs::write(dp1.join("status"), "connected\n").unwrap();
    fs::write(
        dp1.join("modes"),
        "1920x1080\n3840x2160\n2560x1440\n3840x2160\n1920x1080i\n",
    )
    .unwrap();
    let hdmi_disc = drm_dir.join("card0-HDMI-A-1");
    fs::create_dir_all(&hdmi_disc).unwrap();
    fs::write(hdmi_disc.join("status"), "disconnected\n").unwrap();
    fs::write(hdmi_disc.join("modes"), "1280x720\n").unwrap();

    let probed = probe_physical_displays_from(None, &drm_dir);
    assert_eq!(probed.len(), 1);
    assert_eq!(probed[0].connector_name, "DP-1");
    // DRM sysfs modes 首行代表当前优选默认模式（1920x1080），线缆列表按像素面积去重降序排列
    assert_eq!(
        (probed[0].native_width, probed[0].native_height),
        (1920, 1080)
    );
    let wire_drm = probed[0].to_wire_display_info();
    let wh_list: Vec<(u32, u32)> = wire_drm
        .resolution_list
        .iter()
        .map(|r| (r.width as u32, r.height as u32))
        .collect();
    assert_eq!(wh_list, vec![(3840, 2160), (2560, 1440), (1920, 1080)]);

    // 3) VirtualDisplayRecord::to_wire_display_info 去重检查（不再含重复 2560x1440）
    let vrec = VirtualDisplayRecord {
        desc: VirtualDisplayDesc {
            display_id: "pico_virt_0".to_owned(),
            width: 2560,
            height: 1440,
            frame_rate: 90,
            position_x: 0,
            position_y: 0,
            rotation: 0,
        },
        display_name: "PICODisplay0".to_owned(),
    };
    let vwire = vrec.to_wire_display_info();
    let v_wh: Vec<(u32, u32)> = vwire
        .resolution_list
        .iter()
        .map(|r| (r.width as u32, r.height as u32))
        .collect();
    let mut unique = v_wh.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(
        v_wh.len(),
        unique.len(),
        "VirtualDisplayRecord::to_wire_display_info 不应包含重复模式: {v_wh:?}"
    );
    assert!(v_wh.contains(&(2560, 1440)));

    // 4) RestoreTokenStore 在临时隔离目录下持久化读写与清除（绝不写 ~/.config）
    let tok_path = empty_dir.path().join("nested").join("screencast_token");
    let store = RestoreTokenStore::new(&tok_path);
    assert_eq!(store.load(), None);
    store.save("token-alpha-001").unwrap();
    assert_eq!(store.load().as_deref(), Some("token-alpha-001"));
    store.save("token-beta-002").unwrap();
    assert_eq!(store.load().as_deref(), Some("token-beta-002"));
    store.clear().unwrap();
    assert_eq!(store.load(), None);

    // 5) DRM FourCC -> Vulkan 格式映射校验
    assert_eq!(
        map_drm_fourcc_to_vk_format(DRM_FORMAT_XRGB8888),
        Some((vk::Format::B8G8R8A8_UNORM, false))
    );
    assert_eq!(
        map_drm_fourcc_to_vk_format(DRM_FORMAT_ARGB8888),
        Some((vk::Format::B8G8R8A8_UNORM, false))
    );
    assert_eq!(
        map_drm_fourcc_to_vk_format(DRM_FORMAT_XBGR8888),
        Some((vk::Format::R8G8B8A8_UNORM, false))
    );
}

// =============================================================================
// 测试 10（P1-4 回归）：PipeWire DMA-BUF modifier EnumFormat Pod、解析与 Buffers dataType 选择
// =============================================================================

#[test]
fn pipewire_enum_format_modifier_pods_and_buffer_datatype_selection() {
    use pipewire::spa::buffer::DataType;
    use pipewire::spa::param::ParamType;
    use pipewire::spa::param::format::{FormatProperties, MediaSubtype, MediaType};
    use pipewire::spa::param::video::VideoFormat;
    use pipewire::spa::pod::deserialize::PodDeserializer;
    use pipewire::spa::pod::serialize::PodSerializer;
    use pipewire::spa::pod::{ChoiceValue, Object, Pod, Property, PropertyFlags, Value};
    use pipewire::spa::sys::{
        SPA_PARAM_BUFFERS_dataType, SPA_POD_PROP_FLAG_DONT_FIXATE, SPA_POD_PROP_FLAG_MANDATORY,
    };
    use pipewire::spa::utils::{Choice, ChoiceEnum, Fraction, Id, Rectangle, SpaTypes};

    let mod_tiled: u64 = 0x0300_0000_0060_6014;
    let mod_linear: u64 = 0;

    // 1) 校验生成的 DMA-BUF + SHM 双 SPA_PARAM_EnumFormat Pod 二进制结构
    let offers = vec![PipeWireFormatOffer {
        format: VideoFormat::BGRx,
        modifiers: vec![mod_tiled, mod_linear],
    }];
    let pods = build_pipewire_enum_format_pods(&offers).expect("构建 EnumFormat Pods 失败");
    assert_eq!(pods.len(), 2, "应先输出 DMA-BUF Pod，再追加 SHM 兜底 Pod");

    // Pod 0：DMA-BUF Pod 必须包含 MANDATORY | DONT_FIXATE 的 VideoModifier SPA_CHOICE_Enum
    let (_, val0) = PodDeserializer::deserialize_any_from(&pods[0]).expect("反序列化 Pod 0 失败");
    let Value::Object(obj0) = val0 else {
        panic!("Pod 0 应为 SPA Object");
    };
    assert_eq!(obj0.type_, SpaTypes::ObjectParamFormat.as_raw());
    assert_eq!(obj0.id, ParamType::EnumFormat.as_raw());
    let mod_prop0 = obj0
        .properties
        .iter()
        .find(|p| p.key == FormatProperties::VideoModifier.as_raw())
        .expect("Pod 0 必须携带 SPA_FORMAT_VIDEO_modifier 属性");
    assert_eq!(
        mod_prop0.flags.bits() & (SPA_POD_PROP_FLAG_MANDATORY | SPA_POD_PROP_FLAG_DONT_FIXATE),
        SPA_POD_PROP_FLAG_MANDATORY | SPA_POD_PROP_FLAG_DONT_FIXATE,
        "VideoModifier 必须同时带 MANDATORY 与 DONT_FIXATE 标志"
    );
    match &mod_prop0.value {
        Value::Choice(ChoiceValue::Long(Choice(
            _,
            ChoiceEnum::Enum {
                default,
                alternatives,
            },
        ))) => {
            assert_eq!(*default as u64, mod_tiled);
            let parsed_mods: Vec<u64> = alternatives.iter().map(|&v| v as u64).collect();
            assert_eq!(parsed_mods, vec![mod_tiled, mod_linear]);
        }
        other => panic!("VideoModifier 应为 SPA_CHOICE_Enum 64-bit Long，实际={other:?}"),
    }

    // Pod 1：SHM 兜底 Pod 不得包含 VideoModifier
    let (_, val1) = PodDeserializer::deserialize_any_from(&pods[1]).expect("反序列化 Pod 1 失败");
    let Value::Object(obj1) = val1 else {
        panic!("Pod 1 应为 SPA Object");
    };
    assert!(
        obj1.properties
            .iter()
            .all(|p| p.key != FormatProperties::VideoModifier.as_raw()),
        "SHM 兜底 Pod 不应携带 VideoModifier"
    );

    // 2) 校验 `parse_pipewire_negotiated_format_pod` 对含固定 modifier / 待 fixation / 无 modifier 的解析
    let build_negotiated_pod =
        |fmt: VideoFormat, w: u32, h: u32, modifier_prop: Option<Property>| {
            let mut props = vec![
                Property {
                    key: FormatProperties::MediaType.as_raw(),
                    flags: PropertyFlags::empty(),
                    value: Value::Id(Id(MediaType::Video.as_raw())),
                },
                Property {
                    key: FormatProperties::MediaSubtype.as_raw(),
                    flags: PropertyFlags::empty(),
                    value: Value::Id(Id(MediaSubtype::Raw.as_raw())),
                },
                Property {
                    key: FormatProperties::VideoFormat.as_raw(),
                    flags: PropertyFlags::empty(),
                    value: Value::Id(Id(fmt.as_raw())),
                },
                Property {
                    key: FormatProperties::VideoSize.as_raw(),
                    flags: PropertyFlags::empty(),
                    value: Value::Rectangle(Rectangle {
                        width: w,
                        height: h,
                    }),
                },
                Property {
                    key: FormatProperties::VideoFramerate.as_raw(),
                    flags: PropertyFlags::empty(),
                    value: Value::Fraction(Fraction { num: 60, denom: 1 }),
                },
            ];
            if let Some(m) = modifier_prop {
                props.push(m);
            }
            let obj = Object {
                type_: SpaTypes::ObjectParamFormat.as_raw(),
                id: ParamType::Format.as_raw(),
                properties: props,
            };
            PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(obj))
                .unwrap()
                .0
                .into_inner()
        };

    let dmabuf_fixed_bytes = build_negotiated_pod(
        VideoFormat::BGRx,
        1920,
        1080,
        Some(Property {
            key: FormatProperties::VideoModifier.as_raw(),
            flags: PropertyFlags::MANDATORY,
            value: Value::Long(mod_tiled as i64),
        }),
    );
    let parsed_fixed =
        parse_pipewire_negotiated_format_pod(Pod::from_bytes(&dmabuf_fixed_bytes).unwrap())
            .expect("含固定 VideoModifier 的 Format Pod 解析失败");
    assert_eq!((parsed_fixed.width, parsed_fixed.height), (1920, 1080));
    assert_eq!(parsed_fixed.vk_format, vk::Format::B8G8R8A8_UNORM);
    assert_eq!(parsed_fixed.negotiated_modifier, Some(mod_tiled));
    assert!(!parsed_fixed.needs_modifier_fixation);

    let dmabuf_unfixated_bytes = build_negotiated_pod(
        VideoFormat::BGRx,
        1920,
        1080,
        Some(Property {
            key: FormatProperties::VideoModifier.as_raw(),
            flags: PropertyFlags::from_bits_retain(
                SPA_POD_PROP_FLAG_MANDATORY | SPA_POD_PROP_FLAG_DONT_FIXATE,
            ),
            value: Value::Choice(ChoiceValue::Long(Choice(
                pipewire::spa::utils::ChoiceFlags::empty(),
                ChoiceEnum::Enum {
                    default: mod_tiled as i64,
                    alternatives: vec![mod_tiled as i64, mod_linear as i64],
                },
            ))),
        }),
    );
    let parsed_unfixated =
        parse_pipewire_negotiated_format_pod(Pod::from_bytes(&dmabuf_unfixated_bytes).unwrap())
            .expect("带 DONT_FIXATE modifier 集合的 Format Pod 解析失败");
    assert!(parsed_unfixated.needs_modifier_fixation);
    assert_eq!(parsed_unfixated.negotiated_modifier, Some(mod_tiled));

    let shm_only_bytes = build_negotiated_pod(VideoFormat::RGBA, 1280, 720, None);
    let parsed_shm =
        parse_pipewire_negotiated_format_pod(Pod::from_bytes(&shm_only_bytes).unwrap())
            .expect("不含 VideoModifier 的 SHM Format Pod 解析失败");
    assert_eq!((parsed_shm.width, parsed_shm.height), (1280, 720));
    assert_eq!(parsed_shm.vk_format, vk::Format::R8G8B8A8_UNORM);
    assert_eq!(parsed_shm.negotiated_modifier, None);
    assert!(!parsed_shm.needs_modifier_fixation);

    // 3) 校验 `build_pipewire_buffers_param_pod(use_dmabuf)` 的 SPA_PARAM_BUFFERS_dataType 掩码
    let extract_datatype_mask = |bytes: &[u8]| -> i32 {
        let (_, val) = PodDeserializer::deserialize_any_from(bytes).unwrap();
        let Value::Object(obj) = val else {
            panic!("Buffers Pod 应为 SPA Object");
        };
        assert_eq!(obj.type_, SpaTypes::ObjectParamBuffers.as_raw());
        assert_eq!(obj.id, ParamType::Buffers.as_raw());
        let prop = obj
            .properties
            .iter()
            .find(|p| p.key == SPA_PARAM_BUFFERS_dataType)
            .expect("缺少 SPA_PARAM_BUFFERS_dataType");
        match &prop.value {
            Value::Choice(ChoiceValue::Int(Choice(_, ChoiceEnum::Flags { default, .. }))) => {
                *default
            }
            other => panic!("dataType 应为 Flags Int Choice，实际={other:?}"),
        }
    };

    let mask_dmabuf = extract_datatype_mask(&build_pipewire_buffers_param_pod(true).unwrap());
    assert_eq!(mask_dmabuf, 1i32 << DataType::DmaBuf.as_raw());

    let mask_shm = extract_datatype_mask(&build_pipewire_buffers_param_pod(false).unwrap());
    assert_eq!(
        mask_shm,
        (1i32 << DataType::MemFd.as_raw()) | (1i32 << DataType::MemPtr.as_raw())
    );
    eprintln!(
        "[p1_4_pipewire_pods] verified DMA-BUF+SHM EnumFormat pods, modifier parser, buffers mask dmabuf=0x{mask_dmabuf:x} shm=0x{mask_shm:x}"
    );
}
