//! `pico-openxr` 综合自测套件：
//! - C ABI 结构体校验、空指针/非法句柄拦截、`catch_unwind` 防护；
//! - `RenderIpcClient::call` 服务端全错误码与断连零吞错映射；
//! - `PICOTRK2` 同源 `MonotonicNs` `±100ms` 钳制位姿外推、立体视图合成与 `timespec` 双向无损转换；
//! - 全部 6 套主流手柄 Profile（含 PICO 4 / PICO Neo 3 / Touch / Index / Vive / WMR / Simple）映射与触觉反馈；
//! - 26 关节手势追踪（含相邻帧线速度/角速度）与眼动追踪全链路；
//! - `XR_KHR_vulkan_enable` / `XR_KHR_vulkan_enable2` 扩展去重注入与模拟设备创建校验。

use std::collections::BTreeMap;
use std::ffi::{CStr, CString, c_char, c_void};
use std::fs;
use std::mem::{size_of, transmute};
use std::os::unix::io::AsFd;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use openxr_sys::platform::{
    VkAllocationCallbacks, VkDevice, VkDeviceCreateInfo, VkInstance, VkInstanceCreateInfo,
    VkPhysicalDevice, VkResult,
};
use openxr_sys::{
    Action, ActionCreateInfo, ActionSet, ActionSetCreateInfo, ActionSpaceCreateInfo,
    ActionStateBoolean, ActionStateFloat, ActionStateGetInfo, ActionStatePose, ActionStateVector2f,
    ActionSuggestedBinding, ActionType, ActionsSyncInfo, ActiveActionSet, ApplicationInfo,
    CURRENT_API_VERSION, CURRENT_LOADER_RUNTIME_VERSION, Duration, EventDataBuffer,
    EventDataInteractionProfileChanged, EventDataSessionStateChanged, EyeGazeSampleTimeEXT,
    FormFactor, FrameState, GraphicsBindingVulkanKHR, GraphicsRequirementsVulkanKHR, HandEXT,
    HandJointLocationEXT, HandJointLocationsEXT, HandJointSetEXT, HandJointVelocitiesEXT,
    HandJointVelocityEXT, HandJointsLocateInfoEXT, HandTrackerCreateInfoEXT, HandTrackerEXT,
    Handle, HapticActionInfo, HapticBaseHeader, HapticVibration, Instance, InstanceCreateFlags,
    InstanceCreateInfo, InstanceProperties, InteractionProfileState,
    InteractionProfileSuggestedBinding, NegotiateLoaderInfo, NegotiateRuntimeRequest,
    Path as XrPath, Posef as XrPosef, Quaternionf as XrQuat, ReferenceSpaceCreateInfo,
    ReferenceSpaceType, Result as XrResult, Session, SessionActionSetsAttachInfo, SessionBeginInfo,
    SessionCreateFlags, SessionCreateInfo, SessionState, Space, SpaceLocation, SpaceLocationFlags,
    SpaceVelocity, SpaceVelocityFlags, StructureType, SystemEyeGazeInteractionPropertiesEXT,
    SystemGetInfo, SystemHandTrackingPropertiesEXT, SystemId, SystemProperties, Time,
    Vector3f as XrVec3, Version, View, ViewConfigurationType, ViewLocateInfo, ViewState,
    ViewStateFlags, VulkanDeviceCreateFlagsKHR, VulkanDeviceCreateInfoKHR,
    VulkanGraphicsDeviceGetInfoKHR, VulkanInstanceCreateFlagsKHR, VulkanInstanceCreateInfoKHR, pfn,
};
use pico_ipc::render::{
    AcquireSwapchainImageOk, BeginFrameOk, CreateSessionOk, CreateSwapchainOk, DestroySessionOk,
    DestroySwapchainOk, EndFrameOk, EndSessionOk, ReleaseSwapchainImageOk, RenderHandshakeOk,
    RenderOkEnvelope, RenderRequestEnvelope, RenderRpcError, SwapchainBacking,
    SwapchainSlotTracker, WaitFrameOk, WaitSlotStatus, WaitSwapchainImageOk, recv_render_request,
    send_render_response,
};
use pico_ipc::shm::{
    ControllerInputState, EyeGazeState, HAND_JOINT_COUNT, HandJointSample, HandSkeletonState,
    MotionPoseState, PoseFrameData, Posef, Quatf, TrackingShmWriter, Vec2f, Vec3f,
};
use pico_ipc::time::MonotonicNs;
use pico_ipc::version::IpcVersion;

use openxr_pico::abi::ffi_guard;
use openxr_pico::input::{
    PROFILE_EXT_EYE_GAZE, PROFILE_HTC_VIVE, PROFILE_KHR_SIMPLE, PROFILE_MICROSOFT_MOTION,
    PROFILE_OCULUS_TOUCH, PROFILE_PICO_NEO3, PROFILE_PICO4, PROFILE_VALVE_INDEX,
    controller_buttons,
};
use openxr_pico::ipc::ENV_OPENXR_SOCKET;
use openxr_pico::tracking::{
    DEFAULT_IPD_METERS, IDENTITY_QUAT, POSE_FLAG_ORIENTATION_VALID, POSE_FLAG_POSITION_VALID,
    POSE_FLAGS_FULL_TRACKED_WITH_VELOCITY, POSE_FLAGS_TRACKED,
};
use openxr_pico::vulkan::{
    REQUIRED_VK_DEVICE_EXTENSIONS, REQUIRED_VK_INSTANCE_EXTENSIONS, VK_SUCCESS,
    VkDeviceCreateInfoRaw, VkExtensionPropertiesRaw, VkInstanceCreateInfoRaw,
};
use openxr_pico::xrNegotiateLoaderRuntimeInterface;

// 进程内互斥锁，防止并行测试同时修改 `PICO_OPENXR_SOCKET` 环境变量。
static ENV_SOCKET_LOCK: Mutex<()> = Mutex::new(());
static TEMP_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

struct TestTempDir {
    path: PathBuf,
}

