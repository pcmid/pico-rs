use std::fs;
use std::path::Path;
use std::time::Duration;

use ksni::{MenuItem, Tray};
use pico_agent::daemon_core::make_diag_log;
use pico_agent::gui_ipc::{read_control_frame, write_control_frame};
use pico_agent::openxr_runtime::OpenXrRuntimeSwitcher;
use pico_agent::runtime::RuntimeControlCommand;
use pico_agent::tray::PicoAgentKsniTray;
use pico_ipc::control::{
    ConnectionStateView, ControlClientMessage, ControlCommand, ControlServerMessage,
    DiagnosticFrame, DiagnosticLogLevel, OpenXrRuntimeChoice,
};
use pico_ipc::runtime_dir::RuntimePaths;
use pico_protocol::ch0::{CMD_KEEP_ALIVE, Ch0Packet};
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope, PreAuthCh1Event};
use pico_protocol::frame::CHANNEL_CH0;
use tokio::net::UnixStream;
use tokio::sync::oneshot;

use crate::harness::*;

pub(crate) struct FloodAndDisconnectPaths<'a> {
    pub(crate) runtime_paths: &'a RuntimePaths,
    pub(crate) cfg_file_path: &'a Path,
    pub(crate) active_rt_path: &'a Path,
    pub(crate) pico_manifest_path: &'a Path,
    pub(crate) cdylib_path: &'a Path,
    pub(crate) original_active_json: &'a [u8],
}

