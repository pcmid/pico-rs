use std::collections::BTreeSet;
use std::fmt;

use pico_ipc::control::VirtualDisplayDesc;
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope};
use pico_protocol::messages::{
    AddVirtualDisplayRequest, AddVirtualDisplayResponse, CloseDisplayRequest, CloseDisplayResponse,
    DisplayInfo, DisplayResolution, DisplayType, RpcResult, SetDisplayResolutionRequest,
    SetDisplayResolutionResponse, UpdateDisplayEvent, UpdateDisplayLayoutEvent,
};

use super::authorized_session::AuthorizedSession;
use crate::capabilities::{
    PhysicalDisplayInfo, VIRTUAL_DESKTOP_MAX_STREAM_FPS, stable_virtual_display_id,
};

pub const MAX_VIRTUAL_DISPLAYS: usize = 3;

/// 虚拟屏生命周期清理钩子：在 `AuthorizedSession::drop` 或会话被新连接抢占时自动回收虚拟屏。
pub trait VirtualDisplayCleanup: Send + Sync + fmt::Debug {
    fn on_virtual_display_created(&self, desc: &VirtualDisplayDesc);
    fn on_virtual_display_closed(&self, display_id: &str);
    fn on_session_teardown(&self, display_ids: &[String]);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VirtualDisplayMeta {
    pub display_name: String,
    pub output_name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VirtualDisplayRecord {
    pub desc: VirtualDisplayDesc,
    pub display_name: String,
}

impl VirtualDisplayRecord {
    pub fn to_wire_display_info(&self) -> DisplayInfo {
        let current = DisplayResolution {
            width: self.desc.width as f32,
            height: self.desc.height as f32,
            scale: 1.0,
        };
        let resolution_list = vec![
            DisplayResolution {
                width: 3840.0,
                height: 2160.0,
                scale: 1.0,
            },
            DisplayResolution {
                width: 3200.0,
                height: 1800.0,
                scale: 1.0,
            },
            DisplayResolution {
                width: 2880.0,
                height: 1620.0,
                scale: 1.0,
            },
            DisplayResolution {
                width: 2560.0,
                height: 1440.0,
                scale: 1.0,
            },
        ];
        DisplayInfo {
            display_id: self.desc.display_id.clone(),
            display_type: DisplayType::PicoVirtual.as_i32(),
            display_name: self.display_name.clone(),
            refresh_rate_khz: self.desc.frame_rate,
            main_display: false,
            connected: true,
            capturable: true,
            origin_x: self.desc.position_x as f32,
            origin_y: self.desc.position_y as f32,
            current_resolution: Some(current),
            resolution_list,
            rotation_clockwise_degree: self.desc.rotation as i32,
        }
    }
}

/// 物理屏无损串流分辨率切换事件（绝不改动宿主合成器物理输出模式，仅热更新预处理与硬件编码器目标尺寸）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhysicalStreamResize {
    pub display_id: String,
    pub width: u32,
    pub height: u32,
}

impl AuthorizedSession {
    /// Allocate the next monotonic `(display_id, requested_name, suggested_origin_x, frame_rate)`
    /// tuple for a standard virtual display creation request.
    pub fn allocate_virtual_display_slot(
        &mut self,
        requested_fps: u32,
    ) -> (String, String, i32, u32) {
        let seq = self.next_virtual_display_seq;
        self.next_virtual_display_seq = self.next_virtual_display_seq.saturating_add(1);
        let frame_rate = if requested_fps == 0 {
            VIRTUAL_DESKTOP_MAX_STREAM_FPS
        } else {
            requested_fps.clamp(30, VIRTUAL_DESKTOP_MAX_STREAM_FPS)
        };
        let mut used_ids: BTreeSet<String> = self
            .physical_displays
            .iter()
            .map(|d| d.display_id.clone())
            .chain(self.virtual_displays.iter().map(|d| d.display_id.clone()))
            .collect();
        for existing in self.virtual_display_meta.keys() {
            used_ids.insert(existing.clone());
        }
        let display_id = stable_virtual_display_id(self.media_grant.generation(), seq, &used_ids);
        let requested_name = format!("PICODisplay{seq}");
        let mut right_edge = 0i32;
        for phys in &self.physical_displays {
            let edge = phys
                .origin_x
                .saturating_add(phys.effective_logical_width() as i32);
            if edge > right_edge {
                right_edge = edge;
            }
        }
        for vdisp in &self.virtual_displays {
            let edge = vdisp.position_x.saturating_add(vdisp.width as i32);
            if edge > right_edge {
                right_edge = edge;
            }
        }
        let origin_x = if right_edge > 0 {
            right_edge
        } else {
            1280 + (seq as i32) * 2560
        };
        (display_id, requested_name, origin_x, frame_rate)
    }

