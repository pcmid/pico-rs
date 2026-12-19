use std::ffi::CStr;
use std::mem::transmute;
use std::ptr;

use openxr_sys::Handle as _;
use openxr_sys::{
    ApplicationInfo, CURRENT_API_VERSION, CURRENT_LOADER_RUNTIME_VERSION, FormFactor, HandEXT,
    HandJointLocationEXT, HandJointLocationsEXT, HandJointsLocateInfoEXT, HandTrackerCreateInfoEXT,
    HandTrackerEXT, Instance, InstanceCreateFlags, InstanceCreateInfo, NegotiateLoaderInfo,
    NegotiateRuntimeRequest, ReferenceSpaceCreateInfo, ReferenceSpaceType, Result as XrResult,
    Session, SessionBeginInfo, SessionCreateFlags, SessionCreateInfo, Space, SpaceLocation,
    SystemGetInfo, SystemId, Time, Version, View, ViewConfigurationType, ViewLocateInfo, ViewState,
    pfn,
};
use pico_ipc::runtime_dir::ENV_RUNTIME_DIR;
use pico_ipc::shm::HAND_JOINT_COUNT;
use pico_ipc::time::MonotonicNs;
use std::ffi::c_char;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use crate::bitstream_verifier::codec_ffmpeg_demuxer_name;
use bytes::BytesMut;
use openxr_sys::{Posef as XrPosef, Quaternionf, Vector3f};
use pico_agent::video_encoder::VideoCodecProfile;
use pico_ipc::control::{ControlServerMessage, encode_control_frame, try_decode_control_frame};
use pico_protocol::media::ANNEX_B_START_CODE_4;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

/// 校验剥离 60B 包头后的 HEVC/H.264 Annex-B 码流可被外部 `ffprobe` + `ffmpeg -v error -xerror` 完整解码。
pub(crate) fn verify_bitstream_with_ffprobe_and_ffmpeg(
    bitstream: &[u8],
    demuxer: &str,
    expected_codec: &str,
    expected_width: u32,
    expected_height: u32,
    expected_min_frames: usize,
) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let file_path = dir.path().join(format!("stream.{demuxer}"));
    fs::write(&file_path, bitstream).unwrap();

    // 1) ffprobe 校验编解码器、宽高
    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-f",
            demuxer,
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_name,width,height",
            "-of",
            "csv=p=0",
        ])
        .arg(&file_path)
        .output()
        .expect("执行 ffprobe 失败");
    assert!(
        probe.status.success(),
        "ffprobe 失败: {}",
        String::from_utf8_lossy(&probe.stderr)
    );
    let stdout = String::from_utf8_lossy(&probe.stdout).trim().to_owned();
    let expected_csv = format!("{expected_codec},{expected_width},{expected_height}");
    assert_eq!(
        stdout, expected_csv,
        "ffprobe 解析流规格与预期不一致: actual={stdout:?}, expected={expected_csv:?}"
    );

    // 2) ffmpeg 严格零错误全帧解码为 rawvideo，统计解码帧数
    let decode = Command::new("ffmpeg")
        .args(["-v", "error", "-xerror", "-f", demuxer, "-i"])
        .arg(&file_path)
        .args(["-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("执行 ffmpeg 失败");
    assert!(
        decode.status.success(),
        "ffmpeg 严格解码失败: {}",
        String::from_utf8_lossy(&decode.stderr)
    );
    assert!(
        decode.stderr.is_empty(),
        "ffmpeg 输出非空 stderr: {}",
        String::from_utf8_lossy(&decode.stderr)
    );
    let frame_bytes = (expected_width as usize) * (expected_height as usize) * 3;
    let decoded_frames = decode.stdout.len() / frame_bytes;
    assert!(
        decoded_frames >= expected_min_frames,
        "ffmpeg 实解帧数不足: got={decoded_frames}, expected>={expected_min_frames}"
    );
    decode.stdout[..frame_bytes].to_vec()
}

pub(crate) fn assert_quadrant_and_bottom_padding(
    rgb24: &[u8],
    coded_w: u32,
    coded_h: u32,
    visible_h: u32,
    label: &str,
) {
    let px = |x: u32, y: u32| -> (u8, u8, u8) {
        let off = ((y as usize) * (coded_w as usize) + (x as usize)) * 3;
        (rgb24[off], rgb24[off + 1], rgb24[off + 2])
    };
    let tl = px(coded_w / 4, visible_h / 4);
    let tr = px(coded_w * 3 / 4, visible_h / 4);
    let bl = px(coded_w / 4, visible_h * 3 / 4);
    let br = px(coded_w * 3 / 4, visible_h * 3 / 4);
    assert!(tl.0 > 160 && tl.1 < 90, "[{label}] 左上红象限异常: {tl:?}");
    assert!(tr.1 > 160 && tr.0 < 90, "[{label}] 右上绿象限异常: {tr:?}");
    assert!(bl.2 > 160 && bl.0 < 90, "[{label}] 左下蓝象限异常: {bl:?}");
    assert!(
        br.0 > 160 && br.1 > 160 && br.2 < 90,
        "[{label}] 右下黄象限异常: {br:?}"
    );
    if coded_h > visible_h {
        let pad_y = visible_h + (coded_h - visible_h) / 2;
        let pad = px(coded_w / 2, pad_y);
        assert!(
            pad.0 < 24 && pad.1 < 24 && pad.2 < 24,
            "[{label}] 底部 64px 对齐填充行应为纯黑 (y={pad_y}): {pad:?}"
        );
    }
}

pub(crate) fn contains_hevc_idr_nal(bitstream: &[u8]) -> bool {
    bitstream.windows(6).any(|w| {
        if w[0..4] != ANNEX_B_START_CODE_4 {
            return false;
        }
        let nal_type = (w[4] >> 1) & 0x3F;
        nal_type == 19 || nal_type == 20
    })
}

pub(crate) fn contains_h264_idr_nal(bitstream: &[u8]) -> bool {
    bitstream.windows(5).any(|w| {
        if w[0..4] != ANNEX_B_START_CODE_4 {
            return false;
        }
        let nal_type = w[4] & 0x1F;
        nal_type == 5
    })
}

pub(crate) fn probe_bitstream_r_frame_rate(bitstream: &[u8], demuxer: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    let file_path = dir.path().join(format!("stream_fps.{demuxer}"));
    fs::write(&file_path, bitstream).unwrap();
    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-f",
            demuxer,
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=r_frame_rate",
            "-of",
            "csv=p=0",
        ])
        .arg(&file_path)
        .output()
        .expect("执行 ffprobe 查询帧率失败");
    assert!(
        probe.status.success(),
        "ffprobe 查询帧率失败: {}",
        String::from_utf8_lossy(&probe.stderr)
    );
    String::from_utf8_lossy(&probe.stdout).trim().to_owned()
}

