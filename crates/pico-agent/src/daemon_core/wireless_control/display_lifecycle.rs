use std::sync::Arc;

use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope};
use pico_protocol::messages::{
    AddVirtualDisplayRequest, CloseDisplayRequest, DisplayResolution, RpcResult,
    SetDisplayResolutionRequest, SetDisplayResolutionResponse,
};

use crate::connection_slot::MAX_VIRTUAL_DISPLAYS;
use crate::daemon_core::{DaemonCore, VirtualDisplayAsyncCompleted};
use crate::virtual_display::{
    DEFAULT_VIRTUAL_DISPLAY_HEIGHT, DEFAULT_VIRTUAL_DISPLAY_WIDTH, ManagedVirtualDisplay,
    VirtualDisplayError, VirtualOutputCreateRequest,
};

impl DaemonCore {
    pub(in crate::daemon_core) fn handle_add_virtual_display_request(
        &mut self,
        req: AddVirtualDisplayRequest,
    ) {
        let manager_available = self.virtual_display_manager.is_available();
        let has_async_vdisp_tx = self.vdisp_op_tx.is_some();
        let allocated = {
            let Some(session) = self.authorized_session_mut() else {
                return;
            };
            if session.virtual_displays.len() + session.in_flight_vdisp_creates.len()
                >= MAX_VIRTUAL_DISPLAYS
            {
                Err(session.reject_add_virtual_display_envelopes(
                    &req.request_id,
                    "Virtual display limit reached",
                ))
            } else if !manager_available {
                tracing::warn!(
                    target: super::LOG_TARGET,
                    request_id = %req.request_id,
                    "rejected AddVirtualDisplayRequest: no standard virtual display backend is available in current desktop session"
                );
                Err(session.reject_add_virtual_display_envelopes(
                    &req.request_id,
                    "Virtual display creation is not supported in the current desktop environment",
                ))
            } else {
                let session_gen = session.media_generation();
                let (slot_id, name, origin_x, fps) =
                    session.allocate_virtual_display_slot(req.frame_rate);
                if has_async_vdisp_tx {
                    session.in_flight_vdisp_creates.insert(slot_id.clone());
                }
                Ok((session_gen, slot_id, name, origin_x, fps))
            }
        };

        let (session_gen, slot_display_id, requested_name, suggested_origin_x, frame_rate) =
            match allocated {
                Ok(tuple) => tuple,
                Err(reject_envelopes) => {
                    for env in reject_envelopes {
                        self.send_ch1_envelope(&env);
                    }
                    return;
                }
            };

        let create_req = VirtualOutputCreateRequest {
            requested_name,
            width: DEFAULT_VIRTUAL_DISPLAY_WIDTH,
            height: DEFAULT_VIRTUAL_DISPLAY_HEIGHT,
            refresh_hz: frame_rate,
            origin_x: suggested_origin_x,
            origin_y: 0,
        };

        if let Some(tx) = self.vdisp_op_tx.clone() {
            let manager = Arc::clone(&self.virtual_display_manager);
            let request_id = req.request_id;
            tokio::task::spawn_blocking(move || {
                let result = manager.create_display(&slot_display_id, &create_req);
                let created_ok = result.is_ok();
                if tx
                    .blocking_send(VirtualDisplayAsyncCompleted::Created {
                        session_gen,
                        request_id,
                        slot_display_id: slot_display_id.clone(),
                        result,
                    })
                    .is_err()
                    && created_ok
                {
                    tracing::warn!(
                        target: super::LOG_TARGET,
                        display_id = %slot_display_id,
                        "daemon event loop exited before receiving created virtual display; closing orphaned output"
                    );
                    let _ = manager.close_display(&slot_display_id);
                }
            });
            return;
        }

        let result = self
            .virtual_display_manager
            .create_display(&slot_display_id, &create_req);
        self.complete_virtual_display_create(session_gen, req.request_id, slot_display_id, result);
    }

    fn complete_virtual_display_create(
        &mut self,
        session_gen: u64,
        request_id: String,
        slot_display_id: String,
        result: Result<ManagedVirtualDisplay, VirtualDisplayError>,
    ) {
        if let Some(session) = self.authorized_session_mut()
            && session.media_generation() == session_gen
        {
            session.in_flight_vdisp_creates.remove(&slot_display_id);
        }
        if self.active_authorized_session_gen() != Some(session_gen) {
            if result.is_ok() {
                tracing::info!(
                    target: super::LOG_TARGET,
                    display_id = %slot_display_id,
                    session_gen,
                    "session changed or disconnected during async virtual display creation; rolling back output"
                );
                let manager = Arc::clone(&self.virtual_display_manager);
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn_blocking(move || {
                        let _ = manager.close_display(&slot_display_id);
                    });
                } else {
                    let _ = manager.close_display(&slot_display_id);
                }
            }
            return;
        }

