//! `pico-agent`：独立常驻后台进程核心模块。
//!
//! 绝不链接 `gpui-kit`；`DaemonCore` 由单个异步任务独占持有且内部零 `Mutex`。

pub mod abr;
pub mod audio;
pub mod capabilities;
pub mod channel_table;
pub mod clipboard;
pub mod connection_slot;
pub mod cursor_style;
pub mod daemon_core;
pub mod desktop_capture;
pub mod desktop_input;
pub mod discovery;
pub mod gpu_vulkan;
pub mod gui_ipc;
pub mod host_input_capture;
pub mod logging;
pub mod media_gate;
pub mod openxr_ipc;
pub mod openxr_runtime;
pub mod preprocess;
pub mod protocol_session;
pub mod runtime;
pub mod tracking_ingest;
pub mod tray;
pub mod udp_probe;
pub mod video_encoder;
pub mod virtual_display;
pub mod wireless_stream;

#[cfg(test)]
extern crate self as pico_agent;

pub fn init_logging() {
    logging::init_logging();
}

#[cfg(test)]
mod tests {
    use std::os::unix::io::AsFd;
    use std::sync::Arc;

    use pico_ipc::shm::{PoseFrameData, TrackingShmReader, TrackingShmWriter};
    use pico_ipc::time::MonotonicNs;
    use pico_protocol::ch1::AuthCh1Event;
    use pico_protocol::config::encode_full_wire_config;
    use pico_protocol::frame::{CHANNEL_CH0, CHANNEL_PREAMBLE};
    use pico_protocol::messages::PchActiveEvent;

    use crate::channel_table::{ChannelRoute, ChannelTable, MediaChannelRole};
    use crate::connection_slot::{
        AuthorizedSession, ConnectionSlot, PendingConfirmCtx, dispatch_authorized_ch1_event,
    };
    use crate::daemon_core::DaemonCore;

    #[test]
    fn channel_table_enforces_three_stage_registration_and_reserved_pdc() {
        let mut table = ChannelTable::new_tcp_initial();
        assert!(ChannelTable::is_reserved_service_name("PDC"));
        assert_eq!(table.classify(CHANNEL_PREAMBLE), ChannelRoute::Preamble);
        assert_eq!(table.classify(CHANNEL_CH0), ChannelRoute::Ch0Control);
        assert_eq!(table.classify(1), ChannelRoute::DropUnregistered);
        assert_eq!(table.classify(2), ChannelRoute::DropUnregistered);
        assert_eq!(table.classify(3), ChannelRoute::DropUnregistered);

        // Bind PICOConnect ch=1 and reserve headset PDC ch=2
        table.register_switch_control(1, &[2]).unwrap();
        assert_eq!(table.classify(1), ChannelRoute::PicoConnectControl);
        assert_eq!(table.classify(2), ChannelRoute::ReservedPeerOwned);
        assert_eq!(table.classify(3), ChannelRoute::DropUnregistered);

        // Media channel binding must reject ch=0, 0xFE, ch=1 (PICOConnect), and ch=2 (PDC)
        assert!(
            table
                .bind_authorized_media_channel(0, MediaChannelRole::HeadsetMicInbound)
                .is_err()
        );
        assert!(
            table
                .bind_authorized_media_channel(1, MediaChannelRole::HeadsetMicInbound)
                .is_err()
        );
        assert!(
            table
                .bind_authorized_media_channel(2, MediaChannelRole::HeadsetMicInbound)
                .is_err()
        );
        table
            .bind_authorized_media_channel(3, MediaChannelRole::HeadsetMicInbound)
            .unwrap();
        assert_eq!(
            table.classify(3),
            ChannelRoute::AuthorizedMedia(MediaChannelRole::HeadsetMicInbound)
        );

        // Dynamic allocation skips PICOConnect (1), PDC (2), and already-bound HeadsetMicInbound (3)
        let tracking_ch = table
            .allocate_authorized_media_channel(MediaChannelRole::TrackingStream)
            .unwrap();
        assert_ne!(tracking_ch, 0);
        assert_ne!(tracking_ch, 1);
        assert_ne!(tracking_ch, 2);
        assert_ne!(tracking_ch, 3);

        table.unbind_all_media_channels();
        assert_eq!(table.classify(3), ChannelRoute::DropUnregistered);
        assert_eq!(table.classify(tracking_ch), ChannelRoute::DropUnregistered);
    }

