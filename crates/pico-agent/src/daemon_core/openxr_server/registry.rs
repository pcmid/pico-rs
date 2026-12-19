use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::io::OwnedFd;
use std::sync::Arc;
use std::time::Instant;

use pico_ipc::render::{
    EndSessionOk, RenderRpcError, RenderWireResponse, SwapchainBacking, SwapchainSlotTracker,
};
use rand::RngCore;

use crate::gpu_vulkan::VulkanSwapchainImages;

/// 对齐官方 `picostreaming-openxr.dll`（`frame.cpp:244`）：`xrWaitFrame` 直接输出当前单调时间 `now_ns`，
/// 仅在同纳秒连续调用时做 `+1ns` 严格单调递增保底，不做 VSync 栅格吸附、迟滞或 `+2*period` 推前。
pub(crate) fn compute_predicted_display_time_ns(
    now_ns: i64,
    last_predicted_display_time_ns: i64,
) -> i64 {
    if now_ns <= last_predicted_display_time_ns {
        last_predicted_display_time_ns.saturating_add(1)
    } else {
        now_ns
    }
}

#[derive(Debug)]
pub(super) struct SessionEntry {
    pub(super) owner_client_id: Option<u64>,
    pub(super) vulkan_device_uuid: [u8; 16],
    pub(super) pending_waited_frames: u8,
    pub(super) frame_begun: bool,
    pub(super) last_predicted_display_time_ns: i64,
}

#[derive(Debug)]
pub(super) struct PendingSwapchainWait {
    pub(super) slot_index: u32,
    pub(super) deadline: Option<Instant>,
    pub(super) waiter_raw_client_id: Option<u64>,
    pub(super) reply: tokio::sync::oneshot::Sender<(RenderWireResponse, Vec<OwnedFd>)>,
}

#[derive(Debug)]
pub(super) struct OwnedSwapchainEntry {
    pub(super) owner_session_id: u64,
    pub(super) tracker: SwapchainSlotTracker,
    pub(super) server_fds: Vec<OwnedFd>,
    pub(super) vulkan_images: Option<Arc<VulkanSwapchainImages>>,
    pub(super) pending_wait: Option<PendingSwapchainWait>,
}

#[derive(Debug, Default)]
pub struct OpenXrRegistry {
    pub(super) active_sessions: BTreeMap<u64, SessionEntry>,
    pub(super) swapchains: BTreeMap<u64, OwnedSwapchainEntry>,
    pub(super) raw_to_logical_client: BTreeMap<u64, u64>,
    pub(super) logical_client_sockets: BTreeMap<u64, BTreeSet<u64>>,
    pub(super) token_to_logical_client: BTreeMap<[u8; 16], u64>,
    pub(super) logical_client_token: BTreeMap<u64, [u8; 16]>,
    pub(super) next_id: u64,
}

impl OpenXrRegistry {
    pub fn active_session_count(&self) -> u32 {
        self.active_sessions.len() as u32
    }

    pub fn has_connected_clients(&self) -> bool {
        !self.raw_to_logical_client.is_empty()
    }

    pub fn swapchain_count(&self) -> usize {
        self.swapchains.len()
    }

    pub fn total_held_server_fds(&self) -> usize {
        self.swapchains
            .values()
            .map(|e| e.server_fds.len() + e.vulkan_images.as_ref().map_or(0, |vk| vk.slots().len()))
            .sum()
    }

    pub fn session_device_uuid(&self, session_id: u64) -> Option<[u8; 16]> {
        self.active_sessions
            .get(&session_id)
            .map(|s| s.vulkan_device_uuid)
    }

    pub fn swapchain_vulkan_images(
        &self,
        session_id: u64,
        swapchain_id: u64,
    ) -> Option<Arc<VulkanSwapchainImages>> {
        let entry = self.swapchains.get(&swapchain_id)?;
        if entry.owner_session_id != session_id {
            return None;
        }
        entry.vulkan_images.clone()
    }