/// 经 `ffmpeg -bsf:v trace_headers` 直接从 Annex-B SPS VUI 核验 `num_units_in_tick` 与 `time_scale` 精确数值。
pub(crate) fn assert_sps_vui_timing_matches(
    bitstream: &[u8],
    profile: VideoCodecProfile,
    expected_fps: u32,
) {
    let demuxer = codec_ffmpeg_demuxer_name(profile);
    let dir = tempfile::tempdir().unwrap();
    let file_path = dir.path().join(format!("stream_vui.{demuxer}"));
    fs::write(&file_path, bitstream).unwrap();
    let out = Command::new("ffmpeg")
        .args(["-v", "info", "-f", demuxer, "-i"])
        .arg(&file_path)
        .args(["-c", "copy", "-bsf:v", "trace_headers", "-f", "null", "-"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("执行 ffmpeg trace_headers 失败");
    assert!(
        out.status.success(),
        "ffmpeg trace_headers 失败: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let trace = String::from_utf8_lossy(&out.stderr);
    let (units_key, scale_key, expected_scale) = match profile {
        VideoCodecProfile::H264 => ("num_units_in_tick", "time_scale", expected_fps * 2),
        VideoCodecProfile::Hevc8Bit | VideoCodecProfile::Hevc10Bit => {
            ("vui_num_units_in_tick", "vui_time_scale", expected_fps)
        }
    };
    let extract_val = |key: &str| -> Option<u32> {
        trace.lines().find_map(|line| {
            let after_key = line.split(key).nth(1)?;
            let eq = after_key.split('=').nth(1)?.trim();
            eq.parse::<u32>().ok()
        })
    };
    assert_eq!(
        extract_val(units_key),
        Some(1),
        "{profile:?} SPS VUI {units_key} 必须为 1"
    );
    assert_eq!(
        extract_val(scale_key),
        Some(expected_scale),
        "{profile:?} SPS VUI {scale_key} 必须为 {expected_scale} (fps={expected_fps})"
    );
}

pub(crate) fn infer_target_dir_from_exe(exe: &Path) -> Option<PathBuf> {
    for anc in exe.ancestors() {
        if anc
            .file_name()
            .is_some_and(|n| n == "debug" || n == "release")
        {
            return anc.parent().map(Path::to_path_buf);
        }
    }
    None
}

pub(crate) fn locate_or_build_cdylib() -> PathBuf {
    let exe = std::env::current_exe().expect("无法获取当前测试可执行文件路径");
    let find_existing = || -> Vec<(SystemTime, PathBuf)> {
        let mut out = Vec::new();
        let mut roots: Vec<PathBuf> = exe.ancestors().skip(1).map(Path::to_path_buf).collect();
        if let Some(tdir) = infer_target_dir_from_exe(&exe) {
            roots.push(tdir.join("debug"));
            roots.push(tdir.join("release"));
        }
        for root in roots {
            let direct = root.join("libopenxr_pico.so");
            if direct.is_file()
                && let Ok(meta) = fs::metadata(&direct)
                && let Ok(mt) = meta.modified()
            {
                out.push((mt, direct));
            }
        }
        out
    };
    let mut found = find_existing();
    if found.is_empty() {
        let target_dir = infer_target_dir_from_exe(&exe)
            .or_else(|| std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from))
            .unwrap_or_else(|| {
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("../..")
                    .join("target")
            });
        let status = Command::new("cargo")
            .args(["build", "-p", "pico-openxr", "--lib"])
            .env("CARGO_TARGET_DIR", &target_dir)
            .status()
            .expect("构建 libopenxr_pico.so 失败");
        assert!(status.success(), "构建 libopenxr_pico.so 返回非零");
        found = find_existing();
    }
    found.sort_by_key(|a| std::cmp::Reverse(a.0));
    found
        .into_iter()
        .next()
        .expect("未找到 libopenxr_pico.so")
        .1
}

pub(crate) fn fixed_cstr<const N: usize>(s: &str) -> [c_char; N] {
    let mut buf = [0 as c_char; N];
    for (i, b) in s.bytes().take(N.saturating_sub(1)).enumerate() {
        buf[i] = b as c_char;
    }
    buf
}

pub(crate) fn identity_xr_pose() -> XrPosef {
    XrPosef {
        orientation: Quaternionf {
            x: 0.0,
            y: 0.0,
            z: 0.0,
            w: 1.0,
        },
        position: Vector3f {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        },
    }
}

pub(crate) async fn write_gui_frame<T: serde::Serialize>(stream: &mut UnixStream, msg: &T) {
    let bytes = encode_control_frame(msg).unwrap();
    stream.write_all(&bytes).await.unwrap();
    stream.flush().await.unwrap();
}

pub(crate) async fn read_gui_frame(
    stream: &mut UnixStream,
    buf: &mut BytesMut,
) -> ControlServerMessage {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(msg) = try_decode_control_frame::<ControlServerMessage>(buf).unwrap() {
                return msg;
            }
            let n = stream.read_buf(buf).await.unwrap();
            assert!(n > 0, "gui.sock 对端断开");
        }
    })
    .await
    .expect("等待 gui.sock 消息超时")
}

