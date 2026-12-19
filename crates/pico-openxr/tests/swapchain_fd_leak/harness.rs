use std::ffi::{CStr, c_char};
use std::fs;
use std::mem::size_of;
use std::os::unix::io::{FromRawFd, OwnedFd};
use std::path::PathBuf;

use openxr_pico::xrNegotiateLoaderRuntimeInterface;
use openxr_sys::{
    CURRENT_LOADER_RUNTIME_VERSION, Instance, NegotiateLoaderInfo, NegotiateRuntimeRequest,
    Posef as XrPosef, Quaternionf as XrQuat, Result as XrResult, Vector3f as XrVec3, Version, pfn,
};

pub(crate) fn count_open_fds() -> usize {
    fs::read_dir("/proc/self/fd")
        .expect("读取 /proc/self/fd 失败")
        .count()
}

pub(crate) fn make_sealed_dummy_fd(label: &str) -> OwnedFd {
    let name = std::ffi::CString::new(label).unwrap();
    // SAFETY: 创建匿名测试 memfd 模拟服务端单向分配下发的外部显存/信号量 FD。
    let raw = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    assert!(raw >= 0, "memfd_create 失败");
    unsafe { OwnedFd::from_raw_fd(raw) }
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
    assert_eq!(
        unsafe { xrNegotiateLoaderRuntimeInterface(&raw const info, &raw mut req) },
        XrResult::SUCCESS
    );
    req.get_instance_proc_addr.unwrap()
}

pub(crate) unsafe fn load_fn<T>(gipa: pfn::GetInstanceProcAddr, inst: Instance, name: &CStr) -> T {
    let mut raw: Option<pfn::VoidFunction> = None;
    let res = unsafe { gipa(inst, name.as_ptr(), &raw mut raw) };
    assert_eq!(res, XrResult::SUCCESS, "查询函数 {name:?} 失败: {res:?}");
    let ptr_val = raw.unwrap();
    unsafe { std::mem::transmute_copy(&ptr_val) }
}

pub(crate) fn copy_name<const N: usize>(s: &str) -> [c_char; N] {
    let mut buf = [0 as c_char; N];
    for (dst, &b) in buf.iter_mut().zip(s.as_bytes().iter()) {
        *dst = b as c_char;
    }
    buf
}

pub(crate) fn identity_pose() -> XrPosef {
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

pub(crate) struct ScopedTempDir(pub(crate) PathBuf);

impl Drop for ScopedTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