impl TestTempDir {
    fn new(prefix: &str) -> Self {
        let seq = TEMP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "pico-openxr-test-{prefix}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("创建临时测试目录失败");
        Self { path: dir }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn negotiate_gipa() -> pfn::GetInstanceProcAddr {
    let info = NegotiateLoaderInfo {
        struct_type: NegotiateLoaderInfo::TYPE,
        struct_version: NegotiateLoaderInfo::VERSION,
        struct_size: size_of::<NegotiateLoaderInfo>(),
        min_interface_version: 1,
        max_interface_version: CURRENT_LOADER_RUNTIME_VERSION as u32,
        min_api_version: Version::new(1, 0, 0),
        max_api_version: Version::new(1, 1, 0xFFFF),
    };
    let mut req = NegotiateRuntimeRequest {
        struct_type: NegotiateRuntimeRequest::TYPE,
        struct_version: NegotiateRuntimeRequest::VERSION,
        struct_size: size_of::<NegotiateRuntimeRequest>(),
        runtime_interface_version: 0,
        runtime_api_version: Version::new(0, 0, 0),
        get_instance_proc_addr: None,
    };
    let res = unsafe { xrNegotiateLoaderRuntimeInterface(&raw const info, &raw mut req) };
    assert_eq!(res, XrResult::SUCCESS);
    assert_eq!(req.runtime_api_version, CURRENT_API_VERSION);
    req.get_instance_proc_addr
        .expect("应返回 xrGetInstanceProcAddr")
}

unsafe fn load_fn<T>(gipa: pfn::GetInstanceProcAddr, inst: Instance, name: &CStr) -> T {
    let mut raw: Option<pfn::VoidFunction> = None;
    let res = unsafe { gipa(inst, name.as_ptr(), &raw mut raw) };
    assert_eq!(res, XrResult::SUCCESS, "查询函数 {name:?} 失败: {res:?}");
    let ptr_val = raw.expect("函数指针不能为空");
    unsafe { std::mem::transmute_copy(&ptr_val) }
}

fn copy_name<const N: usize>(s: &str) -> [c_char; N] {
    let mut buf = [0 as c_char; N];
    for (dst, &b) in buf.iter_mut().zip(s.as_bytes().iter()) {
        *dst = b as c_char;
    }
    buf
}

fn identity_xr_pose() -> XrPosef {
    XrPosef {
        orientation: XrQuat {
            x: 0.0,
            y: 0.0,
            z: 0.0,
            w: 1.0,
        },
        position: XrVec3 {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        },
    }
}

struct MockServerControl {
    next_wait_frame_time: Mutex<MonotonicNs>,
    next_error: Mutex<Option<RenderRpcError>>,
    drop_next_connection: Mutex<bool>,
    omit_handshake_fd: Mutex<bool>,
    defer_end_frame_consume: Mutex<bool>,
    flush_deferred_consume: Mutex<bool>,
    last_end_frame: Mutex<Option<pico_ipc::render::EndFrameRequest>>,
}

impl Default for MockServerControl {
    fn default() -> Self {
        Self {
            next_wait_frame_time: Mutex::new(MonotonicNs::now()),
            next_error: Mutex::new(None),
            drop_next_connection: Mutex::new(false),
            omit_handshake_fd: Mutex::new(false),
            defer_end_frame_consume: Mutex::new(false),
            flush_deferred_consume: Mutex::new(false),
            last_end_frame: Mutex::new(None),
        }
    }
}

struct MockRenderServer {
    _dir: TestTempDir,
    sock_path: PathBuf,
    shm_writer: Arc<TrackingShmWriter>,
    control: Arc<MockServerControl>,
    handle: Option<JoinHandle<()>>,
}

impl MockRenderServer {
    fn start(tag: &str, max_connections: usize) -> Self {
        let dir = TestTempDir::new(tag);
        let sock_path = dir.path().join("openxr.sock");
        let listener = UnixListener::bind(&sock_path).expect("绑定测试 openxr.sock 失败");
        let shm_writer =
            Arc::new(TrackingShmWriter::create(&format!("pico-oxr-{tag}")).expect("创建 SHM 失败"));
        let control = Arc::new(MockServerControl::default());

        let writer_bg = Arc::clone(&shm_writer);
        let ctrl_bg = Arc::clone(&control);
        let handle = thread::spawn(move || {
            for _ in 0..max_connections {
                let Ok((stream, _)) = listener.accept() else {
                    break;
                };
                let mut next_id = 10u64;
                let mut sessions: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
                let mut swapchains: BTreeMap<u64, SwapchainSlotTracker> = BTreeMap::new();
                let mut deferred_in_flight: Vec<(u64, u32)> = Vec::new();

                loop {
                    let Ok((req, _fds)) = recv_render_request(&stream) else {
                        break;
                    };
                    if *ctrl_bg.flush_deferred_consume.lock().unwrap() {
                        *ctrl_bg.flush_deferred_consume.lock().unwrap() = false;
                        for (sc_id, slot) in deferred_in_flight.drain(..) {
                            if let Some(t) = swapchains.get_mut(&sc_id) {
                                let _ = t.complete_consume(slot);
                            }
                        }
                    }
                    if *ctrl_bg.drop_next_connection.lock().unwrap() {
                        *ctrl_bg.drop_next_connection.lock().unwrap() = false;
                        break;
                    }
                    if let Some(injected_err) = ctrl_bg.next_error.lock().unwrap().take() {
                        let _ = send_render_response(&stream, &Err(injected_err), &[]);
                        continue;
                    }
                    match req {
                        RenderRequestEnvelope::Handshake(_) => {
                            let ok = Ok(RenderOkEnvelope::Handshake(RenderHandshakeOk {
                                negotiated_version: IpcVersion::CURRENT,
                                runtime_name: "pico-rs-mock-agent".to_owned(),
                                client_token: None,
                                recommended_eye_width: 0,
                                recommended_eye_height: 0,
                            }));
                            if *ctrl_bg.omit_handshake_fd.lock().unwrap() {
                                *ctrl_bg.omit_handshake_fd.lock().unwrap() = false;
                                let _ = send_render_response(&stream, &ok, &[]);
                            } else {
                                let ro_fd = writer_bg.export_readonly_fd().unwrap();
                                let _ = send_render_response(&stream, &ok, &[ro_fd.as_fd()]);
                            }
                        }
                        RenderRequestEnvelope::CreateSession(_) => {
                            next_id += 1;
                            sessions.insert(next_id, Vec::new());
                            let _ = send_render_response(
                                &stream,
                                &Ok(RenderOkEnvelope::CreateSession(CreateSessionOk {
                                    session_id: next_id,
                                })),
                                &[],
                            );
                        }
                        RenderRequestEnvelope::EndSession(r) => {
                            if let Some(scs) = sessions.get(&r.session_id) {
                                for sc in scs {
                                    if let Some(t) = swapchains.get_mut(sc) {
                                        t.reset_for_end_session();
                                    }
                                }
                                let _ = send_render_response(
                                    &stream,
                                    &Ok(RenderOkEnvelope::EndSession(EndSessionOk)),
                                    &[],
                                );
                            } else {
                                let _ = send_render_response(
                                    &stream,
                                    &Err(RenderRpcError::InvalidSession {
                                        session_id: r.session_id,
                                    }),
                                    &[],
                                );
                            }
                        }
                        RenderRequestEnvelope::DestroySession(r) => {
                            if let Some(scs) = sessions.remove(&r.session_id) {
                                for sc in scs {
                                    swapchains.remove(&sc);
                                }
                                let _ = send_render_response(
                                    &stream,
                                    &Ok(RenderOkEnvelope::DestroySession(DestroySessionOk)),
                                    &[],
                                );
                            } else {
                                let _ = send_render_response(
                                    &stream,
                                    &Err(RenderRpcError::InvalidSession {
                                        session_id: r.session_id,
                                    }),
                                    &[],
                                );
                            }
                        }
                        RenderRequestEnvelope::CreateSwapchain(r) => {
                            if let Some(list) = sessions.get_mut(&r.session_id) {
                                next_id += 1;
                                let backing = SwapchainBacking::MetadataOnly { slot_count: 2 };
                                let tracker = SwapchainSlotTracker::from_backing(&backing).unwrap();
                                swapchains.insert(next_id, tracker);
                                list.push(next_id);
                                let _ = send_render_response(
                                    &stream,
                                    &Ok(RenderOkEnvelope::CreateSwapchain(CreateSwapchainOk {
                                        swapchain_id: next_id,
                                        backing,
                                    })),
                                    &[],
                                );
                            } else {
                                let _ = send_render_response(
                                    &stream,
                                    &Err(RenderRpcError::InvalidSession {
                                        session_id: r.session_id,
                                    }),
                                    &[],
                                );
                            }
                        }
                        RenderRequestEnvelope::DestroySwapchain(r) => {
                            swapchains.remove(&r.swapchain_id);
                            let _ = send_render_response(
                                &stream,
                                &Ok(RenderOkEnvelope::DestroySwapchain(DestroySwapchainOk)),
                                &[],
                            );
                        }
                        RenderRequestEnvelope::AcquireSwapchainImage(r) => {
                            let resp = match swapchains.get_mut(&r.swapchain_id) {
                                Some(t) => t.acquire().map(|slot_index| {
                                    RenderOkEnvelope::AcquireSwapchainImage(
                                        AcquireSwapchainImageOk { slot_index },
                                    )
                                }),
                                None => Err(RenderRpcError::InvalidSwapchain {
                                    swapchain_id: r.swapchain_id,
                                }),
                            };
                            let _ = send_render_response(&stream, &resp, &[]);
                        }
                        RenderRequestEnvelope::WaitSwapchainImage(r) => {
                            let resp = match swapchains.get_mut(&r.swapchain_id) {
                                Some(t) => t.try_wait_acquired().map(|status| {
                                    let (slot_index, timed_out) = match status {
                                        WaitSlotStatus::Ready(idx) => (idx, false),
                                        WaitSlotStatus::PendingConsumer(idx) => (idx, true),
                                    };
                                    RenderOkEnvelope::WaitSwapchainImage(WaitSwapchainImageOk {
                                        slot_index,
                                        timed_out,
                                    })
                                }),
                                None => Err(RenderRpcError::InvalidSwapchain {
                                    swapchain_id: r.swapchain_id,
                                }),
                            };
                            let _ = send_render_response(&stream, &resp, &[]);
                        }
                        RenderRequestEnvelope::ReleaseSwapchainImage(r) => {
                            let resp = match swapchains.get_mut(&r.swapchain_id) {
                                Some(t) => t.release().map(|released_slot_index| {
                                    RenderOkEnvelope::ReleaseSwapchainImage(
                                        ReleaseSwapchainImageOk {
                                            released_slot_index,
                                        },
                                    )
                                }),
                                None => Err(RenderRpcError::InvalidSwapchain {
                                    swapchain_id: r.swapchain_id,
                                }),
                            };
                            let _ = send_render_response(&stream, &resp, &[]);
                        }
                        RenderRequestEnvelope::WaitFrame(_) => {
                            let predicted = *ctrl_bg.next_wait_frame_time.lock().unwrap();
                            let _ = send_render_response(
                                &stream,
                                &Ok(RenderOkEnvelope::WaitFrame(WaitFrameOk {
                                    predicted_display_time: predicted,
                                    predicted_display_period_ns: 11_111_111,
                                    should_render: true,
                                })),
                                &[],
                            );
                        }
                        RenderRequestEnvelope::BeginFrame(_) => {
                            let _ = send_render_response(
                                &stream,
                                &Ok(RenderOkEnvelope::BeginFrame(BeginFrameOk {
                                    frame_discarded: false,
                                })),
                                &[],
                            );
                        }
                        RenderRequestEnvelope::EndFrame(r) => {
                            *ctrl_bg.last_end_frame.lock().unwrap() = Some(r.clone());
                            let mut locked = Vec::new();
                            let mut err = None;
                            for layer in &r.layers {
                                for v in &layer.views {
                                    let sc_id = v.sub_image.swapchain_id;
                                    if locked.iter().any(|&(id, _)| id == sc_id) {
                                        continue;
                                    }
                                    match swapchains.get_mut(&sc_id) {
                                        Some(t) => match t.lock_for_end_frame() {
                                            Ok(slot) => {
                                                locked.push((sc_id, slot));
                                                if *ctrl_bg.defer_end_frame_consume.lock().unwrap()
                                                {
                                                    deferred_in_flight.push((sc_id, slot));
                                                } else {
                                                    let _ = t.complete_consume(slot);
                                                }
                                            }
                                            Err(e) => {
                                                err = Some(e);
                                                break;
                                            }
                                        },
                                        None => {
                                            err = Some(RenderRpcError::InvalidSwapchain {
                                                swapchain_id: sc_id,
                                            });
                                            break;
                                        }
                                    }
                                }
                            }
                            let resp = match err {
                                Some(e) => Err(e),
                                None => Ok(RenderOkEnvelope::EndFrame(EndFrameOk {
                                    in_flight_slots: locked,
                                })),
                            };
                            let _ = send_render_response(&stream, &resp, &[]);
                        }
                    }
                }
            }
        });

        Self {
            _dir: dir,
            sock_path,
            shm_writer,
            control,
            handle: Some(handle),
        }
    }

    fn create_instance_with_exts(
        &self,
        gipa: pfn::GetInstanceProcAddr,
        exts: &[&CStr],
    ) -> Result<Instance, XrResult> {
        let _env_guard = ENV_SOCKET_LOCK.lock().unwrap();
        // SAFETY: 受进程内 `ENV_SOCKET_LOCK` 互斥保护，仅在测试创建实例窗口设置。
        unsafe { std::env::set_var(ENV_OPENXR_SOCKET, &self.sock_path) };

        let create_inst: pfn::CreateInstance =
            unsafe { load_fn(gipa, Instance::NULL, c"xrCreateInstance") };
        let ext_ptrs: Vec<*const c_char> = exts.iter().map(|s| s.as_ptr()).collect();
        let ci = InstanceCreateInfo {
            ty: InstanceCreateInfo::TYPE,
            next: ptr::null(),
            create_flags: InstanceCreateFlags::EMPTY,
            application_info: ApplicationInfo {
                application_name: copy_name("pico-openxr-unit-test"),
                application_version: 1,
                engine_name: copy_name("test-engine"),
                engine_version: 1,
                api_version: Version::new(1, 0, 0),
            },
            enabled_api_layer_count: 0,
            enabled_api_layer_names: ptr::null(),
            enabled_extension_count: ext_ptrs.len() as u32,
            enabled_extension_names: ext_ptrs.as_ptr(),
        };
        let mut instance = Instance::NULL;
        let res = unsafe { create_inst(&raw const ci, &raw mut instance) };

        // SAFETY: 同上受 `ENV_SOCKET_LOCK` 保护。
        unsafe { std::env::remove_var(ENV_OPENXR_SOCKET) };
        if res == XrResult::SUCCESS {
            Ok(instance)
        } else {
            Err(res)
        }
    }
}

impl Drop for MockRenderServer {
    fn drop(&mut self) {
        if let Some(h) = self.handle.take()
            && !thread::panicking()
        {
            let _ = h.join();
        }
    }
}

fn create_headless_session(gipa: pfn::GetInstanceProcAddr, inst: Instance) -> (SystemId, Session) {
    let get_sys: pfn::GetSystem = unsafe { load_fn(gipa, inst, c"xrGetSystem") };
    let create_sess: pfn::CreateSession = unsafe { load_fn(gipa, inst, c"xrCreateSession") };
    let begin_sess: pfn::BeginSession = unsafe { load_fn(gipa, inst, c"xrBeginSession") };

    let sys_info = SystemGetInfo {
        ty: SystemGetInfo::TYPE,
        next: ptr::null(),
        form_factor: FormFactor::HEAD_MOUNTED_DISPLAY,
    };
    let mut sys_id = SystemId::NULL;
    assert_eq!(
        unsafe { get_sys(inst, &raw const sys_info, &raw mut sys_id) },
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
        unsafe { create_sess(inst, &raw const sess_ci, &raw mut sess) },
        XrResult::SUCCESS
    );

    let begin_info = SessionBeginInfo {
        ty: SessionBeginInfo::TYPE,
        next: ptr::null(),
        primary_view_configuration_type: ViewConfigurationType::PRIMARY_STEREO,
    };
    assert_eq!(
        unsafe { begin_sess(sess, &raw const begin_info) },
        XrResult::SUCCESS
    );
    (sys_id, sess)
}

// =============================================================================
// 1. catch_unwind 防护、结构体校验、空指针/非法句柄拦截与服务端全错误码零吞错
// =============================================================================

#[test]
fn ffi_guard_catches_panic_across_c_abi_and_returns_runtime_failure() {
    unsafe extern "system" fn panicking_entry() -> XrResult {
        ffi_guard(|| {
            panic!("模拟 OpenXR FFI 内部意外 panic");
        })
    }

    let res = unsafe { panicking_entry() };
    assert_eq!(res, XrResult::ERROR_RUNTIME_FAILURE);
}

#[test]
fn struct_validation_invalid_handles_and_zero_swallowed_server_errors() {
    let gipa = negotiate_gipa();
    let server = MockRenderServer::start("err-map", 3);

    // 1) 服务端 Handshake 缺 SHM FD -> 拒绝创建实例（绝不吞错返回 SUCCESS）
    *server.control.omit_handshake_fd.lock().unwrap() = true;
    assert_eq!(
        server.create_instance_with_exts(gipa, &[c"XR_MND_headless"]),
        Err(XrResult::ERROR_RUNTIME_FAILURE)
    );

    // 2) 服务端 Handshake 返回 VersionMismatch -> 映射为 ERROR_RUNTIME_UNAVAILABLE
    *server.control.next_error.lock().unwrap() = Some(RenderRpcError::VersionMismatch {
        detail: "v1 != v2".to_owned(),
    });
    assert_eq!(
        server.create_instance_with_exts(gipa, &[c"XR_MND_headless"]),
        Err(XrResult::ERROR_RUNTIME_UNAVAILABLE)
    );

    // 3) 正常建连后测试未启用扩展函数不可查、错误 StructureType 与空指针/非法句柄拦截
    let inst = server
        .create_instance_with_exts(gipa, &[c"XR_MND_headless"])
        .expect("创建无头实例失败");

    let mut raw_fn: Option<pfn::VoidFunction> = None;
    // 未启用 XR_EXT_hand_tracking 或查询不存在的扩展函数时必须返回 ERROR_FUNCTION_UNSUPPORTED
    assert_eq!(
        unsafe { gipa(inst, c"xrCreateHandTrackerEXT".as_ptr(), &raw mut raw_fn) },
        XrResult::ERROR_FUNCTION_UNSUPPORTED
    );
    assert_eq!(
        unsafe { gipa(inst, c"xrCreateXDevListMNDX".as_ptr(), &raw mut raw_fn) },
        XrResult::ERROR_FUNCTION_UNSUPPORTED
    );

    let get_inst_props: pfn::GetInstanceProperties =
        unsafe { load_fn(gipa, inst, c"xrGetInstanceProperties") };
    let mut bad_inst_props = InstanceProperties {
        ty: StructureType::UNKNOWN,
        next: ptr::null_mut(),
        runtime_version: Version::new(0, 0, 0),
        runtime_name: [0; 128],
    };
    assert_eq!(
        unsafe { get_inst_props(inst, &raw mut bad_inst_props) },
        XrResult::ERROR_VALIDATION_FAILURE
    );
    assert_eq!(
        unsafe { get_inst_props(Instance::from_raw(999_999), &raw mut bad_inst_props) },
        XrResult::ERROR_HANDLE_INVALID
    );
    assert_eq!(
        unsafe { get_inst_props(inst, ptr::null_mut()) },
        XrResult::ERROR_VALIDATION_FAILURE
    );

    // 查询 SystemId 前创建 Session 报错
    let create_sess: pfn::CreateSession = unsafe { load_fn(gipa, inst, c"xrCreateSession") };
    let bad_sess_ci = SessionCreateInfo {
        ty: SessionCreateInfo::TYPE,
        next: ptr::null(),
        create_flags: SessionCreateFlags::EMPTY,
        system_id: SystemId::from_raw(1),
    };
    let mut sess = Session::NULL;
    assert_eq!(
        unsafe { create_sess(inst, &raw const bad_sess_ci, &raw mut sess) },
        XrResult::ERROR_SYSTEM_INVALID
    );

    let (_sys_id, sess) = create_headless_session(gipa, inst);
    let wait_frame: pfn::WaitFrame = unsafe { load_fn(gipa, inst, c"xrWaitFrame") };

    // 4) 注入服务端全部 6 种 RenderRpcError，验证零吞错精确映射
    let error_cases = [
        (
            RenderRpcError::VersionMismatch {
                detail: "mismatch".to_owned(),
            },
            XrResult::ERROR_RUNTIME_UNAVAILABLE,
        ),
        (
            RenderRpcError::InvalidSession { session_id: 99 },
            XrResult::ERROR_SESSION_LOST,
        ),
        (
            RenderRpcError::InvalidSwapchain { swapchain_id: 88 },
            XrResult::ERROR_HANDLE_INVALID,
        ),
        (
            RenderRpcError::InvalidSlotTransition {
                detail: "out of order".to_owned(),
            },
            XrResult::ERROR_CALL_ORDER_INVALID,
        ),
        (
            RenderRpcError::ProtocolViolation {
                detail: "bad arg".to_owned(),
            },
            XrResult::ERROR_VALIDATION_FAILURE,
        ),
        (
            RenderRpcError::Internal {
                detail: "boom".to_owned(),
            },
            XrResult::ERROR_RUNTIME_FAILURE,
        ),
    ];

    for (rpc_err, expected_xr) in error_cases {
        *server.control.next_error.lock().unwrap() = Some(rpc_err);
        let mut fs = FrameState {
            ty: FrameState::TYPE,
            next: ptr::null_mut(),
            predicted_display_time: Time::from_nanos(0),
            predicted_display_period: Duration::from_nanos(0),
            should_render: openxr_sys::Bool32::from_raw(0),
        };
        let actual = unsafe { wait_frame(sess, ptr::null(), &raw mut fs) };
        assert_eq!(actual, expected_xr);
    }

    // 5) 服务端异常断开连接 -> 必须显式返回 ERROR_SESSION_LOST，严禁返回 SUCCESS
    *server.control.drop_next_connection.lock().unwrap() = true;
    let mut fs = FrameState {
        ty: FrameState::TYPE,
        next: ptr::null_mut(),
        predicted_display_time: Time::from_nanos(0),
        predicted_display_period: Duration::from_nanos(0),
        should_render: openxr_sys::Bool32::from_raw(0),
    };
    assert_eq!(
        unsafe { wait_frame(sess, ptr::null(), &raw mut fs) },
        XrResult::ERROR_SESSION_LOST
    );

    let destroy_inst: pfn::DestroyInstance = unsafe { load_fn(gipa, inst, c"xrDestroyInstance") };
    // 对端已断开，DestroyInstance 清理残留 session 时也如实上报断连错误而非静默吞错
    let destroy_res = unsafe { destroy_inst(inst) };
    assert_ne!(destroy_res, XrResult::SUCCESS);
}

// =============================================================================
// 2. PICOTRK2 同源 MonotonicNs ±100ms 钳制外推、立体视图 IPD/FOV 与 timespec 双向转换
// =============================================================================

#[test]
fn picotrk2_extrapolation_100ms_clamp_same_clock_domain_and_timespec_roundtrip() {
    let gipa = negotiate_gipa();
    let server = MockRenderServer::start("tracking", 1);
    let inst = server
        .create_instance_with_exts(gipa, &[c"XR_MND_headless", c"XR_KHR_convert_timespec_time"])
        .expect("创建实例失败");
    let (_sys_id, sess) = create_headless_session(gipa, inst);

    let create_ref_space: pfn::CreateReferenceSpace =
        unsafe { load_fn(gipa, inst, c"xrCreateReferenceSpace") };
    let locate_space: pfn::LocateSpace = unsafe { load_fn(gipa, inst, c"xrLocateSpace") };
    let locate_views: pfn::LocateViews = unsafe { load_fn(gipa, inst, c"xrLocateViews") };
    let wait_frame: pfn::WaitFrame = unsafe { load_fn(gipa, inst, c"xrWaitFrame") };
    let to_ts: pfn::ConvertTimeToTimespecTimeKHR =
        unsafe { load_fn(gipa, inst, c"xrConvertTimeToTimespecTimeKHR") };
    let from_ts: pfn::ConvertTimespecTimeToTimeKHR =
        unsafe { load_fn(gipa, inst, c"xrConvertTimespecTimeToTimeKHR") };

    let mut stage_space = Space::NULL;
    let stage_ci = ReferenceSpaceCreateInfo {
        ty: ReferenceSpaceCreateInfo::TYPE,
        next: ptr::null(),
        reference_space_type: ReferenceSpaceType::STAGE,
        pose_in_reference_space: identity_xr_pose(),
    };
    assert_eq!(
        unsafe { create_ref_space(sess, &raw const stage_ci, &raw mut stage_space) },
        XrResult::SUCCESS
    );

    let mut view_space = Space::NULL;
    let view_ci = ReferenceSpaceCreateInfo {
        ty: ReferenceSpaceCreateInfo::TYPE,
        next: ptr::null(),
        reference_space_type: ReferenceSpaceType::VIEW,
        pose_in_reference_space: identity_xr_pose(),
    };
    assert_eq!(
        unsafe { create_ref_space(sess, &raw const view_ci, &raw mut view_space) },
        XrResult::SUCCESS
    );

    // 1) 发布带线速度与角速度的 HMD 样本，采样时间与 WaitFrame 预测时间同源（差 +50ms）
    let sample_t = MonotonicNs::from_raw_ns(50_000_000_000);
    let predicted_t = sample_t.saturating_add_ns(50_000_000); // +50ms
    *server.control.next_wait_frame_time.lock().unwrap() = predicted_t;

    let pose_frame = PoseFrameData {
        sample_time: sample_t,
        hmd: MotionPoseState {
            pose: Posef {
                orientation: IDENTITY_QUAT,
                position: Vec3f {
                    x: 1.0,
                    y: 1.65,
                    z: -0.5,
                },
            },
            linear_velocity: Vec3f {
                x: 2.0,
                y: 0.0,
                z: -1.0,
            },
            angular_velocity: Vec3f {
                x: 0.0,
                y: 1.5, // rad/s around +Y
                z: 0.0,
            },
            flags: POSE_FLAGS_FULL_TRACKED_WITH_VELOCITY,
        },
        ..PoseFrameData::default()
    };
    server.shm_writer.publish_pose(1, &pose_frame);

    // 2) WaitFrame 返回同源 MonotonicNs，并验证 timespec 双向无损转换
    let mut frame_state = FrameState {
        ty: FrameState::TYPE,
        next: ptr::null_mut(),
        predicted_display_time: Time::from_nanos(0),
        predicted_display_period: Duration::from_nanos(0),
        should_render: openxr_sys::Bool32::from_raw(0),
    };
    assert_eq!(
        unsafe { wait_frame(sess, ptr::null(), &raw mut frame_state) },
        XrResult::SUCCESS
    );
    assert_eq!(
        frame_state.predicted_display_time.as_nanos(),
        predicted_t.as_ns()
    );

    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    assert_eq!(
        unsafe { to_ts(inst, frame_state.predicted_display_time, &raw mut ts) },
        XrResult::SUCCESS
    );
    assert_eq!(ts.tv_sec, 50);
    assert_eq!(ts.tv_nsec, 50_000_000);
    let mut roundtrip_time = Time::from_nanos(0);
    assert_eq!(
        unsafe { from_ts(inst, &raw const ts, &raw mut roundtrip_time) },
        XrResult::SUCCESS
    );
    assert_eq!(roundtrip_time, frame_state.predicted_display_time);

    // 非法 timespec / 非法 time 拒绝
    let bad_ts = libc::timespec {
        tv_sec: 10,
        tv_nsec: 1_500_000_000,
    };
    assert_eq!(
        unsafe { from_ts(inst, &raw const bad_ts, &raw mut roundtrip_time) },
        XrResult::ERROR_TIME_INVALID
    );
    assert_eq!(
        unsafe { to_ts(inst, Time::from_nanos(0), &raw mut ts) },
        XrResult::ERROR_TIME_INVALID
    );

    // 3) 将 WaitFrame 返回的 predicted_display_time 直接传给 xrLocateSpace：
    //    对齐官方 picostreaming-openxr.dll，PC 侧原样透传最新采样位姿与原生速度（不做未来外推过冲）。
    let mut vel = SpaceVelocity {
        ty: SpaceVelocity::TYPE,
        next: ptr::null_mut(),
        velocity_flags: SpaceVelocityFlags::EMPTY,
        linear_velocity: XrVec3 {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        },
        angular_velocity: XrVec3 {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        },
    };
    let mut loc = SpaceLocation {
        ty: SpaceLocation::TYPE,
        next: (&raw mut vel).cast::<c_void>(),
        location_flags: SpaceLocationFlags::EMPTY,
        pose: identity_xr_pose(),
    };
    assert_eq!(
        unsafe {
            locate_space(
                view_space,
                stage_space,
                frame_state.predicted_display_time,
                &raw mut loc,
            )
        },
        XrResult::SUCCESS
    );
    assert!(loc.location_flags.contains(
        SpaceLocationFlags::ORIENTATION_VALID
            | SpaceLocationFlags::POSITION_VALID
            | SpaceLocationFlags::ORIENTATION_TRACKED
            | SpaceLocationFlags::POSITION_TRACKED
    ));
    assert!((loc.pose.position.x - 1.0).abs() < 1e-5);
    assert!((loc.pose.position.y - 1.65).abs() < 1e-5);
    assert!((loc.pose.position.z - (-0.5)).abs() < 1e-5);
    let q = loc.pose.orientation;
    let q_norm = (q.x * q.x + q.y * q.y + q.z * q.z + q.w * q.w).sqrt();
    assert!((q_norm - 1.0).abs() < 1e-5, "位姿四元数必须保持单位长度");
    assert!((q.y - 0.0).abs() < 1e-5);
    assert!((q.w - 1.0).abs() < 1e-5);
    assert!(
        vel.velocity_flags
            .contains(SpaceVelocityFlags::LINEAR_VALID | SpaceVelocityFlags::ANGULAR_VALID)
    );
    assert!((vel.linear_velocity.x - 2.0).abs() < 1e-5);
    assert!((vel.angular_velocity.y - 1.5).abs() < 1e-5);

    // 4) 将 WaitFrame 返回的时间直接传给 xrLocateViews，验证双目 IPD 间距精确等于 DEFAULT_IPD_METERS
    let locate_info = ViewLocateInfo {
        ty: ViewLocateInfo::TYPE,
        next: ptr::null(),
        view_configuration_type: ViewConfigurationType::PRIMARY_STEREO,
        display_time: frame_state.predicted_display_time,
        space: stage_space,
    };
    let mut view_state = ViewState {
        ty: ViewState::TYPE,
        next: ptr::null_mut(),
        view_state_flags: ViewStateFlags::EMPTY,
    };
    let mut view_count = 0u32;
    let mut views = [
        View {
            ty: View::TYPE,
            next: ptr::null_mut(),
            pose: identity_xr_pose(),
            fov: openxr_sys::Fovf {
                angle_left: 0.0,
                angle_right: 0.0,
                angle_up: 0.0,
                angle_down: 0.0,
            },
        },
        View {
            ty: View::TYPE,
            next: ptr::null_mut(),
            pose: identity_xr_pose(),
            fov: openxr_sys::Fovf {
                angle_left: 0.0,
                angle_right: 0.0,
                angle_up: 0.0,
                angle_down: 0.0,
            },
        },
    ];
    assert_eq!(
        unsafe {
            locate_views(
                sess,
                &raw const locate_info,
                &raw mut view_state,
                2,
                &raw mut view_count,
                views.as_mut_ptr(),
            )
        },
        XrResult::SUCCESS
    );
    assert_eq!(view_count, 2);
    assert!(view_state.view_state_flags.contains(
        ViewStateFlags::ORIENTATION_VALID
            | ViewStateFlags::POSITION_VALID
            | ViewStateFlags::ORIENTATION_TRACKED
            | ViewStateFlags::POSITION_TRACKED
    ));
    let dx = views[1].pose.position.x - views[0].pose.position.x;
    let dy = views[1].pose.position.y - views[0].pose.position.y;
    let dz = views[1].pose.position.z - views[0].pose.position.z;
    let eye_dist = (dx * dx + dy * dy + dz * dz).sqrt();
    assert!(
        (eye_dist - DEFAULT_IPD_METERS).abs() < 1e-5,
        "双目立体视图间距应严格等于 IPD"
    );
    // 左右眼中点应与原生 HMD 位置一致（不做未来外推）
    let mid_x = 0.5 * (views[0].pose.position.x + views[1].pose.position.x);
    assert!((mid_x - 1.0).abs() < 1e-5);
    assert!(views[0].fov.angle_left < views[0].fov.angle_right);
    assert!(views[1].fov.angle_down < views[1].fov.angle_up);

    // 5) 未来 +350ms / 过去 -400ms 查询均原生透传当前采样位姿，不做未来外推过冲
    let mut loc_plus = SpaceLocation {
        ty: SpaceLocation::TYPE,
        next: ptr::null_mut(),
        location_flags: SpaceLocationFlags::EMPTY,
        pose: identity_xr_pose(),
    };
    assert_eq!(
        unsafe {
            locate_space(
                view_space,
                stage_space,
                Time::from_nanos(sample_t.saturating_add_ns(350_000_000).as_ns()),
                &raw mut loc_plus,
            )
        },
        XrResult::SUCCESS
    );
    assert!((loc_plus.pose.position.x - 1.0).abs() < 1e-5);
    let qp = loc_plus.pose.orientation;
    assert!(((qp.x * qp.x + qp.y * qp.y + qp.z * qp.z + qp.w * qp.w).sqrt() - 1.0).abs() < 1e-5);

    let mut loc_minus = SpaceLocation {
        ty: SpaceLocation::TYPE,
        next: ptr::null_mut(),
        location_flags: SpaceLocationFlags::EMPTY,
        pose: identity_xr_pose(),
    };
    assert_eq!(
        unsafe {
            locate_space(
                view_space,
                stage_space,
                Time::from_nanos(sample_t.saturating_add_ns(-400_000_000).as_ns()),
                &raw mut loc_minus,
            )
        },
        XrResult::SUCCESS
    );
    assert!((loc_minus.pose.position.x - 1.0).abs() < 1e-5);

    // 6) 追踪丢失（仅 VALID 不含 TRACKED）与会话断开（clear_session）准确清除 TRACKED 标志
    let mut lost_frame = pose_frame;
    lost_frame.hmd.flags = POSE_FLAG_ORIENTATION_VALID | POSE_FLAG_POSITION_VALID;
    server.shm_writer.publish_pose(1, &lost_frame);
    assert_eq!(
        unsafe {
            locate_space(
                view_space,
                stage_space,
                Time::from_nanos(predicted_t.as_ns()),
                &raw mut loc_plus,
            )
        },
        XrResult::SUCCESS
    );
    assert!(
        !loc_plus
            .location_flags
            .contains(SpaceLocationFlags::POSITION_TRACKED)
    );
    assert!(
        !loc_plus
            .location_flags
            .contains(SpaceLocationFlags::ORIENTATION_TRACKED)
    );
    // 未追踪时不做位置外推
    assert!((loc_plus.pose.position.x - 1.0).abs() < 1e-5);

    server.shm_writer.clear_session();
    assert_eq!(
        unsafe {
            locate_space(
                view_space,
                stage_space,
                Time::from_nanos(predicted_t.as_ns()),
                &raw mut loc_plus,
            )
        },
        XrResult::SUCCESS
    );
    assert_eq!(loc_plus.location_flags, SpaceLocationFlags::EMPTY);

    let destroy_sess: pfn::DestroySession = unsafe { load_fn(gipa, inst, c"xrDestroySession") };
    let destroy_inst: pfn::DestroyInstance = unsafe { load_fn(gipa, inst, c"xrDestroyInstance") };
    assert_eq!(unsafe { destroy_sess(sess) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_inst(inst) }, XrResult::SUCCESS);
}

// =============================================================================
// 3. 全部 6 套主流手柄 Profile + PICO Neo 3 映射、位姿与触觉测试
// =============================================================================

struct ProfileTestSpec {
    profile_path: &'static str,
    bool_path: &'static str,
    float_path: &'static str,
    vec2_path: Option<&'static str>,
    grip_path: &'static str,
    aim_path: &'static str,
    haptic_path: &'static str,
    expected_button_bit: u64,
}

#[test]
fn all_six_mainstream_controller_profiles_buttons_axes_poses_and_haptics() {
    let profiles = [
        ProfileTestSpec {
            profile_path: PROFILE_KHR_SIMPLE,
            bool_path: "/user/hand/right/input/select/click",
            float_path: "/user/hand/right/input/menu/click",
            vec2_path: None,
            grip_path: "/user/hand/right/input/grip/pose",
            aim_path: "/user/hand/right/input/aim/pose",
            haptic_path: "/user/hand/right/output/haptic",
            expected_button_bit: controller_buttons::TRIGGER,
        },
        ProfileTestSpec {
            profile_path: PROFILE_PICO4,
            bool_path: "/user/hand/right/input/a/click",
            float_path: "/user/hand/right/input/trigger/value",
            vec2_path: Some("/user/hand/right/input/thumbstick"),
            grip_path: "/user/hand/right/input/grip/pose",
            aim_path: "/user/hand/right/input/aim/pose",
            haptic_path: "/user/hand/right/output/haptic",
            expected_button_bit: controller_buttons::A_OR_X,
        },
        ProfileTestSpec {
            profile_path: PROFILE_PICO_NEO3,
            bool_path: "/user/hand/left/input/x/click",
            float_path: "/user/hand/left/input/squeeze/value",
            vec2_path: Some("/user/hand/left/input/thumbstick"),
            grip_path: "/user/hand/left/input/grip/pose",
            aim_path: "/user/hand/left/input/aim/pose",
            haptic_path: "/user/hand/left/output/haptic",
            expected_button_bit: controller_buttons::A_OR_X,
        },
        ProfileTestSpec {
            profile_path: PROFILE_OCULUS_TOUCH,
            bool_path: "/user/hand/right/input/b/click",
            float_path: "/user/hand/right/input/trigger/value",
            vec2_path: Some("/user/hand/right/input/thumbstick"),
            grip_path: "/user/hand/right/input/grip/pose",
            aim_path: "/user/hand/right/input/aim/pose",
            haptic_path: "/user/hand/right/output/haptic",
            expected_button_bit: controller_buttons::B_OR_Y,
        },
        ProfileTestSpec {
            profile_path: PROFILE_VALVE_INDEX,
            bool_path: "/user/hand/left/input/a/click",
            float_path: "/user/hand/left/input/squeeze/force",
            vec2_path: Some("/user/hand/left/input/thumbstick"),
            grip_path: "/user/hand/left/input/grip/pose",
            aim_path: "/user/hand/left/input/aim/pose",
            haptic_path: "/user/hand/left/output/haptic",
            expected_button_bit: controller_buttons::A_OR_X,
        },
        ProfileTestSpec {
            profile_path: PROFILE_HTC_VIVE,
            bool_path: "/user/hand/right/input/trackpad/click",
            float_path: "/user/hand/right/input/trigger/value",
            vec2_path: Some("/user/hand/right/input/trackpad"),
            grip_path: "/user/hand/right/input/grip/pose",
            aim_path: "/user/hand/right/input/aim/pose",
            haptic_path: "/user/hand/right/output/haptic",
            expected_button_bit: controller_buttons::TRACKPAD,
        },
        ProfileTestSpec {
            profile_path: PROFILE_MICROSOFT_MOTION,
            bool_path: "/user/hand/left/input/thumbstick/click",
            float_path: "/user/hand/left/input/trigger/value",
            vec2_path: Some("/user/hand/left/input/thumbstick"),
            grip_path: "/user/hand/left/input/grip/pose",
            aim_path: "/user/hand/left/input/aim/pose",
            haptic_path: "/user/hand/left/output/haptic",
            expected_button_bit: controller_buttons::THUMBSTICK,
        },
    ];

    let gipa = negotiate_gipa();
    let server = MockRenderServer::start("profiles", profiles.len());

    let sample_t = MonotonicNs::from_raw_ns(77_000_000_000);
    let ctrl_state = |btn_mask: u64, x_pos: f32| ControllerInputState {
        motion: MotionPoseState {
            pose: Posef {
                orientation: IDENTITY_QUAT,
                position: Vec3f {
                    x: x_pos,
                    y: 1.1,
                    z: -0.35,
                },
            },
            linear_velocity: Vec3f::default(),
            angular_velocity: Vec3f::default(),
            flags: POSE_FLAGS_TRACKED,
        },
        buttons_pressed: btn_mask | controller_buttons::MENU,
        buttons_touched: btn_mask,
        thumbstick: Vec2f { x: 0.65, y: -0.45 },
        trigger_value: 0.85,
        grip_value: 0.72,
        active: 1,
        _pad: [0; 7],
    };

    for spec in &profiles {
        let is_left = spec.bool_path.starts_with("/user/hand/left");
        let hand_user_path = if is_left {
            "/user/hand/left"
        } else {
            "/user/hand/right"
        };

        server.shm_writer.publish_pose(
            1,
            &PoseFrameData {
                sample_time: sample_t,
                left_controller: ctrl_state(spec.expected_button_bit, -0.25),
                right_controller: ctrl_state(spec.expected_button_bit, 0.25),
                ..PoseFrameData::default()
            },
        );

        let inst = server
            .create_instance_with_exts(gipa, &[c"XR_MND_headless", c"XR_BD_controller_interaction"])
            .expect("创建实例失败");
        let (_sys, sess) = create_headless_session(gipa, inst);

        let str_to_path: pfn::StringToPath = unsafe { load_fn(gipa, inst, c"xrStringToPath") };
        let create_set: pfn::CreateActionSet = unsafe { load_fn(gipa, inst, c"xrCreateActionSet") };
        let create_action: pfn::CreateAction = unsafe { load_fn(gipa, inst, c"xrCreateAction") };
        let suggest: pfn::SuggestInteractionProfileBindings =
            unsafe { load_fn(gipa, inst, c"xrSuggestInteractionProfileBindings") };
        let attach: pfn::AttachSessionActionSets =
            unsafe { load_fn(gipa, inst, c"xrAttachSessionActionSets") };
        let get_profile: pfn::GetCurrentInteractionProfile =
            unsafe { load_fn(gipa, inst, c"xrGetCurrentInteractionProfile") };
        let poll_event: pfn::PollEvent = unsafe { load_fn(gipa, inst, c"xrPollEvent") };
        let sync: pfn::SyncActions = unsafe { load_fn(gipa, inst, c"xrSyncActions") };
        let get_bool: pfn::GetActionStateBoolean =
            unsafe { load_fn(gipa, inst, c"xrGetActionStateBoolean") };
        let get_float: pfn::GetActionStateFloat =
            unsafe { load_fn(gipa, inst, c"xrGetActionStateFloat") };
        let get_vec2: pfn::GetActionStateVector2f =
            unsafe { load_fn(gipa, inst, c"xrGetActionStateVector2f") };
        let get_pose: pfn::GetActionStatePose =
            unsafe { load_fn(gipa, inst, c"xrGetActionStatePose") };
        let create_ref_space: pfn::CreateReferenceSpace =
            unsafe { load_fn(gipa, inst, c"xrCreateReferenceSpace") };
        let create_act_space: pfn::CreateActionSpace =
            unsafe { load_fn(gipa, inst, c"xrCreateActionSpace") };
        let locate_space: pfn::LocateSpace = unsafe { load_fn(gipa, inst, c"xrLocateSpace") };
        let apply_haptic: pfn::ApplyHapticFeedback =
            unsafe { load_fn(gipa, inst, c"xrApplyHapticFeedback") };
        let stop_haptic: pfn::StopHapticFeedback =
            unsafe { load_fn(gipa, inst, c"xrStopHapticFeedback") };

        let to_path = |s: &str| -> XrPath {
            let c = CString::new(s).unwrap();
            let mut p = XrPath::NULL;
            assert_eq!(
                unsafe { str_to_path(inst, c.as_ptr(), &raw mut p) },
                XrResult::SUCCESS,
                "xrStringToPath({s}) 失败"
            );
            p
        };

        let mut action_set = ActionSet::NULL;
        let set_ci = ActionSetCreateInfo {
            ty: ActionSetCreateInfo::TYPE,
            next: ptr::null(),
            action_set_name: copy_name("gameplay"),
            localized_action_set_name: copy_name("Gameplay"),
            priority: 0,
        };
        assert_eq!(
            unsafe { create_set(inst, &raw const set_ci, &raw mut action_set) },
            XrResult::SUCCESS
        );

        let mk_action = |name: &str, ty: ActionType| -> Action {
            let mut act = Action::NULL;
            let ci = ActionCreateInfo {
                ty: ActionCreateInfo::TYPE,
                next: ptr::null(),
                action_name: copy_name(name),
                action_type: ty,
                count_subaction_paths: 0,
                subaction_paths: ptr::null(),
                localized_action_name: copy_name(name),
            };
            assert_eq!(
                unsafe { create_action(action_set, &raw const ci, &raw mut act) },
                XrResult::SUCCESS
            );
            act
        };

        let act_bool = mk_action("btn", ActionType::BOOLEAN_INPUT);
        let act_float = mk_action("analog", ActionType::FLOAT_INPUT);
        let act_vec2 = mk_action("stick", ActionType::VECTOR2F_INPUT);
        let act_grip = mk_action("grip_pose", ActionType::POSE_INPUT);
        let act_aim = mk_action("aim_pose", ActionType::POSE_INPUT);
        let act_haptic = mk_action("vibe", ActionType::VIBRATION_OUTPUT);

        let mut bindings = vec![
            ActionSuggestedBinding {
                action: act_bool,
                binding: to_path(spec.bool_path),
            },
            ActionSuggestedBinding {
                action: act_float,
                binding: to_path(spec.float_path),
            },
            ActionSuggestedBinding {
                action: act_grip,
                binding: to_path(spec.grip_path),
            },
            ActionSuggestedBinding {
                action: act_aim,
                binding: to_path(spec.aim_path),
            },
            ActionSuggestedBinding {
                action: act_haptic,
                binding: to_path(spec.haptic_path),
            },
        ];
        if let Some(v2p) = spec.vec2_path {
            bindings.push(ActionSuggestedBinding {
                action: act_vec2,
                binding: to_path(v2p),
            });
        }

        let profile_path = to_path(spec.profile_path);
        let suggest_info = InteractionProfileSuggestedBinding {
            ty: InteractionProfileSuggestedBinding::TYPE,
            next: ptr::null(),
            interaction_profile: profile_path,
            count_suggested_bindings: bindings.len() as u32,
            suggested_bindings: bindings.as_ptr(),
        };
        assert_eq!(
            unsafe { suggest(inst, &raw const suggest_info) },
            XrResult::SUCCESS,
            "Profile {} 建议绑定失败",
            spec.profile_path
        );

        let attach_info = SessionActionSetsAttachInfo {
            ty: SessionActionSetsAttachInfo::TYPE,
            next: ptr::null(),
            count_action_sets: 1,
            action_sets: &raw const action_set,
        };
        assert_eq!(
            unsafe { attach(sess, &raw const attach_info) },
            XrResult::SUCCESS
        );

        // 验证事件队列收到 SessionStateChanged 与 InteractionProfileChanged
        let mut saw_profile_event = false;
        let mut saw_focused_event = false;
        loop {
            let mut ev = EventDataBuffer {
                ty: EventDataBuffer::TYPE,
                next: ptr::null(),
                varying: [0; 4000],
            };
            let poll_res = unsafe { poll_event(inst, &raw mut ev) };
            if poll_res == XrResult::EVENT_UNAVAILABLE {
                break;
            }
            assert_eq!(poll_res, XrResult::SUCCESS);
            if ev.ty == EventDataInteractionProfileChanged::TYPE {
                saw_profile_event = true;
            } else if ev.ty == EventDataSessionStateChanged::TYPE {
                let st = unsafe { *(&raw const ev).cast::<EventDataSessionStateChanged>() };
                if st.state == SessionState::FOCUSED {
                    saw_focused_event = true;
                }
            }
        }
        assert!(saw_focused_event && saw_profile_event);

        // 验证 xrGetCurrentInteractionProfile 返回期望 Profile
        let mut cur_prof = InteractionProfileState {
            ty: InteractionProfileState::TYPE,
            next: ptr::null_mut(),
            interaction_profile: XrPath::NULL,
        };
        assert_eq!(
            unsafe { get_profile(sess, to_path(hand_user_path), &raw mut cur_prof) },
            XrResult::SUCCESS
        );
        assert_eq!(cur_prof.interaction_profile, profile_path);

        // 同步并读取 Bool / Float / Vec2 / Pose
        let active_set = ActiveActionSet {
            action_set,
            subaction_path: XrPath::NULL,
        };
        let sync_info = ActionsSyncInfo {
            ty: ActionsSyncInfo::TYPE,
            next: ptr::null(),
            count_active_action_sets: 1,
            active_action_sets: &raw const active_set,
        };
        assert_eq!(
            unsafe { sync(sess, &raw const sync_info) },
            XrResult::SUCCESS
        );

        let mut st_bool = ActionStateBoolean {
            ty: ActionStateBoolean::TYPE,
            next: ptr::null_mut(),
            current_state: openxr_sys::Bool32::from_raw(0),
            changed_since_last_sync: openxr_sys::Bool32::from_raw(0),
            last_change_time: Time::from_nanos(0),
            is_active: openxr_sys::Bool32::from_raw(0),
        };
        let gi_bool = ActionStateGetInfo {
            ty: ActionStateGetInfo::TYPE,
            next: ptr::null(),
            action: act_bool,
            subaction_path: XrPath::NULL,
        };
        assert_eq!(
            unsafe { get_bool(sess, &raw const gi_bool, &raw mut st_bool) },
            XrResult::SUCCESS
        );
        assert_eq!(st_bool.is_active.into_raw(), 1);
        assert_eq!(st_bool.current_state.into_raw(), 1);

        let mut st_float = ActionStateFloat {
            ty: ActionStateFloat::TYPE,
            next: ptr::null_mut(),
            current_state: 0.0,
            changed_since_last_sync: openxr_sys::Bool32::from_raw(0),
            last_change_time: Time::from_nanos(0),
            is_active: openxr_sys::Bool32::from_raw(0),
        };
        let gi_float = ActionStateGetInfo {
            ty: ActionStateGetInfo::TYPE,
            next: ptr::null(),
            action: act_float,
            subaction_path: XrPath::NULL,
        };
        assert_eq!(
            unsafe { get_float(sess, &raw const gi_float, &raw mut st_float) },
            XrResult::SUCCESS
        );
        assert_eq!(st_float.is_active.into_raw(), 1);
        assert!(st_float.current_state > 0.7);

        if spec.vec2_path.is_some() {
            let mut st_vec2 = ActionStateVector2f {
                ty: ActionStateVector2f::TYPE,
                next: ptr::null_mut(),
                current_state: openxr_sys::Vector2f { x: 0.0, y: 0.0 },
                changed_since_last_sync: openxr_sys::Bool32::from_raw(0),
                last_change_time: Time::from_nanos(0),
                is_active: openxr_sys::Bool32::from_raw(0),
            };
            let gi_vec2 = ActionStateGetInfo {
                ty: ActionStateGetInfo::TYPE,
                next: ptr::null(),
                action: act_vec2,
                subaction_path: XrPath::NULL,
            };
            assert_eq!(
                unsafe { get_vec2(sess, &raw const gi_vec2, &raw mut st_vec2) },
                XrResult::SUCCESS
            );
            assert_eq!(st_vec2.is_active.into_raw(), 1);
            assert!((st_vec2.current_state.x - 0.65).abs() < 1e-5);
            assert!((st_vec2.current_state.y - (-0.45)).abs() < 1e-5);
        }

        let mut st_pose = ActionStatePose {
            ty: ActionStatePose::TYPE,
            next: ptr::null_mut(),
            is_active: openxr_sys::Bool32::from_raw(0),
        };
        let gi_pose = ActionStateGetInfo {
            ty: ActionStateGetInfo::TYPE,
            next: ptr::null(),
            action: act_grip,
            subaction_path: XrPath::NULL,
        };
        assert_eq!(
            unsafe { get_pose(sess, &raw const gi_pose, &raw mut st_pose) },
            XrResult::SUCCESS
        );
        assert_eq!(st_pose.is_active.into_raw(), 1);

        // 验证 grip 与 aim 空间定位（aim 比 grip 向前偏移 -0.055m）
        let mut stage = Space::NULL;
        let stage_ci = ReferenceSpaceCreateInfo {
            ty: ReferenceSpaceCreateInfo::TYPE,
            next: ptr::null(),
            reference_space_type: ReferenceSpaceType::STAGE,
            pose_in_reference_space: identity_xr_pose(),
        };
        assert_eq!(
            unsafe { create_ref_space(sess, &raw const stage_ci, &raw mut stage) },
            XrResult::SUCCESS
        );

        let mut grip_space = Space::NULL;
        let grip_ci = ActionSpaceCreateInfo {
            ty: ActionSpaceCreateInfo::TYPE,
            next: ptr::null(),
            action: act_grip,
            subaction_path: XrPath::NULL,
            pose_in_action_space: identity_xr_pose(),
        };
        assert_eq!(
            unsafe { create_act_space(sess, &raw const grip_ci, &raw mut grip_space) },
            XrResult::SUCCESS
        );

        let mut aim_space = Space::NULL;
        let aim_ci = ActionSpaceCreateInfo {
            ty: ActionSpaceCreateInfo::TYPE,
            next: ptr::null(),
            action: act_aim,
            subaction_path: XrPath::NULL,
            pose_in_action_space: identity_xr_pose(),
        };
        assert_eq!(
            unsafe { create_act_space(sess, &raw const aim_ci, &raw mut aim_space) },
            XrResult::SUCCESS
        );

        let mut grip_loc = SpaceLocation {
            ty: SpaceLocation::TYPE,
            next: ptr::null_mut(),
            location_flags: SpaceLocationFlags::EMPTY,
            pose: identity_xr_pose(),
        };
        let mut aim_loc = grip_loc;
        assert_eq!(
            unsafe {
                locate_space(
                    grip_space,
                    stage,
                    Time::from_nanos(sample_t.as_ns()),
                    &raw mut grip_loc,
                )
            },
            XrResult::SUCCESS
        );
        assert_eq!(
            unsafe {
                locate_space(
                    aim_space,
                    stage,
                    Time::from_nanos(sample_t.as_ns()),
                    &raw mut aim_loc,
                )
            },
            XrResult::SUCCESS
        );
        assert!((aim_loc.pose.position.z - (grip_loc.pose.position.z - 0.055)).abs() < 1e-5);

        // 触觉震动施加与停止 C ABI 返回码规范校验
        let hap_info = HapticActionInfo {
            ty: HapticActionInfo::TYPE,
            next: ptr::null(),
            action: act_haptic,
            subaction_path: XrPath::NULL,
        };
        let vib = HapticVibration {
            ty: HapticVibration::TYPE,
            next: ptr::null(),
            duration: Duration::from_nanos(200_000_000),
            frequency: 160.0,
            amplitude: 0.75,
        };
        assert_eq!(
            unsafe {
                apply_haptic(
                    sess,
                    &raw const hap_info,
                    (&raw const vib).cast::<HapticBaseHeader>(),
                )
            },
            XrResult::SUCCESS
        );
        let invalid_vib = HapticVibration {
            amplitude: 1.5,
            ..vib
        };
        assert_eq!(
            unsafe {
                apply_haptic(
                    sess,
                    &raw const hap_info,
                    (&raw const invalid_vib).cast::<HapticBaseHeader>(),
                )
            },
            XrResult::ERROR_VALIDATION_FAILURE
        );
        let mismatch_hap_info = HapticActionInfo {
            action: act_bool,
            ..hap_info
        };
        assert_eq!(
            unsafe {
                apply_haptic(
                    sess,
                    &raw const mismatch_hap_info,
                    (&raw const vib).cast::<HapticBaseHeader>(),
                )
            },
            XrResult::ERROR_ACTION_TYPE_MISMATCH
        );

        assert_eq!(
            unsafe { stop_haptic(sess, &raw const hap_info) },
            XrResult::SUCCESS
        );
        assert_eq!(
            unsafe { stop_haptic(sess, &raw const mismatch_hap_info) },
            XrResult::ERROR_ACTION_TYPE_MISMATCH
        );

        let destroy_sess: pfn::DestroySession = unsafe { load_fn(gipa, inst, c"xrDestroySession") };
        let destroy_inst: pfn::DestroyInstance =
            unsafe { load_fn(gipa, inst, c"xrDestroyInstance") };
        assert_eq!(unsafe { destroy_sess(sess) }, XrResult::SUCCESS);
        assert_eq!(unsafe { destroy_inst(inst) }, XrResult::SUCCESS);
    }
}

// =============================================================================
// 4. 26 关节手势追踪与眼动追踪全函数链路
// =============================================================================

#[test]
fn hand_tracking_26_joints_and_eye_gaze_full_pipeline() {
    let gipa = negotiate_gipa();
    let server = MockRenderServer::start("ext-features", 1);
    let inst = server
        .create_instance_with_exts(
            gipa,
            &[
                c"XR_MND_headless",
                c"XR_EXT_hand_tracking",
                c"XR_EXT_eye_gaze_interaction",
            ],
        )
        .expect("创建扩展实例失败");
    let (sys_id, sess) = create_headless_session(gipa, inst);

    // 1) 系统属性链同时上报手势追踪与眼动追踪支持
    let get_sys_props: pfn::GetSystemProperties =
        unsafe { load_fn(gipa, inst, c"xrGetSystemProperties") };
    let mut eye_sys = SystemEyeGazeInteractionPropertiesEXT {
        ty: SystemEyeGazeInteractionPropertiesEXT::TYPE,
        next: ptr::null_mut(),
        supports_eye_gaze_interaction: openxr_sys::Bool32::from_raw(0),
    };
    let mut hand_sys = SystemHandTrackingPropertiesEXT {
        ty: SystemHandTrackingPropertiesEXT::TYPE,
        next: (&raw mut eye_sys).cast::<c_void>(),
        supports_hand_tracking: openxr_sys::Bool32::from_raw(0),
    };
    let mut sys_props = SystemProperties {
        ty: SystemProperties::TYPE,
        next: (&raw mut hand_sys).cast::<c_void>(),
        system_id: SystemId::NULL,
        vendor_id: 0,
        system_name: [0; 256],
        graphics_properties: openxr_sys::SystemGraphicsProperties {
            max_swapchain_image_height: 0,
            max_swapchain_image_width: 0,
            max_layer_count: 0,
        },
        tracking_properties: openxr_sys::SystemTrackingProperties {
            orientation_tracking: openxr_sys::Bool32::from_raw(0),
            position_tracking: openxr_sys::Bool32::from_raw(0),
        },
    };
    assert_eq!(
        unsafe { get_sys_props(inst, sys_id, &raw mut sys_props) },
        XrResult::SUCCESS
    );
    assert_eq!(hand_sys.supports_hand_tracking.into_raw(), 1);
    assert_eq!(eye_sys.supports_eye_gaze_interaction.into_raw(), 1);

    let create_ref_space: pfn::CreateReferenceSpace =
        unsafe { load_fn(gipa, inst, c"xrCreateReferenceSpace") };
    let locate_space: pfn::LocateSpace = unsafe { load_fn(gipa, inst, c"xrLocateSpace") };
    let mut stage = Space::NULL;
    let stage_ci = ReferenceSpaceCreateInfo {
        ty: ReferenceSpaceCreateInfo::TYPE,
        next: ptr::null(),
        reference_space_type: ReferenceSpaceType::STAGE,
        pose_in_reference_space: identity_xr_pose(),
    };
    assert_eq!(
        unsafe { create_ref_space(sess, &raw const stage_ci, &raw mut stage) },
        XrResult::SUCCESS
    );

    // 2) 26 关节手势追踪（发布连续两帧验证位置、半径与线速度/角速度差分计算）
    let create_hand: pfn::CreateHandTrackerEXT =
        unsafe { load_fn(gipa, inst, c"xrCreateHandTrackerEXT") };
    let locate_hand: pfn::LocateHandJointsEXT =
        unsafe { load_fn(gipa, inst, c"xrLocateHandJointsEXT") };
    let destroy_hand: pfn::DestroyHandTrackerEXT =
        unsafe { load_fn(gipa, inst, c"xrDestroyHandTrackerEXT") };

    let mut left_tracker = HandTrackerEXT::NULL;
    let ht_ci = HandTrackerCreateInfoEXT {
        ty: HandTrackerCreateInfoEXT::TYPE,
        next: ptr::null(),
        hand: HandEXT::LEFT,
        hand_joint_set: HandJointSetEXT::DEFAULT,
    };
    assert_eq!(
        unsafe { create_hand(sess, &raw const ht_ci, &raw mut left_tracker) },
        XrResult::SUCCESS
    );

    let t0 = MonotonicNs::from_raw_ns(80_000_000_000);
    let t1 = t0.saturating_add_ns(20_000_000); // +20ms
    let make_hand_joints = |x_shift: f32,
                            yaw_rad: f32,
                            lin_vel: Vec3f,
                            ang_vel: Vec3f,
                            vel_flags: u32|
     -> HandSkeletonState {
        let mut joints = [HandJointSample::default(); HAND_JOINT_COUNT];
        let q = Quatf {
            x: 0.0,
            y: (0.5 * yaw_rad).sin(),
            z: 0.0,
            w: (0.5 * yaw_rad).cos(),
        };
        for (i, j) in joints.iter_mut().enumerate() {
            *j = HandJointSample {
                pose: Posef {
                    orientation: q,
                    position: Vec3f {
                        x: x_shift + (i as f32) * 0.01,
                        y: 1.2,
                        z: -0.4,
                    },
                },
                radius: 0.008 + (i as f32) * 0.0005,
                flags: POSE_FLAGS_TRACKED,
                velocity_flags: vel_flags,
                linear_velocity: lin_vel,
                angular_velocity: ang_vel,
            };
        }
        HandSkeletonState {
            joints,
            active: 1,
            _pad: [0; 7],
        }
    };

    server.shm_writer.publish_pose(
        1,
        &PoseFrameData {
            sample_time: t0,
            left_hand: make_hand_joints(0.0, 0.0, Vec3f::default(), Vec3f::default(), 0),
            ..PoseFrameData::default()
        },
    );

    let mut joint_locs = [HandJointLocationEXT {
        location_flags: SpaceLocationFlags::EMPTY,
        pose: identity_xr_pose(),
        radius: 0.0,
    }; HAND_JOINT_COUNT];
    let mut joint_vels = [HandJointVelocityEXT {
        velocity_flags: SpaceVelocityFlags::EMPTY,
        linear_velocity: XrVec3 {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        },
        angular_velocity: XrVec3 {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        },
    }; HAND_JOINT_COUNT];
    let mut vel_struct = HandJointVelocitiesEXT {
        ty: HandJointVelocitiesEXT::TYPE,
        next: ptr::null_mut(),
        joint_count: HAND_JOINT_COUNT as u32,
        joint_velocities: joint_vels.as_mut_ptr(),
    };
    let mut locs_struct = HandJointLocationsEXT {
        ty: HandJointLocationsEXT::TYPE,
        next: (&raw mut vel_struct).cast::<c_void>(),
        is_active: openxr_sys::Bool32::from_raw(0),
        joint_count: HAND_JOINT_COUNT as u32,
        joint_locations: joint_locs.as_mut_ptr(),
    };
    let loc_info0 = HandJointsLocateInfoEXT {
        ty: HandJointsLocateInfoEXT::TYPE,
        next: ptr::null(),
        base_space: stage,
        time: Time::from_nanos(t0.as_ns()),
    };
    assert_eq!(
        unsafe { locate_hand(left_tracker, &raw const loc_info0, &raw mut locs_struct) },
        XrResult::SUCCESS
    );
    assert_eq!(locs_struct.is_active.into_raw(), 1);
    assert!((joint_locs[25].pose.position.x - 0.25).abs() < 1e-5);
    assert!((joint_locs[25].radius - (0.008 + 25.0 * 0.0005)).abs() < 1e-5);

    // 第 2 帧：X 位移 +0.04m（20ms -> 2.0 m/s），绕 Y 旋转 +0.06 rad（20ms -> 3.0 rad/s）
    server.shm_writer.publish_pose(
        1,
        &PoseFrameData {
            sample_time: t1,
            hmd: MotionPoseState {
                pose: Posef {
                    orientation: IDENTITY_QUAT,
                    position: Vec3f {
                        x: 0.2,
                        y: 1.7,
                        z: -0.1,
                    },
                },
                linear_velocity: Vec3f {
                    x: 1.0,
                    y: 0.0,
                    z: 0.0,
                },
                angular_velocity: Vec3f::default(),
                flags: POSE_FLAGS_FULL_TRACKED_WITH_VELOCITY,
            },
            left_controller: ControllerInputState {
                motion: MotionPoseState {
                    pose: Posef {
                        orientation: IDENTITY_QUAT,
                        position: Vec3f {
                            x: -0.3,
                            y: 1.0,
                            z: -0.4,
                        },
                    },
                    linear_velocity: Vec3f::default(),
                    angular_velocity: Vec3f::default(),
                    flags: POSE_FLAGS_TRACKED,
                },
                active: 1,
                ..ControllerInputState::default()
            },
            left_hand: make_hand_joints(
                0.04,
                0.06,
                Vec3f {
                    x: 2.0,
                    y: 0.0,
                    z: 0.0,
                },
                Vec3f {
                    x: 0.0,
                    y: 3.0,
                    z: 0.0,
                },
                0x03,
            ),
            eye_gaze: EyeGazeState {
                pose: Posef {
                    orientation: IDENTITY_QUAT,
                    position: Vec3f {
                        x: 0.2,
                        y: 1.7,
                        z: -0.15,
                    },
                },
                active: 1,
                _pad: [0; 3],
            },
            ..PoseFrameData::default()
        },
    );
    let loc_info1 = HandJointsLocateInfoEXT {
        ty: HandJointsLocateInfoEXT::TYPE,
        next: ptr::null(),
        base_space: stage,
        time: Time::from_nanos(t1.as_ns()),
    };
    assert_eq!(
        unsafe { locate_hand(left_tracker, &raw const loc_info1, &raw mut locs_struct) },
        XrResult::SUCCESS
    );
    assert!(
        joint_vels[0]
            .velocity_flags
            .contains(SpaceVelocityFlags::LINEAR_VALID | SpaceVelocityFlags::ANGULAR_VALID)
    );
    assert!((joint_vels[0].linear_velocity.x - 2.0).abs() < 1e-3);
    assert!((joint_vels[0].angular_velocity.y - 3.0).abs() < 1e-3);
    assert_eq!(unsafe { destroy_hand(left_tracker) }, XrResult::SUCCESS);

    // 3) 眼动追踪：绑定 /user/eyes_ext/input/gaze_ext/pose 并核验 EyeGazeSampleTimeEXT
    let str_to_path: pfn::StringToPath = unsafe { load_fn(gipa, inst, c"xrStringToPath") };
    let create_set: pfn::CreateActionSet = unsafe { load_fn(gipa, inst, c"xrCreateActionSet") };
    let create_action: pfn::CreateAction = unsafe { load_fn(gipa, inst, c"xrCreateAction") };
    let suggest: pfn::SuggestInteractionProfileBindings =
        unsafe { load_fn(gipa, inst, c"xrSuggestInteractionProfileBindings") };
    let attach: pfn::AttachSessionActionSets =
        unsafe { load_fn(gipa, inst, c"xrAttachSessionActionSets") };
    let create_act_space: pfn::CreateActionSpace =
        unsafe { load_fn(gipa, inst, c"xrCreateActionSpace") };

    let to_path = |s: &str| -> XrPath {
        let c = CString::new(s).unwrap();
        let mut p = XrPath::NULL;
        assert_eq!(
            unsafe { str_to_path(inst, c.as_ptr(), &raw mut p) },
            XrResult::SUCCESS
        );
        p
    };

    let mut eye_set = ActionSet::NULL;
    let set_ci = ActionSetCreateInfo {
        ty: ActionSetCreateInfo::TYPE,
        next: ptr::null(),
        action_set_name: copy_name("eye_set"),
        localized_action_set_name: copy_name("Eye Set"),
        priority: 0,
    };
    assert_eq!(
        unsafe { create_set(inst, &raw const set_ci, &raw mut eye_set) },
        XrResult::SUCCESS
    );

    let mut gaze_action = Action::NULL;
    let act_ci = ActionCreateInfo {
        ty: ActionCreateInfo::TYPE,
        next: ptr::null(),
        action_name: copy_name("gaze_pose"),
        action_type: ActionType::POSE_INPUT,
        count_subaction_paths: 0,
        subaction_paths: ptr::null(),
        localized_action_name: copy_name("Gaze Pose"),
    };
    assert_eq!(
        unsafe { create_action(eye_set, &raw const act_ci, &raw mut gaze_action) },
        XrResult::SUCCESS
    );

    let gaze_binding = ActionSuggestedBinding {
        action: gaze_action,
        binding: to_path("/user/eyes_ext/input/gaze_ext/pose"),
    };
    let eye_suggest = InteractionProfileSuggestedBinding {
        ty: InteractionProfileSuggestedBinding::TYPE,
        next: ptr::null(),
        interaction_profile: to_path(PROFILE_EXT_EYE_GAZE),
        count_suggested_bindings: 1,
        suggested_bindings: &raw const gaze_binding,
    };
    assert_eq!(
        unsafe { suggest(inst, &raw const eye_suggest) },
        XrResult::SUCCESS
    );
    let attach_info = SessionActionSetsAttachInfo {
        ty: SessionActionSetsAttachInfo::TYPE,
        next: ptr::null(),
        count_action_sets: 1,
        action_sets: &raw const eye_set,
    };
    assert_eq!(
        unsafe { attach(sess, &raw const attach_info) },
        XrResult::SUCCESS
    );

    let mut gaze_space = Space::NULL;
    let gaze_sp_ci = ActionSpaceCreateInfo {
        ty: ActionSpaceCreateInfo::TYPE,
        next: ptr::null(),
        action: gaze_action,
        subaction_path: XrPath::NULL,
        pose_in_action_space: identity_xr_pose(),
    };
    assert_eq!(
        unsafe { create_act_space(sess, &raw const gaze_sp_ci, &raw mut gaze_space) },
        XrResult::SUCCESS
    );

    let mut gaze_sample = EyeGazeSampleTimeEXT {
        ty: EyeGazeSampleTimeEXT::TYPE,
        next: ptr::null_mut(),
        time: Time::from_nanos(0),
    };
    let mut gaze_loc = SpaceLocation {
        ty: SpaceLocation::TYPE,
        next: (&raw mut gaze_sample).cast::<c_void>(),
        location_flags: SpaceLocationFlags::EMPTY,
        pose: identity_xr_pose(),
    };
    assert_eq!(
        unsafe {
            locate_space(
                gaze_space,
                stage,
                Time::from_nanos(t1.as_ns()),
                &raw mut gaze_loc,
            )
        },
        XrResult::SUCCESS
    );
    assert!(
        gaze_loc.location_flags.contains(
            SpaceLocationFlags::ORIENTATION_TRACKED | SpaceLocationFlags::POSITION_TRACKED
        )
    );
    assert!((gaze_loc.pose.position.z - (-0.15)).abs() < 1e-5);
    assert_eq!(gaze_sample.time.as_nanos(), t1.as_ns());

    let destroy_sess: pfn::DestroySession = unsafe { load_fn(gipa, inst, c"xrDestroySession") };
    let destroy_inst: pfn::DestroyInstance = unsafe { load_fn(gipa, inst, c"xrDestroyInstance") };
    assert_eq!(unsafe { destroy_sess(sess) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_inst(inst) }, XrResult::SUCCESS);
}

// =============================================================================
// 5. XR_KHR_vulkan_enable & XR_KHR_vulkan_enable2 扩展去重注入与绑定校验
// =============================================================================

static MOCK_VK_INSTANCE_EXTS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static MOCK_VK_DEVICE_EXTS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static MOCK_VK_PNEXT_PRESERVED: Mutex<usize> = Mutex::new(0);

const MOCK_VK_INSTANCE_HANDLE: VkInstance = 0x1111_0000usize as VkInstance;
const MOCK_VK_PHYS_HANDLE: VkPhysicalDevice = 0x2222_0000usize as VkPhysicalDevice;
const MOCK_VK_DEVICE_HANDLE: VkDevice = 0x3333_0000usize as VkDevice;

unsafe extern "system" fn mock_vk_create_instance(
    ci: *const VkInstanceCreateInfoRaw,
    _alloc: *const VkAllocationCallbacks,
    out_inst: *mut VkInstance,
) -> VkResult {
    let info = unsafe { &*ci };
    *MOCK_VK_PNEXT_PRESERVED.lock().unwrap() = info.p_next as usize;
    let mut collected = Vec::new();
    for i in 0..(info.enabled_extension_count as usize) {
        let s = unsafe { CStr::from_ptr(*info.pp_enabled_extension_names.add(i)) }
            .to_string_lossy()
            .into_owned();
        collected.push(s);
    }
    *MOCK_VK_INSTANCE_EXTS.lock().unwrap() = collected;
    unsafe {
        *out_inst = MOCK_VK_INSTANCE_HANDLE;
    }
    VK_SUCCESS
}

unsafe extern "system" fn mock_vk_enumerate_physical_devices(
    _inst: VkInstance,
    count: *mut u32,
    devices: *mut VkPhysicalDevice,
) -> VkResult {
    unsafe {
        if devices.is_null() {
            *count = 1;
        } else {
            *count = 1;
            *devices = MOCK_VK_PHYS_HANDLE;
        }
    }
    VK_SUCCESS
}

unsafe extern "system" fn mock_vk_create_device(
    _phys: VkPhysicalDevice,
    ci: *const VkDeviceCreateInfoRaw,
    _alloc: *const VkAllocationCallbacks,
    out_dev: *mut VkDevice,
) -> VkResult {
    let info = unsafe { &*ci };
    let mut collected = Vec::new();
    for i in 0..(info.enabled_extension_count as usize) {
        let s = unsafe { CStr::from_ptr(*info.pp_enabled_extension_names.add(i)) }
            .to_string_lossy()
            .into_owned();
        collected.push(s);
    }
    *MOCK_VK_DEVICE_EXTS.lock().unwrap() = collected;
    unsafe {
        *out_dev = MOCK_VK_DEVICE_HANDLE;
    }
    VK_SUCCESS
}

unsafe extern "system" fn mock_vk_get_instance_proc_addr(
    _inst: VkInstance,
    name: *const c_char,
) -> Option<unsafe extern "system" fn()> {
    let n = unsafe { CStr::from_ptr(name) }.to_str().ok()?;
    match n {
        "vkCreateInstance" => Some(unsafe {
            transmute::<
                unsafe extern "system" fn(
                    *const VkInstanceCreateInfoRaw,
                    *const VkAllocationCallbacks,
                    *mut VkInstance,
                ) -> VkResult,
                unsafe extern "system" fn(),
            >(mock_vk_create_instance)
        }),
        "vkEnumeratePhysicalDevices" => Some(unsafe {
            transmute::<
                unsafe extern "system" fn(VkInstance, *mut u32, *mut VkPhysicalDevice) -> VkResult,
                unsafe extern "system" fn(),
            >(mock_vk_enumerate_physical_devices)
        }),
        "vkCreateDevice" => Some(unsafe {
            transmute::<
                unsafe extern "system" fn(
                    VkPhysicalDevice,
                    *const VkDeviceCreateInfoRaw,
                    *const VkAllocationCallbacks,
                    *mut VkDevice,
                ) -> VkResult,
                unsafe extern "system" fn(),
            >(mock_vk_create_device)
        }),
        _ => None,
    }
}

unsafe extern "system" fn mock_vk_enum_dev_exts_no_drm_modifier(
    _phys: VkPhysicalDevice,
    _layer: *const c_char,
    count: *mut u32,
    props: *mut VkExtensionPropertiesRaw,
) -> VkResult {
    const SUPPORTED: &[&[u8]] = &[
        b"VK_KHR_swapchain",
        b"VK_KHR_external_memory",
        b"VK_KHR_external_memory_fd",
        b"VK_EXT_external_memory_dma_buf",
        b"VK_KHR_external_semaphore",
        b"VK_KHR_external_semaphore_fd",
    ];
    unsafe {
        if props.is_null() {
            *count = SUPPORTED.len() as u32;
            return VK_SUCCESS;
        }
        let cap = (*count as usize).min(SUPPORTED.len());
        for (i, &name) in SUPPORTED.iter().take(cap).enumerate() {
            let dst = &mut *props.add(i);
            dst.extension_name = [0; 256];
            for (j, &b) in name.iter().enumerate() {
                dst.extension_name[j] = b as c_char;
            }
            dst.spec_version = 1;
        }
        *count = cap as u32;
    }
    VK_SUCCESS
}

unsafe extern "system" fn mock_vk_gipa_no_drm_modifier(
    inst: VkInstance,
    name: *const c_char,
) -> Option<unsafe extern "system" fn()> {
    let n = unsafe { CStr::from_ptr(name) }.to_str().ok()?;
    if n == "vkEnumerateDeviceExtensionProperties" {
        return Some(unsafe {
            transmute::<
                unsafe extern "system" fn(
                    VkPhysicalDevice,
                    *const c_char,
                    *mut u32,
                    *mut VkExtensionPropertiesRaw,
                ) -> VkResult,
                unsafe extern "system" fn(),
            >(mock_vk_enum_dev_exts_no_drm_modifier)
        });
    }
    unsafe { mock_vk_get_instance_proc_addr(inst, name) }
}

#[test]
fn vulkan_enable_and_enable2_inject_deduplicated_extensions_and_validate_binding() {
    let gipa = negotiate_gipa();
    let server = MockRenderServer::start("vulkan-enable", 1);
    let inst = server
        .create_instance_with_exts(gipa, &[c"XR_KHR_vulkan_enable", c"XR_KHR_vulkan_enable2"])
        .expect("创建 Vulkan 扩展实例失败");

    let get_sys: pfn::GetSystem = unsafe { load_fn(gipa, inst, c"xrGetSystem") };
    let mut sys_id = SystemId::NULL;
    let sys_info = SystemGetInfo {
        ty: SystemGetInfo::TYPE,
        next: ptr::null(),
        form_factor: FormFactor::HEAD_MOUNTED_DISPLAY,
    };
    assert_eq!(
        unsafe { get_sys(inst, &raw const sys_info, &raw mut sys_id) },
        XrResult::SUCCESS
    );

    // 1) XR_KHR_vulkan_enable (v1) 扩展字符串查询
    let get_vk_inst_exts: pfn::GetVulkanInstanceExtensionsKHR =
        unsafe { load_fn(gipa, inst, c"xrGetVulkanInstanceExtensionsKHR") };
    let get_vk_dev_exts: pfn::GetVulkanDeviceExtensionsKHR =
        unsafe { load_fn(gipa, inst, c"xrGetVulkanDeviceExtensionsKHR") };

    let mut len = 0u32;
    assert_eq!(
        unsafe { get_vk_inst_exts(inst, sys_id, 0, &raw mut len, ptr::null_mut()) },
        XrResult::SUCCESS
    );
    let mut buf = vec![0 as c_char; len as usize];
    assert_eq!(
        unsafe { get_vk_inst_exts(inst, sys_id, len, &raw mut len, buf.as_mut_ptr()) },
        XrResult::SUCCESS
    );
    let inst_ext_str = unsafe { CStr::from_ptr(buf.as_ptr()) }.to_str().unwrap();
    for req in REQUIRED_VK_INSTANCE_EXTENSIONS {
        assert!(inst_ext_str.contains(req.to_str().unwrap()));
    }

    assert_eq!(
        unsafe { get_vk_dev_exts(inst, sys_id, 0, &raw mut len, ptr::null_mut()) },
        XrResult::SUCCESS
    );
    let mut dev_buf = vec![0 as c_char; len as usize];
    assert_eq!(
        unsafe { get_vk_dev_exts(inst, sys_id, len, &raw mut len, dev_buf.as_mut_ptr()) },
        XrResult::SUCCESS
    );
    let dev_ext_str = unsafe { CStr::from_ptr(dev_buf.as_ptr()) }
        .to_str()
        .unwrap();
    for req in REQUIRED_VK_DEVICE_EXTENSIONS {
        assert!(dev_ext_str.contains(req.to_str().unwrap()));
    }

    // 2) XR_KHR_vulkan_enable2 (v2)：注入去重扩展且保留调用方 pNext
    let create_vk_inst: pfn::CreateVulkanInstanceKHR =
        unsafe { load_fn(gipa, inst, c"xrCreateVulkanInstanceKHR") };
    let get_vk_phys2: pfn::GetVulkanGraphicsDevice2KHR =
        unsafe { load_fn(gipa, inst, c"xrGetVulkanGraphicsDevice2KHR") };
    let create_vk_dev: pfn::CreateVulkanDeviceKHR =
        unsafe { load_fn(gipa, inst, c"xrCreateVulkanDeviceKHR") };
    let get_vk_reqs2: pfn::GetVulkanGraphicsRequirements2KHR =
        unsafe { load_fn(gipa, inst, c"xrGetVulkanGraphicsRequirements2KHR") };

    let caller_inst_exts = [
        c"VK_KHR_surface".as_ptr(),
        // 故意重复传入一个必需扩展以验证严格去重
        c"VK_KHR_external_memory_capabilities".as_ptr(),
    ];
    let sentinel_pnext = 0xDEAD_BEEFusize as *const c_void;
    let raw_inst_ci = VkInstanceCreateInfoRaw {
        s_type: 1,
        p_next: sentinel_pnext,
        flags: 0,
        p_application_info: ptr::null(),
        enabled_layer_count: 0,
        pp_enabled_layer_names: ptr::null(),
        enabled_extension_count: caller_inst_exts.len() as u32,
        pp_enabled_extension_names: caller_inst_exts.as_ptr(),
    };
    let xr_vk_inst_ci = VulkanInstanceCreateInfoKHR {
        ty: VulkanInstanceCreateInfoKHR::TYPE,
        next: ptr::null(),
        system_id: sys_id,
        create_flags: VulkanInstanceCreateFlagsKHR::EMPTY,
        pfn_get_instance_proc_addr: Some(mock_vk_get_instance_proc_addr),
        vulkan_create_info: (&raw const raw_inst_ci).cast::<VkInstanceCreateInfo>(),
        vulkan_allocator: ptr::null(),
    };
    let mut vk_inst: VkInstance = ptr::null();
    let mut vk_res: VkResult = -1;
    assert_eq!(
        unsafe {
            create_vk_inst(
                inst,
                &raw const xr_vk_inst_ci,
                &raw mut vk_inst,
                &raw mut vk_res,
            )
        },
        XrResult::SUCCESS
    );
    assert_eq!(vk_res, VK_SUCCESS);
    assert_eq!(vk_inst, MOCK_VK_INSTANCE_HANDLE);
    assert_eq!(
        *MOCK_VK_PNEXT_PRESERVED.lock().unwrap(),
        sentinel_pnext as usize
    );
    let injected_inst = MOCK_VK_INSTANCE_EXTS.lock().unwrap().clone();
    assert_eq!(injected_inst[0], "VK_KHR_surface");
    assert_eq!(
        injected_inst
            .iter()
            .filter(|e| e.as_str() == "VK_KHR_external_memory_capabilities")
            .count(),
        1,
        "重复扩展必须去重"
    );
    for req in REQUIRED_VK_INSTANCE_EXTENSIONS {
        assert!(injected_inst.iter().any(|e| e == req.to_str().unwrap()));
    }

    let get_dev_info = VulkanGraphicsDeviceGetInfoKHR {
        ty: VulkanGraphicsDeviceGetInfoKHR::TYPE,
        next: ptr::null(),
        system_id: sys_id,
        vulkan_instance: vk_inst,
    };
    let mut vk_phys: VkPhysicalDevice = ptr::null();
    assert_eq!(
        unsafe { get_vk_phys2(inst, &raw const get_dev_info, &raw mut vk_phys) },
        XrResult::SUCCESS
    );
    assert_eq!(vk_phys, MOCK_VK_PHYS_HANDLE);

    let caller_dev_exts = [
        c"VK_KHR_swapchain".as_ptr(),
        c"VK_EXT_external_memory_dma_buf".as_ptr(),
    ];
    let raw_dev_ci = VkDeviceCreateInfoRaw {
        s_type: 3,
        p_next: ptr::null(),
        flags: 0,
        queue_create_info_count: 0,
        p_queue_create_infos: ptr::null(),
        enabled_layer_count: 0,
        pp_enabled_layer_names: ptr::null(),
        enabled_extension_count: caller_dev_exts.len() as u32,
        pp_enabled_extension_names: caller_dev_exts.as_ptr(),
        p_enabled_features: ptr::null(),
    };
    let xr_vk_dev_ci = VulkanDeviceCreateInfoKHR {
        ty: VulkanDeviceCreateInfoKHR::TYPE,
        next: ptr::null(),
        system_id: sys_id,
        create_flags: VulkanDeviceCreateFlagsKHR::EMPTY,
        pfn_get_instance_proc_addr: Some(mock_vk_get_instance_proc_addr),
        vulkan_physical_device: vk_phys,
        vulkan_create_info: (&raw const raw_dev_ci).cast::<VkDeviceCreateInfo>(),
        vulkan_allocator: ptr::null(),
    };
    let mut vk_dev: VkDevice = ptr::null();
    assert_eq!(
        unsafe {
            create_vk_dev(
                inst,
                &raw const xr_vk_dev_ci,
                &raw mut vk_dev,
                &raw mut vk_res,
            )
        },
        XrResult::SUCCESS
    );
    assert_eq!(vk_res, VK_SUCCESS);
    assert_eq!(vk_dev, MOCK_VK_DEVICE_HANDLE);
    let injected_dev = MOCK_VK_DEVICE_EXTS.lock().unwrap().clone();
    assert_eq!(injected_dev[0], "VK_KHR_swapchain");
    assert_eq!(
        injected_dev
            .iter()
            .filter(|e| e.as_str() == "VK_EXT_external_memory_dma_buf")
            .count(),
        1
    );
    for req in REQUIRED_VK_DEVICE_EXTENSIONS {
        assert!(injected_dev.iter().any(|e| e == req.to_str().unwrap()));
    }

    // 2b) 当物理设备枚举出不支持 VK_EXT_image_drm_format_modifier 时，仅注入设备实际支持的可选扩展，避免 vkCreateDevice 失败
    let caller_only_swapchain = [c"VK_KHR_swapchain".as_ptr()];
    let raw_dev_ci_no_drm = VkDeviceCreateInfoRaw {
        enabled_extension_count: caller_only_swapchain.len() as u32,
        pp_enabled_extension_names: caller_only_swapchain.as_ptr(),
        ..raw_dev_ci
    };
    let xr_vk_dev_ci_no_drm = VulkanDeviceCreateInfoKHR {
        pfn_get_instance_proc_addr: Some(mock_vk_gipa_no_drm_modifier),
        vulkan_create_info: (&raw const raw_dev_ci_no_drm).cast::<VkDeviceCreateInfo>(),
        ..xr_vk_dev_ci
    };
    let mut vk_dev_no_drm: VkDevice = ptr::null();
    assert_eq!(
        unsafe {
            create_vk_dev(
                inst,
                &raw const xr_vk_dev_ci_no_drm,
                &raw mut vk_dev_no_drm,
                &raw mut vk_res,
            )
        },
        XrResult::SUCCESS
    );
    assert_eq!(vk_res, VK_SUCCESS);
    let injected_no_drm = MOCK_VK_DEVICE_EXTS.lock().unwrap().clone();
    assert!(
        injected_no_drm
            .iter()
            .any(|e| e == "VK_KHR_external_memory")
    );
    assert!(
        injected_no_drm
            .iter()
            .any(|e| e == "VK_KHR_external_memory_fd")
    );
    assert!(
        injected_no_drm
            .iter()
            .any(|e| e == "VK_EXT_external_memory_dma_buf")
    );
    assert!(
        injected_no_drm
            .iter()
            .any(|e| e == "VK_KHR_external_semaphore")
    );
    assert!(
        injected_no_drm
            .iter()
            .any(|e| e == "VK_KHR_external_semaphore_fd")
    );
    assert!(
        !injected_no_drm
            .iter()
            .any(|e| e == "VK_EXT_image_drm_format_modifier"),
        "不支持 DRM modifier 的设备不应被强行注入 VK_EXT_image_drm_format_modifier: {injected_no_drm:?}"
    );

    // 3) 未调用 xrGetVulkanGraphicsRequirements(2)KHR 前创建 Vulkan Session 必须返回 ERROR_GRAPHICS_REQUIREMENTS_CALL_MISSING
    let create_sess: pfn::CreateSession = unsafe { load_fn(gipa, inst, c"xrCreateSession") };
    let binding = GraphicsBindingVulkanKHR {
        ty: GraphicsBindingVulkanKHR::TYPE,
        next: ptr::null(),
        instance: vk_inst,
        physical_device: vk_phys,
        device: vk_dev,
        queue_family_index: 0,
        queue_index: 0,
    };
    let sess_ci = SessionCreateInfo {
        ty: SessionCreateInfo::TYPE,
        next: (&raw const binding).cast::<c_void>(),
        create_flags: SessionCreateFlags::EMPTY,
        system_id: sys_id,
    };
    let mut sess = Session::NULL;
    assert_eq!(
        unsafe { create_sess(inst, &raw const sess_ci, &raw mut sess) },
        XrResult::ERROR_GRAPHICS_REQUIREMENTS_CALL_MISSING
    );

    // 调用 GraphicsRequirements2 后校验空设备拒绝与合法绑定创建成功
    let mut reqs = GraphicsRequirementsVulkanKHR {
        ty: GraphicsRequirementsVulkanKHR::TYPE,
        next: ptr::null_mut(),
        min_api_version_supported: Version::new(0, 0, 0),
        max_api_version_supported: Version::new(0, 0, 0),
    };
    assert_eq!(
        unsafe { get_vk_reqs2(inst, sys_id, &raw mut reqs) },
        XrResult::SUCCESS
    );
    assert!(reqs.min_api_version_supported >= Version::new(1, 1, 0));

    let bad_binding = GraphicsBindingVulkanKHR {
        device: ptr::null(),
        ..binding
    };
    let bad_sess_ci = SessionCreateInfo {
        next: (&raw const bad_binding).cast::<c_void>(),
        ..sess_ci
    };
    assert_eq!(
        unsafe { create_sess(inst, &raw const bad_sess_ci, &raw mut sess) },
        XrResult::ERROR_GRAPHICS_DEVICE_INVALID
    );

    assert_eq!(
        unsafe { create_sess(inst, &raw const sess_ci, &raw mut sess) },
        XrResult::SUCCESS
    );
    assert_ne!(sess, Session::NULL);

    let destroy_sess: pfn::DestroySession = unsafe { load_fn(gipa, inst, c"xrDestroySession") };
    let destroy_inst: pfn::DestroyInstance = unsafe { load_fn(gipa, inst, c"xrDestroyInstance") };
    assert_eq!(unsafe { destroy_sess(sess) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_inst(inst) }, XrResult::SUCCESS);
}

#[test]
fn hand_joints_extrapolate_with_view_space_zero_drift_and_100ms_clamp() {
    let gipa = negotiate_gipa();
    let server = MockRenderServer::start("hand-extrap-view", 1);
    let inst = server
        .create_instance_with_exts(gipa, &[c"XR_MND_headless", c"XR_EXT_hand_tracking"])
        .expect("创建手势外推测试实例失败");

    let get_sys: pfn::GetSystem = unsafe { load_fn(gipa, inst, c"xrGetSystem") };
    let create_sess: pfn::CreateSession = unsafe { load_fn(gipa, inst, c"xrCreateSession") };
    let begin_sess: pfn::BeginSession = unsafe { load_fn(gipa, inst, c"xrBeginSession") };
    let create_ref_space: pfn::CreateReferenceSpace =
        unsafe { load_fn(gipa, inst, c"xrCreateReferenceSpace") };
    let create_hand: pfn::CreateHandTrackerEXT =
        unsafe { load_fn(gipa, inst, c"xrCreateHandTrackerEXT") };
    let locate_hand: pfn::LocateHandJointsEXT =
        unsafe { load_fn(gipa, inst, c"xrLocateHandJointsEXT") };
    let destroy_hand: pfn::DestroyHandTrackerEXT =
        unsafe { load_fn(gipa, inst, c"xrDestroyHandTrackerEXT") };
    let destroy_space: pfn::DestroySpace = unsafe { load_fn(gipa, inst, c"xrDestroySpace") };
    let destroy_sess: pfn::DestroySession = unsafe { load_fn(gipa, inst, c"xrDestroySession") };
    let destroy_inst: pfn::DestroyInstance = unsafe { load_fn(gipa, inst, c"xrDestroyInstance") };

    let mut sys_id = SystemId::NULL;
    let sys_info = SystemGetInfo {
        ty: SystemGetInfo::TYPE,
        next: ptr::null(),
        form_factor: FormFactor::HEAD_MOUNTED_DISPLAY,
    };
    assert_eq!(
        unsafe { get_sys(inst, &raw const sys_info, &raw mut sys_id) },
        XrResult::SUCCESS
    );

    let mut sess = Session::NULL;
    let sess_ci = SessionCreateInfo {
        ty: SessionCreateInfo::TYPE,
        next: ptr::null(),
        create_flags: SessionCreateFlags::EMPTY,
        system_id: sys_id,
    };
    assert_eq!(
        unsafe { create_sess(inst, &raw const sess_ci, &raw mut sess) },
        XrResult::SUCCESS
    );
    let begin_info = SessionBeginInfo {
        ty: SessionBeginInfo::TYPE,
        next: ptr::null(),
        primary_view_configuration_type: ViewConfigurationType::PRIMARY_STEREO,
    };
    assert_eq!(
        unsafe { begin_sess(sess, &raw const begin_info) },
        XrResult::SUCCESS
    );

    let mut view_space = Space::NULL;
    let view_ci = ReferenceSpaceCreateInfo {
        ty: ReferenceSpaceCreateInfo::TYPE,
        next: ptr::null(),
        reference_space_type: ReferenceSpaceType::VIEW,
        pose_in_reference_space: identity_xr_pose(),
    };
    assert_eq!(
        unsafe { create_ref_space(sess, &raw const view_ci, &raw mut view_space) },
        XrResult::SUCCESS
    );

    let mut stage_space = Space::NULL;
    let stage_ci = ReferenceSpaceCreateInfo {
        ty: ReferenceSpaceCreateInfo::TYPE,
        next: ptr::null(),
        reference_space_type: ReferenceSpaceType::STAGE,
        pose_in_reference_space: identity_xr_pose(),
    };
    assert_eq!(
        unsafe { create_ref_space(sess, &raw const stage_ci, &raw mut stage_space) },
        XrResult::SUCCESS
    );

    let mut tracker = HandTrackerEXT::NULL;
    let ht_ci = HandTrackerCreateInfoEXT {
        ty: HandTrackerCreateInfoEXT::TYPE,
        next: ptr::null(),
        hand: HandEXT::LEFT,
        hand_joint_set: HandJointSetEXT::DEFAULT,
    };
    assert_eq!(
        unsafe { create_hand(sess, &raw const ht_ci, &raw mut tracker) },
        XrResult::SUCCESS
    );

    // 场景 1：HMD (VIEW) 与手部 26 关节以完全相同的匀速直线速度 v=(1.5, -0.5, 0.8) m/s 同步运动，
    // 在 sample_time + 20ms 处以 VIEW 为 base_space 查询，相对位置必须保持零漂移。
    let t0 = MonotonicNs::from_raw_ns(90_000_000_000);
    let dt_ns = 20_000_000i64;
    let t1 = t0.saturating_add_ns(dt_ns);
    let t_pred = t1.saturating_add_ns(dt_ns);

    let vel = Vec3f {
        x: 1.5,
        y: -0.5,
        z: 0.8,
    };
    let hmd_p0 = Vec3f {
        x: 0.2,
        y: 1.6,
        z: -0.1,
    };
    let hmd_p1 = Vec3f {
        x: hmd_p0.x + vel.x * 0.02,
        y: hmd_p0.y + vel.y * 0.02,
        z: hmd_p0.z + vel.z * 0.02,
    };

    let make_hand_at = |base_pos: Vec3f,
                        yaw_rad: f32,
                        lin_vel: Vec3f,
                        ang_vel: Vec3f|
     -> HandSkeletonState {
        let mut joints = [HandJointSample::default(); HAND_JOINT_COUNT];
        let q = Quatf {
            x: 0.0,
            y: (0.5 * yaw_rad).sin(),
            z: 0.0,
            w: (0.5 * yaw_rad).cos(),
        };
        for (i, j) in joints.iter_mut().enumerate() {
            *j = HandJointSample {
                pose: Posef {
                    orientation: q,
                    position: Vec3f {
                        x: base_pos.x + 0.15 + (i as f32) * 0.005,
                        y: base_pos.y - 0.25,
                        z: base_pos.z - 0.35,
                    },
                },
                radius: 0.01,
                flags: POSE_FLAGS_TRACKED,
                velocity_flags: 0x03,
                linear_velocity: lin_vel,
                angular_velocity: ang_vel,
            };
        }
        HandSkeletonState {
            joints,
            active: 1,
            _pad: [0; 7],
        }
    };

    server.shm_writer.publish_pose(
        1,
        &PoseFrameData {
            sample_time: t0,
            hmd: MotionPoseState {
                pose: Posef {
                    orientation: IDENTITY_QUAT,
                    position: hmd_p0,
                },
                linear_velocity: vel,
                angular_velocity: Vec3f::default(),
                flags: POSE_FLAGS_FULL_TRACKED_WITH_VELOCITY,
            },
            left_hand: make_hand_at(hmd_p0, 0.0, vel, Vec3f::default()),
            ..PoseFrameData::default()
        },
    );

    let mut joint_locs = [HandJointLocationEXT {
        location_flags: SpaceLocationFlags::EMPTY,
        pose: identity_xr_pose(),
        radius: 0.0,
    }; HAND_JOINT_COUNT];
    let mut joint_vels = [HandJointVelocityEXT {
        velocity_flags: SpaceVelocityFlags::EMPTY,
        linear_velocity: XrVec3 {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        },
        angular_velocity: XrVec3 {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        },
    }; HAND_JOINT_COUNT];
    let mut vel_struct = HandJointVelocitiesEXT {
        ty: HandJointVelocitiesEXT::TYPE,
        next: ptr::null_mut(),
        joint_count: HAND_JOINT_COUNT as u32,
        joint_velocities: joint_vels.as_mut_ptr(),
    };
    let mut locs_struct = HandJointLocationsEXT {
        ty: HandJointLocationsEXT::TYPE,
        next: (&raw mut vel_struct).cast::<c_void>(),
        is_active: openxr_sys::Bool32::from_raw(0),
        joint_count: HAND_JOINT_COUNT as u32,
        joint_locations: joint_locs.as_mut_ptr(),
    };

    let info0 = HandJointsLocateInfoEXT {
        ty: HandJointsLocateInfoEXT::TYPE,
        next: ptr::null(),
        base_space: view_space,
        time: Time::from_nanos(t0.as_ns()),
    };
    assert_eq!(
        unsafe { locate_hand(tracker, &raw const info0, &raw mut locs_struct) },
        XrResult::SUCCESS
    );

    server.shm_writer.publish_pose(
        1,
        &PoseFrameData {
            sample_time: t1,
            hmd: MotionPoseState {
                pose: Posef {
                    orientation: IDENTITY_QUAT,
                    position: hmd_p1,
                },
                linear_velocity: vel,
                angular_velocity: Vec3f::default(),
                flags: POSE_FLAGS_FULL_TRACKED_WITH_VELOCITY,
            },
            left_hand: make_hand_at(hmd_p1, 0.0, vel, Vec3f::default()),
            ..PoseFrameData::default()
        },
    );
    let info_pred = HandJointsLocateInfoEXT {
        ty: HandJointsLocateInfoEXT::TYPE,
        next: ptr::null(),
        base_space: view_space,
        time: Time::from_nanos(t_pred.as_ns()),
    };
    assert_eq!(
        unsafe { locate_hand(tracker, &raw const info_pred, &raw mut locs_struct) },
        XrResult::SUCCESS
    );
    assert_eq!(locs_struct.is_active.into_raw(), 1);
    for i in 0..HAND_JOINT_COUNT {
        let expected_x = 0.15 + (i as f32) * 0.005;
        assert!(
            (joint_locs[i].pose.position.x - expected_x).abs() < 1e-4,
            "joint[{i}] 相对 VIEW X 漂移: 期望 {expected_x}, 实际 {}",
            joint_locs[i].pose.position.x
        );
        assert!((joint_locs[i].pose.position.y - (-0.25)).abs() < 1e-4);
        assert!((joint_locs[i].pose.position.z - (-0.35)).abs() < 1e-4);
        assert!(
            joint_vels[i]
                .velocity_flags
                .contains(SpaceVelocityFlags::LINEAR_VALID)
        );
        assert!(joint_vels[i].linear_velocity.x.abs() < 1e-3);
        assert!(joint_vels[i].linear_velocity.y.abs() < 1e-3);
        assert!(joint_vels[i].linear_velocity.z.abs() < 1e-3);
    }

    // 场景 2：同一帧内以 STAGE 为 base_space 查询 +500ms 与 -500ms，验证原生透传不做未来外推漂移
    let far_future = Time::from_nanos(t1.saturating_add_ns(500_000_000).as_ns());
    let info_future = HandJointsLocateInfoEXT {
        ty: HandJointsLocateInfoEXT::TYPE,
        next: ptr::null(),
        base_space: stage_space,
        time: far_future,
    };
    assert_eq!(
        unsafe { locate_hand(tracker, &raw const info_future, &raw mut locs_struct) },
        XrResult::SUCCESS
    );
    let expected_raw_pos_x = hmd_p1.x + 0.15;
    assert!(
        (joint_locs[0].pose.position.x - expected_raw_pos_x).abs() < 1e-4,
        "+500ms 不应做未来外推 (x={expected_raw_pos_x}), 实际={}",
        joint_locs[0].pose.position.x
    );

    let far_past = Time::from_nanos(t1.saturating_add_ns(-500_000_000).as_ns());
    let info_past = HandJointsLocateInfoEXT {
        ty: HandJointsLocateInfoEXT::TYPE,
        next: ptr::null(),
        base_space: stage_space,
        time: far_past,
    };
    assert_eq!(
        unsafe { locate_hand(tracker, &raw const info_past, &raw mut locs_struct) },
        XrResult::SUCCESS
    );
    assert!(
        (joint_locs[0].pose.position.x - expected_raw_pos_x).abs() < 1e-4,
        "-500ms 不应做反向外推 (x={expected_raw_pos_x}), 实际={}",
        joint_locs[0].pose.position.x
    );

    // 场景 3：HMD (VIEW) 与手部关节绕 Y 轴同角速度（2.0 rad/s）同步旋转，原生相对姿态保持恒定零漂移
    let t2 = t1.saturating_add_ns(50_000_000);
    let t3 = t2.saturating_add_ns(dt_ns);
    let t3_pred = t3.saturating_add_ns(dt_ns);
    let omega_y = 2.0f32;
    let yaw0 = 0.10f32;
    let yaw1 = yaw0 + omega_y * 0.02;
    let hand_yaw_offset = 0.25f32;
    let q_yaw = |rad: f32| Quatf {
        x: 0.0,
        y: (0.5 * rad).sin(),
        z: 0.0,
        w: (0.5 * rad).cos(),
    };
    let ang_v = Vec3f {
        x: 0.0,
        y: omega_y,
        z: 0.0,
    };

    let origin = Vec3f::default();
    server.shm_writer.publish_pose(
        1,
        &PoseFrameData {
            sample_time: t2,
            hmd: MotionPoseState {
                pose: Posef {
                    orientation: q_yaw(yaw0),
                    position: origin,
                },
                linear_velocity: Vec3f::default(),
                angular_velocity: ang_v,
                flags: POSE_FLAGS_FULL_TRACKED_WITH_VELOCITY,
            },
            left_hand: make_hand_at(origin, yaw0 + hand_yaw_offset, Vec3f::default(), ang_v),
            ..PoseFrameData::default()
        },
    );
    let info_rot0 = HandJointsLocateInfoEXT {
        ty: HandJointsLocateInfoEXT::TYPE,
        next: ptr::null(),
        base_space: view_space,
        time: Time::from_nanos(t2.as_ns()),
    };
    assert_eq!(
        unsafe { locate_hand(tracker, &raw const info_rot0, &raw mut locs_struct) },
        XrResult::SUCCESS
    );

    server.shm_writer.publish_pose(
        1,
        &PoseFrameData {
            sample_time: t3,
            hmd: MotionPoseState {
                pose: Posef {
                    orientation: q_yaw(yaw1),
                    position: origin,
                },
                linear_velocity: Vec3f::default(),
                angular_velocity: ang_v,
                flags: POSE_FLAGS_FULL_TRACKED_WITH_VELOCITY,
            },
            left_hand: make_hand_at(origin, yaw1 + hand_yaw_offset, Vec3f::default(), ang_v),
            ..PoseFrameData::default()
        },
    );
    let info_rot_pred = HandJointsLocateInfoEXT {
        ty: HandJointsLocateInfoEXT::TYPE,
        next: ptr::null(),
        base_space: view_space,
        time: Time::from_nanos(t3_pred.as_ns()),
    };
    assert_eq!(
        unsafe { locate_hand(tracker, &raw const info_rot_pred, &raw mut locs_struct) },
        XrResult::SUCCESS
    );
    let expected_rel_q = q_yaw(hand_yaw_offset);
    let dot = (joint_locs[0].pose.orientation.x * expected_rel_q.x
        + joint_locs[0].pose.orientation.y * expected_rel_q.y
        + joint_locs[0].pose.orientation.z * expected_rel_q.z
        + joint_locs[0].pose.orientation.w * expected_rel_q.w)
        .abs();
    assert!(
        (dot - 1.0).abs() < 1e-4,
        "同步旋转外推 +20ms 后手部相对 VIEW 姿态应保持恒定零漂移，dot={dot}"
    );

    assert_eq!(unsafe { destroy_hand(tracker) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_space(stage_space) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_space(view_space) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_sess(sess) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_inst(inst) }, XrResult::SUCCESS);
}

#[test]
fn swapchain_acquire_reserves_inflight_slots_and_wait_returns_timeout_expired_until_consumed() {
    let server = MockRenderServer::start("sc-inflight-wait", 1);
    *server.control.defer_end_frame_consume.lock().unwrap() = true;
    let gipa = negotiate_gipa();
    let inst = server
        .create_instance_with_exts(gipa, &[c"XR_MND_headless"])
        .expect("创建实例失败");
    let (_sys_id, sess) = create_headless_session(gipa, inst);

    let create_space: pfn::CreateReferenceSpace =
        unsafe { load_fn(gipa, inst, c"xrCreateReferenceSpace") };
    let create_sc: pfn::CreateSwapchain = unsafe { load_fn(gipa, inst, c"xrCreateSwapchain") };
    let acquire_sc: pfn::AcquireSwapchainImage =
        unsafe { load_fn(gipa, inst, c"xrAcquireSwapchainImage") };
    let wait_sc: pfn::WaitSwapchainImage = unsafe { load_fn(gipa, inst, c"xrWaitSwapchainImage") };
    let release_sc: pfn::ReleaseSwapchainImage =
        unsafe { load_fn(gipa, inst, c"xrReleaseSwapchainImage") };
    let wait_frame: pfn::WaitFrame = unsafe { load_fn(gipa, inst, c"xrWaitFrame") };
    let begin_frame: pfn::BeginFrame = unsafe { load_fn(gipa, inst, c"xrBeginFrame") };
    let end_frame: pfn::EndFrame = unsafe { load_fn(gipa, inst, c"xrEndFrame") };
    let destroy_sc: pfn::DestroySwapchain = unsafe { load_fn(gipa, inst, c"xrDestroySwapchain") };
    let destroy_space: pfn::DestroySpace = unsafe { load_fn(gipa, inst, c"xrDestroySpace") };
    let destroy_sess: pfn::DestroySession = unsafe { load_fn(gipa, inst, c"xrDestroySession") };
    let destroy_inst: pfn::DestroyInstance = unsafe { load_fn(gipa, inst, c"xrDestroyInstance") };

    let space_ci = ReferenceSpaceCreateInfo {
        ty: ReferenceSpaceCreateInfo::TYPE,
        next: ptr::null(),
        reference_space_type: ReferenceSpaceType::LOCAL,
        pose_in_reference_space: identity_xr_pose(),
    };
    let mut local_space = Space::NULL;
    assert_eq!(
        unsafe { create_space(sess, &raw const space_ci, &raw mut local_space) },
        XrResult::SUCCESS
    );

    let sc_ci = openxr_sys::SwapchainCreateInfo {
        ty: openxr_sys::SwapchainCreateInfo::TYPE,
        next: ptr::null(),
        create_flags: openxr_sys::SwapchainCreateFlags::EMPTY,
        usage_flags: openxr_sys::SwapchainUsageFlags::COLOR_ATTACHMENT,
        format: 43,
        sample_count: 1,
        width: 512,
        height: 512,
        face_count: 1,
        array_size: 1,
        mip_count: 1,
    };
    let mut sc = openxr_sys::Swapchain::NULL;
    assert_eq!(
        unsafe { create_sc(sess, &raw const sc_ci, &raw mut sc) },
        XrResult::SUCCESS
    );

    let submit_frame = |display_t: i64| {
        *server.control.next_wait_frame_time.lock().unwrap() = MonotonicNs::from_raw_ns(display_t);
        let mut fs = FrameState {
            ty: FrameState::TYPE,
            next: ptr::null_mut(),
            predicted_display_time: Time::from_nanos(0),
            predicted_display_period: Duration::from_nanos(0),
            should_render: openxr_sys::Bool32::from_raw(0),
        };
        assert_eq!(
            unsafe { wait_frame(sess, ptr::null(), &raw mut fs) },
            XrResult::SUCCESS
        );
        assert_eq!(unsafe { begin_frame(sess, ptr::null()) }, XrResult::SUCCESS);
        let mut idx = u32::MAX;
        assert_eq!(
            unsafe { acquire_sc(sc, ptr::null(), &raw mut idx) },
            XrResult::SUCCESS
        );
        let wi = openxr_sys::SwapchainImageWaitInfo {
            ty: openxr_sys::SwapchainImageWaitInfo::TYPE,
            next: ptr::null(),
            timeout: Duration::from_nanos(1_000_000),
        };
        assert_eq!(unsafe { wait_sc(sc, &raw const wi) }, XrResult::SUCCESS);
        assert_eq!(unsafe { release_sc(sc, ptr::null()) }, XrResult::SUCCESS);

        let view = openxr_sys::CompositionLayerProjectionView {
            ty: openxr_sys::CompositionLayerProjectionView::TYPE,
            next: ptr::null(),
            pose: identity_xr_pose(),
            fov: openxr_sys::Fovf {
                angle_left: -0.8,
                angle_right: 0.8,
                angle_up: 0.8,
                angle_down: -0.8,
            },
            sub_image: openxr_sys::SwapchainSubImage {
                swapchain: sc,
                image_rect: openxr_sys::Rect2Di {
                    offset: openxr_sys::Offset2Di { x: 0, y: 0 },
                    extent: openxr_sys::Extent2Di {
                        width: 512,
                        height: 512,
                    },
                },
                image_array_index: 0,
            },
        };
        let views = [view, view];
        let layer = openxr_sys::CompositionLayerProjection {
            ty: openxr_sys::CompositionLayerProjection::TYPE,
            next: ptr::null(),
            layer_flags: openxr_sys::CompositionLayerFlags::EMPTY,
            space: local_space,
            view_count: 2,
            views: views.as_ptr(),
        };
        let layer_ptr = (&raw const layer).cast::<openxr_sys::CompositionLayerBaseHeader>();
        let end_info = openxr_sys::FrameEndInfo {
            ty: openxr_sys::FrameEndInfo::TYPE,
            next: ptr::null(),
            display_time: fs.predicted_display_time,
            environment_blend_mode: openxr_sys::EnvironmentBlendMode::OPAQUE,
            layer_count: 1,
            layers: &raw const layer_ptr,
        };
        assert_eq!(
            unsafe { end_frame(sess, &raw const end_info) },
            XrResult::SUCCESS
        );
        idx
    };

    // MockSwapchain 共 2 个槽位：连续提交 2 帧且服务端暂不归还，全部 2 个槽位进入 InFlightConsumer
    assert_eq!(submit_frame(100_000_000), 0);
    assert_eq!(submit_frame(111_111_111), 1);

    // 1) 按 OpenXR 1.0 Section 10.7，两槽均处于 InFlightConsumer 时 Acquire 不得报 ERROR_CALL_ORDER_INVALID，而是预约最早在途槽位
    let mut reserved0 = u32::MAX;
    let mut reserved1 = u32::MAX;
    assert_eq!(
        unsafe { acquire_sc(sc, ptr::null(), &raw mut reserved0) },
        XrResult::SUCCESS
    );
    assert_eq!(reserved0, 0);
    assert_eq!(
        unsafe { acquire_sc(sc, ptr::null(), &raw mut reserved1) },
        XrResult::SUCCESS
    );
    assert_eq!(reserved1, 1);

    // 2) 当全部 2 槽都已被应用 Acquire 且未 Release 时，第 3 次 Acquire 必须返回 ERROR_CALL_ORDER_INVALID
    let mut overflow = u32::MAX;
    assert_eq!(
        unsafe { acquire_sc(sc, ptr::null(), &raw mut overflow) },
        XrResult::ERROR_CALL_ORDER_INVALID
    );

    // 3) 服务端尚未 complete_consume 时，xrWaitSwapchainImage 必须返回 XR_TIMEOUT_EXPIRED，且禁止提前 Release
    let zero_wait = openxr_sys::SwapchainImageWaitInfo {
        ty: openxr_sys::SwapchainImageWaitInfo::TYPE,
        next: ptr::null(),
        timeout: Duration::from_nanos(0),
    };
    assert_eq!(
        unsafe { wait_sc(sc, &raw const zero_wait) },
        XrResult::TIMEOUT_EXPIRED
    );
    assert_eq!(
        unsafe { release_sc(sc, ptr::null()) },
        XrResult::ERROR_CALL_ORDER_INVALID
    );

    // 4) 服务端完成消费归还后，下一次 xrWaitSwapchainImage 继续等待同一队首槽位并返回 XR_SUCCESS
    *server.control.flush_deferred_consume.lock().unwrap() = true;
    assert_eq!(
        unsafe { wait_sc(sc, &raw const zero_wait) },
        XrResult::SUCCESS
    );
    assert_eq!(unsafe { release_sc(sc, ptr::null()) }, XrResult::SUCCESS);
    assert_eq!(
        unsafe { wait_sc(sc, &raw const zero_wait) },
        XrResult::SUCCESS
    );
    assert_eq!(unsafe { release_sc(sc, ptr::null()) }, XrResult::SUCCESS);

    assert_eq!(unsafe { destroy_sc(sc) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_space(local_space) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_sess(sess) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_inst(inst) }, XrResult::SUCCESS);
}

#[test]
fn xr_wait_frame_throttles_by_display_period_and_end_session_resets_frame_state_and_exits() {
    let gipa = negotiate_gipa();
    let server = MockRenderServer::start("pacing-exit", 1);
    let inst = server
        .create_instance_with_exts(gipa, &[c"XR_MND_headless"])
        .expect("创建实例失败");
    let (_sys_id, sess) = create_headless_session(gipa, inst);

    let wait_frame: pfn::WaitFrame = unsafe { load_fn(gipa, inst, c"xrWaitFrame") };
    let begin_frame: pfn::BeginFrame = unsafe { load_fn(gipa, inst, c"xrBeginFrame") };
    let end_frame: pfn::EndFrame = unsafe { load_fn(gipa, inst, c"xrEndFrame") };
    let request_exit: pfn::RequestExitSession =
        unsafe { load_fn(gipa, inst, c"xrRequestExitSession") };
    let end_session: pfn::EndSession = unsafe { load_fn(gipa, inst, c"xrEndSession") };
    let begin_session: pfn::BeginSession = unsafe { load_fn(gipa, inst, c"xrBeginSession") };
    let poll_event: pfn::PollEvent = unsafe { load_fn(gipa, inst, c"xrPollEvent") };
    let destroy_sess: pfn::DestroySession = unsafe { load_fn(gipa, inst, c"xrDestroySession") };
    let destroy_inst: pfn::DestroyInstance = unsafe { load_fn(gipa, inst, c"xrDestroyInstance") };

    // 清空初始事件队列
    loop {
        let mut ev = EventDataBuffer {
            ty: EventDataBuffer::TYPE,
            next: ptr::null_mut(),
            varying: [0; 4000],
        };
        if unsafe { poll_event(inst, &raw mut ev) } != XrResult::SUCCESS {
            break;
        }
    }

    // 连续跑 4 帧（90Hz ~ 11.11ms/帧）：首帧零延迟，后续 3 次间隔累计至少 >= 28ms
    let t_start = std::time::Instant::now();
    for _ in 0..4 {
        let mut fs = FrameState {
            ty: FrameState::TYPE,
            next: ptr::null_mut(),
            predicted_display_time: Time::from_nanos(0),
            predicted_display_period: Duration::from_nanos(0),
            should_render: openxr_sys::Bool32::from_raw(0),
        };
        assert_eq!(
            unsafe { wait_frame(sess, ptr::null(), &raw mut fs) },
            XrResult::SUCCESS
        );
        assert_eq!(unsafe { begin_frame(sess, ptr::null()) }, XrResult::SUCCESS);
        let end_info = openxr_sys::FrameEndInfo {
            ty: openxr_sys::FrameEndInfo::TYPE,
            next: ptr::null(),
            display_time: fs.predicted_display_time,
            environment_blend_mode: openxr_sys::EnvironmentBlendMode::OPAQUE,
            layer_count: 0,
            layers: ptr::null(),
        };
        assert_eq!(
            unsafe { end_frame(sess, &raw const end_info) },
            XrResult::SUCCESS
        );
    }
    let elapsed = t_start.elapsed();
    assert!(
        elapsed >= std::time::Duration::from_millis(28),
        "4 paced frames at ~90Hz must take >= 28ms instead of spinning unconstrained; got {elapsed:?}"
    );

    // 模拟未 EndFrame 的半帧状态后执行 RequestExitSession -> STOPPING -> EndSession：
    // 必须推进至 IDLE -> EXITING（使 hello_xr 正常退出而不死循环重启），且服务端同步重置帧状态。
    let mut fs_half = FrameState {
        ty: FrameState::TYPE,
        next: ptr::null_mut(),
        predicted_display_time: Time::from_nanos(0),
        predicted_display_period: Duration::from_nanos(0),
        should_render: openxr_sys::Bool32::from_raw(0),
    };
    assert_eq!(
        unsafe { wait_frame(sess, ptr::null(), &raw mut fs_half) },
        XrResult::SUCCESS
    );
    assert_eq!(unsafe { request_exit(sess) }, XrResult::SUCCESS);
    assert_eq!(unsafe { end_session(sess) }, XrResult::SUCCESS);

    let mut states = Vec::new();
    loop {
        let mut ev = EventDataBuffer {
            ty: EventDataBuffer::TYPE,
            next: ptr::null_mut(),
            varying: [0; 4000],
        };
        if unsafe { poll_event(inst, &raw mut ev) } != XrResult::SUCCESS {
            break;
        }
        if ev.ty == EventDataSessionStateChanged::TYPE {
            let sc_ev = unsafe { &*((&raw const ev).cast::<EventDataSessionStateChanged>()) };
            states.push(sc_ev.state);
        }
    }
    assert_eq!(
        states,
        vec![
            SessionState::VISIBLE,
            SessionState::SYNCHRONIZED,
            SessionState::STOPPING,
            SessionState::IDLE,
            SessionState::EXITING
        ],
        "xrRequestExitSession + xrEndSession from FOCUSED must step down VISIBLE -> SYNCHRONIZED -> STOPPING -> IDLE -> EXITING"
    );

    let _ = begin_session;
    assert_eq!(unsafe { destroy_sess(sess) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_inst(inst) }, XrResult::SUCCESS);
}

#[test]
fn concurrent_wait_swapchain_image_does_not_block_sibling_thread_frame_rpcs_via_render_ipc_pool() {
    let gipa = negotiate_gipa();
    let dir = TestTempDir::new("concurrent-ipc-pool");
    let sock_path = dir.path().join("openxr.sock");
    let listener = UnixListener::bind(&sock_path).expect("绑定并发测试 openxr.sock 失败");
    let shm_writer =
        Arc::new(TrackingShmWriter::create("pico-oxr-concurrent-pool").expect("创建 SHM 失败"));

    let expected_token = [0xA5u8; 16];
    let (parked_tx, parked_rx) = std::sync::mpsc::channel::<()>();
    let (wake_tx, wake_rx) = std::sync::mpsc::channel::<()>();
    let attached_handshakes = Arc::new(AtomicU64::new(0));
    let attached_bg = Arc::clone(&attached_handshakes);
    let shm_bg = Arc::clone(&shm_writer);

    let server_thread = thread::spawn(move || {
        let (stream0, _) = listener
            .accept()
            .expect("accept primary openxr pool connection");
        let shm0 = Arc::clone(&shm_bg);
        let parked0 = parked_tx.clone();
        let h0 = thread::spawn(move || {
            while let Ok((req, _fds)) = recv_render_request(&stream0) {
                match req {
                    RenderRequestEnvelope::Handshake(hs) => {
                        assert_eq!(hs.attach_client_token, None);
                        let ro_fd = shm0.export_readonly_fd().unwrap();
                        let ok = Ok(RenderOkEnvelope::Handshake(RenderHandshakeOk {
                            negotiated_version: IpcVersion::CURRENT,
                            runtime_name: "pico-rs-pool-test".to_owned(),
                            client_token: Some(expected_token),
                            recommended_eye_width: 0,
                            recommended_eye_height: 0,
                        }));
                        send_render_response(&stream0, &ok, &[ro_fd.as_fd()]).unwrap();
                    }
                    RenderRequestEnvelope::CreateSession(_) => {
                        let ok = Ok(RenderOkEnvelope::CreateSession(CreateSessionOk {
                            session_id: 1,
                        }));
                        send_render_response(&stream0, &ok, &[]).unwrap();
                    }
                    RenderRequestEnvelope::CreateSwapchain(_) => {
                        let ok = Ok(RenderOkEnvelope::CreateSwapchain(CreateSwapchainOk {
                            swapchain_id: 10,
                            backing: SwapchainBacking::MetadataOnly { slot_count: 2 },
                        }));
                        send_render_response(&stream0, &ok, &[]).unwrap();
                    }
                    RenderRequestEnvelope::AcquireSwapchainImage(_) => {
                        let ok = Ok(RenderOkEnvelope::AcquireSwapchainImage(
                            AcquireSwapchainImageOk { slot_index: 0 },
                        ));
                        send_render_response(&stream0, &ok, &[]).unwrap();
                    }
                    RenderRequestEnvelope::WaitSwapchainImage(_) => {
                        // Park socket 0 until Thread B finishes its WaitFrame RPC on socket 1!
                        let _ = parked0.send(());
                        let _ = wake_rx.recv_timeout(std::time::Duration::from_secs(3));
                        let ok = Ok(RenderOkEnvelope::WaitSwapchainImage(WaitSwapchainImageOk {
                            slot_index: 0,
                            timed_out: false,
                        }));
                        send_render_response(&stream0, &ok, &[]).unwrap();
                    }
                    RenderRequestEnvelope::ReleaseSwapchainImage(_) => {
                        let ok = Ok(RenderOkEnvelope::ReleaseSwapchainImage(
                            ReleaseSwapchainImageOk {
                                released_slot_index: 0,
                            },
                        ));
                        send_render_response(&stream0, &ok, &[]).unwrap();
                    }
                    RenderRequestEnvelope::DestroySwapchain(_) => {
                        let ok = Ok(RenderOkEnvelope::DestroySwapchain(DestroySwapchainOk));
                        send_render_response(&stream0, &ok, &[]).unwrap();
                    }
                    RenderRequestEnvelope::DestroySession(_) => {
                        let ok = Ok(RenderOkEnvelope::DestroySession(DestroySessionOk));
                        send_render_response(&stream0, &ok, &[]).unwrap();
                    }
                    RenderRequestEnvelope::EndSession(_) => {
                        let ok = Ok(RenderOkEnvelope::EndSession(EndSessionOk));
                        send_render_response(&stream0, &ok, &[]).unwrap();
                    }
                    other => panic!("unexpected request on parked primary socket: {other:?}"),
                }
            }
        });

        // Accept secondary pooled connection while primary socket is blocked inside WaitSwapchainImage!
        let (stream1, _) = listener
            .accept()
            .expect("accept secondary pooled openxr connection");
        let h1 = thread::spawn(move || {
            while let Ok((req, _fds)) = recv_render_request(&stream1) {
                match req {
                    RenderRequestEnvelope::Handshake(hs) => {
                        assert_eq!(hs.attach_client_token, Some(expected_token));
                        attached_bg.fetch_add(1, Ordering::AcqRel);
                        let ok = Ok(RenderOkEnvelope::Handshake(RenderHandshakeOk {
                            negotiated_version: IpcVersion::CURRENT,
                            runtime_name: "pico-rs-pool-test".to_owned(),
                            client_token: Some(expected_token),
                            recommended_eye_width: 0,
                            recommended_eye_height: 0,
                        }));
                        send_render_response(&stream1, &ok, &[]).unwrap();
                    }
                    RenderRequestEnvelope::WaitFrame(_) => {
                        let ok = Ok(RenderOkEnvelope::WaitFrame(WaitFrameOk {
                            predicted_display_time: MonotonicNs::now()
                                .saturating_add_ns(11_111_111),
                            predicted_display_period_ns: 11_111_111,
                            should_render: true,
                        }));
                        send_render_response(&stream1, &ok, &[]).unwrap();
                    }
                    RenderRequestEnvelope::DestroySwapchain(_) => {
                        let ok = Ok(RenderOkEnvelope::DestroySwapchain(DestroySwapchainOk));
                        send_render_response(&stream1, &ok, &[]).unwrap();
                    }
                    RenderRequestEnvelope::DestroySession(_) => {
                        let ok = Ok(RenderOkEnvelope::DestroySession(DestroySessionOk));
                        send_render_response(&stream1, &ok, &[]).unwrap();
                    }
                    _ => {}
                }
            }
        });

        let _ = h0.join();
        let _ = h1.join();
    });

    let inst = {
        let _guard = ENV_SOCKET_LOCK.lock().unwrap();
        // SAFETY: serialized under ENV_SOCKET_LOCK in test process.
        unsafe { std::env::set_var(ENV_OPENXR_SOCKET, &sock_path) };
        let create_instance: pfn::CreateInstance =
            unsafe { load_fn(gipa, Instance::NULL, c"xrCreateInstance") };
        let ext = c"XR_MND_headless".as_ptr();
        let ci = InstanceCreateInfo {
            ty: InstanceCreateInfo::TYPE,
            next: ptr::null(),
            create_flags: InstanceCreateFlags::EMPTY,
            application_info: ApplicationInfo {
                application_name: copy_name("pool-test"),
                application_version: 1,
                engine_name: copy_name("pico-test"),
                engine_version: 1,
                api_version: CURRENT_API_VERSION,
            },
            enabled_api_layer_count: 0,
            enabled_api_layer_names: ptr::null(),
            enabled_extension_count: 1,
            enabled_extension_names: &raw const ext,
        };
        let mut out = Instance::NULL;
        assert_eq!(
            unsafe { create_instance(&raw const ci, &raw mut out) },
            XrResult::SUCCESS
        );
        unsafe { std::env::remove_var(ENV_OPENXR_SOCKET) };
        out
    };

    let (_sys_id, sess) = create_headless_session(gipa, inst);
    let create_sc: pfn::CreateSwapchain = unsafe { load_fn(gipa, inst, c"xrCreateSwapchain") };
    let acquire_sc: pfn::AcquireSwapchainImage =
        unsafe { load_fn(gipa, inst, c"xrAcquireSwapchainImage") };
    let wait_sc: pfn::WaitSwapchainImage = unsafe { load_fn(gipa, inst, c"xrWaitSwapchainImage") };
    let release_sc: pfn::ReleaseSwapchainImage =
        unsafe { load_fn(gipa, inst, c"xrReleaseSwapchainImage") };
    let wait_frame: pfn::WaitFrame = unsafe { load_fn(gipa, inst, c"xrWaitFrame") };
    let destroy_sc: pfn::DestroySwapchain = unsafe { load_fn(gipa, inst, c"xrDestroySwapchain") };
    let destroy_sess: pfn::DestroySession = unsafe { load_fn(gipa, inst, c"xrDestroySession") };
    let destroy_inst: pfn::DestroyInstance = unsafe { load_fn(gipa, inst, c"xrDestroyInstance") };

    let sci = openxr_sys::SwapchainCreateInfo {
        ty: openxr_sys::SwapchainCreateInfo::TYPE,
        next: ptr::null(),
        create_flags: openxr_sys::SwapchainCreateFlags::EMPTY,
        usage_flags: openxr_sys::SwapchainUsageFlags::COLOR_ATTACHMENT,
        format: 43,
        sample_count: 1,
        width: 128,
        height: 128,
        face_count: 1,
        array_size: 1,
        mip_count: 1,
    };
    let mut sc = openxr_sys::Swapchain::NULL;
    assert_eq!(
        unsafe { create_sc(sess, &raw const sci, &raw mut sc) },
        XrResult::SUCCESS
    );
    let mut idx = u32::MAX;
    assert_eq!(
        unsafe { acquire_sc(sc, ptr::null(), &raw mut idx) },
        XrResult::SUCCESS
    );

    // Thread A parks inside xrWaitSwapchainImage (holding socket 0, NOT locking the whole pool!)
    let sc_raw = sc.into_raw();
    let waiter_thread = thread::spawn(move || {
        let sc_h = openxr_sys::Swapchain::from_raw(sc_raw);
        let wi = openxr_sys::SwapchainImageWaitInfo {
            ty: openxr_sys::SwapchainImageWaitInfo::TYPE,
            next: ptr::null(),
            timeout: Duration::from_nanos(2_000_000_000),
        };
        unsafe { wait_sc(sc_h, &raw const wi) }
    });

    parked_rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .expect("Thread A must reach server WaitSwapchainImage");

    // While Thread A is parked on socket 0, Thread B calls xrWaitFrame concurrently -> opens attached socket 1 and completes without waiting on Thread A!
    let t_b = std::time::Instant::now();
    let mut fs = FrameState {
        ty: FrameState::TYPE,
        next: ptr::null_mut(),
        predicted_display_time: Time::from_nanos(0),
        predicted_display_period: Duration::from_nanos(0),
        should_render: openxr_sys::Bool32::from_raw(0),
    };
    assert_eq!(
        unsafe { wait_frame(sess, ptr::null(), &raw mut fs) },
        XrResult::SUCCESS
    );
    assert!(
        t_b.elapsed() < std::time::Duration::from_millis(300),
        "xrWaitFrame on sibling thread must not block behind xrWaitSwapchainImage"
    );
    assert_eq!(attached_handshakes.load(Ordering::Acquire), 1);

    // Unblock Thread A and verify clean completion
    wake_tx.send(()).unwrap();
    assert_eq!(waiter_thread.join().unwrap(), XrResult::SUCCESS);
    assert_eq!(unsafe { release_sc(sc, ptr::null()) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_sc(sc) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_sess(sess) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_inst(inst) }, XrResult::SUCCESS);
    drop(shm_writer);
    let _ = server_thread.join();
}

#[test]
fn handshake_recommended_5184_resolution_and_wait_frame_locks_same_frame_pose_snapshot() {
    let gipa = negotiate_gipa();
    let dir = TestTempDir::new("rec-5184-and-pose-lock");
    let sock_path = dir.path().join("openxr.sock");
    let listener = UnixListener::bind(&sock_path).expect("bind openxr.sock");
    let shm_writer =
        Arc::new(TrackingShmWriter::create("pico-oxr-pose-lock-5184").expect("create SHM"));
    let shm_bg = Arc::clone(&shm_writer);
    let predicted_t = MonotonicNs::from_raw_ns(80_000_000_000);
    let captured_end_frame = Arc::new(Mutex::new(None));
    let captured_end_frame_bg = Arc::clone(&captured_end_frame);

    let server_thread = thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept openxr client");
        while let Ok((req, _fds)) = recv_render_request(&stream) {
            match req {
                RenderRequestEnvelope::Handshake(_) => {
                    let ro_fd = shm_bg.export_readonly_fd().unwrap();
                    let ok = Ok(RenderOkEnvelope::Handshake(RenderHandshakeOk {
                        negotiated_version: IpcVersion::CURRENT,
                        runtime_name: "pico-rs-5184".to_owned(),
                        client_token: None,
                        recommended_eye_width: 5184,
                        recommended_eye_height: 5184,
                    }));
                    send_render_response(&stream, &ok, &[ro_fd.as_fd()]).unwrap();
                }
                RenderRequestEnvelope::CreateSession(_) => {
                    let ok = Ok(RenderOkEnvelope::CreateSession(CreateSessionOk {
                        session_id: 1,
                    }));
                    send_render_response(&stream, &ok, &[]).unwrap();
                }
                RenderRequestEnvelope::CreateSwapchain(_) => {
                    let ok = Ok(RenderOkEnvelope::CreateSwapchain(CreateSwapchainOk {
                        swapchain_id: 42,
                        backing: SwapchainBacking::MetadataOnly { slot_count: 2 },
                    }));
                    send_render_response(&stream, &ok, &[]).unwrap();
                }
                RenderRequestEnvelope::WaitFrame(_) => {
                    let ok = Ok(RenderOkEnvelope::WaitFrame(WaitFrameOk {
                        predicted_display_time: predicted_t,
                        predicted_display_period_ns: 11_111_111,
                        should_render: true,
                    }));
                    send_render_response(&stream, &ok, &[]).unwrap();
                }
                RenderRequestEnvelope::BeginFrame(_) => {
                    let ok = Ok(RenderOkEnvelope::BeginFrame(BeginFrameOk {
                        frame_discarded: false,
                    }));
                    send_render_response(&stream, &ok, &[]).unwrap();
                }
                RenderRequestEnvelope::EndFrame(ef) => {
                    *captured_end_frame_bg.lock().unwrap() = Some(ef);
                    let ok = Ok(RenderOkEnvelope::EndFrame(EndFrameOk {
                        in_flight_slots: Vec::new(),
                    }));
                    send_render_response(&stream, &ok, &[]).unwrap();
                }
                RenderRequestEnvelope::DestroySwapchain(_) => {
                    let ok = Ok(RenderOkEnvelope::DestroySwapchain(DestroySwapchainOk));
                    send_render_response(&stream, &ok, &[]).unwrap();
                }
                RenderRequestEnvelope::EndSession(_) => {
                    let ok = Ok(RenderOkEnvelope::EndSession(EndSessionOk));
                    send_render_response(&stream, &ok, &[]).unwrap();
                }
                RenderRequestEnvelope::DestroySession(_) => {
                    let ok = Ok(RenderOkEnvelope::DestroySession(DestroySessionOk));
                    send_render_response(&stream, &ok, &[]).unwrap();
                }
                _ => {}
            }
        }
    });