        let managed = match result {
            Ok(managed) => managed,
            Err(err) => {
                tracing::warn!(
                    target: super::LOG_TARGET,
                    request_id = %request_id,
                    %err,
                    "failed to create standard dynamic virtual display"
                );
                let reject_envelopes = self
                    .authorized_session()
                    .map(|session| {
                        session.reject_add_virtual_display_envelopes(
                            &request_id,
                            format!("Virtual display creation failed: {err}"),
                        )
                    })
                    .unwrap_or_default();
                for env in reject_envelopes {
                    self.send_ch1_envelope(&env);
                }
                return;
            }
        };

        let envelopes = {
            let Some(session) = self.authorized_session_mut() else {
                let _ = self.virtual_display_manager.close_display(&slot_display_id);
                return;
            };
            session.register_virtual_display(
                &request_id,
                managed.desc,
                managed.display_name,
                managed.output_name,
            )
        };
        self.sync_desktop_input_displays();
        self.publish_state_snapshot();
        for env in envelopes {
            self.send_ch1_envelope(&env);
        }
    }

    pub(in crate::daemon_core) fn handle_set_display_resolution_request(
        &mut self,
        req: SetDisplayResolutionRequest,
    ) {
        let virtual_target: Option<(u64, u32, u32, u32, bool)> = match self.authorized_session() {
            Some(session) => {
                let sgen = session.media_generation();
                let in_flight = session.in_flight_vdisp_resizes.contains(&req.display_id);
                session
                    .virtual_displays
                    .iter()
                    .find(|d| d.display_id == req.display_id)
                    .map(|d| (sgen, d.frame_rate, d.width, d.height, in_flight))
            }
            None => return,
        };

        if let Some((session_gen, frame_rate, cur_w, cur_h, already_in_flight)) = virtual_target {
            let Some(res) = &req.resolution else {
                let fail = Ch1EventEnvelope::Auth(AuthCh1Event::SetDisplayResolutionResponse(
                    SetDisplayResolutionResponse {
                        request_id: req.request_id,
                        result: Some(RpcResult::failed()),
                        display_id: req.display_id,
                        resolution: None,
                    },
                ));
                self.send_ch1_envelope(&fail);
                return;
            };
            if already_in_flight {
                let fail = Ch1EventEnvelope::Auth(AuthCh1Event::SetDisplayResolutionResponse(
                    SetDisplayResolutionResponse {
                        request_id: req.request_id,
                        result: Some(RpcResult::new(
                            -1,
                            "Virtual display resize already in progress",
                        )),
                        display_id: req.display_id,
                        resolution: Some(DisplayResolution {
                            width: cur_w as f32,
                            height: cur_h as f32,
                            scale: 1.0,
                        }),
                    },
                ));
                self.send_ch1_envelope(&fail);
                return;
            }
            let req_w = res.width.round().max(1.0) as u32;
            let req_h = res.height.round().max(1.0) as u32;

            if let Some(tx) = self.vdisp_op_tx.clone() {
                if let Some(session) = self.authorized_session_mut() {
                    session
                        .in_flight_vdisp_resizes
                        .insert(req.display_id.clone());
                }
                let manager = Arc::clone(&self.virtual_display_manager);
                let request_id = req.request_id;
                let display_id = req.display_id;
                tokio::task::spawn_blocking(move || {
                    let result = manager.resize_display(&display_id, req_w, req_h, frame_rate);
                    let _ = tx.blocking_send(VirtualDisplayAsyncCompleted::Resized {
                        session_gen,
                        request_id,
                        display_id,
                        prev_width: cur_w,
                        prev_height: cur_h,
                        result,
                    });
                });
                return;
            }

            let result = self.virtual_display_manager.resize_display(
                &req.display_id,
                req_w,
                req_h,
                frame_rate,
            );
            self.complete_virtual_display_resize(
                session_gen,
                req.request_id,
                req.display_id,
                cur_w,
                cur_h,
                result,
            );
            return;
        }

        let (frames, phys_resize) = {
            let Some(session) = self.authorized_session_mut() else {
                return;
            };
            session.handle_set_display_resolution(&req)
        };
        for env in frames {
            self.send_ch1_envelope(&env);
        }
        if let Some(resize) = phys_resize {
            self.apply_live_desktop_resolution_resize(
                &resize.display_id,
                resize.width,
                resize.height,
            );
            if let Some(tx) = &self.physical_stream_resize_tx {
                let _ = tx.try_send(resize);
            }
        }
        self.publish_state_snapshot();
    }

    fn complete_virtual_display_resize(
        &mut self,
        session_gen: u64,
        request_id: String,
        display_id: String,
        prev_width: u32,
        prev_height: u32,
        result: Result<ManagedVirtualDisplay, VirtualDisplayError>,
    ) {
        if let Some(session) = self.authorized_session_mut()
            && session.media_generation() == session_gen
        {
            session.in_flight_vdisp_resizes.remove(&display_id);
        }
        if self.active_authorized_session_gen() != Some(session_gen) {
            return;
        }

        match result {
            Ok(managed) => {
                let applied_w = managed.desc.width;
                let applied_h = managed.desc.height;
                let envelopes = self.authorized_session_mut().and_then(|session| {
                    session.apply_virtual_display_resolution(
                        &request_id,
                        &display_id,
                        applied_w,
                        applied_h,
                        managed.desc.position_x,
                        managed.desc.position_y,
                    )
                });
                if let Some(envelopes) = envelopes {
                    self.sync_desktop_input_displays();
                    self.apply_live_desktop_resolution_resize(&display_id, applied_w, applied_h);
                    self.publish_state_snapshot();
                    for env in envelopes {
                        self.send_ch1_envelope(&env);
                    }
                }
            }
            Err(err) => {
                tracing::warn!(
                    target: super::LOG_TARGET,
                    display_id = %display_id,
                    %err,
                    "failed to resize standard virtual display"
                );
                let fail = Ch1EventEnvelope::Auth(AuthCh1Event::SetDisplayResolutionResponse(
                    SetDisplayResolutionResponse {
                        request_id,
                        result: Some(RpcResult::new(
                            -1,
                            format!("Virtual display resize failed: {err}"),
                        )),
                        display_id,
                        resolution: Some(DisplayResolution {
                            width: prev_width as f32,
                            height: prev_height as f32,
                            scale: 1.0,
                        }),
                    },
                ));
                self.send_ch1_envelope(&fail);
            }
        }
    }

    pub fn handle_virtual_display_async_completed(&mut self, done: VirtualDisplayAsyncCompleted) {
        match done {
            VirtualDisplayAsyncCompleted::Created {
                session_gen,
                request_id,
                slot_display_id,
                result,
            } => {
                self.complete_virtual_display_create(
                    session_gen,
                    request_id,
                    slot_display_id,
                    result,
                );
            }
            VirtualDisplayAsyncCompleted::Resized {
                session_gen,
                request_id,
                display_id,
                prev_width,
                prev_height,
                result,
            } => {
                self.complete_virtual_display_resize(
                    session_gen,
                    request_id,
                    display_id,
                    prev_width,
                    prev_height,
                    result,
                );
            }
        }
    }

    pub(in crate::daemon_core) fn handle_close_display_request(
        &mut self,
        req: CloseDisplayRequest,
    ) {
        if let Some(session) = self.authorized_session_mut() {
            for target_id in &req.display_id {
                if let Some(worker) = session.wireless.desktop_workers.remove(target_id) {
                    session.wireless.retire_desktop_worker(worker);
                }
            }
        }
        self.collect_retiring_workers();
        for target_id in &req.display_id {
            if let Err(err) = self.virtual_display_manager.close_display(target_id) {
                tracing::warn!(
                    target: super::LOG_TARGET,
                    display_id = %target_id,
                    %err,
                    "failed to destroy virtual display output during CloseDisplayRequest"
                );
            }
        }

        let (frames, stopped_streaming) = {
            let Some(session) = self.authorized_session_mut() else {
                return;
            };
            session.handle_close_display(&req)
        };
        self.sync_desktop_input_displays();
        if stopped_streaming {
            self.stop_all_wireless_streaming();
            if let Err(err) = self.rebind_stage2_inbound_channels(0) {
                tracing::warn!(
                    target: super::LOG_TARGET,
                    ?err,
                    "failed to rebind Stage 2 base inbound channels after closing last active display"
                );
            }
            let rtt = self.clock_sync.last_measurement().map_or(0, |m| m.rtt_us);
            self.push_link_telemetry(rtt, 0);
        } else if !req.display_id.is_empty() {
            self.handle_closed_displays_stream_cleanup(&req.display_id);
        }
        self.publish_state_snapshot();
        for env in frames {
            self.send_ch1_envelope(&env);
        }
    }
}
