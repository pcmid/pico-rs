use std::fs;
use std::os::unix::io::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;

use pico_ipc::IpcError;
use pico_ipc::scm_rights::{
    MAX_SCM_RIGHTS_FDS, recv_frame_with_fds, recv_frame_with_fds_limit, recv_json_with_fds,
    send_frame_with_fds,
};

fn count_open_fds() -> usize {
    fs::read_dir("/proc/self/fd")
        .expect("读取 /proc/self/fd 失败")
        .count()
}

fn make_pipe_pair() -> (OwnedFd, OwnedFd) {
    let mut fds = [0i32; 2];
    // SAFETY: `fds` 为 2 元素有效栈数组，附带 `O_CLOEXEC`。
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    assert_eq!(rc, 0, "pipe2 失败");
    // SAFETY: `pipe2` 成功返回两个新建有效文件描述符。
    unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
}

/// 独立单测试二进制进程校验 `/proc/self/fd` 打开句柄数，避免同进程其他并行测试线程干扰计数。
#[test]
fn scm_rights_cloexec_truncation_and_malformed_json_have_zero_fd_leaks() {
    let baseline = count_open_fds();

    // 0. 入参 max_fds > MAX_SCM_RIGHTS_FDS 上界校验
    {
        let (_tx, rx) = UnixStream::pair().unwrap();
        let err = recv_frame_with_fds_limit(&rx, MAX_SCM_RIGHTS_FDS + 1).unwrap_err();
        assert!(matches!(
            err,
            IpcError::TooManyFds {
                count,
                max: MAX_SCM_RIGHTS_FDS
            } if count == MAX_SCM_RIGHTS_FDS + 1
        ));
    }
    assert_eq!(count_open_fds(), baseline);

    // 1. 正常多 FD 传递与 FD_CLOEXEC 标志核验
    {
        let (tx, rx) = UnixStream::pair().unwrap();
        let (p1_r, p1_w) = make_pipe_pair();
        let (p2_r, p2_w) = make_pipe_pair();
        send_frame_with_fds(
            &tx,
            b"ok-payload",
            &[p1_r.as_fd(), p1_w.as_fd(), p2_r.as_fd()],
        )
        .unwrap();
        drop((p1_r, p1_w, p2_r, p2_w));

        let (payload, fds) = recv_frame_with_fds(&rx).unwrap();
        assert_eq!(payload, b"ok-payload");
        assert_eq!(fds.len(), 3);
        for fd in &fds {
            // SAFETY: 读取有效 `OwnedFd` 的描述符标志位，验证 `MSG_CMSG_CLOEXEC` 生效。
            let fd_flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) };
            assert!(fd_flags >= 0);
            assert_ne!(
                fd_flags & libc::FD_CLOEXEC,
                0,
                "接收的 FD 必须带 FD_CLOEXEC"
            );
        }
        drop((fds, tx, rx));
        assert_eq!(count_open_fds(), baseline);
    }

    // 2. MSG_CTRUNC 控制消息截断场景：发送 4 个 FD 进入仅 1 槽位（64 位下最多容纳 2 个 FD）的 cmsg 缓冲，
    // 内核部分安装前 2 个 FD 并置位 MSG_CTRUNC，接收端必须自动回收所有部分安装的 FD。
    for _ in 0..8 {
        let (tx, rx) = UnixStream::pair().unwrap();
        let (a_r, a_w) = make_pipe_pair();
        let (b_r, b_w) = make_pipe_pair();
        send_frame_with_fds(
            &tx,
            b"trunc-test",
            &[a_r.as_fd(), a_w.as_fd(), b_r.as_fd(), b_w.as_fd()],
        )
        .unwrap();
        drop((a_r, a_w, b_r, b_w));

        let err = recv_frame_with_fds_limit(&rx, 1).unwrap_err();
        assert!(
            matches!(err, IpcError::AncillaryTruncated),
            "预期 AncillaryTruncated, 实际得到 {err:?}"
        );
        drop((tx, rx));
        assert_eq!(
            count_open_fds(),
            baseline,
            "MSG_CTRUNC 截断场景发生 FD 泄漏"
        );
    }

    // 2b. 对端发送 FD 数超过 max_fds 但未触发内核 MSG_CTRUNC（发送 2 个 FD，限制 max_fds = 1）：
    // 必须准确返回 TooManyFds 并自动关闭全部收到的 FD。
    for _ in 0..4 {
        let (tx, rx) = UnixStream::pair().unwrap();
        let (a_r, a_w) = make_pipe_pair();
        send_frame_with_fds(&tx, b"too-many", &[a_r.as_fd(), a_w.as_fd()]).unwrap();
        drop((a_r, a_w));

        let err = recv_frame_with_fds_limit(&rx, 1).unwrap_err();
        assert!(
            matches!(err, IpcError::TooManyFds { count: 2, max: 1 }),
            "预期 TooManyFds(2 > 1), 实际得到 {err:?}"
        );
        drop((tx, rx));
        assert_eq!(
            count_open_fds(),
            baseline,
            "TooManyFds 超限场景发生 FD 泄漏"
        );
    }

    // 3. 附带有效 FD 的畸形 JSON 报文：反序列化报错返回时必须自动关闭已收到的全部 FD。
    for _ in 0..8 {
        let (tx, rx) = UnixStream::pair().unwrap();
        let (a_r, a_w) = make_pipe_pair();
        send_frame_with_fds(&tx, b"{malformed-json!!!", &[a_r.as_fd(), a_w.as_fd()]).unwrap();
        drop((a_r, a_w));

        let res: Result<(serde_json::Value, Vec<OwnedFd>), IpcError> = recv_json_with_fds(&rx);
        assert!(matches!(res, Err(IpcError::Json(_))));
        drop((tx, rx));
        assert_eq!(
            count_open_fds(),
            baseline,
            "畸形报文附带有效 FD 场景发生 FD 泄漏"
        );
    }
}