    #[test]
    fn daemon_core_raii_connection_slot_drops_media_grant_and_clears_shm_session() {
        let shm_writer = Arc::new(TrackingShmWriter::create("agent-slot-test").unwrap());
        let ro_fd = shm_writer.export_readonly_fd().unwrap();
        let shm_reader = TrackingShmReader::from_readonly_fd(ro_fd.as_fd()).unwrap();

        let (mut core, mut rx) = DaemonCore::new(Arc::clone(&shm_writer));
        assert!(!rx.borrow().disconnect_enabled);

        let conn_1 = core.allocate_conn_id();
        core.replace_connection(ConnectionSlot::HandshakingCh0 {
            conn_id: conn_1,
            peer_ip: "192.168.51.16".to_owned(),
        });
        assert!(!rx.borrow_and_update().disconnect_enabled);

        // Pending wireless confirm enables disconnect and emits dual rejection frames on disconnect
        let deadline = MonotonicNs::now().saturating_add_ns(30_000_000_000);
        core.replace_connection(ConnectionSlot::AwaitingWirelessConfirm {
            conn_id: conn_1,
            pending: PendingConfirmCtx::new(
                1,
                "PICO Space Pro".to_owned(),
                "192.168.51.16".to_owned(),
                deadline,
                None,
                None,
            ),
        });
        assert!(rx.borrow_and_update().disconnect_enabled);

        let wire_cfg = encode_full_wire_config(
            &core.config_store.streaming,
            &core.config_store.connect_policy,
            &[],
        )
        .unwrap();
        let reject_frames = core
            .connection
            .trigger_user_disconnect(&wire_cfg)
            .expect("pending confirm state should allow rejecting disconnect");
        assert_eq!(reject_frames.len(), 2);
        assert!(matches!(core.connection, ConnectionSlot::Ch1Idle { .. }));
        assert!(!core.connection.disconnect_enabled());

        // Enter Authorized: grants MediaSessionGate generation & activates SHM pose visibility
        let grant = core.media_gate.grant();
        let grant_gen = grant.generation();
        assert!(core.media_gate.is_frame_authorized(grant_gen));

        let mut session = AuthorizedSession::new(
            "PICO Space Pro".to_owned(),
            "192.168.51.16".to_owned(),
            grant,
            Arc::clone(&shm_writer),
        );
        let outcome = dispatch_authorized_ch1_event(
            &mut session,
            &AuthCh1Event::PchActive(PchActiveEvent {
                active: true,
                show_cursor: false,
            }),
        );
        assert!(session.pch_active);
        assert_eq!(outcome.outbound_ch1.len(), 1);

        shm_writer.publish_pose(
            grant_gen,
            &PoseFrameData {
                sample_time: MonotonicNs::from_raw_ns(555_000),
                ..PoseFrameData::default()
            },
        );
        assert!(shm_reader.read_latest_pose().is_some());

        core.replace_connection(ConnectionSlot::Authorized {
            conn_id: conn_1,
            session,
        });
        assert!(rx.borrow_and_update().disconnect_enabled);

        // Stale ConnId EOF must NOT clear the active connection
        let stale_conn = crate::connection_slot::ConnId(999);
        assert!(!core.connection.clear_on_transport_eof(stale_conn));
        assert!(core.media_gate.is_frame_authorized(grant_gen));

        // Preempting or disconnecting drops AuthorizedSession -> zeroes MediaSessionGate & SHM session_gen
        core.replace_connection(ConnectionSlot::Disconnected);
        assert!(!core.media_gate.is_frame_authorized(grant_gen));
        assert_eq!(core.media_gate.current_authorized_gen(), 0);
        assert!(shm_reader.read_latest_pose().is_none());
    }