    pub fn virtual_display_name_for(&self, display_id: &str, fallback_idx: usize) -> String {
        if let Some(meta) = self.virtual_display_meta.get(display_id) {
            return meta.display_name.clone();
        }
        if display_id.starts_with("pico_vdisp_")
            && let Some(seq_str) = display_id.rsplit('_').next()
            && seq_str.parse::<u32>().is_ok()
        {
            return format!("PICODisplay{seq_str}");
        }
        format!("PICODisplay{fallback_idx}")
    }

    pub fn virtual_display_output_name_for(&self, display_id: &str) -> Option<&str> {
        self.virtual_display_meta
            .get(display_id)
            .map(|m| m.output_name.as_str())
    }

    /// Build an explicit Stage 1/2 failure `AddVirtualDisplayResponse` without creating any fake display.
    pub fn reject_add_virtual_display(
        request_id: &str,
        reason: impl Into<String>,
    ) -> Ch1EventEnvelope {
        Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayResponse(
            AddVirtualDisplayResponse {
                request_id: request_id.to_owned(),
                result: Some(RpcResult::new(-1, reason)),
                display_info: None,
            },
        ))
    }

    /// Build the ordered envelopes emitted when rejecting `AddVirtualDisplayRequest`:
    /// 1. Failed `AddVirtualDisplayResponse` (`result_code = -1`, `display_info = None`);
    /// 2. If this session currently has active displays, an unchanged `UpdateDisplayLayoutEvent`
    ///    carrying those displays so the official headset UI refreshes its display state and clears
    ///    the `CREATING` spinner without disrupting existing streams.
    pub fn reject_add_virtual_display_envelopes(
        &self,
        request_id: &str,
        reason: impl Into<String>,
    ) -> Vec<Ch1EventEnvelope> {
        let mut envelopes = vec![Self::reject_add_virtual_display(request_id, reason)];
        if !self.physical_displays.is_empty() || !self.virtual_displays.is_empty() {
            let mut display_info: Vec<DisplayInfo> = self
                .physical_displays
                .iter()
                .map(PhysicalDisplayInfo::to_wire_display_info)
                .collect();
            for (idx, desc) in self.virtual_displays.iter().enumerate() {
                display_info.push(
                    VirtualDisplayRecord {
                        desc: desc.clone(),
                        display_name: self.virtual_display_name_for(&desc.display_id, idx),
                    }
                    .to_wire_display_info(),
                );
            }
            envelopes.push(Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDisplayLayout(
                UpdateDisplayLayoutEvent { display_info },
            )));
        }
        envelopes
    }

    /// Register a real compositor-backed virtual display and emit the Stage 1/2 wire pair:
    /// ① `AddVirtualDisplayResponse(Success)` -> ② `UpdateDisplayEvent(add_flag=true)`.
    pub fn register_virtual_display(
        &mut self,
        request_id: &str,
        desc: VirtualDisplayDesc,
        display_name: String,
        output_name: String,
    ) -> Vec<Ch1EventEnvelope> {
        let record = VirtualDisplayRecord {
            desc: desc.clone(),
            display_name: display_name.clone(),
        };
        let wire_info = record.to_wire_display_info();
        if let Some(cleanup) = &self.vdisp_cleanup {
            cleanup.on_virtual_display_created(&desc);
        }
        self.virtual_display_meta.insert(
            desc.display_id.clone(),
            VirtualDisplayMeta {
                display_name,
                output_name,
            },
        );
        self.virtual_displays.push(desc);

        // 严格按阶段 1/2 实证顺序：① AddVirtualDisplayResponse -> ② UpdateDisplayEvent(add_flag=true)
        vec![
            Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayResponse(
                AddVirtualDisplayResponse {
                    request_id: request_id.to_owned(),
                    result: Some(RpcResult::success()),
                    display_info: Some(wire_info.clone()),
                },
            )),
            Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDisplay(UpdateDisplayEvent {
                add_flag: true,
                display_info: Some(wire_info),
            })),
        ]
    }

    /// Apply real applied virtual display geometry returned by `VirtualDisplayManager::resize_display`
    /// and emit ① `SetDisplayResolutionResponse(Success)` -> ② `UpdateDisplayLayoutEvent`.
    pub fn apply_virtual_display_resolution(
        &mut self,
        request_id: &str,
        display_id: &str,
        width: u32,
        height: u32,
        origin_x: i32,
        origin_y: i32,
    ) -> Option<Vec<Ch1EventEnvelope>> {
        let pos = self
            .virtual_displays
            .iter()
            .position(|d| d.display_id == display_id)?;
        let updated_desc = {
            let vdisp = &mut self.virtual_displays[pos];
            vdisp.width = width;
            vdisp.height = height;
            vdisp.position_x = origin_x;
            vdisp.position_y = origin_y;
            vdisp.clone()
        };
        let display_name = self.virtual_display_name_for(display_id, pos);
        let record = VirtualDisplayRecord {
            desc: updated_desc,
            display_name,
        };
        let wire_info = record.to_wire_display_info();
        let applied_res = DisplayResolution {
            width: width as f32,
            height: height as f32,
            scale: 1.0,
        };

        Some(vec![
            Ch1EventEnvelope::Auth(AuthCh1Event::SetDisplayResolutionResponse(
                SetDisplayResolutionResponse {
                    request_id: request_id.to_owned(),
                    result: Some(RpcResult::success()),
                    display_id: display_id.to_owned(),
                    resolution: Some(applied_res),
                },
            )),
            Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDisplayLayout(
                UpdateDisplayLayoutEvent {
                    display_info: vec![wire_info],
                },
            )),
        ])
    }

    pub fn handle_add_virtual_display(
        &mut self,
        req: &AddVirtualDisplayRequest,
    ) -> Vec<Ch1EventEnvelope> {
        // Never fabricate a fake virtual display without a real standard virtual output backend.
        self.reject_add_virtual_display_envelopes(
            &req.request_id,
            "Virtual display creation is not supported in the current desktop environment",
        )
    }

    pub fn handle_set_display_resolution(
        &mut self,
        req: &SetDisplayResolutionRequest,
    ) -> (Vec<Ch1EventEnvelope>, Option<PhysicalStreamResize>) {
        let Some(res) = &req.resolution else {
            return (
                vec![Ch1EventEnvelope::Auth(
                    AuthCh1Event::SetDisplayResolutionResponse(SetDisplayResolutionResponse {
                        request_id: req.request_id.clone(),
                        result: Some(RpcResult::failed()),
                        display_id: req.display_id.clone(),
                        resolution: None,
                    }),
                )],
                None,
            );
        };
        let width = res.width.round().max(1.0) as u32;
        let height = res.height.round().max(1.0) as u32;
        let normalized_res = DisplayResolution {
            width: width as f32,
            height: height as f32,
            scale: 1.0,
        };

        // 1) 物理显示器无损串流分辨率切换：绝不触碰宿主合成器真实物理输出模式，
        //    仅热更新该物理屏的串流目标分辨率并通知管线重建缩放与编码器。
        if let Some(phys) = self
            .physical_displays
            .iter_mut()
            .find(|d| d.display_id == req.display_id)
        {
            phys.stream_width = width;
            phys.stream_height = height;
            let wire_info = phys.to_wire_display_info();
            let resize = PhysicalStreamResize {
                display_id: phys.display_id.clone(),
                width,
                height,
            };
            return (
                vec![
                    Ch1EventEnvelope::Auth(AuthCh1Event::SetDisplayResolutionResponse(
                        SetDisplayResolutionResponse {
                            request_id: req.request_id.clone(),
                            result: Some(RpcResult::success()),
                            display_id: req.display_id.clone(),
                            resolution: Some(normalized_res),
                        },
                    )),
                    Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDisplayLayout(
                        UpdateDisplayLayoutEvent {
                            display_info: vec![wire_info],
                        },
                    )),
                ],
                Some(resize),
            );
        }

        // 2) 虚拟显示器分辨率切换
        let Some(idx) = self
            .virtual_displays
            .iter()
            .position(|d| d.display_id == req.display_id)
        else {
            return (
                vec![Ch1EventEnvelope::Auth(
                    AuthCh1Event::SetDisplayResolutionResponse(SetDisplayResolutionResponse {
                        request_id: req.request_id.clone(),
                        result: Some(RpcResult::new(-1, "Display not found")),
                        display_id: req.display_id.clone(),
                        resolution: Some(normalized_res),
                    }),
                )],
                None,
            );
        };

        let display_name = self.virtual_display_name_for(&req.display_id, idx);
        let vdisp_desc = {
            let vdisp = &mut self.virtual_displays[idx];
            vdisp.width = width;
            vdisp.height = height;
            vdisp.clone()
        };
        let record = VirtualDisplayRecord {
            desc: vdisp_desc,
            display_name,
        };
        let wire_info = record.to_wire_display_info();

        // 严格按阶段 1 实证顺序：① SetDisplayResolutionResponse -> ② UpdateDisplayLayoutEvent
        (
            vec![
                Ch1EventEnvelope::Auth(AuthCh1Event::SetDisplayResolutionResponse(
                    SetDisplayResolutionResponse {
                        request_id: req.request_id.clone(),
                        result: Some(RpcResult::success()),
                        display_id: req.display_id.clone(),
                        resolution: Some(normalized_res),
                    },
                )),
                Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDisplayLayout(
                    UpdateDisplayLayoutEvent {
                        display_info: vec![wire_info],
                    },
                )),
            ],
            None,
        )
    }

    pub fn handle_close_display(
        &mut self,
        req: &CloseDisplayRequest,
    ) -> (Vec<Ch1EventEnvelope>, bool) {
        let had_display_stream = !self.active_streaming_displays.is_empty();
        let mut closed_records = Vec::new();
        for target_id in &req.display_id {
            self.active_streaming_displays.remove(target_id);
            if let Some(pos) = self
                .virtual_displays
                .iter()
                .position(|d| &d.display_id == target_id)
            {
                let removed = self.virtual_displays.remove(pos);
                let display_name = self
                    .virtual_display_meta
                    .remove(&removed.display_id)
                    .map(|m| m.display_name)
                    .unwrap_or_else(|| self.virtual_display_name_for(&removed.display_id, pos));
                if let Some(cleanup) = &self.vdisp_cleanup {
                    cleanup.on_virtual_display_closed(&removed.display_id);
                }
                closed_records.push(VirtualDisplayRecord {
                    desc: removed,
                    display_name,
                });
            }
        }
        let stopped_streaming = had_display_stream && self.active_streaming_displays.is_empty();
        if stopped_streaming {
            self.video_streaming_active = false;
        }

        // 严格按阶段 1 实证顺序：① CloseDisplayResponse -> ② UpdateDisplayEvent(add_flag=false)
        let mut out = vec![Ch1EventEnvelope::Auth(AuthCh1Event::CloseDisplayResponse(
            CloseDisplayResponse {
                request_id: req.request_id.clone(),
                result: Some(RpcResult::success()),
                display_id: req.display_id.clone(),
            },
        ))];
        for rec in closed_records {
            let mut info = rec.to_wire_display_info();
            info.connected = false;
            out.push(Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDisplay(
                UpdateDisplayEvent {
                    add_flag: false,
                    display_info: Some(info),
                },
            )));
        }
        (out, stopped_streaming)
    }

    pub fn all_wire_display_infos(&self) -> Vec<DisplayInfo> {
        let mut infos: Vec<DisplayInfo> = if self.physical_displays.is_empty() {
            vec![PhysicalDisplayInfo::headless_fallback().to_wire_display_info()]
        } else {
            self.physical_displays
                .iter()
                .map(PhysicalDisplayInfo::to_wire_display_info)
                .collect()
        };
        for (idx, desc) in self.virtual_displays.iter().enumerate() {
            infos.push(
                VirtualDisplayRecord {
                    desc: desc.clone(),
                    display_name: self.virtual_display_name_for(&desc.display_id, idx),
                }
                .to_wire_display_info(),
            );
        }
        infos
    }
}