/// 通过真实编译的 `libopenxr_pico.so` 验证标准 OpenXR C ABI（FOV、双目视图、6DoF 位姿与 26 关节手势）。
pub(crate) fn verify_openxr_cdylib_tracking_abi(
    oxr_rt_dir: PathBuf,
    hmd_pos: [f32; 3],
    local_floor_height: f32,
    fov_rad_l: [f32; 4],
    fov_rad_r: [f32; 4],
) {
    let cdylib_path = locate_or_build_cdylib();
    let prev_rt = std::env::var_os(ENV_RUNTIME_DIR);
    let prev_sock = std::env::var_os("PICO_OPENXR_SOCKET");
    unsafe {
        std::env::remove_var("PICO_OPENXR_SOCKET");
        std::env::set_var(ENV_RUNTIME_DIR, &oxr_rt_dir);
    }

    let lib = unsafe { libloading::Library::new(&cdylib_path) }.unwrap();
    let negotiate: libloading::Symbol<'_, pfn::NegotiateLoaderRuntimeInterface> =
        unsafe { lib.get(b"xrNegotiateLoaderRuntimeInterface\0") }.unwrap();

    let loader_info = NegotiateLoaderInfo {
        struct_type: NegotiateLoaderInfo::TYPE,
        struct_version: NegotiateLoaderInfo::VERSION,
        struct_size: std::mem::size_of::<NegotiateLoaderInfo>(),
        min_interface_version: 1,
        max_interface_version: CURRENT_LOADER_RUNTIME_VERSION as u32,
        min_api_version: Version::new(1, 0, 0),
        max_api_version: CURRENT_API_VERSION,
    };
    let mut runtime_req = NegotiateRuntimeRequest {
        struct_type: NegotiateRuntimeRequest::TYPE,
        struct_version: NegotiateRuntimeRequest::VERSION,
        struct_size: std::mem::size_of::<NegotiateRuntimeRequest>(),
        runtime_interface_version: 0,
        runtime_api_version: Version::from_raw(0),
        get_instance_proc_addr: None,
    };
    assert_eq!(
        unsafe { negotiate(&raw const loader_info, &raw mut runtime_req) },
        XrResult::SUCCESS
    );
    let gipa = runtime_req.get_instance_proc_addr.unwrap();

    macro_rules! load_pfn {
        ($inst:expr, $name:literal, $ty:ty) => {{
            let mut fn_ptr: Option<pfn::VoidFunction> = None;
            let cname = CStr::from_bytes_with_nul(concat!($name, "\0").as_bytes()).unwrap();
            let rc = unsafe { gipa($inst, cname.as_ptr(), &raw mut fn_ptr) };
            assert_eq!(rc, XrResult::SUCCESS, "加载 {} 失败", $name);
            unsafe { transmute::<pfn::VoidFunction, $ty>(fn_ptr.unwrap()) }
        }};
    }

    let xr_create_instance = load_pfn!(Instance::NULL, "xrCreateInstance", pfn::CreateInstance);
    let ext_names = [
        c"XR_MND_headless".as_ptr(),
        c"XR_EXT_hand_tracking".as_ptr(),
    ];
    let inst_ci = InstanceCreateInfo {
        ty: InstanceCreateInfo::TYPE,
        next: ptr::null(),
        create_flags: InstanceCreateFlags::EMPTY,
        application_info: ApplicationInfo {
            application_name: fixed_cstr("m2b-oxr-e2e"),
            application_version: 1,
            engine_name: fixed_cstr("pico-rs"),
            engine_version: 1,
            api_version: Version::new(1, 0, 34),
        },
        enabled_api_layer_count: 0,
        enabled_api_layer_names: ptr::null(),
        enabled_extension_count: ext_names.len() as u32,
        enabled_extension_names: ext_names.as_ptr(),
    };
    let mut inst = Instance::NULL;
    assert_eq!(
        unsafe { xr_create_instance(&raw const inst_ci, &raw mut inst) },
        XrResult::SUCCESS
    );

    let xr_get_system = load_pfn!(inst, "xrGetSystem", pfn::GetSystem);
    let xr_create_session = load_pfn!(inst, "xrCreateSession", pfn::CreateSession);
    let xr_begin_session = load_pfn!(inst, "xrBeginSession", pfn::BeginSession);
    let xr_create_ref_space = load_pfn!(inst, "xrCreateReferenceSpace", pfn::CreateReferenceSpace);
    let xr_locate_space = load_pfn!(inst, "xrLocateSpace", pfn::LocateSpace);
    let xr_locate_views = load_pfn!(inst, "xrLocateViews", pfn::LocateViews);
    let xr_create_hand_tracker =
        load_pfn!(inst, "xrCreateHandTrackerEXT", pfn::CreateHandTrackerEXT);
    let xr_locate_hand_joints = load_pfn!(inst, "xrLocateHandJointsEXT", pfn::LocateHandJointsEXT);
    let xr_destroy_instance = load_pfn!(inst, "xrDestroyInstance", pfn::DestroyInstance);

    let mut sys_id = SystemId::NULL;
    let sys_info = SystemGetInfo {
        ty: SystemGetInfo::TYPE,
        next: ptr::null(),
        form_factor: FormFactor::HEAD_MOUNTED_DISPLAY,
    };
    assert_eq!(
        unsafe { xr_get_system(inst, &raw const sys_info, &raw mut sys_id) },
        XrResult::SUCCESS
    );

    let sess_ci = SessionCreateInfo {
        ty: SessionCreateInfo::TYPE,
        next: ptr::null(),
        create_flags: SessionCreateFlags::EMPTY,
        system_id: sys_id,
    };
    let mut sess = Session::NULL;
    assert_eq!(
        unsafe { xr_create_session(inst, &raw const sess_ci, &raw mut sess) },
        XrResult::SUCCESS
    );
    let begin_info = SessionBeginInfo {
        ty: SessionBeginInfo::TYPE,
        next: ptr::null(),
        primary_view_configuration_type: ViewConfigurationType::PRIMARY_STEREO,
    };
    assert_eq!(
        unsafe { xr_begin_session(sess, &raw const begin_info) },
        XrResult::SUCCESS
    );

    let mut local_space = Space::NULL;
    let mut stage_space = Space::NULL;
    let mut view_space = Space::NULL;
    assert_eq!(
        unsafe {
            xr_create_ref_space(
                sess,
                &ReferenceSpaceCreateInfo {
                    ty: ReferenceSpaceCreateInfo::TYPE,
                    next: ptr::null(),
                    reference_space_type: ReferenceSpaceType::LOCAL,
                    pose_in_reference_space: identity_xr_pose(),
                },
                &raw mut local_space,
            )
        },
        XrResult::SUCCESS
    );
    assert_eq!(
        unsafe {
            xr_create_ref_space(
                sess,
                &ReferenceSpaceCreateInfo {
                    ty: ReferenceSpaceCreateInfo::TYPE,
                    next: ptr::null(),
                    reference_space_type: ReferenceSpaceType::STAGE,
                    pose_in_reference_space: identity_xr_pose(),
                },
                &raw mut stage_space,
            )
        },
        XrResult::SUCCESS
    );
    assert_eq!(
        unsafe {
            xr_create_ref_space(
                sess,
                &ReferenceSpaceCreateInfo {
                    ty: ReferenceSpaceCreateInfo::TYPE,
                    next: ptr::null(),
                    reference_space_type: ReferenceSpaceType::VIEW,
                    pose_in_reference_space: identity_xr_pose(),
                },
                &raw mut view_space,
            )
        },
        XrResult::SUCCESS
    );

    let query_time = Time::from_nanos(MonotonicNs::now().as_ns());

    // M2：LOCAL 参考空间原点位于 (0, +local_floor_height, 0)，STAGE 参考空间原点位于地面 (0, 0, 0)
    let mut loc = SpaceLocation {
        ty: SpaceLocation::TYPE,
        next: ptr::null_mut(),
        location_flags: openxr_sys::SpaceLocationFlags::EMPTY,
        pose: identity_xr_pose(),
    };
    assert_eq!(
        unsafe { xr_locate_space(view_space, local_space, query_time, &raw mut loc) },
        XrResult::SUCCESS
    );
    assert!((loc.pose.position.x - hmd_pos[0]).abs() < 1e-4);
    assert!((loc.pose.position.y - (hmd_pos[1] - local_floor_height)).abs() < 1e-4);
    assert!((loc.pose.position.z - hmd_pos[2]).abs() < 1e-4);

    let mut stage_loc = SpaceLocation {
        ty: SpaceLocation::TYPE,
        next: ptr::null_mut(),
        location_flags: openxr_sys::SpaceLocationFlags::EMPTY,
        pose: identity_xr_pose(),
    };
    assert_eq!(
        unsafe { xr_locate_space(view_space, stage_space, query_time, &raw mut stage_loc) },
        XrResult::SUCCESS
    );
    assert!((stage_loc.pose.position.x - hmd_pos[0]).abs() < 1e-4);
    assert!((stage_loc.pose.position.y - hmd_pos[1]).abs() < 1e-4);
    assert!((stage_loc.pose.position.z - hmd_pos[2]).abs() < 1e-4);

    // 校验 xrLocateViews：精确返回 FovChangedEvent 原生 OpenXR 弧度（零二次 atan 失真）与 ViewLocationsEvent 逐眼位姿
    let mut view_state = ViewState {
        ty: ViewState::TYPE,
        next: ptr::null_mut(),
        view_state_flags: openxr_sys::ViewStateFlags::EMPTY,
    };
    let mut views = [
        View {
            ty: View::TYPE,
            next: ptr::null_mut(),
            pose: identity_xr_pose(),
            fov: openxr_sys::Fovf::default(),
        },
        View {
            ty: View::TYPE,
            next: ptr::null_mut(),
            pose: identity_xr_pose(),
            fov: openxr_sys::Fovf::default(),
        },
    ];
    let mut count_out = 0u32;
    assert_eq!(
        unsafe {
            xr_locate_views(
                sess,
                &ViewLocateInfo {
                    ty: ViewLocateInfo::TYPE,
                    next: ptr::null(),
                    view_configuration_type: ViewConfigurationType::PRIMARY_STEREO,
                    display_time: query_time,
                    space: local_space,
                },
                &raw mut view_state,
                2,
                &raw mut count_out,
                views.as_mut_ptr(),
            )
        },
        XrResult::SUCCESS
    );
    assert_eq!(count_out, 2);
    assert!((views[0].fov.angle_left - fov_rad_l[0]).abs() < 1e-5);
    assert!((views[0].fov.angle_right - fov_rad_l[1]).abs() < 1e-5);
    assert!((views[0].fov.angle_up - fov_rad_l[2]).abs() < 1e-5);
    assert!((views[0].fov.angle_down - fov_rad_l[3]).abs() < 1e-5);
    assert!((views[1].fov.angle_left - fov_rad_r[0]).abs() < 1e-5);
    assert!((views[1].fov.angle_right - fov_rad_r[1]).abs() < 1e-5);
    assert!((views[1].fov.angle_up - fov_rad_r[2]).abs() < 1e-5);
    assert!((views[1].fov.angle_down - fov_rad_r[3]).abs() < 1e-5);
    assert!((views[0].pose.position.x - (hmd_pos[0] - 0.031_45)).abs() < 1e-4);
    assert!((views[1].pose.position.x - (hmd_pos[0] + 0.031_45)).abs() < 1e-4);
    assert!((views[0].pose.position.y - (hmd_pos[1] - local_floor_height + 0.002)).abs() < 1e-4);
    assert!((views[0].pose.position.z - (hmd_pos[2] - 0.015)).abs() < 1e-4);

    // 校验 26 关节左手（验证 HandPosef 反向字段解析准确无误）
    let mut hand_tracker = HandTrackerEXT::NULL;
    assert_eq!(
        unsafe {
            xr_create_hand_tracker(
                sess,
                &HandTrackerCreateInfoEXT {
                    ty: HandTrackerCreateInfoEXT::TYPE,
                    next: ptr::null(),
                    hand: HandEXT::LEFT,
                    hand_joint_set: openxr_sys::HandJointSetEXT::DEFAULT,
                },
                &raw mut hand_tracker,
            )
        },
        XrResult::SUCCESS
    );
    let mut joint_locs = [HandJointLocationEXT {
        location_flags: openxr_sys::SpaceLocationFlags::EMPTY,
        pose: identity_xr_pose(),
        radius: 0.0,
    }; HAND_JOINT_COUNT];
    let mut hand_out = HandJointLocationsEXT {
        ty: HandJointLocationsEXT::TYPE,
        next: ptr::null_mut(),
        is_active: openxr_sys::Bool32::from_raw(0),
        joint_count: HAND_JOINT_COUNT as u32,
        joint_locations: joint_locs.as_mut_ptr(),
    };
    assert_eq!(
        unsafe {
            xr_locate_hand_joints(
                hand_tracker,
                &HandJointsLocateInfoEXT {
                    ty: HandJointsLocateInfoEXT::TYPE,
                    next: ptr::null(),
                    base_space: local_space,
                    time: query_time,
                },
                &raw mut hand_out,
            )
        },
        XrResult::SUCCESS
    );
    assert_eq!(hand_out.is_active.into_raw(), 1);
    assert!((joint_locs[0].pose.position.x - (-0.20)).abs() < 1e-4);
    assert!((joint_locs[25].pose.position.x - (-0.20 + 25.0 * 0.005)).abs() < 1e-4);

    assert_eq!(unsafe { xr_destroy_instance(inst) }, XrResult::SUCCESS);

    unsafe {
        match prev_rt {
            Some(v) => std::env::set_var(ENV_RUNTIME_DIR, v),
            None => std::env::remove_var(ENV_RUNTIME_DIR),
        }
        match prev_sock {
            Some(v) => std::env::set_var("PICO_OPENXR_SOCKET", v),
            None => std::env::remove_var("PICO_OPENXR_SOCKET"),
        }
    }
}