    let inst = {
        let _guard = ENV_SOCKET_LOCK.lock().unwrap();
        // SAFETY: serialized under ENV_SOCKET_LOCK in test process.
        unsafe { std::env::set_var(ENV_OPENXR_SOCKET, &sock_path) };
        let create_instance: pfn::CreateInstance =
            unsafe { load_fn(gipa, Instance::NULL, c"xrCreateInstance") };
        let ext = c"XR_MND_headless".as_ptr();
        let ci = InstanceCreateInfo {
            ty: InstanceCreateInfo::TYPE,
            next: ptr::null(),
            create_flags: InstanceCreateFlags::EMPTY,
            application_info: ApplicationInfo {
                application_name: copy_name("pose-lock-test"),
                application_version: 1,
                engine_name: copy_name("pico-test"),
                engine_version: 1,
                api_version: CURRENT_API_VERSION,
            },
            enabled_api_layer_count: 0,
            enabled_api_layer_names: ptr::null(),
            enabled_extension_count: 1,
            enabled_extension_names: &raw const ext,
        };
        let mut out = Instance::NULL;
        assert_eq!(
            unsafe { create_instance(&raw const ci, &raw mut out) },
            XrResult::SUCCESS
        );
        out
    };

    let get_system: pfn::GetSystem = unsafe { load_fn(gipa, inst, c"xrGetSystem") };
    let enum_views: pfn::EnumerateViewConfigurationViews =
        unsafe { load_fn(gipa, inst, c"xrEnumerateViewConfigurationViews") };
    let create_session: pfn::CreateSession = unsafe { load_fn(gipa, inst, c"xrCreateSession") };
    let begin_session: pfn::BeginSession = unsafe { load_fn(gipa, inst, c"xrBeginSession") };
    let create_ref_space: pfn::CreateReferenceSpace =
        unsafe { load_fn(gipa, inst, c"xrCreateReferenceSpace") };
    let wait_frame: pfn::WaitFrame = unsafe { load_fn(gipa, inst, c"xrWaitFrame") };
    let begin_frame: pfn::BeginFrame = unsafe { load_fn(gipa, inst, c"xrBeginFrame") };
    let locate_space: pfn::LocateSpace = unsafe { load_fn(gipa, inst, c"xrLocateSpace") };
    let locate_views: pfn::LocateViews = unsafe { load_fn(gipa, inst, c"xrLocateViews") };
    let destroy_space: pfn::DestroySpace = unsafe { load_fn(gipa, inst, c"xrDestroySpace") };
    let destroy_sess: pfn::DestroySession = unsafe { load_fn(gipa, inst, c"xrDestroySession") };
    let destroy_inst: pfn::DestroyInstance = unsafe { load_fn(gipa, inst, c"xrDestroyInstance") };