    /// 登记主连接或将客户端同实例 `RenderIpcPool` 的并发连接通过 `attach_client_token` 绑定到同一逻辑 `client_id`。
    /// 返回 `(logical_client_id, client_token, is_primary_socket)`。
    pub fn register_or_attach_client_socket(
        &mut self,
        raw_client_id: u64,
        attach_token: Option<[u8; 16]>,
    ) -> Result<(u64, [u8; 16], bool), RenderRpcError> {
        if self.raw_to_logical_client.contains_key(&raw_client_id) {
            return Err(RenderRpcError::ProtocolViolation {
                detail: format!(
                    "duplicate RenderHandshakeRequest on already-registered socket {raw_client_id}"
                ),
            });
        }
        if let Some(token) = attach_token {
            let Some(&logical_id) = self.token_to_logical_client.get(&token) else {
                return Err(RenderRpcError::ProtocolViolation {
                    detail: "unknown or expired RenderHandshake attach_client_token".to_owned(),
                });
            };
            self.raw_to_logical_client.insert(raw_client_id, logical_id);
            self.logical_client_sockets
                .entry(logical_id)
                .or_default()
                .insert(raw_client_id);
            return Ok((logical_id, token, false));
        }

        let mut token = [0u8; 16];
        loop {
            rand::rng().fill_bytes(&mut token);
            if token != [0u8; 16] && !self.token_to_logical_client.contains_key(&token) {
                break;
            }
        }
        let logical_id = raw_client_id;
        self.raw_to_logical_client.insert(raw_client_id, logical_id);
        self.logical_client_sockets
            .entry(logical_id)
            .or_default()
            .insert(raw_client_id);
        self.token_to_logical_client.insert(token, logical_id);
        self.logical_client_token.insert(logical_id, token);
        Ok((logical_id, token, true))
    }

    pub fn resolve_logical_client_id(&self, raw_client_id: u64) -> u64 {
        self.raw_to_logical_client
            .get(&raw_client_id)
            .copied()
            .unwrap_or(raw_client_id)
    }

    pub fn register_session(&mut self, vulkan_device_uuid: [u8; 16]) -> u64 {
        self.register_client_session(None, vulkan_device_uuid)
    }

    pub fn register_client_session(
        &mut self,
        owner_client_id: Option<u64>,
        vulkan_device_uuid: [u8; 16],
    ) -> u64 {
        self.next_id = self.next_id.saturating_add(1);
        let id = self.next_id;
        self.active_sessions.insert(
            id,
            SessionEntry {
                owner_client_id,
                vulkan_device_uuid,
                pending_waited_frames: 0,
                frame_begun: false,
                last_predicted_display_time_ns: 0,
            },
        );
        id
    }

    /// 同步 `xrEndSession`：重置会话双端帧状态与非在途 Swapchain 槽位，并立即唤醒挂起的 `WaitSwapchainImage`。
    pub fn end_session(&mut self, session_id: u64) -> Result<EndSessionOk, RenderRpcError> {
        let entry = self
            .active_sessions
            .get_mut(&session_id)
            .ok_or(RenderRpcError::InvalidSession { session_id })?;
        entry.pending_waited_frames = 0;
        entry.frame_begun = false;
        entry.last_predicted_display_time_ns = 0;

        for sc in self.swapchains.values_mut() {
            if sc.owner_session_id == session_id {
                if let Some(pw) = sc.pending_wait.take() {
                    let _ = pw.reply.send((
                        Err(RenderRpcError::ProtocolViolation {
                            detail: "OpenXR session ended while waiting on swapchain image"
                                .to_owned(),
                        }),
                        Vec::new(),
                    ));
                }
                sc.tracker.reset_for_end_session();
            }
        }
        Ok(EndSessionOk)
    }

    /// 销毁指定 OpenXR 会话，并级联清理该 `session_id` 名下的全部 Swapchain 及关联 FD。
    pub fn remove_session(&mut self, session_id: u64) -> bool {
        let existed = self.active_sessions.remove(&session_id).is_some();
        if existed {
            self.swapchains.retain(|_, entry| {
                if entry.owner_session_id == session_id {
                    if let Some(pw) = entry.pending_wait.take() {
                        let _ = pw.reply.send((
                            Err(RenderRpcError::InvalidSession { session_id }),
                            Vec::new(),
                        ));
                    }
                    false
                } else {
                    true
                }
            });
        }
        existed
    }

    /// 单条 `openxr.sock` 套接字断开：清理挂在该套接字上的 `pending_wait`；
    /// 仅当该逻辑客户端实例的所有池化连接全部关闭时，才级联销毁其名下的 OpenXR 会话与 Swapchain。
    pub fn on_client_socket_disconnected(&mut self, raw_client_id: u64) -> usize {
        for sc in self.swapchains.values_mut() {
            if sc
                .pending_wait
                .as_ref()
                .is_some_and(|pw| pw.waiter_raw_client_id == Some(raw_client_id))
            {
                sc.pending_wait = None;
            }
        }

        let logical_id = self
            .raw_to_logical_client
            .remove(&raw_client_id)
            .unwrap_or(raw_client_id);
        let all_sockets_closed = match self.logical_client_sockets.get_mut(&logical_id) {
            Some(sockets) => {
                sockets.remove(&raw_client_id);
                if sockets.is_empty() {
                    self.logical_client_sockets.remove(&logical_id);
                    true
                } else {
                    false
                }
            }
            None => true,
        };

        if all_sockets_closed {
            if let Some(tok) = self.logical_client_token.remove(&logical_id) {
                self.token_to_logical_client.remove(&tok);
            }
            self.remove_sessions_for_client(logical_id)
        } else {
            0
        }
    }