pub(crate) async fn run_flood_disconnect_and_teardown(
    agent: &pico_agent::runtime::AgentRuntimeHandle,
    ctrl_stream: UnixStream,
    hmd3: &mut SimulatedHeadset,
    paths: FloodAndDisconnectPaths<'_>,
) {
    let FloodAndDisconnectPaths {
        runtime_paths,
        cfg_file_path,
        active_rt_path,
        pico_manifest_path,
        cdylib_path,
        original_active_json,
    } = paths;
    // -------------------------------------------------------------------------
    // 6) 5,000 条 Trace 日志洪峰 + SetLogLevel(Warn -> Trace -> Warn) + 精准增量计数 + Detach 后台存活
    // -------------------------------------------------------------------------
    let (mut cr, mut cw) = ctrl_stream.into_split();

    // 默认 Warn 期间推送 Trace 日志必须被过滤
    agent
        .control_tx
        .send(RuntimeControlCommand::PushDiagnosticLog(make_diag_log(
            DiagnosticLogLevel::Trace,
            "joint",
            "filtered-at-warn",
        )))
        .await
        .unwrap();

    // 切日志页动态提级至 Trace
    write_control_frame(
        &mut cw,
        &ControlClientMessage::Request {
            request_id: 200,
            command: ControlCommand::SetLogLevel {
                min_level: DiagnosticLogLevel::Trace,
            },
        },
    )
    .await
    .unwrap();
    wait_control_response(&mut cr, 200).await;

    // 瞬间灌入 5,000 条 Trace 日志并并发发送 8 条控制命令 + 刷新状态快照
    let burst: Vec<_> = (0..5_000)
        .map(|i| {
            make_diag_log(
                DiagnosticLogLevel::Trace,
                "joint-flood",
                format!("trace-{i}"),
            )
        })
        .collect();
    agent
        .control_tx
        .send(RuntimeControlCommand::PushDiagnosticLogBurst(burst))
        .await
        .unwrap();

    for req_id in 201u64..=208u64 {
        write_control_frame(
            &mut cw,
            &ControlClientMessage::Request {
                request_id: req_id,
                command: ControlCommand::UpdateConnectPolicy {
                    confirm_wireless_connect: true,
                    auto_connect: req_id == 208,
                    auto_km_reverse_control: false,
                },
            },
        )
        .await
        .unwrap();
    }
    let (rev_tx, rev_rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::PublishSnapshotNow(rev_tx))
        .await
        .unwrap();
    let target_rev = rev_rx.await.unwrap();

    let mut got_resps = Vec::new();
    let mut sum_dropped = 0u64;
    let mut received_trace = 0u64;
    let mut latest_snap = None;

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match read_control_frame::<_, ControlServerMessage>(&mut cr)
                .await
                .unwrap()
            {
                ControlServerMessage::Response { request_id, result } => {
                    assert!(result.is_ok());
                    got_resps.push(request_id);
                }
                ControlServerMessage::StateSnapshot(s) => {
                    latest_snap = Some(*s);
                }
                ControlServerMessage::Diagnostic(DiagnosticFrame::LogBatch {
                    dropped_logs,
                    entries,
                }) => {
                    sum_dropped = sum_dropped.saturating_add(dropped_logs);
                    received_trace +=
                        entries.iter().filter(|e| e.target == "joint-flood").count() as u64;
                }
                _ => {}
            }

            let reached_latest = if got_resps.len() == 8 {
                let required_rev = agent.state_rx.borrow().revision.max(target_rev);
                latest_snap
                    .as_ref()
                    .is_some_and(|s| s.revision >= required_rev)
            } else {
                false
            };
            if got_resps.len() == 8
                && sum_dropped > 0
                && reached_latest
                && received_trace + sum_dropped == 5_000
            {
                break;
            }
        }
    })
    .await
    .expect(
        "5,000 条 Trace 洪峰下必须同时满足命令零丢、最新快照送达且 received+sum(dropped)==5000",
    );

    got_resps.sort();
    assert_eq!(got_resps, (201u64..=208u64).collect::<Vec<_>>());
    assert!(sum_dropped >= 4_000);
    assert_eq!(
        received_trace + sum_dropped,
        5_000,
        "服务端 per-batch dropped_logs 增量与送达条数必须精确守恒"
    );
    let final_snap = latest_snap.unwrap();
    assert!(final_snap.revision >= target_rev);
    assert!(final_snap.connect_policy.auto_connect);

    // 离开日志页恢复 Warn 订阅：后续 Trace 日志立即不再送达，仅 Error 哨兵送达
    write_control_frame(
        &mut cw,
        &ControlClientMessage::Request {
            request_id: 209,
            command: ControlCommand::SetLogLevel {
                min_level: DiagnosticLogLevel::Warn,
            },
        },
    )
    .await
    .unwrap();
    wait_control_response(&mut cr, 209).await;
    for i in 0..32 {
        agent
            .control_tx
            .send(RuntimeControlCommand::PushDiagnosticLog(make_diag_log(
                DiagnosticLogLevel::Trace,
                "after-downgrade-trace",
                format!("drop-me-{i}"),
            )))
            .await
            .unwrap();
    }
    agent
        .control_tx
        .send(RuntimeControlCommand::PushDiagnosticLog(make_diag_log(
            DiagnosticLogLevel::Error,
            "after-downgrade-sentinel",
            "must-arrive",
        )))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let ControlServerMessage::Diagnostic(DiagnosticFrame::LogBatch { entries, .. }) =
                read_control_frame::<_, ControlServerMessage>(&mut cr)
                    .await
                    .unwrap()
            {
                for e in &entries {
                    assert_ne!(
                        e.target, "after-downgrade-trace",
                        "切回 Warn 后绝不能再收到 Trace 日志"
                    );
                }
                if entries
                    .iter()
                    .any(|e| e.target == "after-downgrade-sentinel")
                {
                    break;
                }
            }
        }
    })
    .await
    .expect("切回 Warn 后 Error 哨兵必须送达且零 Trace 泄露");

    // -------------------------------------------------------------------------
    // 7) 应用层断开保持底层 TCP 保活 + ksni 托盘断开按钮置灰 + OpenXR 切换/回滚 + Detach 后台存活
    // -------------------------------------------------------------------------
    write_control_frame(
        &mut cw,
        &ControlClientMessage::Request {
            request_id: 210,
            command: ControlCommand::DisconnectActiveSession,
        },
    )
    .await
    .unwrap();
    wait_control_response(&mut cr, 210).await;
    loop {
        match hmd3.recv_next_ch1().await {
            Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(_)) => continue,
            Ch1EventEnvelope::PreAuth(PreAuthCh1Event::DisconnectRequest(_)) => break,
            other => panic!("主动断开期望发送 DisconnectFromPeerDeviceRequest，实际: {other:?}"),
        }
    }
    assert!(matches!(
        agent.state_rx.borrow().connection_state,
        ConnectionStateView::Ch1Idle
    ));
    assert!(!agent.state_rx.borrow().disconnect_enabled);

    // 验证底层 TCP 在应用层断开后保持空闲保活（仍能继续收到 Ch0 KeepAlive）
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let f = hmd3.recv_frame().await;
            if f.channel == CHANNEL_CH0
                && let Ok(Ch0Packet::Request {
                    cmd: CMD_KEEP_ALIVE,
                    ..
                }) = Ch0Packet::decode(&f.payload)
            {
                break;
            }
        }
    })
    .await
    .expect("应用层断开后底层 TCP 必须继续 Ch0 保活");

    // 验证 ksni 托盘菜单断开项在 Ch1Idle 下严格置灰
    let (tray_tx, tray_rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::QueryTraySnapshot(tray_tx))
        .await
        .unwrap();
    let tray_snap = tray_rx.await.unwrap();
    assert!(!tray_snap.disconnect_enabled);
    assert!(!tray_snap.disconnect_item().unwrap().enabled);
    let ksni_tray = PicoAgentKsniTray::new(tray_snap, None);
    let ksni_disconnect_enabled = ksni_tray.menu().into_iter().find_map(|item| match item {
        MenuItem::Standard(s) if s.label == "断开连接" => Some(s.enabled),
        _ => None,
    });
    assert_eq!(ksni_disconnect_enabled, Some(false));

    // 验证 active_runtime.json 指向真实 libopenxr_pico.so，并验证回滚与写后校验失败自动回滚
    let active_json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(active_rt_path).unwrap()).unwrap();
    assert_eq!(
        active_json["runtime"]["library_path"].as_str(),
        Some(cdylib_path.to_string_lossy().as_ref())
    );
    write_control_frame(
        &mut cw,
        &ControlClientMessage::Request {
            request_id: 211,
            command: ControlCommand::SetSystemOpenXrRuntime {
                activate_pico: false,
            },
        },
    )
    .await
    .unwrap();
    wait_control_response(&mut cr, 211).await;
    assert_eq!(fs::read(active_rt_path).unwrap(), original_active_json);
    assert!(!agent.state_rx.borrow().openxr_runtime.is_pico_active);
    assert_eq!(
        agent.state_rx.borrow().openxr_runtime.preferred_runtime,
        Some(OpenXrRuntimeChoice::SteamXr)
    );
    let persisted_final: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(cfg_file_path).unwrap()).unwrap();
    assert_eq!(
        persisted_final["openxr_preferred_runtime"].as_str(),
        Some("steamxr")
    );

    // 写后校验失败时必须自动回滚原文件字节
    let mut failing_switcher = OpenXrRuntimeSwitcher::new(
        active_rt_path.to_path_buf(),
        pico_manifest_path.to_path_buf(),
        cdylib_path.to_path_buf(),
    )
    .with_validator(Box::new(AlwaysFailOpenXrValidator));
    assert!(
        failing_switcher
            .switch_to(OpenXrRuntimeChoice::OpenXr)
            .is_err()
    );
    assert_eq!(fs::read(active_rt_path).unwrap(), original_active_json);

    // GUI 发 Detach 退出后，pico-agent 继续存活并接受新客户端连接
    write_control_frame(&mut cw, &ControlClientMessage::Detach)
        .await
        .unwrap();
    drop(cw);
    drop(cr);

    let (mut ctrl2, ack2) =
        connect_control_client(&runtime_paths.gui_socket(), DiagnosticLogLevel::Warn).await;
    assert_eq!(ack2.initial_state.streaming_settings.game_sharpen_pct, 55);
    write_control_frame(&mut ctrl2, &ControlClientMessage::Detach)
        .await
        .unwrap();
    drop(ctrl2);
}