    let mut sys_id = SystemId::NULL;
    let sgi = SystemGetInfo {
        ty: SystemGetInfo::TYPE,
        next: ptr::null(),
        form_factor: FormFactor::HEAD_MOUNTED_DISPLAY,
    };
    assert_eq!(
        unsafe { get_system(inst, &raw const sgi, &raw mut sys_id) },
        XrResult::SUCCESS
    );

    // 1) 验证 LegendPlus 5184x5184 推荐分辨率与上限精确透传至 xrEnumerateViewConfigurationViews
    let mut vcv = [openxr_sys::ViewConfigurationView {
        ty: openxr_sys::ViewConfigurationView::TYPE,
        next: ptr::null_mut(),
        recommended_image_rect_width: 0,
        max_image_rect_width: 0,
        recommended_image_rect_height: 0,
        max_image_rect_height: 0,
        recommended_swapchain_sample_count: 0,
        max_swapchain_sample_count: 0,
    }; 2];
    let mut view_count = 0u32;
    assert_eq!(
        unsafe {
            enum_views(
                inst,
                sys_id,
                ViewConfigurationType::PRIMARY_STEREO,
                2,
                &raw mut view_count,
                vcv.as_mut_ptr(),
            )
        },
        XrResult::SUCCESS
    );
    assert_eq!(view_count, 2);
    for v in &vcv {
        assert_eq!(v.recommended_image_rect_width, 5184);
        assert_eq!(v.recommended_image_rect_height, 5184);
        assert_eq!(v.max_image_rect_width, 5184);
        assert_eq!(v.max_image_rect_height, 5184);
    }

