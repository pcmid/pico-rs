use std::ffi::CStr;
use std::fs;
use std::mem::{size_of, transmute};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr;
use std::time::SystemTime;

use openxr_sys::{
    CURRENT_API_VERSION, CURRENT_LOADER_RUNTIME_VERSION, ExtensionProperties, Handle, Instance,
    LoaderInterfaceStructs, NegotiateLoaderInfo, NegotiateRuntimeRequest, Result as XrResult,
    StructureType, Version, pfn,
};

fn is_openxr_pico_cdylib(path: &Path) -> bool {
    path.is_file()
        && path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| name.starts_with("libopenxr_pico") && name.ends_with(".so"))
}

fn push_candidate(candidates: &mut Vec<(SystemTime, PathBuf)>, path: PathBuf) {
    if !is_openxr_pico_cdylib(&path) {
        return;
    }
    let canonical = fs::canonicalize(&path).unwrap_or(path);
    if candidates
        .iter()
        .any(|(_, existing)| existing == &canonical)
    {
        return;
    }
    let mtime = fs::metadata(&canonical)
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH);
    candidates.push((mtime, canonical));
}

fn scan_dir_for_cdylibs(dir: &Path, candidates: &mut Vec<(SystemTime, PathBuf)>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        push_candidate(candidates, entry.path());
    }
}

fn collect_cdylib_candidates(exe: &Path) -> Vec<(SystemTime, PathBuf)> {
    let mut candidates = Vec::new();
    for ancestor in exe.ancestors().skip(1) {
        push_candidate(&mut candidates, ancestor.join("libopenxr_pico.so"));
        scan_dir_for_cdylibs(&ancestor.join("deps"), &mut candidates);

        let pkg_build_dir = ancestor.join("build").join("pico-openxr");
        if let Ok(hash_dirs) = fs::read_dir(&pkg_build_dir) {
            for entry in hash_dirs.flatten() {
                scan_dir_for_cdylibs(&entry.path().join("out"), &mut candidates);
            }
        }

        let build_root = ancestor.join("build");
        if let Ok(build_entries) = fs::read_dir(&build_root) {
            for entry in build_entries.flatten() {
                if entry
                    .file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with("pico-openxr-"))
                {
                    scan_dir_for_cdylibs(&entry.path().join("out"), &mut candidates);
                }
            }
        }
    }
    candidates
}

fn infer_target_dir_from_exe(exe: &Path) -> Option<PathBuf> {
    for ancestor in exe.ancestors().skip(1) {
        let name = ancestor.file_name().and_then(|n| n.to_str())?;
        if matches!(name, "debug" | "release") {
            return ancestor.parent().map(Path::to_path_buf);
        }
    }
    None
}

fn locate_built_cdylib() -> PathBuf {
    let exe = std::env::current_exe().expect("无法获取当前测试可执行文件路径");
    let mut candidates = collect_cdylib_candidates(&exe);

    if candidates.is_empty() {
        let mut cmd = Command::new(env!("CARGO"));
        cmd.args(["build", "-p", "pico-openxr", "--lib", "--locked"]);
        if std::env::var_os("CARGO_TARGET_DIR").is_none()
            && let Some(target_dir) = infer_target_dir_from_exe(&exe)
        {
            cmd.arg("--target-dir").arg(target_dir);
        }
        let status = cmd
            .status()
            .expect("调用 CARGO 构建 pico-openxr cdylib 失败");
        assert!(status.success(), "构建 pico-openxr cdylib 返回非零退出码");
        candidates = collect_cdylib_candidates(&exe);
    }

    candidates
        .into_iter()
        .max_by(|(t1, p1), (t2, p2)| t1.cmp(t2).then_with(|| p1.cmp(p2)))
        .map(|(_, path)| path)
        .unwrap_or_else(|| {
            panic!(
                "未在可执行文件 {} 的构建目录中找到任何 libopenxr_pico*.so 产物",
                exe.display()
            )
        })
}

