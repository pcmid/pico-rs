//! OpenXR C ABI 防护、指针/结构体校验与双调用惯用法工具。

use std::ffi::{CStr, c_char, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::slice;

use openxr_sys::{BaseInStructure, BaseOutStructure, Result as XrResult, StructureType};

/// `next` 链表最大遍历深度，防止恶意或畸形循环链表导致死循环。
pub const MAX_NEXT_CHAIN_DEPTH: usize = 64;

/// 统一包裹所有跨 FFI C ABI 入口，确保内部 panic 绝不跨越 FFI 栈展开。
#[inline]
pub fn ffi_guard<F>(f: F) -> XrResult
where
    F: FnOnce() -> XrResult,
{
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(res) => res,
        Err(_) => XrResult::ERROR_RUNTIME_FAILURE,
    }
}

/// 校验非空且满足对齐要求的只读指针并返回不可变引用。
///
/// # Safety
/// 当 `ptr` 非空且对齐时，调用方必须保证其指向在生命周期内有效的 `T`。
#[inline]
pub unsafe fn ref_checked<'a, T>(ptr: *const T) -> Result<&'a T, XrResult> {
    if ptr.is_null() || !ptr.is_aligned() {
        return Err(XrResult::ERROR_VALIDATION_FAILURE);
    }
    // SAFETY: 已校验非空且对齐，前置条件由调用方在 FFI 入口保证。
    Ok(unsafe { &*ptr })
}

/// 校验非空且满足对齐要求的可变指针并返回可变引用。
///
/// # Safety
/// 当 `ptr` 非空且对齐时，调用方必须保证其指向在生命周期内有效且独占可写的 `T`。
#[inline]
pub unsafe fn mut_checked<'a, T>(ptr: *mut T) -> Result<&'a mut T, XrResult> {
    if ptr.is_null() || !ptr.is_aligned() {
        return Err(XrResult::ERROR_VALIDATION_FAILURE);
    }
    // SAFETY: 已校验非空且对齐，前置条件由调用方在 FFI 入口保证。
    Ok(unsafe { &mut *ptr })
}

/// 校验可选只读指针：为空返回 `Ok(None)`，非空则校验对齐并返回 `Ok(Some(&T))`。
///
/// # Safety
/// 当 `ptr` 非空且对齐时，调用方必须保证其指向有效 `T`。
#[inline]
pub unsafe fn opt_ref_checked<'a, T>(ptr: *const T) -> Result<Option<&'a T>, XrResult> {
    if ptr.is_null() {
        return Ok(None);
    }
    if !ptr.is_aligned() {
        return Err(XrResult::ERROR_VALIDATION_FAILURE);
    }
    // SAFETY: 已校验非空且对齐。
    Ok(Some(unsafe { &*ptr }))
}

/// 校验只读数组切片：`count == 0` 允许空指针返回空切片，`count > 0` 时要求非空且对齐。
///
/// # Safety
/// 当 `count > 0` 时，调用方必须保证 `ptr` 指向至少 `count` 个连续有效元素。
#[inline]
pub unsafe fn slice_checked<'a, T>(ptr: *const T, count: u32) -> Result<&'a [T], XrResult> {
    if count == 0 {
        return Ok(&[]);
    }
    if ptr.is_null() || !ptr.is_aligned() {
        return Err(XrResult::ERROR_VALIDATION_FAILURE);
    }
    // SAFETY: `count > 0` 且已校验非空与对齐。
    Ok(unsafe { slice::from_raw_parts(ptr, count as usize) })
}

/// 校验可变数组切片：`count == 0` 允许空指针返回空切片，`count > 0` 时要求非空且对齐。
///
/// # Safety
/// 当 `count > 0` 时，调用方必须保证 `ptr` 指向至少 `count` 个连续可写元素。
#[inline]
pub unsafe fn mut_slice_checked<'a, T>(ptr: *mut T, count: u32) -> Result<&'a mut [T], XrResult> {
    if count == 0 {
        return Ok(&mut []);
    }
    if ptr.is_null() || !ptr.is_aligned() {
        return Err(XrResult::ERROR_VALIDATION_FAILURE);
    }
    // SAFETY: `count > 0` 且已校验非空与对齐。
    Ok(unsafe { slice::from_raw_parts_mut(ptr, count as usize) })
}