    // 2) 验证 xrWaitFrame 锁定本帧位姿快照后，即使中途新网络包改写 SHM，同帧 xrLocateSpace / xrLocateViews 严格保持同一快照不撕裂
    let mut sess = Session::NULL;
    let sci = SessionCreateInfo {
        ty: SessionCreateInfo::TYPE,
        next: ptr::null(),
        create_flags: SessionCreateFlags::EMPTY,
        system_id: sys_id,
    };
    assert_eq!(
        unsafe { create_session(inst, &raw const sci, &raw mut sess) },
        XrResult::SUCCESS
    );
    let sbi = SessionBeginInfo {
        ty: SessionBeginInfo::TYPE,
        next: ptr::null(),
        primary_view_configuration_type: ViewConfigurationType::PRIMARY_STEREO,
    };
    assert_eq!(
        unsafe { begin_session(sess, &raw const sbi) },
        XrResult::SUCCESS
    );

    let mut stage_space = Space::NULL;
    let mut view_space = Space::NULL;
    for (rt, out_sp) in [
        (ReferenceSpaceType::STAGE, &raw mut stage_space),
        (ReferenceSpaceType::VIEW, &raw mut view_space),
    ] {
        let rci = ReferenceSpaceCreateInfo {
            ty: ReferenceSpaceCreateInfo::TYPE,
            next: ptr::null(),
            reference_space_type: rt,
            pose_in_reference_space: identity_xr_pose(),
        };
        assert_eq!(
            unsafe { create_ref_space(sess, &raw const rci, out_sp) },
            XrResult::SUCCESS
        );
    }

