use std::collections::BTreeMap;
use std::ffi::{CStr, c_char};
use std::fs;
use std::mem::size_of;
use std::os::unix::io::AsFd;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use openxr_sys::{
    ApplicationInfo, CURRENT_API_VERSION, CURRENT_LOADER_RUNTIME_VERSION, FormFactor, Handle,
    Instance, InstanceCreateFlags, InstanceCreateInfo, NegotiateLoaderInfo,
    NegotiateRuntimeRequest, Posef as XrPosef, Quaternionf as XrQuat, Result as XrResult, Session,
    SessionBeginInfo, SessionCreateFlags, SessionCreateInfo, SystemGetInfo, SystemId,
    Vector3f as XrVec3, Version, ViewConfigurationType, pfn,
};
use pico_ipc::render::{
    AcquireSwapchainImageOk, BeginFrameOk, CreateSessionOk, CreateSwapchainOk, DestroySessionOk,
    DestroySwapchainOk, EndFrameOk, EndSessionOk, ReleaseSwapchainImageOk, RenderHandshakeOk,
    RenderOkEnvelope, RenderRequestEnvelope, RenderRpcError, SwapchainBacking,
    SwapchainSlotTracker, WaitFrameOk, WaitSlotStatus, WaitSwapchainImageOk, recv_render_request,
    send_render_response,
};
use pico_ipc::shm::TrackingShmWriter;
use pico_ipc::time::MonotonicNs;
use pico_ipc::version::IpcVersion;

use openxr_pico::ipc::ENV_OPENXR_SOCKET;
use openxr_pico::xrNegotiateLoaderRuntimeInterface;

// 进程内互斥锁，防止并行测试同时修改 `PICO_OPENXR_SOCKET` 环境变量。
pub(crate) static ENV_SOCKET_LOCK: Mutex<()> = Mutex::new(());
static TEMP_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

pub(crate) struct TestTempDir {
    path: PathBuf,
}

impl TestTempDir {
    pub(crate) fn new(prefix: &str) -> Self {
        let seq = TEMP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "pico-openxr-test-{prefix}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("创建临时测试目录失败");
        Self { path: dir }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

pub(crate) fn negotiate_gipa() -> pfn::GetInstanceProcAddr {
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

pub(crate) unsafe fn load_fn<T>(gipa: pfn::GetInstanceProcAddr, inst: Instance, name: &CStr) -> T {
    let mut raw: Option<pfn::VoidFunction> = None;
    let res = unsafe { gipa(inst, name.as_ptr(), &raw mut raw) };
    assert_eq!(res, XrResult::SUCCESS, "查询函数 {name:?} 失败: {res:?}");
    let ptr_val = raw.expect("函数指针不能为空");
    unsafe { std::mem::transmute_copy(&ptr_val) }
}

pub(crate) fn copy_name<const N: usize>(s: &str) -> [c_char; N] {
    let mut buf = [0 as c_char; N];
    for (dst, &b) in buf.iter_mut().zip(s.as_bytes().iter()) {
        *dst = b as c_char;
    }
    buf
}

pub(crate) fn identity_xr_pose() -> XrPosef {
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

pub(crate) struct MockServerControl {
    pub(crate) next_wait_frame_time: Mutex<MonotonicNs>,
    pub(crate) next_error: Mutex<Option<RenderRpcError>>,
    pub(crate) drop_next_connection: Mutex<bool>,
    pub(crate) omit_handshake_fd: Mutex<bool>,
    pub(crate) defer_end_frame_consume: Mutex<bool>,
    pub(crate) flush_deferred_consume: Mutex<bool>,
    pub(crate) last_end_frame: Mutex<Option<pico_ipc::render::EndFrameRequest>>,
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

pub(crate) struct MockRenderServer {
    _dir: TestTempDir,
    pub(crate) sock_path: PathBuf,
    pub(crate) shm_writer: Arc<TrackingShmWriter>,
    pub(crate) control: Arc<MockServerControl>,
    handle: Option<JoinHandle<()>>,
}

impl MockRenderServer {
    pub(crate) fn start(tag: &str, max_connections: usize) -> Self {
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

    pub(crate) fn create_instance_with_exts(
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

pub(crate) fn create_headless_session(
    gipa: pfn::GetInstanceProcAddr,
    inst: Instance,
) -> (SystemId, Session) {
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