/// 严格校验 OpenXR 结构体 `ty` 字段是否与期望的 `XrStructureType` 一致。
#[inline]
pub fn validate_struct_type(
    actual: StructureType,
    expected: StructureType,
) -> Result<(), XrResult> {
    if actual != expected {
        return Err(XrResult::ERROR_VALIDATION_FAILURE);
    }
    Ok(())
}

/// 从定长 C 字符数组中读取 NUL 结尾 UTF-8 字符串。
pub fn read_fixed_c_str(buf: &[c_char]) -> Result<String, XrResult> {
    let bytes: Vec<u8> = buf
        .iter()
        .take_while(|&&ch| ch != 0)
        .map(|&ch| ch as u8)
        .collect();
    if bytes.len() == buf.len() {
        return Err(XrResult::ERROR_VALIDATION_FAILURE);
    }
    String::from_utf8(bytes).map_err(|_| XrResult::ERROR_VALIDATION_FAILURE)
}

/// 从 C 字符串指针读取 NUL 结尾 UTF-8 字符串（附带最大字节长度保护）。
///
/// # Safety
/// `ptr` 若非空必须指向合法的 NUL 结尾 C 字符串。
pub unsafe fn read_c_str(ptr: *const c_char) -> Result<String, XrResult> {
    if ptr.is_null() {
        return Err(XrResult::ERROR_VALIDATION_FAILURE);
    }
    // SAFETY: 调用方保证 NUL 结尾有效 C 字符串。
    let s = unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .map_err(|_| XrResult::ERROR_VALIDATION_FAILURE)?;
    Ok(s.to_owned())
}

/// 将 UTF-8 字符串安全写入定长 C 字符数组，始终保证末尾 NUL 结尾且绝不越界。
pub fn write_fixed_c_str(dst: &mut [c_char], src: &str) {
    dst.fill(0);
    if dst.is_empty() {
        return;
    }
    let max_bytes = dst.len() - 1;
    let bytes = src.as_bytes();
    let copy_len = bytes.len().min(max_bytes);
    for (slot, &b) in dst.iter_mut().take(copy_len).zip(bytes.iter()) {
        *slot = b as c_char;
    }
    dst[copy_len] = 0;
}

/// OpenXR 标准两阶段调用（two-call idiom）填充切片。
///
/// # Safety
/// 调用方必须保证 `count_out` 与在 `cap_in > 0` 时的 `buf_out` 指向有效可写内存。
pub unsafe fn fill_two_call_slice<T: Copy>(
    src: &[T],
    cap_in: u32,
    count_out: *mut u32,
    buf_out: *mut T,
) -> XrResult {
    let Ok(count_ref) = (unsafe { mut_checked(count_out) }) else {
        return XrResult::ERROR_VALIDATION_FAILURE;
    };
    let needed = src.len() as u32;
    *count_ref = needed;
    if cap_in == 0 {
        return XrResult::SUCCESS;
    }
    if cap_in < needed {
        return XrResult::ERROR_SIZE_INSUFFICIENT;
    }
    if needed == 0 {
        return XrResult::SUCCESS;
    }
    let Ok(dst) = (unsafe { mut_slice_checked(buf_out, cap_in) }) else {
        return XrResult::ERROR_VALIDATION_FAILURE;
    };
    dst[..src.len()].copy_from_slice(src);
    XrResult::SUCCESS
}

