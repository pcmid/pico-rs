use std::fs;
use std::mem::size_of;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::{AsFd, AsRawFd};
use std::ptr;

use pico_ipc::IpcError;
use pico_ipc::runtime_dir::{RuntimePaths, SingleInstanceLock};
use pico_ipc::shm::{
    BatteryTelemetryUpdate, MotionPoseState, PoseFrameData, Posef, Quatf, TrackingShmLayoutV2,
    TrackingShmReader, TrackingShmWriter, Vec3f,
};
use pico_ipc::time::{MonotonicNs, WallUnixMs, WallUnixUs};
use pico_ipc::version::{IpcVersion, negotiate_version};

#[test]
fn runtime_dir_0700_symlink_rejection_flock_and_v2_version_gate() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().join("pico-rs");
    let paths = RuntimePaths::from_dir(base.clone());
    paths.ensure_secure_dir().unwrap();

    let mode = fs::metadata(&base).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700);

    // Reject symlink directory
    let symlink_target = tmp.path().join("real_dir");
    fs::create_dir(&symlink_target).unwrap();
    let symlink_path = tmp.path().join("link_dir");
    std::os::unix::fs::symlink(&symlink_target, &symlink_path).unwrap();
    let bad_paths = RuntimePaths::from_dir(symlink_path);
    assert!(matches!(
        bad_paths.ensure_secure_dir(),
        Err(IpcError::UnsafeRuntimeDir { .. })
    ));

    // Non-blocking SingleInstanceLock
    let lock1 = SingleInstanceLock::acquire(&paths.agent_lock()).unwrap();
    assert!(matches!(
        SingleInstanceLock::acquire(&paths.agent_lock()),
        Err(IpcError::AlreadyLocked { .. })
    ));
    drop(lock1);
    let _lock2 = SingleInstanceLock::acquire(&paths.agent_lock()).unwrap();

    // Version v2.0 negotiation: downward minor negotiation + rejects v1.x and v3.x
    assert_eq!(
        negotiate_version(IpcVersion::new(2, 0)).unwrap(),
        IpcVersion::new(2, 0)
    );
    assert_eq!(
        negotiate_version(IpcVersion::new(2, 3)).unwrap(),
        IpcVersion::new(2, 0)
    );
    assert_eq!(
        negotiate_version(IpcVersion::new(2, u16::MAX)).unwrap(),
        IpcVersion::new(2, 0)
    );
    assert!(matches!(
        negotiate_version(IpcVersion::new(1, 0)),
        Err(IpcError::VersionMismatch { .. })
    ));
    assert!(matches!(
        negotiate_version(IpcVersion::new(3, 0)),
        Err(IpcError::VersionMismatch { .. })
    ));

    // Strongly-typed clocks sanity check
    let t0 = MonotonicNs::now();
    let t1 = MonotonicNs::now();
    assert!(t1 >= t0);
    assert_eq!(MonotonicNs::from_raw_ns(12_345_678).as_us(), 12_345);
    assert_eq!(MonotonicNs::from_raw_ns(-5_000).as_us(), -5);
    assert_eq!(MonotonicNs::from_raw_ns(-5_000).as_non_negative_us(), 0);
    assert_eq!(
        MonotonicNs::from_raw_ns(12_345_678).as_non_negative_us(),
        12_345
    );
    assert!(MonotonicNs::now_us() >= 0);
    assert!(WallUnixUs::now().as_us() > 0);
    assert!(WallUnixMs::now().as_ms() > 0);
}