    #[test]
    fn authorized_to_authorized_preemption_preserves_new_session_gen_in_gate_and_shm() {
        let shm_writer = Arc::new(TrackingShmWriter::create("agent-preempt-test").unwrap());
        let ro_fd = shm_writer.export_readonly_fd().unwrap();
        let shm_reader = TrackingShmReader::from_readonly_fd(ro_fd.as_fd()).unwrap();

        let (mut core, _rx) = DaemonCore::new(Arc::clone(&shm_writer));

        // 1) First Authorized session (g1)
        let conn_1 = core.allocate_conn_id();
        let grant_1 = core.media_gate.grant();
        let g1 = grant_1.generation();
        let session_1 = AuthorizedSession::new(
            "HMD-1".to_owned(),
            "192.168.51.16".to_owned(),
            grant_1,
            Arc::clone(&shm_writer),
        );
        shm_writer.publish_pose(
            g1,
            &PoseFrameData {
                sample_time: MonotonicNs::from_raw_ns(111_000),
                ..PoseFrameData::default()
            },
        );
        core.replace_connection(ConnectionSlot::Authorized {
            conn_id: conn_1,
            session: session_1,
        });
        assert_eq!(core.media_gate.current_authorized_gen(), g1);
        assert_eq!(shm_reader.read_link_telemetry().session_gen, g1);

        // 2) Construct new Authorized session (g2) BEFORE replacing ConnectionSlot, then preempt!
        let conn_2 = core.allocate_conn_id();
        let grant_2 = core.media_gate.grant();
        let g2 = grant_2.generation();
        assert_ne!(g1, g2);
        let session_2 = AuthorizedSession::new(
            "HMD-2".to_owned(),
            "192.168.51.17".to_owned(),
            grant_2,
            Arc::clone(&shm_writer),
        );
        core.replace_connection(ConnectionSlot::Authorized {
            conn_id: conn_2,
            session: session_2,
        });

        // Old session_1::drop MUST NOT wipe g2 from either MediaSessionGate or PICOTRK2 SHM,
        // and g1's stale pose/count MUST NOT leak into g2 before g2 publishes its own pose!
        assert!(!core.media_gate.is_frame_authorized(g1));
        assert!(core.media_gate.is_frame_authorized(g2));
        assert_eq!(core.media_gate.current_authorized_gen(), g2);
        assert_eq!(shm_reader.read_link_telemetry().session_gen, g2);
        assert_eq!(shm_reader.read_link_telemetry().published_pose_count, 0);
        assert!(shm_reader.read_latest_pose().is_none());

        // Once g2 publishes a fresh pose, it becomes readable under g2 cleanly.
        shm_writer.publish_pose(
            g2,
            &PoseFrameData {
                sample_time: MonotonicNs::from_raw_ns(222_000),
                ..PoseFrameData::default()
            },
        );
        assert_eq!(shm_reader.read_link_telemetry().published_pose_count, 1);
        assert_eq!(
            shm_reader.read_latest_pose().unwrap().sample_time,
            MonotonicNs::from_raw_ns(222_000)
        );
    }

    #[test]
    fn openxr_registry_enforces_session_ownership_and_cascades_swapchain_cleanup() {
        use pico_ipc::render::{RenderRpcError, SwapchainBacking};

        use crate::daemon_core::OpenXrRegistry;

        let mut reg = OpenXrRegistry::default();
        let backing = SwapchainBacking::MetadataOnly { slot_count: 2 };

        // Creating swapchain on non-existent session must fail with InvalidSession
        assert!(matches!(
            reg.create_swapchain(999, &backing),
            Err(RenderRpcError::InvalidSession { session_id: 999 })
        ));

        let sess_a = reg.register_session([0x11; 16]);
        let sess_b = reg.register_session([0x22; 16]);
        let sc_a1 = reg.create_swapchain(sess_a, &backing).unwrap();
        let sc_a2 = reg.create_swapchain(sess_a, &backing).unwrap();
        let sc_b1 = reg.create_swapchain(sess_b, &backing).unwrap();
        assert_eq!(reg.swapchain_count(), 3);

        // Cross-session access or destruction of another session's swapchain must be rejected
        assert!(matches!(
            reg.swapchain_mut(sess_b, sc_a1),
            Err(RenderRpcError::InvalidSwapchain { swapchain_id }) if swapchain_id == sc_a1
        ));
        assert!(matches!(
            reg.destroy_swapchain(sess_b, sc_a1),
            Err(RenderRpcError::InvalidSwapchain { swapchain_id }) if swapchain_id == sc_a1
        ));
        assert!(matches!(
            reg.swapchain_mut(999, sc_a1),
            Err(RenderRpcError::InvalidSession { session_id: 999 })
        ));

        // Owner session can access and operate its own swapchain
        let tracker_a1 = reg.swapchain_mut(sess_a, sc_a1).unwrap();
        assert_eq!(tracker_a1.acquire().unwrap(), 0);
        assert_eq!(tracker_a1.wait_acquired().unwrap(), 0);
        assert_eq!(tracker_a1.release().unwrap(), 0);

        // Removing sess_a cascades cleanup of sc_a1 and sc_a2 while keeping sess_b's sc_b1 intact
        assert!(reg.remove_session(sess_a));
        assert_eq!(reg.active_session_count(), 1);
        assert_eq!(reg.swapchain_count(), 1);
        assert!(matches!(
            reg.swapchain_mut(sess_b, sc_a2),
            Err(RenderRpcError::InvalidSwapchain { swapchain_id }) if swapchain_id == sc_a2
        ));
        assert!(reg.swapchain_mut(sess_b, sc_b1).is_ok());
        reg.destroy_swapchain(sess_b, sc_b1).unwrap();
        assert_eq!(reg.swapchain_count(), 0);
    }
}