    let frame_0 = PoseFrameData {
        sample_time: predicted_t,
        headset_timestamp_ns: 111_000_000,
        hmd: MotionPoseState {
            pose: Posef {
                orientation: IDENTITY_QUAT,
                position: Vec3f {
                    x: 0.25,
                    y: 1.60,
                    z: -0.10,
                },
            },
            linear_velocity: Vec3f::default(),
            angular_velocity: Vec3f::default(),
            flags: POSE_FLAGS_TRACKED,
        },
        ..PoseFrameData::default()
    };
    shm_writer.publish_pose(1, &frame_0);

    let mut fs = FrameState {
        ty: FrameState::TYPE,
        next: ptr::null_mut(),
        predicted_display_time: Time::from_nanos(0),
        predicted_display_period: Duration::from_nanos(0),
        should_render: openxr_sys::Bool32::from_raw(0),
    };
    assert_eq!(
        unsafe { wait_frame(sess, ptr::null(), &raw mut fs) },
        XrResult::SUCCESS
    );
    assert_eq!(unsafe { begin_frame(sess, ptr::null()) }, XrResult::SUCCESS);

    // 模拟渲染中途新一个 90Hz 网络包抵达改写 SHM (x 从 0.25 跳到 0.85)
    let mut frame_1 = frame_0;
    frame_1.headset_timestamp_ns = 122_111_111;
    frame_1.hmd.pose.position.x = 0.85;
    shm_writer.publish_pose(1, &frame_1);