fn valid_loader_info() -> NegotiateLoaderInfo {
    NegotiateLoaderInfo {
        struct_type: NegotiateLoaderInfo::TYPE,
        struct_version: NegotiateLoaderInfo::VERSION,
        struct_size: size_of::<NegotiateLoaderInfo>(),
        min_interface_version: 1,
        max_interface_version: CURRENT_LOADER_RUNTIME_VERSION as u32,
        min_api_version: Version::new(1, 0, 0),
        max_api_version: Version::new(1, 1, 0xFFFF),
    }
}

fn empty_runtime_request() -> NegotiateRuntimeRequest {
    NegotiateRuntimeRequest {
        struct_type: NegotiateRuntimeRequest::TYPE,
        struct_version: NegotiateRuntimeRequest::VERSION,
        struct_size: size_of::<NegotiateRuntimeRequest>(),
        runtime_interface_version: 0,
        runtime_api_version: Version::new(0, 0, 0),
        get_instance_proc_addr: None,
    }
}

#[test]
fn cdylib_exports_only_negotiate_symbol_and_enumerates_full_extensions() {
    let cdylib_path = locate_built_cdylib();
    // SAFETY: 加载当前工作区刚编译产出的 `libopenxr_pico.so` 动态库。
    let lib = unsafe { libloading::Library::new(&cdylib_path) }
        .expect("libloading 加载 libopenxr_pico.so 失败");

    // 确认非协商符号（如 xrCreateInstance / xrGetInstanceProcAddr）绝不作为全局动态符号导出
    assert!(unsafe { lib.get::<*const ()>(b"xrCreateInstance\0") }.is_err());
    assert!(unsafe { lib.get::<*const ()>(b"xrGetInstanceProcAddr\0") }.is_err());

    // SAFETY: 查找 OpenXR Loader 规范定义的唯一 C ABI 协商符号。
    let negotiate: libloading::Symbol<'_, pfn::NegotiateLoaderRuntimeInterface> = unsafe {
        lib.get(b"xrNegotiateLoaderRuntimeInterface\0")
            .expect("libopenxr_pico.so 未导出 xrNegotiateLoaderRuntimeInterface")
    };

    // 1) 空指针必须安全拒绝而不崩溃
    let mut req = empty_runtime_request();
    assert_eq!(
        unsafe { negotiate(ptr::null(), &raw mut req) },
        XrResult::ERROR_INITIALIZATION_FAILED
    );
    let info = valid_loader_info();
    assert_eq!(
        unsafe { negotiate(&raw const info, ptr::null_mut()) },
        XrResult::ERROR_INITIALIZATION_FAILED
    );

    // 2) 非法 struct_size / struct_type / 接口版本 / API 版本必须拒绝
    let mut bad_size_info = valid_loader_info();
    bad_size_info.struct_size -= 1;
    assert_eq!(
        unsafe { negotiate(&raw const bad_size_info, &raw mut req) },
        XrResult::ERROR_INITIALIZATION_FAILED
    );

    let mut bad_type_req = empty_runtime_request();
    bad_type_req.struct_type = LoaderInterfaceStructs::LOADER_INFO;
    assert_eq!(
        unsafe { negotiate(&raw const info, &raw mut bad_type_req) },
        XrResult::ERROR_INITIALIZATION_FAILED
    );

    let mut bad_iface_info = valid_loader_info();
    bad_iface_info.min_interface_version = 99;
    bad_iface_info.max_interface_version = 100;
    assert_eq!(
        unsafe { negotiate(&raw const bad_iface_info, &raw mut req) },
        XrResult::ERROR_INITIALIZATION_FAILED
    );

    let mut bad_api_info = valid_loader_info();
    bad_api_info.min_api_version = Version::new(2, 0, 0);
    bad_api_info.max_api_version = Version::new(2, 1, 0);
    assert_eq!(
        unsafe { negotiate(&raw const bad_api_info, &raw mut req) },
        XrResult::ERROR_API_VERSION_UNSUPPORTED
    );

    // 3) 合法协商成功返回接口版本、API 版本与 xrGetInstanceProcAddr
    let mut ok_req = empty_runtime_request();
    let res = unsafe { negotiate(&raw const info, &raw mut ok_req) };
    assert_eq!(res, XrResult::SUCCESS);
    assert_eq!(
        ok_req.runtime_interface_version,
        CURRENT_LOADER_RUNTIME_VERSION as u32
    );
    assert_eq!(ok_req.runtime_api_version, CURRENT_API_VERSION);
    let gipa = ok_req
        .get_instance_proc_addr
        .expect("协商成功后 get_instance_proc_addr 不能为空");

    // 4) 全局函数查询、非全局函数对 Instance::NULL 拦截、未知函数拒绝
    let mut fn_ptr: Option<pfn::VoidFunction> = None;
    assert_eq!(
        unsafe {
            gipa(
                Instance::NULL,
                c"xrGetInstanceProcAddr".as_ptr(),
                &raw mut fn_ptr,
            )
        },
        XrResult::SUCCESS
    );
    assert!(fn_ptr.is_some());

    assert_eq!(
        unsafe {
            gipa(
                Instance::NULL,
                c"xrCreateInstance".as_ptr(),
                &raw mut fn_ptr,
            )
        },
        XrResult::SUCCESS
    );
    assert!(fn_ptr.is_some());

    assert_eq!(
        unsafe { gipa(Instance::NULL, c"xrGetSystem".as_ptr(), &raw mut fn_ptr) },
        XrResult::ERROR_HANDLE_INVALID
    );
    assert!(fn_ptr.is_none());

    assert_eq!(
        unsafe {
            gipa(
                Instance::NULL,
                c"xrUnknownVendorFunc".as_ptr(),
                &raw mut fn_ptr,
            )
        },
        XrResult::ERROR_FUNCTION_UNSUPPORTED
    );
    assert!(fn_ptr.is_none());

    // 5) 扩展枚举两阶段调用 + 结构体类型校验
    let mut ext_fn_raw: Option<pfn::VoidFunction> = None;
    assert_eq!(
        unsafe {
            gipa(
                Instance::NULL,
                c"xrEnumerateInstanceExtensionProperties".as_ptr(),
                &raw mut ext_fn_raw,
            )
        },
        XrResult::SUCCESS
    );
    let enum_ext: pfn::EnumerateInstanceExtensionProperties =
        unsafe { transmute(ext_fn_raw.expect("应返回扩展枚举函数指针")) };

    let mut ext_count = 0u32;
    assert_eq!(
        unsafe { enum_ext(ptr::null(), 0, &raw mut ext_count, ptr::null_mut()) },
        XrResult::SUCCESS
    );
    assert_eq!(ext_count, 7);

    // 缓冲区不足返回 ERROR_SIZE_INSUFFICIENT
    let mut small_buf = [ExtensionProperties {
        ty: ExtensionProperties::TYPE,
        next: ptr::null_mut(),
        extension_name: [0; 128],
        extension_version: 0,
    }; 2];
    assert_eq!(
        unsafe { enum_ext(ptr::null(), 2, &raw mut ext_count, small_buf.as_mut_ptr()) },
        XrResult::ERROR_SIZE_INSUFFICIENT
    );

    // 错误 StructureType 必须返回 ERROR_VALIDATION_FAILURE
    let mut bad_props = vec![
        ExtensionProperties {
            ty: StructureType::UNKNOWN,
            next: ptr::null_mut(),
            extension_name: [0; 128],
            extension_version: 0,
        };
        ext_count as usize
    ];
    assert_eq!(
        unsafe {
            enum_ext(
                ptr::null(),
                ext_count,
                &raw mut ext_count,
                bad_props.as_mut_ptr(),
            )
        },
        XrResult::ERROR_VALIDATION_FAILURE
    );

    let mut props = vec![
        ExtensionProperties {
            ty: ExtensionProperties::TYPE,
            next: ptr::null_mut(),
            extension_name: [0; 128],
            extension_version: 0,
        };
        ext_count as usize
    ];
    assert_eq!(
        unsafe {
            enum_ext(
                ptr::null(),
                ext_count,
                &raw mut ext_count,
                props.as_mut_ptr(),
            )
        },
        XrResult::SUCCESS
    );

    let names: Vec<String> = props
        .iter()
        .map(|p| {
            unsafe { CStr::from_ptr(p.extension_name.as_ptr()) }
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    for expected in [
        "XR_KHR_vulkan_enable",
        "XR_KHR_vulkan_enable2",
        "XR_KHR_convert_timespec_time",
        "XR_EXT_hand_tracking",
        "XR_EXT_eye_gaze_interaction",
        "XR_BD_controller_interaction",
        "XR_MND_headless",
    ] {
        assert!(
            names.iter().any(|n| n == expected),
            "缺少期望 OpenXR 扩展 {expected}，实际列表: {names:?}"
        );
    }
    assert!(!names.iter().any(|n| n == "XR_MNDX_xdev_space"));

    // 6) 通过 libloading 加载的 cdylib 执行真实 Instance -> Session -> WaitFrame -> Destroy 全流程
    let tmp_dir = std::env::temp_dir().join(format!("pico-oxr-cdylib-e2e-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp_dir);
    fs::create_dir_all(&tmp_dir).unwrap();
    let sock_path = tmp_dir.join("openxr.sock");
    let listener = std::os::unix::net::UnixListener::bind(&sock_path).unwrap();
    let shm_writer = pico_ipc::shm::TrackingShmWriter::create("cdylib-e2e").unwrap();
    let expected_time = pico_ipc::time::MonotonicNs::from_raw_ns(42_000_000_000);

    let srv = std::thread::spawn(move || {
        use std::os::unix::io::AsFd;
        let (stream, _) = listener.accept().unwrap();
        loop {
            let Ok((req, _)) = pico_ipc::render::recv_render_request(&stream) else {
                break;
            };
            match req {
                pico_ipc::render::RenderRequestEnvelope::Handshake(_) => {
                    let ro = shm_writer.export_readonly_fd().unwrap();
                    let ok = Ok(pico_ipc::render::RenderOkEnvelope::Handshake(
                        pico_ipc::render::RenderHandshakeOk {
                            negotiated_version: pico_ipc::version::IpcVersion::CURRENT,
                            runtime_name: "cdylib-mock".to_owned(),
                            client_token: None,
                            recommended_eye_width: 0,
                            recommended_eye_height: 0,
                        },
                    ));
                    pico_ipc::render::send_render_response(&stream, &ok, &[ro.as_fd()]).unwrap();
                }
                pico_ipc::render::RenderRequestEnvelope::CreateSession(_) => {
                    let ok = Ok(pico_ipc::render::RenderOkEnvelope::CreateSession(
                        pico_ipc::render::CreateSessionOk { session_id: 7 },
                    ));
                    pico_ipc::render::send_render_response(&stream, &ok, &[]).unwrap();
                }
                pico_ipc::render::RenderRequestEnvelope::WaitFrame(_) => {
                    let ok = Ok(pico_ipc::render::RenderOkEnvelope::WaitFrame(
                        pico_ipc::render::WaitFrameOk {
                            predicted_display_time: expected_time,
                            predicted_display_period_ns: 11_111_111,
                            should_render: true,
                        },
                    ));
                    pico_ipc::render::send_render_response(&stream, &ok, &[]).unwrap();
                }
                pico_ipc::render::RenderRequestEnvelope::EndSession(_) => {
                    let ok = Ok(pico_ipc::render::RenderOkEnvelope::EndSession(
                        pico_ipc::render::EndSessionOk,
                    ));
                    pico_ipc::render::send_render_response(&stream, &ok, &[]).unwrap();
                }
                pico_ipc::render::RenderRequestEnvelope::DestroySession(_) => {
                    let ok = Ok(pico_ipc::render::RenderOkEnvelope::DestroySession(
                        pico_ipc::render::DestroySessionOk,
                    ));
                    pico_ipc::render::send_render_response(&stream, &ok, &[]).unwrap();
                }
                _ => break,
            }
        }
    });

    // SAFETY: 单测进程内独占环境变量。
    unsafe { std::env::set_var("PICO_OPENXR_SOCKET", &sock_path) };

    let mut create_inst_raw: Option<pfn::VoidFunction> = None;
    assert_eq!(
        unsafe {
            gipa(
                Instance::NULL,
                c"xrCreateInstance".as_ptr(),
                &raw mut create_inst_raw,
            )
        },
        XrResult::SUCCESS
    );
    let create_inst: pfn::CreateInstance = unsafe { transmute(create_inst_raw.unwrap()) };

    let mut app_name = [0 as std::ffi::c_char; 128];
    for (dst, &b) in app_name.iter_mut().zip(b"cdylib-loader-e2e") {
        *dst = b as std::ffi::c_char;
    }
    let ext_headless = c"XR_MND_headless".as_ptr();
    let inst_ci = openxr_sys::InstanceCreateInfo {
        ty: openxr_sys::InstanceCreateInfo::TYPE,
        next: ptr::null(),
        create_flags: openxr_sys::InstanceCreateFlags::EMPTY,
        application_info: openxr_sys::ApplicationInfo {
            application_name: app_name,
            application_version: 1,
            engine_name: [0; 128],
            engine_version: 1,
            api_version: Version::new(1, 0, 0),
        },
        enabled_api_layer_count: 0,
        enabled_api_layer_names: ptr::null(),
        enabled_extension_count: 1,
        enabled_extension_names: &raw const ext_headless,
    };
    let mut inst = Instance::NULL;
    assert_eq!(
        unsafe { create_inst(&raw const inst_ci, &raw mut inst) },
        XrResult::SUCCESS
    );
    unsafe { std::env::remove_var("PICO_OPENXR_SOCKET") };

    let load = |name: &CStr| -> pfn::VoidFunction {
        let mut f: Option<pfn::VoidFunction> = None;
        assert_eq!(
            unsafe { gipa(inst, name.as_ptr(), &raw mut f) },
            XrResult::SUCCESS
        );
        f.unwrap()
    };

    let get_sys: pfn::GetSystem = unsafe { transmute(load(c"xrGetSystem")) };
    let create_sess: pfn::CreateSession = unsafe { transmute(load(c"xrCreateSession")) };
    let begin_sess: pfn::BeginSession = unsafe { transmute(load(c"xrBeginSession")) };
    let wait_frame: pfn::WaitFrame = unsafe { transmute(load(c"xrWaitFrame")) };
    let destroy_sess: pfn::DestroySession = unsafe { transmute(load(c"xrDestroySession")) };
    let destroy_inst: pfn::DestroyInstance = unsafe { transmute(load(c"xrDestroyInstance")) };

    let mut sys_id = openxr_sys::SystemId::NULL;
    let sys_info = openxr_sys::SystemGetInfo {
        ty: openxr_sys::SystemGetInfo::TYPE,
        next: ptr::null(),
        form_factor: openxr_sys::FormFactor::HEAD_MOUNTED_DISPLAY,
    };
    assert_eq!(
        unsafe { get_sys(inst, &raw const sys_info, &raw mut sys_id) },
        XrResult::SUCCESS
    );

    let mut sess = openxr_sys::Session::NULL;
    let sess_ci = openxr_sys::SessionCreateInfo {
        ty: openxr_sys::SessionCreateInfo::TYPE,
        next: ptr::null(),
        create_flags: openxr_sys::SessionCreateFlags::EMPTY,
        system_id: sys_id,
    };
    assert_eq!(
        unsafe { create_sess(inst, &raw const sess_ci, &raw mut sess) },
        XrResult::SUCCESS
    );

    let begin_info = openxr_sys::SessionBeginInfo {
        ty: openxr_sys::SessionBeginInfo::TYPE,
        next: ptr::null(),
        primary_view_configuration_type: openxr_sys::ViewConfigurationType::PRIMARY_STEREO,
    };
    assert_eq!(
        unsafe { begin_sess(sess, &raw const begin_info) },
        XrResult::SUCCESS
    );

    let mut fs = openxr_sys::FrameState {
        ty: openxr_sys::FrameState::TYPE,
        next: ptr::null_mut(),
        predicted_display_time: openxr_sys::Time::from_nanos(0),
        predicted_display_period: openxr_sys::Duration::from_nanos(0),
        should_render: openxr_sys::Bool32::from_raw(0),
    };
    assert_eq!(
        unsafe { wait_frame(sess, ptr::null(), &raw mut fs) },
        XrResult::SUCCESS
    );
    assert_eq!(fs.predicted_display_time.as_nanos(), expected_time.as_ns());

    assert_eq!(unsafe { destroy_sess(sess) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_inst(inst) }, XrResult::SUCCESS);
    srv.join().unwrap();
    let _ = fs::remove_dir_all(&tmp_dir);
}
