use std::os::unix::io::OwnedFd;
use std::sync::Arc;
use std::time::Instant;

use pico_ipc::control::ActiveStreamingMode;
use pico_ipc::render::{
    AcquireSwapchainImageOk, CreateSessionOk, CreateSwapchainOk, DestroySessionOk,
    DestroySwapchainOk, ReleaseSwapchainImageOk, RenderHandshakeOk, RenderOkEnvelope,
    RenderRequestEnvelope, RenderRpcError, RenderWireResponse, SwapchainSlotTracker,
    WaitSlotStatus, WaitSwapchainImageOk,
};
use pico_ipc::version::negotiate_version;
use pico_protocol::messages::SteamVrState;

use crate::daemon_core::DaemonCore;
use crate::gpu_vulkan::VulkanGpuContext;
use crate::openxr_ipc::{
    FrameConsumeMode, SubmittedOpenXrFrame, SwapchainAllocMode, allocate_swapchain_backing,
    dup_fds_cloexec, ok_resp,
};

use super::OPENXR_SESSION_RECREATE_GRACE;

impl DaemonCore {
    pub(in crate::daemon_core) fn process_render_request(
        &mut self,
        client_id: u64,
        request: RenderRequestEnvelope,
        received_fds: Vec<OwnedFd>,
    ) -> (RenderWireResponse, Vec<OwnedFd>) {
        match request {
            RenderRequestEnvelope::Handshake(req) => {
                drop(received_fds);
                let negotiated = match negotiate_version(req.client_version) {
                    Ok(v) => v,
                    Err(err) => {
                        return (
                            Err(RenderRpcError::VersionMismatch {
                                detail: err.to_string(),
                            }),
                            Vec::new(),
                        );
                    }
                };
                let (_, client_token, is_primary) = match self
                    .openxr_registry
                    .register_or_attach_client_socket(client_id, req.attach_client_token)
                {
                    Ok(res) => res,
                    Err(err) => return (Err(err), Vec::new()),
                };
                let rec_w = self.vr_encode_config.src_eye_width;
                let rec_h = self.vr_encode_config.src_eye_height;
                if !is_primary {
                    return (
                        ok_resp(RenderOkEnvelope::Handshake(RenderHandshakeOk {
                            negotiated_version: negotiated,
                            runtime_name: "pico-rs".to_owned(),
                            client_token: Some(client_token),
                            recommended_eye_width: rec_w,
                            recommended_eye_height: rec_h,
                        })),
                        Vec::new(),
                    );
                }
                match self.shm_writer.export_readonly_fd() {
                    Ok(ro_fd) => (
                        ok_resp(RenderOkEnvelope::Handshake(RenderHandshakeOk {
                            negotiated_version: negotiated,
                            runtime_name: "pico-rs".to_owned(),
                            client_token: Some(client_token),
                            recommended_eye_width: rec_w,
                            recommended_eye_height: rec_h,
                        })),
                        vec![ro_fd],
                    ),
                    Err(err) => {
                        let _ = self
                            .openxr_registry
                            .on_client_socket_disconnected(client_id);
                        (
                            Err(RenderRpcError::Internal {
                                detail: format!(
                                    "failed to export read-only PICOTRK2 SHM FD: {err}"
                                ),
                            }),
                            Vec::new(),
                        )
                    }
                }
            }
            RenderRequestEnvelope::CreateSession(req) => {
                drop(received_fds);
                let had_pending_grace = self.pending_openxr_session_exit_deadline.take().is_some();
                if let Some(session) = self.authorized_session_mut() {
                    session.wireless.hmd_launched_vr = false;
                }
                let prev_count = self.openxr_registry.active_session_count();
                let logical_cid = self.openxr_registry.resolve_logical_client_id(client_id);
                let session_id = self
                    .openxr_registry
                    .register_client_session(Some(logical_cid), req.vulkan_device_uuid);
                if had_pending_grace {
                    tracing::info!(
                        target: super::LOG_TARGET,
                        session_id,
                        client_id = logical_cid,
                        "OpenXR session recreated within grace period; seamlessly continuing active VR stream"
                    );
                }
                if prev_count == 0 && self.openxr_registry.active_session_count() == 1 {
                    self.on_first_openxr_session_created();
                }
                self.publish_state_snapshot();
                (
                    ok_resp(RenderOkEnvelope::CreateSession(CreateSessionOk {
                        session_id,
                    })),
                    Vec::new(),
                )
            }
            RenderRequestEnvelope::EndSession(req) => {
                drop(received_fds);
                if let Err(err) = self
                    .openxr_registry
                    .verify_session_owner(Some(client_id), req.session_id)
                {
                    return (Err(err), Vec::new());
                }
                match self.openxr_registry.end_session(req.session_id) {
                    Ok(ok) => (ok_resp(RenderOkEnvelope::EndSession(ok)), Vec::new()),
                    Err(err) => (Err(err), Vec::new()),
                }
            }
            RenderRequestEnvelope::DestroySession(req) => {
                drop(received_fds);
                if let Err(err) = self
                    .openxr_registry
                    .verify_session_owner(Some(client_id), req.session_id)
                {
                    return (Err(err), Vec::new());
                }
                let prev_count = self.openxr_registry.active_session_count();
                self.openxr_registry.remove_session(req.session_id);
                if prev_count > 0 && self.openxr_registry.active_session_count() == 0 {
                    let hold_for_vr_recreate = self.authorized_session().is_some_and(|s| {
                        s.wireless.active_mode == ActiveStreamingMode::VrStereo
                            || matches!(
                                s.wireless.steamvr_state,
                                SteamVrState::Ready | SteamVrState::Streaming
                            )
                    });
                    if hold_for_vr_recreate && self.openxr_registry.has_connected_clients() {
                        tracing::info!(
                            target: super::LOG_TARGET,
                            destroyed_session_id = req.session_id,
                            grace_ms = OPENXR_SESSION_RECREATE_GRACE.as_millis() as u64,
                            "last OpenXR session destroyed while client socket remains connected; holding VR ready/streaming state for fast recreate"
                        );
                        self.pending_openxr_session_exit_deadline =
                            Some(Instant::now() + OPENXR_SESSION_RECREATE_GRACE);
                    } else {
                        self.pending_openxr_session_exit_deadline = None;
                        self.on_last_openxr_session_exited();
                    }
                }
                self.publish_state_snapshot();
                (
                    ok_resp(RenderOkEnvelope::DestroySession(DestroySessionOk)),
                    Vec::new(),
                )
            }
            RenderRequestEnvelope::CreateSwapchain(req) => {
                drop(received_fds);
                if let Err(err) = self
                    .openxr_registry
                    .verify_session_owner(Some(client_id), req.session_id)
                {
                    return (Err(err), Vec::new());
                }
                if req.sample_count == 0 {
                    return (
                        Err(RenderRpcError::ProtocolViolation {
                            detail: "Swapchain sample_count cannot be 0".to_owned(),
                        }),
                        Vec::new(),
                    );
                }
                let session_uuid = self
                    .openxr_registry
                    .session_device_uuid(req.session_id)
                    .unwrap_or([0u8; 16]);
                if let SwapchainAllocMode::VulkanOrHeadless { slot_count } =
                    self.swapchain_alloc_mode
                    && session_uuid != [0u8; 16]
                {
                    let ctx = match self.vulkan_contexts.get(&session_uuid) {
                        Some(existing) => Arc::clone(existing),
                        None => match VulkanGpuContext::for_device_uuid(session_uuid) {
                            Ok(created) => {
                                self.vulkan_contexts
                                    .insert(session_uuid, Arc::clone(&created));
                                created
                            }
                            Err(err) => return (Err(err.into()), Vec::new()),
                        },
                    };
                    let vk_sc = match ctx.allocate_swapchain(
                        req.width,
                        req.height,
                        req.format,
                        req.array_size,
                        req.sample_count,
                        req.usage_flags,
                        slot_count,
                    ) {
                        Ok(sc) => Arc::new(sc),
                        Err(err) => return (Err(err.into()), Vec::new()),
                    };
                    let client_fds = match vk_sc.dup_client_fds() {
                        Ok(fds) => fds,
                        Err(err) => {
                            return (
                                Err(RenderRpcError::Internal {
                                    detail: format!(
                                        "failed to duplicate Vulkan swapchain FD: {err}"
                                    ),
                                }),
                                Vec::new(),
                            );
                        }
                    };
                    let backing = vk_sc.to_wire_backing();
                    return match self.openxr_registry.create_swapchain_with_vulkan(
                        req.session_id,
                        &backing,
                        vk_sc,
                    ) {
                        Ok(swapchain_id) => (
                            ok_resp(RenderOkEnvelope::CreateSwapchain(CreateSwapchainOk {
                                swapchain_id,
                                backing,
                            })),
                            client_fds,
                        ),
                        Err(err) => (Err(err), Vec::new()),
                    };
                }

                let allocated = match allocate_swapchain_backing(
                    self.swapchain_alloc_mode,
                    req.width,
                    req.height,
                    req.format,
                    req.array_size,
                ) {
                    Ok(a) => a,
                    Err(err) => return (Err(err), Vec::new()),
                };
                let client_fds = match dup_fds_cloexec(&allocated.server_fds) {
                    Ok(fds) => fds,
                    Err(err) => {
                        return (
                            Err(RenderRpcError::Internal {
                                detail: format!("failed to duplicate swapchain FD: {err}"),
                            }),
                            Vec::new(),
                        );
                    }
                };
                match self.openxr_registry.create_swapchain_with_fds(
                    req.session_id,
                    &allocated.backing,
                    allocated.server_fds,
                ) {
                    Ok(swapchain_id) => (
                        ok_resp(RenderOkEnvelope::CreateSwapchain(CreateSwapchainOk {
                            swapchain_id,
                            backing: allocated.backing,
                        })),
                        client_fds,
                    ),
                    Err(err) => (Err(err), Vec::new()),
                }
            }
            RenderRequestEnvelope::DestroySwapchain(req) => {
                drop(received_fds);
                if let Err(err) = self
                    .openxr_registry
                    .verify_session_owner(Some(client_id), req.session_id)
                {
                    return (Err(err), Vec::new());
                }
                match self
                    .openxr_registry
                    .destroy_swapchain(req.session_id, req.swapchain_id)
                {
                    Ok(()) => (
                        ok_resp(RenderOkEnvelope::DestroySwapchain(DestroySwapchainOk)),
                        Vec::new(),
                    ),
                    Err(err) => (Err(err), Vec::new()),
                }
            }
            RenderRequestEnvelope::AcquireSwapchainImage(req) => {
                drop(received_fds);
                if let Err(err) = self
                    .openxr_registry
                    .verify_session_owner(Some(client_id), req.session_id)
                {
                    return (Err(err), Vec::new());
                }
                match self
                    .openxr_registry
                    .swapchain_mut(req.session_id, req.swapchain_id)
                    .and_then(SwapchainSlotTracker::acquire)
                {
                    Ok(slot_index) => (
                        ok_resp(RenderOkEnvelope::AcquireSwapchainImage(
                            AcquireSwapchainImageOk { slot_index },
                        )),
                        Vec::new(),
                    ),
                    Err(err) => (Err(err), Vec::new()),
                }
            }
            RenderRequestEnvelope::WaitSwapchainImage(req) => {
                drop(received_fds);
                if let Err(err) = self
                    .openxr_registry
                    .verify_session_owner(Some(client_id), req.session_id)
                {
                    return (Err(err), Vec::new());
                }
                match self
                    .openxr_registry
                    .swapchain_mut(req.session_id, req.swapchain_id)
                    .and_then(SwapchainSlotTracker::try_wait_acquired)
                {
                    Ok(WaitSlotStatus::Ready(slot_index)) => (
                        ok_resp(RenderOkEnvelope::WaitSwapchainImage(WaitSwapchainImageOk {
                            slot_index,
                            timed_out: false,
                        })),
                        Vec::new(),
                    ),
                    Ok(WaitSlotStatus::PendingConsumer(slot_index)) => (
                        ok_resp(RenderOkEnvelope::WaitSwapchainImage(WaitSwapchainImageOk {
                            slot_index,
                            timed_out: true,
                        })),
                        Vec::new(),
                    ),
                    Err(err) => (Err(err), Vec::new()),
                }
            }
            RenderRequestEnvelope::ReleaseSwapchainImage(req) => {
                drop(received_fds);
                if let Err(err) = self
                    .openxr_registry
                    .verify_session_owner(Some(client_id), req.session_id)
                {
                    return (Err(err), Vec::new());
                }
                match self
                    .openxr_registry
                    .swapchain_mut(req.session_id, req.swapchain_id)
                    .and_then(SwapchainSlotTracker::release)
                {
                    Ok(released_slot_index) => (
                        ok_resp(RenderOkEnvelope::ReleaseSwapchainImage(
                            ReleaseSwapchainImageOk {
                                released_slot_index,
                            },
                        )),
                        Vec::new(),
                    ),
                    Err(err) => (Err(err), Vec::new()),
                }
            }
            RenderRequestEnvelope::WaitFrame(req) => {
                drop(received_fds);
                if let Err(err) = self
                    .openxr_registry
                    .verify_session_owner(Some(client_id), req.session_id)
                {
                    return (Err(err), Vec::new());
                }
                match self
                    .openxr_registry
                    .wait_frame(req.session_id, self.display_period_ns)
                {
                    Ok(ok) => (ok_resp(RenderOkEnvelope::WaitFrame(ok)), Vec::new()),
                    Err(err) => (Err(err), Vec::new()),
                }
            }
            RenderRequestEnvelope::BeginFrame(req) => {
                drop(received_fds);
                if let Err(err) = self
                    .openxr_registry
                    .verify_session_owner(Some(client_id), req.session_id)
                {
                    return (Err(err), Vec::new());
                }
                match self.openxr_registry.begin_frame(req.session_id) {
                    Ok(ok) => (ok_resp(RenderOkEnvelope::BeginFrame(ok)), Vec::new()),
                    Err(err) => (Err(err), Vec::new()),
                }
            }
            RenderRequestEnvelope::EndFrame(req) => {
                if let Err(err) = self
                    .openxr_registry
                    .verify_session_owner(Some(client_id), req.session_id)
                {
                    drop(received_fds);
                    return (Err(err), Vec::new());
                }
                if req.sync.has_acquire_fence_fd && received_fds.is_empty() {
                    return (
                        Err(RenderRpcError::ProtocolViolation {
                            detail: "EndFrame declared an acquire fence FD, but no SCM_RIGHTS FD was received"
                                .to_owned(),
                        }),
                        Vec::new(),
                    );
                }
                let sync_fd = if req.sync.has_acquire_fence_fd {
                    received_fds.into_iter().next()
                } else {
                    drop(received_fds);
                    None
                };

                let swapchain_ids: Vec<u64> = req
                    .layers
                    .iter()
                    .flat_map(|layer| layer.views.iter().map(|v| v.sub_image.swapchain_id))
                    .collect();
                match self.openxr_registry.end_frame(
                    req.session_id,
                    &swapchain_ids,
                    self.frame_consume_mode,
                ) {
                    Ok(ok) => {
                        let has_vr_worker = self
                            .authorized_session()
                            .is_some_and(|s| s.wireless.vr_worker.is_some());
                        if self.frame_consume_mode != FrameConsumeMode::Immediate
                            && (has_vr_worker || self.openxr_frame_tx.is_some())
                        {
                            let mut vulkan_slots = Vec::with_capacity(ok.in_flight_slots.len());
                            for &(sc_id, slot_idx) in &ok.in_flight_slots {
                                if let Some(vk_imgs) = self
                                    .openxr_registry
                                    .swapchain_vulkan_images(req.session_id, sc_id)
                                {
                                    vulkan_slots.push((sc_id, slot_idx, vk_imgs));
                                }
                            }
                            let mut layers = req.layers;
                            if let Some(snap) = self
                                .authorized_session()
                                .map(|s| s.tracking_ingestor.latest_vr_pose_snapshot())
                                && snap.valid
                            {
                                for layer in &mut layers {
                                    if layer.render_head_pose.is_none() && layer.views.len() >= 2 {
                                        let (quat, pos) =
                                            crate::wireless_stream::extract_vr_render_pose(
                                                &layer.views[0],
                                                &layer.views[1],
                                                &snap,
                                            );
                                        layer.render_head_pose =
                                            Some(pico_ipc::render::RenderHeadPoseDesc {
                                                orientation_xyzw: quat,
                                                position_xyz: pos,
                                                hmd_timestamp_ns: snap.hmd_timestamp_ns,
                                                host_sample_time_ns: snap.host_received_at_ns,
                                            });
                                    } else if let Some(hp) = layer.render_head_pose.as_mut() {
                                        if hp.hmd_timestamp_ns == 0 {
                                            hp.hmd_timestamp_ns = snap.hmd_timestamp_ns;
                                        }
                                        if hp.host_sample_time_ns == 0 {
                                            hp.host_sample_time_ns = snap.host_received_at_ns;
                                        }
                                    }
                                }
                            }
                            let submitted = SubmittedOpenXrFrame {
                                session_id: req.session_id,
                                display_time: req.display_time,
                                layers,
                                in_flight_slots: ok.in_flight_slots.clone(),
                                vulkan_slots,
                                sync_fd,
                            };

                            // 当 `vr_worker` 活跃且存在在途 Swapchain 槽位时，独占移交 `vr_worker`，
                            // 绝不在 `vr_worker` 满队列时静默退回默认排空器 `openxr_frame_tx`。
                            enum EndFrameRoute {
                                HandledByVr(Result<(), SubmittedOpenXrFrame>),
                                DefaultConsumer(SubmittedOpenXrFrame),
                            }
                            let route = if !submitted.in_flight_slots.is_empty()
                                && let Some(vr_worker) = self
                                    .authorized_session()
                                    .and_then(|s| s.wireless.vr_worker.as_ref())
                            {
                                EndFrameRoute::HandledByVr(vr_worker.try_submit_frame(submitted))
                            } else {
                                EndFrameRoute::DefaultConsumer(submitted)
                            };

                            match route {
                                EndFrameRoute::HandledByVr(Ok(())) => {}
                                EndFrameRoute::HandledByVr(Err(rejected)) => {
                                    self.reclaim_rejected_vr_frame(rejected);
                                }
                                EndFrameRoute::DefaultConsumer(frame) => {
                                    if let Some(frame_tx) = &self.openxr_frame_tx {
                                        if let Err(err) = frame_tx.try_send(frame) {
                                            tracing::warn!(
                                                target: super::LOG_TARGET,
                                                ?err,
                                                "OpenXR frame consumer queue full or closed; releasing in-flight slot"
                                            );
                                            for &(sc_id, slot_idx) in &ok.in_flight_slots {
                                                let _ = self.openxr_registry.complete_consume(
                                                    req.session_id,
                                                    sc_id,
                                                    slot_idx,
                                                );
                                            }
                                        }
                                    } else {
                                        for &(sc_id, slot_idx) in &ok.in_flight_slots {
                                            let _ = self.openxr_registry.complete_consume(
                                                req.session_id,
                                                sc_id,
                                                slot_idx,
                                            );
                                        }
                                    }
                                }
                            }
                        } else if self.frame_consume_mode == FrameConsumeMode::DeferredAutoDrain {
                            for &(sc_id, slot_idx) in &ok.in_flight_slots {
                                let _ = self.openxr_registry.complete_consume(
                                    req.session_id,
                                    sc_id,
                                    slot_idx,
                                );
                            }
                        }
                        (ok_resp(RenderOkEnvelope::EndFrame(ok)), Vec::new())
                    }
                    Err(err) => (Err(err), Vec::new()),
                }
            }
        }
    }
}