    /// 客户端断连时清理其名下所有 OpenXR 会话、Swapchain 及服务端 FD，保证零泄漏。
    pub fn remove_sessions_for_client(&mut self, client_id: u64) -> usize {
        let owned_ids: Vec<u64> = self
            .active_sessions
            .iter()
            .filter_map(|(&sid, entry)| {
                if entry.owner_client_id == Some(client_id) {
                    Some(sid)
                } else {
                    None
                }
            })
            .collect();
        for sid in &owned_ids {
            self.remove_session(*sid);
        }
        owned_ids.len()
    }

    pub fn verify_session_owner(
        &self,
        client_id: Option<u64>,
        session_id: u64,
    ) -> Result<(), RenderRpcError> {
        let Some(entry) = self.active_sessions.get(&session_id) else {
            return Err(RenderRpcError::InvalidSession { session_id });
        };
        if let Some(cid) = client_id {
            let logical_cid = self.resolve_logical_client_id(cid);
            if entry.owner_client_id != Some(logical_cid) {
                return Err(RenderRpcError::InvalidSession { session_id });
            }
        }
        Ok(())
    }

    pub fn create_swapchain(
        &mut self,
        session_id: u64,
        backing: &SwapchainBacking,
    ) -> Result<u64, RenderRpcError> {
        self.create_swapchain_with_fds(session_id, backing, Vec::new())
    }

    pub fn create_swapchain_with_fds(
        &mut self,
        session_id: u64,
        backing: &SwapchainBacking,
        server_fds: Vec<OwnedFd>,
    ) -> Result<u64, RenderRpcError> {
        self.create_swapchain_full(session_id, backing, server_fds, None)
    }

    pub fn create_swapchain_with_vulkan(
        &mut self,
        session_id: u64,
        backing: &SwapchainBacking,
        vulkan_images: Arc<VulkanSwapchainImages>,
    ) -> Result<u64, RenderRpcError> {
        self.create_swapchain_full(session_id, backing, Vec::new(), Some(vulkan_images))
    }

    fn create_swapchain_full(
        &mut self,
        session_id: u64,
        backing: &SwapchainBacking,
        server_fds: Vec<OwnedFd>,
        vulkan_images: Option<Arc<VulkanSwapchainImages>>,
    ) -> Result<u64, RenderRpcError> {
        if !self.active_sessions.contains_key(&session_id) {
            return Err(RenderRpcError::InvalidSession { session_id });
        }
        let tracker = SwapchainSlotTracker::from_backing(backing)?;
        self.next_id = self.next_id.saturating_add(1);
        let id = self.next_id;
        self.swapchains.insert(
            id,
            OwnedSwapchainEntry {
                owner_session_id: session_id,
                tracker,
                server_fds,
                vulkan_images,
                pending_wait: None,
            },
        );
        Ok(id)
    }

    pub fn swapchain_mut(
        &mut self,
        session_id: u64,
        swapchain_id: u64,
    ) -> Result<&mut SwapchainSlotTracker, RenderRpcError> {
        if !self.active_sessions.contains_key(&session_id) {
            return Err(RenderRpcError::InvalidSession { session_id });
        }
        let entry = self
            .swapchains
            .get_mut(&swapchain_id)
            .ok_or(RenderRpcError::InvalidSwapchain { swapchain_id })?;
        if entry.owner_session_id != session_id {
            return Err(RenderRpcError::InvalidSwapchain { swapchain_id });
        }
        Ok(&mut entry.tracker)
    }

    pub fn destroy_swapchain(
        &mut self,
        session_id: u64,
        swapchain_id: u64,
    ) -> Result<(), RenderRpcError> {
        if !self.active_sessions.contains_key(&session_id) {
            return Err(RenderRpcError::InvalidSession { session_id });
        }
        let Some(entry) = self.swapchains.get(&swapchain_id) else {
            return Err(RenderRpcError::InvalidSwapchain { swapchain_id });
        };
        if entry.owner_session_id != session_id {
            return Err(RenderRpcError::InvalidSwapchain { swapchain_id });
        }
        if let Some(mut removed) = self.swapchains.remove(&swapchain_id)
            && let Some(pw) = removed.pending_wait.take()
        {
            let _ = pw.reply.send((
                Err(RenderRpcError::InvalidSwapchain { swapchain_id }),
                Vec::new(),
            ));
        }
        Ok(())
    }
}