    let mut loc = SpaceLocation {
        ty: SpaceLocation::TYPE,
        next: ptr::null_mut(),
        location_flags: SpaceLocationFlags::EMPTY,
        pose: identity_xr_pose(),
    };
    assert_eq!(
        unsafe {
            locate_space(
                view_space,
                stage_space,
                fs.predicted_display_time,
                &raw mut loc,
            )
        },
        XrResult::SUCCESS
    );
    assert!(
        (loc.pose.position.x - 0.25).abs() < 1e-5,
        "same-frame xrLocateSpace must use snapshot locked at xrWaitFrame (0.25), got {}",
        loc.pose.position.x
    );

    let vli = ViewLocateInfo {
        ty: ViewLocateInfo::TYPE,
        next: ptr::null(),
        view_configuration_type: ViewConfigurationType::PRIMARY_STEREO,
        display_time: fs.predicted_display_time,
        space: stage_space,
    };
    let mut vs = ViewState {
        ty: ViewState::TYPE,
        next: ptr::null_mut(),
        view_state_flags: ViewStateFlags::EMPTY,
    };
    let mut views = [View {
        ty: View::TYPE,
        next: ptr::null_mut(),
        pose: identity_xr_pose(),
        fov: openxr_sys::Fovf::default(),
    }; 2];
    let mut vcnt = 0u32;
    assert_eq!(
        unsafe {
            locate_views(
                sess,
                &raw const vli,
                &raw mut vs,
                2,
                &raw mut vcnt,
                views.as_mut_ptr(),
            )
        },
        XrResult::SUCCESS
    );
    let mid_eye_x = 0.5 * (views[0].pose.position.x + views[1].pose.position.x);
    assert!(
        (mid_eye_x - 0.25).abs() < 1e-4,
        "same-frame xrLocateViews midpoint must match locked snapshot (0.25), got {mid_eye_x}"
    );