#[test]
fn picotrk2_1hz_atomic_updates_never_touch_pose_sample_time_or_count_and_readonly_seal() {
    let writer = TrackingShmWriter::create("picotrk2-test").unwrap();
    let ro_fd = writer.export_readonly_fd().unwrap();

    // Kernel must reject PROT_WRITE MAP_SHARED on the exported read-only FD
    // SAFETY: 验证内核对只读打开句柄拒绝写映射；若意外成功也立即 munmap。
    let write_map = unsafe {
        libc::mmap(
            ptr::null_mut(),
            size_of::<TrackingShmLayoutV2>(),
            libc::PROT_WRITE,
            libc::MAP_SHARED,
            ro_fd.as_raw_fd(),
            0,
        )
    };
    if write_map != libc::MAP_FAILED {
        unsafe {
            let _ = libc::munmap(write_map, size_of::<TrackingShmLayoutV2>());
        }
        panic!("只读导出的共享内存 FD 不应允许 PROT_WRITE MAP_SHARED 映射");
    }

    // Re-opening /proc/self/fd/<ro_fd> with O_RDWR must be denied by VFS due to 0o400 inode mode
    let proc_ro_path =
        std::ffi::CString::new(format!("/proc/self/fd/{}", ro_fd.as_raw_fd())).unwrap();
    // SAFETY: 验证 VFS 拒绝以 `O_RDWR` 重新打开 `ro_fd`；若意外成功则立即 close 并 panic。
    let reopen_rw = unsafe { libc::open(proc_ro_path.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
    if reopen_rw >= 0 {
        unsafe {
            let _ = libc::close(reopen_rw);
        }
        panic!("只读导出的共享内存 FD 不应允许通过 /proc/self/fd 以 O_RDWR 重新打开");
    }
    assert!(reopen_rw < 0);

    let reader = TrackingShmReader::from_readonly_fd(ro_fd.as_fd()).unwrap();
    assert!(reader.read_latest_pose().is_none());

    let fixed_sample_time = MonotonicNs::from_raw_ns(987_654_321_123);
    let pose = PoseFrameData {
        sample_time: fixed_sample_time,
        hmd: MotionPoseState {
            pose: Posef {
                orientation: Quatf {
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                    w: 1.0,
                },
                position: Vec3f {
                    x: 0.1,
                    y: 1.65,
                    z: -0.2,
                },
            },
            linear_velocity: Vec3f::default(),
            angular_velocity: Vec3f::default(),
            flags: 0x0F,
        },
        ..PoseFrameData::default()
    };

    writer.publish_pose(42, &pose);

    let initial_pose = reader.read_latest_pose().expect("应读到已发布位姿");
    assert_eq!(initial_pose.sample_time, fixed_sample_time);
    assert_eq!(initial_pose.hmd.pose.position.y, 1.65);
    assert_eq!(reader.read_link_telemetry().published_pose_count, 1);

    // Consecutive 1Hz ClockSync & battery updates must NEVER alter sample_time or published_pose_count
    for step in 1..=10u64 {
        writer.update_link_telemetry(-25_000 * (step as i64), 1_200 + step, 11_111_111);
        writer.update_battery(&BatteryTelemetryUpdate {
            hmd_percent: (80 + step) as u8,
            hmd_charging: step % 2 == 0,
            left_controller_percent: 65,
            left_controller_charging: false,
            right_controller_percent: 70,
            right_controller_charging: true,
        });

        let snap = reader.read_link_telemetry();
        assert_eq!(snap.session_gen, 42);
        assert_eq!(snap.ntp_offset_ns, -25_000 * (step as i64));
        assert_eq!(snap.rtt_us, 1_200 + step);
        assert_eq!(snap.display_period_ns, 11_111_111);
        assert_eq!(snap.battery.hmd_percent, (80 + step) as u8);
        assert!(snap.battery.right_controller_charging);
        assert_eq!(
            snap.published_pose_count, 1,
            "1Hz 遥测/电量更新绝不能改动 published_pose_count"
        );

        let latest = reader.read_latest_pose().expect("位姿仍应可读");
        assert_eq!(
            latest.sample_time, fixed_sample_time,
            "1Hz 遥测/电量更新绝不能改动位姿 sample_time"
        );
    }

    // clear_session() zeroes session_gen, published_pose_count, and pose slots
    writer.clear_session();
    assert_eq!(reader.read_link_telemetry().session_gen, 0);
    assert_eq!(reader.read_link_telemetry().published_pose_count, 0);
    assert!(reader.read_latest_pose().is_none());
}

#[test]
fn picotrk2_session_disconnect_and_rapid_reconnect_isolate_pose_and_count() {
    let writer = TrackingShmWriter::create("picotrk2-gen-isolation").unwrap();
    let ro_fd = writer.export_readonly_fd().unwrap();
    let reader = TrackingShmReader::from_readonly_fd(ro_fd.as_fd()).unwrap();

    // 1) 第 1 轮会话发布位姿
    writer.set_session_gen(1);
    let pose_round1 = PoseFrameData {
        sample_time: MonotonicNs::now(),
        hmd: MotionPoseState {
            pose: Posef {
                orientation: Quatf {
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                    w: 1.0,
                },
                position: Vec3f {
                    x: 0.25,
                    y: 1.60,
                    z: -0.40,
                },
            },
            linear_velocity: Vec3f::default(),
            angular_velocity: Vec3f::default(),
            flags: 0x0F,
        },
        ..PoseFrameData::default()
    };
    writer.publish_pose(1, &pose_round1);
    assert_eq!(reader.read_link_telemetry().session_gen, 1);
    assert_eq!(reader.read_link_telemetry().published_pose_count, 1);
    assert_eq!(reader.read_latest_pose().unwrap().hmd.pose.position.x, 0.25);

    // 2) 断开连接（按世代 CAS 清理）：session_gen、published_pose_count 与双槽全部归零
    assert!(!writer.clear_session_if_gen(999));
    assert_eq!(reader.read_link_telemetry().published_pose_count, 1);
    assert!(writer.clear_session_if_gen(1));
    assert_eq!(reader.read_link_telemetry().session_gen, 0);
    assert_eq!(reader.read_link_telemetry().published_pose_count, 0);
    assert!(reader.read_latest_pose().is_none());

    // 3) 1 秒内快速重连进入第 2 轮世代（尚无任何新位姿）：绝不能读出第 1 轮残留位姿或计数
    writer.set_session_gen(2);
    let snap_round2_empty = reader.read_link_telemetry();
    assert_eq!(snap_round2_empty.session_gen, 2);
    assert_eq!(snap_round2_empty.published_pose_count, 0);
    assert!(reader.read_latest_pose().is_none());

    // 4) 第 2 轮发布新位姿后正常恢复，且不会受到旧世代 CAS 清理干扰
    let pose_round2 = PoseFrameData {
        sample_time: MonotonicNs::now(),
        hmd: MotionPoseState {
            pose: Posef {
                orientation: Quatf {
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                    w: 1.0,
                },
                position: Vec3f {
                    x: -0.50,
                    y: 1.72,
                    z: 0.15,
                },
            },
            linear_velocity: Vec3f::default(),
            angular_velocity: Vec3f::default(),
            flags: 0x0F,
        },
        ..PoseFrameData::default()
    };
    writer.publish_pose(2, &pose_round2);
    assert!(!writer.clear_session_if_gen(1));
    assert_eq!(reader.read_link_telemetry().session_gen, 2);
    assert_eq!(reader.read_link_telemetry().published_pose_count, 1);
    assert_eq!(
        reader.read_latest_pose().unwrap().hmd.pose.position.x,
        -0.50
    );

    // 5) 直接由世代 2 切换至世代 3（模拟同进程抢占重连）同样必须清空旧位姿与计数
    writer.set_session_gen(3);
    assert_eq!(reader.read_link_telemetry().session_gen, 3);
    assert_eq!(reader.read_link_telemetry().published_pose_count, 0);
    assert!(reader.read_latest_pose().is_none());
}