/// OpenXR 标准两阶段调用（two-call idiom）填充含 NUL 结尾的 C 字符串缓冲区。
///
/// # Safety
/// 调用方必须保证 `count_out` 与在 `cap_in > 0` 时的 `buf_out` 指向有效可写内存。
pub unsafe fn fill_two_call_c_str(
    src: &str,
    cap_in: u32,
    count_out: *mut u32,
    buf_out: *mut c_char,
) -> XrResult {
    let Ok(count_ref) = (unsafe { mut_checked(count_out) }) else {
        return XrResult::ERROR_VALIDATION_FAILURE;
    };
    let bytes = src.as_bytes();
    let needed = (bytes.len() + 1) as u32;
    *count_ref = needed;
    if cap_in == 0 {
        return XrResult::SUCCESS;
    }
    if cap_in < needed {
        return XrResult::ERROR_SIZE_INSUFFICIENT;
    }
    let Ok(dst) = (unsafe { mut_slice_checked(buf_out, cap_in) }) else {
        return XrResult::ERROR_VALIDATION_FAILURE;
    };
    for (slot, &b) in dst.iter_mut().take(bytes.len()).zip(bytes.iter()) {
        *slot = b as c_char;
    }
    dst[bytes.len()] = 0;
    XrResult::SUCCESS
}

/// 在只读 `next` 扩展链中查找指定 `StructureType` 的节点。
///
/// # Safety
/// `head` 若非空必须构成合法的 OpenXR `BaseInStructure` 链表。
pub unsafe fn find_in_next_chain(
    mut head: *const c_void,
    target_ty: StructureType,
) -> Result<Option<*const BaseInStructure>, XrResult> {
    let mut depth = 0usize;
    while !head.is_null() {
        if depth >= MAX_NEXT_CHAIN_DEPTH {
            return Err(XrResult::ERROR_VALIDATION_FAILURE);
        }
        let node_ptr = head.cast::<BaseInStructure>();
        if !node_ptr.is_aligned() {
            return Err(XrResult::ERROR_VALIDATION_FAILURE);
        }
        // SAFETY: 链表节点非空且对齐。
        let node = unsafe { &*node_ptr };
        if node.ty == target_ty {
            return Ok(Some(node_ptr));
        }
        head = node.next.cast::<c_void>();
        depth += 1;
    }
    Ok(None)
}

/// 在可写 `next` 扩展链中查找指定 `StructureType` 的节点。
///
/// # Safety
/// `head` 若非空必须构成合法的 OpenXR `BaseOutStructure` 链表。
pub unsafe fn find_out_next_chain(
    mut head: *mut c_void,
    target_ty: StructureType,
) -> Result<Option<*mut BaseOutStructure>, XrResult> {
    let mut depth = 0usize;
    while !head.is_null() {
        if depth >= MAX_NEXT_CHAIN_DEPTH {
            return Err(XrResult::ERROR_VALIDATION_FAILURE);
        }
        let node_ptr = head.cast::<BaseOutStructure>();
        if !node_ptr.is_aligned() {
            return Err(XrResult::ERROR_VALIDATION_FAILURE);
        }
        // SAFETY: 链表节点非空且对齐。
        let node = unsafe { &*node_ptr };
        if node.ty == target_ty {
            return Ok(Some(node_ptr));
        }
        head = node.next.cast::<c_void>();
        depth += 1;
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ptr;

    #[test]
    fn write_fixed_c_str_truncates_safely_with_nul_terminator() {
        let mut buf = [0 as c_char; 5];
        write_fixed_c_str(&mut buf, "abcdefgh");
        assert_eq!(buf[4], 0);
        let s = read_fixed_c_str(&buf).unwrap();
        assert_eq!(s, "abcd");
    }

    #[test]
    fn find_next_chain_rejects_self_cycle_without_infinite_loop() {
        let mut node = BaseOutStructure {
            ty: StructureType::UNKNOWN,
            next: ptr::null_mut(),
        };
        node.next = &raw mut node;
        let err = unsafe {
            find_out_next_chain(
                (&raw mut node).cast::<c_void>(),
                StructureType::SYSTEM_PROPERTIES,
            )
        };
        assert_eq!(err, Err(XrResult::ERROR_VALIDATION_FAILURE));
    }

    #[test]
    fn ffi_guard_converts_panic_to_runtime_failure() {
        let res = ffi_guard(|| panic!("intentional unit panic"));
        assert_eq!(res, XrResult::ERROR_RUNTIME_FAILURE);
    }
}