    // 3) 验证应用层在 XrCompositionLayerProjectionView.pose 中传入偏移位置与旋转翻转时，
    //    xrEndFrame 发出的 render_head_pose 仍严格采用 xrWaitFrame 锁定的物理 HMD 中心位姿与原始头显时间戳！
    let create_sc: pfn::CreateSwapchain = unsafe { load_fn(gipa, inst, c"xrCreateSwapchain") };
    let destroy_sc: pfn::DestroySwapchain = unsafe { load_fn(gipa, inst, c"xrDestroySwapchain") };
    let end_frame: pfn::EndFrame = unsafe { load_fn(gipa, inst, c"xrEndFrame") };

    let mut sc = openxr_sys::Swapchain::NULL;
    let scci = openxr_sys::SwapchainCreateInfo {
        ty: openxr_sys::SwapchainCreateInfo::TYPE,
        next: ptr::null(),
        create_flags: openxr_sys::SwapchainCreateFlags::EMPTY,
        usage_flags: openxr_sys::SwapchainUsageFlags::COLOR_ATTACHMENT,
        format: 43, // VK_FORMAT_R8G8B8A8_SRGB
        sample_count: 1,
        width: 5184,
        height: 5184,
        face_count: 1,
        array_size: 1,
        mip_count: 1,
    };
    assert_eq!(
        unsafe { create_sc(sess, &raw const scci, &raw mut sc) },
        XrResult::SUCCESS
    );

    let sub_img = openxr_sys::SwapchainSubImage {
        swapchain: sc,
        image_rect: openxr_sys::Rect2Di {
            offset: openxr_sys::Offset2Di { x: 0, y: 0 },
            extent: openxr_sys::Extent2Di {
                width: 5184,
                height: 5184,
            },
        },
        image_array_index: 0,
    };
    let altered_pose_l = XrPosef {
        orientation: XrQuat {
            x: 0.0,
            y: 0.707_106_77,
            z: 0.0,
            w: -0.707_106_77,
        },
        position: XrVec3 {
            x: 9.0,
            y: -3.0,
            z: 4.0,
        },
    };
    let altered_pose_r = XrPosef {
        orientation: altered_pose_l.orientation,
        position: XrVec3 {
            x: 9.08,
            y: -3.0,
            z: 4.0,
        },
    };
    let fov_valid = openxr_sys::Fovf {
        angle_left: -0.8,
        angle_right: 0.8,
        angle_up: 0.8,
        angle_down: -0.8,
    };
    let proj_views = [
        openxr_sys::CompositionLayerProjectionView {
            ty: openxr_sys::CompositionLayerProjectionView::TYPE,
            next: ptr::null(),
            pose: altered_pose_l,
            fov: fov_valid,
            sub_image: sub_img,
        },
        openxr_sys::CompositionLayerProjectionView {
            ty: openxr_sys::CompositionLayerProjectionView::TYPE,
            next: ptr::null(),
            pose: altered_pose_r,
            fov: fov_valid,
            sub_image: sub_img,
        },
    ];
    let proj_layer = openxr_sys::CompositionLayerProjection {
        ty: openxr_sys::CompositionLayerProjection::TYPE,
        next: ptr::null(),
        layer_flags: openxr_sys::CompositionLayerFlags::EMPTY,
        space: stage_space,
        view_count: 2,
        views: proj_views.as_ptr(),
    };
    let layer_ptrs = [(&raw const proj_layer).cast::<openxr_sys::CompositionLayerBaseHeader>()];
    let fei = openxr_sys::FrameEndInfo {
        ty: openxr_sys::FrameEndInfo::TYPE,
        next: ptr::null(),
        display_time: fs.predicted_display_time,
        environment_blend_mode: openxr_sys::EnvironmentBlendMode::OPAQUE,
        layer_count: 1,
        layers: layer_ptrs.as_ptr(),
    };
    assert_eq!(
        unsafe { end_frame(sess, &raw const fei) },
        XrResult::SUCCESS
    );

    let ef_req = captured_end_frame
        .lock()
        .unwrap()
        .take()
        .expect("must capture EndFrameRequest");
    let head = ef_req.layers[0]
        .render_head_pose
        .expect("must populate render_head_pose");
    assert_eq!(head.hmd_timestamp_ns, 111_000_000);
    assert!((head.position_xyz[0] - 0.25).abs() < 1e-5);
    assert!((head.position_xyz[1] - 1.60).abs() < 1e-5);
    assert!((head.position_xyz[2] - (-0.10)).abs() < 1e-5);
    assert!((head.orientation_xyzw[0]).abs() < 1e-5);
    assert!((head.orientation_xyzw[1]).abs() < 1e-5);
    assert!((head.orientation_xyzw[2]).abs() < 1e-5);
    assert!((head.orientation_xyzw[3] - 1.0).abs() < 1e-5);

    assert_eq!(unsafe { destroy_sc(sc) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_space(view_space) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_space(stage_space) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_sess(sess) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_inst(inst) }, XrResult::SUCCESS);
    drop(shm_writer);
    let _ = server_thread.join();
}

#[test]
fn local_space_applies_floor_height_offset_and_end_frame_reconstructs_world_height() {
    let gipa = negotiate_gipa();
    let server = MockRenderServer::start("local-floor-m2", 1);
    let inst = server
        .create_instance_with_exts(gipa, &[c"XR_MND_headless"])
        .expect("创建实例失败");
    let (_sys_id, sess) = create_headless_session(gipa, inst);

    let create_ref_space: pfn::CreateReferenceSpace =
        unsafe { load_fn(gipa, inst, c"xrCreateReferenceSpace") };
    let create_sc: pfn::CreateSwapchain = unsafe { load_fn(gipa, inst, c"xrCreateSwapchain") };
    let acquire_sc: pfn::AcquireSwapchainImage =
        unsafe { load_fn(gipa, inst, c"xrAcquireSwapchainImage") };
    let wait_sc: pfn::WaitSwapchainImage = unsafe { load_fn(gipa, inst, c"xrWaitSwapchainImage") };
    let release_sc: pfn::ReleaseSwapchainImage =
        unsafe { load_fn(gipa, inst, c"xrReleaseSwapchainImage") };
    let wait_frame: pfn::WaitFrame = unsafe { load_fn(gipa, inst, c"xrWaitFrame") };
    let begin_frame: pfn::BeginFrame = unsafe { load_fn(gipa, inst, c"xrBeginFrame") };
    let locate_space: pfn::LocateSpace = unsafe { load_fn(gipa, inst, c"xrLocateSpace") };
    let locate_views: pfn::LocateViews = unsafe { load_fn(gipa, inst, c"xrLocateViews") };
    let end_frame: pfn::EndFrame = unsafe { load_fn(gipa, inst, c"xrEndFrame") };
    let destroy_sc: pfn::DestroySwapchain = unsafe { load_fn(gipa, inst, c"xrDestroySwapchain") };
    let destroy_space: pfn::DestroySpace = unsafe { load_fn(gipa, inst, c"xrDestroySpace") };
    let destroy_sess: pfn::DestroySession = unsafe { load_fn(gipa, inst, c"xrDestroySession") };
    let destroy_inst: pfn::DestroyInstance = unsafe { load_fn(gipa, inst, c"xrDestroyInstance") };

    let mut local_space = Space::NULL;
    let mut stage_space = Space::NULL;
    let mut local_floor_space = Space::NULL;
    let mut view_space = Space::NULL;
    for (ref_ty, out) in [
        (ReferenceSpaceType::LOCAL, &mut local_space),
        (ReferenceSpaceType::STAGE, &mut stage_space),
        (ReferenceSpaceType::LOCAL_FLOOR, &mut local_floor_space),
        (ReferenceSpaceType::VIEW, &mut view_space),
    ] {
        let info = ReferenceSpaceCreateInfo {
            ty: ReferenceSpaceCreateInfo::TYPE,
            next: ptr::null(),
            reference_space_type: ref_ty,
            pose_in_reference_space: identity_xr_pose(),
        };
        assert_eq!(
            unsafe { create_ref_space(sess, &raw const info, out) },
            XrResult::SUCCESS
        );
    }

    // M2：写入地面校准高度 floor_height_meters = 1.52m，HMD 世界高度 Y = 1.52m
    server.shm_writer.update_optical_config(
        1,
        &pico_ipc::shm::OpticalConfigData {
            floor_height_meters: 1.52,
            flags: pico_ipc::shm::OPTICAL_FLAG_FLOOR_HEIGHT_VALID,
            ..pico_ipc::shm::OpticalConfigData::default()
        },
    );
    let now = MonotonicNs::now();
    *server.control.next_wait_frame_time.lock().unwrap() = now;
    server.shm_writer.publish_pose(
        1,
        &PoseFrameData {
            sample_time: now,
            headset_timestamp_ns: 222_000_000,
            hmd: MotionPoseState {
                pose: Posef {
                    orientation: IDENTITY_QUAT,
                    position: Vec3f {
                        x: 0.10,
                        y: 1.52,
                        z: -0.20,
                    },
                },
                linear_velocity: Vec3f::default(),
                angular_velocity: Vec3f::default(),
                flags: POSE_FLAGS_TRACKED,
            },
            ..PoseFrameData::default()
        },
    );

    let mut fs = FrameState {
        ty: FrameState::TYPE,
        next: ptr::null_mut(),
        predicted_display_time: Time::from_nanos(0),
        predicted_display_period: Duration::from_nanos(0),
        should_render: openxr_sys::Bool32::from_raw(0),
    };
    assert_eq!(
        unsafe { wait_frame(sess, ptr::null(), &raw mut fs) },
        XrResult::SUCCESS
    );
    assert_eq!(unsafe { begin_frame(sess, ptr::null()) }, XrResult::SUCCESS);

    let query_y = |base: Space| -> f32 {
        let mut loc = SpaceLocation {
            ty: SpaceLocation::TYPE,
            next: ptr::null_mut(),
            location_flags: SpaceLocationFlags::EMPTY,
            pose: identity_xr_pose(),
        };
        assert_eq!(
            unsafe { locate_space(view_space, base, fs.predicted_display_time, &raw mut loc) },
            XrResult::SUCCESS
        );
        loc.pose.position.y
    };
    assert!(
        query_y(local_space).abs() < 1e-5,
        "LOCAL 空间应将世界原点设在 +1.52m，使 HMD 相对 LOCAL 高度为 0.0m"
    );
    assert!(
        (query_y(stage_space) - 1.52).abs() < 1e-5,
        "STAGE 空间原点保持地面 0.0m，HMD 相对 STAGE 高度为 1.52m"
    );
    assert!(
        (query_y(local_floor_space) - 1.52).abs() < 1e-5,
        "LOCAL_FLOOR 空间原点保持地面 0.0m，HMD 相对 LOCAL_FLOOR 高度为 1.52m"
    );

    // 以 LOCAL 空间调用 xrLocateViews -> xrEndFrame，验证上报给服务端的世界系 render_head_pose 精确还原回 Y = 1.52m
    let mut vs = ViewState {
        ty: ViewState::TYPE,
        next: ptr::null_mut(),
        view_state_flags: ViewStateFlags::EMPTY,
    };
    let mut views = [View {
        ty: View::TYPE,
        next: ptr::null_mut(),
        pose: identity_xr_pose(),
        fov: openxr_sys::Fovf::default(),
    }; 2];
    let mut vcnt = 0u32;
    let vli = ViewLocateInfo {
        ty: ViewLocateInfo::TYPE,
        next: ptr::null(),
        view_configuration_type: ViewConfigurationType::PRIMARY_STEREO,
        display_time: fs.predicted_display_time,
        space: local_space,
    };
    assert_eq!(
        unsafe {
            locate_views(
                sess,
                &raw const vli,
                &raw mut vs,
                2,
                &raw mut vcnt,
                views.as_mut_ptr(),
            )
        },
        XrResult::SUCCESS
    );
    assert!(views[0].pose.position.y.abs() < 1e-5);
    assert!(views[1].pose.position.y.abs() < 1e-5);

    let sc_info = openxr_sys::SwapchainCreateInfo {
        ty: openxr_sys::SwapchainCreateInfo::TYPE,
        next: ptr::null(),
        create_flags: openxr_sys::SwapchainCreateFlags::EMPTY,
        usage_flags: openxr_sys::SwapchainUsageFlags::COLOR_ATTACHMENT,
        format: 43,
        sample_count: 1,
        width: 512,
        height: 512,
        face_count: 1,
        array_size: 1,
        mip_count: 1,
    };
    let mut sc = openxr_sys::Swapchain::NULL;
    assert_eq!(
        unsafe { create_sc(sess, &raw const sc_info, &raw mut sc) },
        XrResult::SUCCESS
    );
    let mut idx = 0u32;
    assert_eq!(
        unsafe { acquire_sc(sc, ptr::null(), &raw mut idx) },
        XrResult::SUCCESS
    );
    let wi = openxr_sys::SwapchainImageWaitInfo {
        ty: openxr_sys::SwapchainImageWaitInfo::TYPE,
        next: ptr::null(),
        timeout: Duration::from_nanos(10_000_000),
    };
    assert_eq!(
        unsafe { wait_sc(sc, &raw const wi) },
        XrResult::SUCCESS
    );
    assert_eq!(unsafe { release_sc(sc, ptr::null()) }, XrResult::SUCCESS);

    let sub_img = openxr_sys::SwapchainSubImage {
        swapchain: sc,
        image_rect: openxr_sys::Rect2Di {
            offset: openxr_sys::Offset2Di { x: 0, y: 0 },
            extent: openxr_sys::Extent2Di {
                width: 512,
                height: 512,
            },
        },
        image_array_index: 0,
    };
    let proj_views = [
        openxr_sys::CompositionLayerProjectionView {
            ty: openxr_sys::CompositionLayerProjectionView::TYPE,
            next: ptr::null(),
            pose: views[0].pose,
            fov: views[0].fov,
            sub_image: sub_img,
        },
        openxr_sys::CompositionLayerProjectionView {
            ty: openxr_sys::CompositionLayerProjectionView::TYPE,
            next: ptr::null(),
            pose: views[1].pose,
            fov: views[1].fov,
            sub_image: sub_img,
        },
    ];
    let proj_layer = openxr_sys::CompositionLayerProjection {
        ty: openxr_sys::CompositionLayerProjection::TYPE,
        next: ptr::null(),
        layer_flags: openxr_sys::CompositionLayerFlags::EMPTY,
        space: local_space,
        view_count: 2,
        views: proj_views.as_ptr(),
    };
    let layer_ptr = (&raw const proj_layer).cast::<openxr_sys::CompositionLayerBaseHeader>();
    let fei = openxr_sys::FrameEndInfo {
        ty: openxr_sys::FrameEndInfo::TYPE,
        next: ptr::null(),
        display_time: fs.predicted_display_time,
        environment_blend_mode: openxr_sys::EnvironmentBlendMode::OPAQUE,
        layer_count: 1,
        layers: &raw const layer_ptr,
    };
    assert_eq!(
        unsafe { end_frame(sess, &raw const fei) },
        XrResult::SUCCESS
    );

    let ef_req = server
        .control
        .last_end_frame
        .lock()
        .unwrap()
        .take()
        .expect("must capture EndFrameRequest");
    let head = ef_req.layers[0]
        .render_head_pose
        .expect("must reconstruct world render_head_pose");
    assert!(
        (head.position_xyz[1] - 1.52).abs() < 1e-5,
        "以 LOCAL 提交 xrEndFrame 必须将层高 +1.52m 还原回世界系，实际={:?}",
        head.position_xyz
    );

    assert_eq!(unsafe { destroy_sc(sc) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_space(view_space) }, XrResult::SUCCESS);
    assert_eq!(
        unsafe { destroy_space(local_floor_space) },
        XrResult::SUCCESS
    );
    assert_eq!(unsafe { destroy_space(stage_space) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_space(local_space) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_sess(sess) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_inst(inst) }, XrResult::SUCCESS);
}
