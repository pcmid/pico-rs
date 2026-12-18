use std::mem::size_of;
use std::os::unix::io::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::ptr;

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::error::IpcError;

pub const MAX_IPC_FRAME_LEN: usize = 4 * 1024 * 1024;
pub const MAX_SCM_RIGHTS_FDS: usize = 16;

pub fn send_frame_with_fds(
    stream: &UnixStream,
    payload: &[u8],
    fds: &[BorrowedFd<'_>],
) -> Result<(), IpcError> {
    if payload.len() > MAX_IPC_FRAME_LEN {
        return Err(IpcError::FrameTooLarge {
            len: payload.len(),
            max: MAX_IPC_FRAME_LEN,
        });
    }
    if fds.len() > MAX_SCM_RIGHTS_FDS {
        return Err(IpcError::TooManyFds {
            count: fds.len(),
            max: MAX_SCM_RIGHTS_FDS,
        });
    }

    let len_be = (payload.len() as u32).to_be_bytes();
    let total_len = len_be.len() + payload.len();

    let mut iov = [
        libc::iovec {
            iov_base: (&raw const len_be).cast::<libc::c_void>().cast_mut(),
            iov_len: len_be.len(),
        },
        libc::iovec {
            iov_base: payload.as_ptr().cast::<libc::c_void>().cast_mut(),
            iov_len: payload.len(),
        },
    ];
    let iov_count = if payload.is_empty() { 1 } else { 2 };

    let raw_fds: Vec<RawFd> = fds.iter().map(AsRawFd::as_raw_fd).collect();
    let fd_bytes = raw_fds.len() * size_of::<RawFd>();
    // SAFETY: `CMSG_SPACE` 为纯宏/算术计算。
    let cmsg_space = if raw_fds.is_empty() {
        0usize
    } else {
        unsafe { libc::CMSG_SPACE(fd_bytes as u32) as usize }
    };
    let mut cmsg_storage = vec![0u64; cmsg_space.div_ceil(size_of::<u64>())];

    let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
    hdr.msg_iov = iov.as_mut_ptr();
    hdr.msg_iovlen = iov_count;

    if !raw_fds.is_empty() {
        hdr.msg_control = cmsg_storage.as_mut_ptr().cast::<libc::c_void>();
        hdr.msg_controllen = cmsg_space;
        // SAFETY: `cmsg_storage` 按 8 字节对齐且容量为 `CMSG_SPACE(fd_bytes)`。
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&raw const hdr);
            assert!(!cmsg.is_null(), "CMSG_FIRSTHDR returned null pointer");
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(fd_bytes as u32) as usize;
            let data_ptr = libc::CMSG_DATA(cmsg);
            ptr::copy_nonoverlapping(raw_fds.as_ptr().cast::<u8>(), data_ptr, fd_bytes);
        }
    }

    let first_sent = loop {
        // SAFETY: `hdr` 指向当前栈帧有效的 `iov` 与 `cmsg_storage`；附带 `MSG_NOSIGNAL` 防止 SIGPIPE。
        let rc = unsafe { libc::sendmsg(stream.as_raw_fd(), &raw const hdr, libc::MSG_NOSIGNAL) };
        if rc > 0 {
            break rc as usize;
        }
        if rc == 0 {
            return Err(IpcError::UnexpectedEof);
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return Err(IpcError::Io(err));
    };

    if first_sent == total_len {
        return Ok(());
    }

    // 首包已将附带的 SCM_RIGHTS FD 投递给内核，剩余流式分片仅继续发普通字节。
    let mut offset = first_sent;
    while offset < total_len {
        let slice: &[u8] = if offset < len_be.len() {
            &len_be[offset..]
        } else {
            &payload[(offset - len_be.len())..]
        };
        // SAFETY: `slice` 指向有效只读内存，附带 `MSG_NOSIGNAL` 防 SIGPIPE。
        let rc = unsafe {
            libc::send(
                stream.as_raw_fd(),
                slice.as_ptr().cast::<libc::c_void>(),
                slice.len(),
                libc::MSG_NOSIGNAL,
            )
        };
        if rc > 0 {
            offset += rc as usize;
            continue;
        }
        if rc == 0 {
            return Err(IpcError::UnexpectedEof);
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return Err(IpcError::Io(err));
    }

    Ok(())
}

pub fn recv_frame_with_fds(stream: &UnixStream) -> Result<(Vec<u8>, Vec<OwnedFd>), IpcError> {
    recv_frame_with_fds_limit(stream, MAX_SCM_RIGHTS_FDS)
}

pub fn recv_frame_with_fds_limit(
    stream: &UnixStream,
    max_fds: usize,
) -> Result<(Vec<u8>, Vec<OwnedFd>), IpcError> {
    if max_fds > MAX_SCM_RIGHTS_FDS {
        return Err(IpcError::TooManyFds {
            count: max_fds,
            max: MAX_SCM_RIGHTS_FDS,
        });
    }
    let mut fds_out: Vec<OwnedFd> = Vec::new();
    let mut len_buf = [0u8; 4];
    recv_exact_with_cmsg(stream.as_raw_fd(), &mut len_buf, max_fds, &mut fds_out)?;

    let payload_len = u32::from_be_bytes(len_buf) as usize;
    if payload_len > MAX_IPC_FRAME_LEN {
        // `fds_out` 在此随错误返回自动 Drop 关闭全部已收到的 FD。
        return Err(IpcError::FrameTooLarge {
            len: payload_len,
            max: MAX_IPC_FRAME_LEN,
        });
    }

    let mut payload = vec![0u8; payload_len];
    if payload_len > 0 {
        recv_exact_with_cmsg(stream.as_raw_fd(), &mut payload, max_fds, &mut fds_out)?;
    }

    Ok((payload, fds_out))
}

pub fn send_json_with_fds<T: Serialize>(
    stream: &UnixStream,
    msg: &T,
    fds: &[BorrowedFd<'_>],
) -> Result<(), IpcError> {
    let bytes = serde_json::to_vec(msg)?;
    send_frame_with_fds(stream, &bytes, fds)
}

pub fn recv_json_with_fds<T: DeserializeOwned>(
    stream: &UnixStream,
) -> Result<(T, Vec<OwnedFd>), IpcError> {
    recv_json_with_fds_limit(stream, MAX_SCM_RIGHTS_FDS)
}

pub fn recv_json_with_fds_limit<T: DeserializeOwned>(
    stream: &UnixStream,
    max_fds: usize,
) -> Result<(T, Vec<OwnedFd>), IpcError> {
    let (bytes, fds) = recv_frame_with_fds_limit(stream, max_fds)?;
    // 若 JSON 反序列化失败，`fds` 随作用域自动 Drop 关闭，零 FD 泄漏。
    let parsed = serde_json::from_slice(&bytes)?;
    Ok((parsed, fds))
}

fn recv_exact_with_cmsg(
    sock_fd: RawFd,
    dst: &mut [u8],
    max_fds: usize,
    fds_out: &mut Vec<OwnedFd>,
) -> Result<(), IpcError> {
    debug_assert!(max_fds <= MAX_SCM_RIGHTS_FDS);
    // 多预留 1 个 FD 探测槽位以精确区分对端超发 (TooManyFds) 与内核缓冲截断 (MSG_CTRUNC)。
    let probe_fds = max_fds.saturating_add(1);
    let fd_cap_bytes = probe_fds.saturating_mul(size_of::<RawFd>());
    // SAFETY: `max_fds <= MAX_SCM_RIGHTS_FDS (16)`，故 `fd_cap_bytes <= 68`，转为 `u32` 无截断。
    let cmsg_space = unsafe { libc::CMSG_SPACE(fd_cap_bytes as u32) as usize };
    let mut cmsg_storage = vec![0u64; cmsg_space.div_ceil(size_of::<u64>())];

    let mut read_offset = 0usize;
    while read_offset < dst.len() {
        let remaining = &mut dst[read_offset..];
        let mut iov = libc::iovec {
            iov_base: remaining.as_mut_ptr().cast::<libc::c_void>(),
            iov_len: remaining.len(),
        };
        cmsg_storage.fill(0);

        let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
        hdr.msg_iov = &raw mut iov;
        hdr.msg_iovlen = 1;
        if cmsg_space > 0 {
            hdr.msg_control = cmsg_storage.as_mut_ptr().cast::<libc::c_void>();
            hdr.msg_controllen = cmsg_space;
        }

        // SAFETY: `hdr` 指向有效栈/堆缓冲，强制携带 `MSG_CMSG_CLOEXEC`。
        let rc = unsafe { libc::recvmsg(sock_fd, &raw mut hdr, libc::MSG_CMSG_CLOEXEC) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(IpcError::Io(err));
        }

        // 第一时间将内核可能已安装到当前进程 FD 表的全部 raw FD 包装为 OwnedFd，
        // 再检查 MSG_CTRUNC、EOF 或上限，确保任何异常分支自动关闭所有部分收到的 FD。
        harvest_cmsg_fds(&hdr, fds_out);

        if (hdr.msg_flags & libc::MSG_CTRUNC) != 0 {
            return Err(IpcError::AncillaryTruncated);
        }
        if fds_out.len() > max_fds {
            return Err(IpcError::TooManyFds {
                count: fds_out.len(),
                max: max_fds,
            });
        }
        if rc == 0 {
            return Err(IpcError::UnexpectedEof);
        }

        read_offset += rc as usize;
    }

    Ok(())
}

fn harvest_cmsg_fds(hdr: &libc::msghdr, fds_out: &mut Vec<OwnedFd>) {
    if hdr.msg_control.is_null() || hdr.msg_controllen == 0 {
        return;
    }
    // SAFETY: 按 POSIX `CMSG_FIRSTHDR` / `CMSG_NXTHDR` 规范遍历内核填充的控制消息缓冲。
    unsafe {
        let base_hdr_len = libc::CMSG_LEN(0) as usize;
        let mut cmsg = libc::CMSG_FIRSTHDR(hdr);
        while !cmsg.is_null() {
            let cmsg_ref = &*cmsg;
            if cmsg_ref.cmsg_level == libc::SOL_SOCKET
                && cmsg_ref.cmsg_type == libc::SCM_RIGHTS
                && cmsg_ref.cmsg_len >= base_hdr_len
            {
                let data_bytes = cmsg_ref.cmsg_len - base_hdr_len;
                let fd_count = data_bytes / size_of::<RawFd>();
                let data_ptr = libc::CMSG_DATA(cmsg).cast::<RawFd>();
                for i in 0..fd_count {
                    let raw_fd = ptr::read_unaligned(data_ptr.add(i));
                    if raw_fd >= 0 {
                        fds_out.push(OwnedFd::from_raw_fd(raw_fd));
                    }
                }
            }
            cmsg = libc::CMSG_NXTHDR(hdr, cmsg);
        }
    }
}
