use std::fmt;
use std::io::Read;
use std::sync::Arc;

use pico_protocol::clipboard::{
    ClipboardFingerprint, ClipboardMimeKind, NormalizedClipboard, RawClipboardCandidate,
};
use pico_protocol::messages::ClipboardUpdateEvent;
use wl_clipboard_rs::copy::{MimeSource, MimeType as CopyMimeType, Options as CopyOptions, Source};
use wl_clipboard_rs::paste::{
    ClipboardType as PasteClipboardType, Error as PasteError, MimeType as PasteMimeType,
    Seat as PasteSeat, get_contents, get_mime_types,
};

use crate::media_gate::MediaSessionGate;

#[derive(Debug, thiserror::Error)]
pub enum ClipboardError {
    #[error("clipboard protocol validation failed: {0}")]
    Protocol(#[from] pico_protocol::ProtocolError),

    #[error("clipboard backend unavailable or operation failed: {0}")]
    Backend(String),
}

/// 剪贴板系统后端抽象（生产环境通过 `wl-clipboard-rs` 对接 Wayland 席位，测试环境注入内存模拟后端）。
pub trait ClipboardBackend: Send + Sync + fmt::Debug {
    fn is_available(&self) -> bool;

    /// 读取当前本地剪贴板的所有候选 MIME 载荷，交由 `NormalizedClipboard::select_preferred` 按协议优先级归一化。
    fn read_candidates(&self) -> Result<Vec<RawClipboardCandidate>, ClipboardError>;

    /// 将来自对端的归一化内容写入本地剪贴板。
    fn write_normalized(&self, content: &NormalizedClipboard) -> Result<(), ClipboardError>;
}

/// 基于 `wl-clipboard-rs` 的 Wayland 剪贴板后端（无真实 Wayland 席位时优雅返回不可用）。
#[derive(Debug, Default)]
pub struct WaylandClipboardBackend;

impl WaylandClipboardBackend {
    fn has_wayland_seat() -> bool {
        std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
    }

    fn read_specific_mime(mime: &str) -> Option<Vec<u8>> {
        let (mut pipe, _actual_mime) = get_contents(
            PasteClipboardType::Regular,
            PasteSeat::Unspecified,
            PasteMimeType::Specific(mime),
        )
        .ok()?;
        let mut buf = Vec::new();
        pipe.read_to_end(&mut buf).ok()?;
        Some(buf)
    }
}

impl ClipboardBackend for WaylandClipboardBackend {
    fn is_available(&self) -> bool {
        if !Self::has_wayland_seat() {
            return false;
        }
        match get_mime_types(PasteClipboardType::Regular, PasteSeat::Unspecified) {
            Ok(_) | Err(PasteError::ClipboardEmpty) | Err(PasteError::NoMimeType) => true,
            Err(_) => false,
        }
    }

    fn read_candidates(&self) -> Result<Vec<RawClipboardCandidate>, ClipboardError> {
        if !Self::has_wayland_seat() {
            return Err(ClipboardError::Backend(
                "WAYLAND_DISPLAY seat not detected".to_owned(),
            ));
        }
        let offered = match get_mime_types(PasteClipboardType::Regular, PasteSeat::Unspecified) {
            Ok(mimes) => mimes,
            Err(PasteError::ClipboardEmpty) | Err(PasteError::NoMimeType) => return Ok(Vec::new()),
            Err(err) => {
                return Err(ClipboardError::Backend(format!(
                    "failed to query Wayland clipboard MIME via wl-clipboard-rs: {err}"
                )));
            }
        };

        let plain_text = offered
            .iter()
            .find(|m| {
                m.eq_ignore_ascii_case("text/plain;charset=utf-8")
                    || m.eq_ignore_ascii_case("text/plain")
            })
            .and_then(|m| Self::read_specific_mime(m))
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default();

        let mut candidates = Vec::new();
        for mime in &offered {
            let lower = mime
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            match lower.as_str() {
                "image/png" => {
                    if let Some(bytes) = Self::read_specific_mime(mime)
                        && pico_protocol::clipboard::is_valid_png_bytes(&bytes)
                    {
                        candidates.push(RawClipboardCandidate {
                            raw_mime: mime.clone(),
                            plain_text: String::new(),
                            payload_bytes: bytes,
                        });
                    }
                }
                "text/html" | "application/rtf" | "text/rtf" => {
                    if let Some(bytes) = Self::read_specific_mime(mime) {
                        candidates.push(RawClipboardCandidate {
                            raw_mime: mime.clone(),
                            plain_text: plain_text.clone(),
                            payload_bytes: bytes,
                        });
                    }
                }
                "text/plain" => {
                    candidates.push(RawClipboardCandidate {
                        raw_mime: mime.clone(),
                        plain_text: plain_text.clone(),
                        payload_bytes: Vec::new(),
                    });
                }
                _ => {}
            }
        }
        Ok(candidates)
    }

    fn write_normalized(&self, content: &NormalizedClipboard) -> Result<(), ClipboardError> {
        if !Self::has_wayland_seat() {
            return Err(ClipboardError::Backend(
                "WAYLAND_DISPLAY seat not detected".to_owned(),
            ));
        }
        let opts = CopyOptions::new();
        match content.kind {
            ClipboardMimeKind::ImagePng => opts
                .copy(
                    Source::Bytes(content.data.clone().into_boxed_slice()),
                    CopyMimeType::Specific("image/png".to_owned()),
                )
                .map_err(|err| {
                    ClipboardError::Backend(format!("wl-clipboard-rs failed to write PNG: {err}"))
                }),
            ClipboardMimeKind::ImageJpeg => opts
                .copy(
                    Source::Bytes(content.data.clone().into_boxed_slice()),
                    CopyMimeType::Specific("image/jpeg".to_owned()),
                )
                .map_err(|err| {
                    ClipboardError::Backend(format!("wl-clipboard-rs failed to write JPEG: {err}"))
                }),
            ClipboardMimeKind::TextHtml => {
                let mut sources = vec![MimeSource {
                    source: Source::Bytes(content.data.clone().into_boxed_slice()),
                    mime_type: CopyMimeType::Specific("text/html".to_owned()),
                }];
                if !content.plain_text.is_empty() {
                    sources.push(MimeSource {
                        source: Source::Bytes(
                            content.plain_text.as_bytes().to_vec().into_boxed_slice(),
                        ),
                        mime_type: CopyMimeType::Text,
                    });
                }
                opts.copy_multi(sources).map_err(|err| {
                    ClipboardError::Backend(format!("wl-clipboard-rs failed to write HTML: {err}"))
                })
            }
            ClipboardMimeKind::ApplicationRtf => {
                let mut sources = vec![MimeSource {
                    source: Source::Bytes(content.data.clone().into_boxed_slice()),
                    mime_type: CopyMimeType::Specific("application/rtf".to_owned()),
                }];
                if !content.plain_text.is_empty() {
                    sources.push(MimeSource {
                        source: Source::Bytes(
                            content.plain_text.as_bytes().to_vec().into_boxed_slice(),
                        ),
                        mime_type: CopyMimeType::Text,
                    });
                }
                opts.copy_multi(sources).map_err(|err| {
                    ClipboardError::Backend(format!("wl-clipboard-rs failed to write RTF: {err}"))
                })
            }
            ClipboardMimeKind::TextPlain => opts
                .copy(
                    Source::Bytes(content.plain_text.as_bytes().to_vec().into_boxed_slice()),
                    CopyMimeType::Text,
                )
                .map_err(|err| {
                    ClipboardError::Backend(format!(
                        "wl-clipboard-rs failed to write plain text: {err}"
                    ))
                }),
        }
    }
}

#[derive(Clone, Debug)]
struct SyncStamp {
    session_gen: u64,
    fingerprint: ClipboardFingerprint,
    content: NormalizedClipboard,
}

impl SyncStamp {
    fn matches(&self, session_gen: u64, content: &NormalizedClipboard) -> bool {
        self.session_gen == session_gen
            && self.fingerprint == content.fingerprint()
            && self.content.content_eq(content)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteClipboardOutcome {
    /// 已应用至本地剪贴板并记录防回环来源标记。
    Applied,
    /// 与最近一次同步内容完全一致，跳过重复写入。
    SuppressedDuplicate,
    /// 未授权、世代过期或剪贴板同步开关关闭，已拦截。
    Blocked,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteClipboardPlan {
    /// 校验通过且需要后台异步写入宿主机剪贴板；防回环来源标记已按当前会话世代登记。
    ApplyToHost(NormalizedClipboard),
    /// 与最近一次同步内容完全一致，跳过重复写入。
    SuppressedDuplicate,
    /// 未授权、世代过期或剪贴板同步开关关闭，已拦截。
    Blocked,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocalClipboardOutcome {
    /// 检测到真实本地变更，生成待发送给头显的 `ClipboardUpdateEvent`。
    EmitToPeer(ClipboardUpdateEvent),
    /// 命中远端写入产生的回环回声，严格抑制绝不回发。
    SuppressedLoopback,
    /// 与上次本地发送内容一致或剪贴板为空，无需重发。
    Unchanged,
    /// 未授权、世代过期或剪贴板同步开关关闭，已拦截。
    Blocked,
}

/// 4-MIME 双向剪贴板防回环同步控制器。
///
/// 通过 `(session_gen, ClipboardFingerprint, NormalizedClipboard::content_eq)` 双重校验，
/// 彻底防止「头显 -> 本地 Wayland 写入 -> Wayland 变更回调 -> 再回发头显」的回环死循环，
/// 且全路径受 `MediaSessionGate` 原子世代与 `desktop.clipboard` 开关双重门禁保护。
pub struct ClipboardSyncController {
    backend: Arc<dyn ClipboardBackend>,
    media_gate: Arc<MediaSessionGate>,
    enabled: bool,
    last_applied_remote: Option<SyncStamp>,
    last_emitted_local: Option<SyncStamp>,
    suppressed_loopback_count: u64,
}

impl fmt::Debug for ClipboardSyncController {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClipboardSyncController")
            .field("backend", &self.backend)
            .field("enabled", &self.enabled)
            .field("suppressed_loopback_count", &self.suppressed_loopback_count)
            .finish()
    }
}

impl ClipboardSyncController {
    pub fn new(backend: Box<dyn ClipboardBackend>, media_gate: Arc<MediaSessionGate>) -> Self {
        Self {
            backend: Arc::from(backend),
            media_gate,
            enabled: false,
            last_applied_remote: None,
            last_emitted_local: None,
            suppressed_loopback_count: 0,
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.reset_state();
        }
    }

    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub const fn suppressed_loopback_count(&self) -> u64 {
        self.suppressed_loopback_count
    }

    pub fn backend(&self) -> &dyn ClipboardBackend {
        self.backend.as_ref()
    }

    pub fn backend_arc(&self) -> Arc<dyn ClipboardBackend> {
        Arc::clone(&self.backend)
    }

    /// 会话断开或被抢占时清理全部防回环记忆，避免跨会话污染。
    pub fn reset_state(&mut self) {
        self.last_applied_remote = None;
        self.last_emitted_local = None;
    }

    /// 非阻塞校验并预登记来自头显的 `ClipboardUpdateEvent`，将实际阻塞写入交由后台工作线程执行。
    pub fn prepare_remote_event(
        &mut self,
        session_gen: u64,
        event: &ClipboardUpdateEvent,
    ) -> Result<RemoteClipboardPlan, ClipboardError> {
        if !self.enabled || !self.media_gate.is_frame_authorized(session_gen) {
            return Ok(RemoteClipboardPlan::Blocked);
        }

        let normalized = NormalizedClipboard::from_wire_event(event)?;

        if let Some(prev) = &self.last_applied_remote
            && prev.matches(session_gen, &normalized)
        {
            return Ok(RemoteClipboardPlan::SuppressedDuplicate);
        }
        if let Some(prev_local) = &self.last_emitted_local
            && prev_local.matches(session_gen, &normalized)
        {
            self.suppressed_loopback_count = self.suppressed_loopback_count.saturating_add(1);
            return Ok(RemoteClipboardPlan::SuppressedDuplicate);
        }

        let stamp = SyncStamp {
            session_gen,
            fingerprint: normalized.fingerprint(),
            content: normalized.clone(),
        };
        self.last_applied_remote = Some(stamp);
        Ok(RemoteClipboardPlan::ApplyToHost(normalized))
    }

    /// 若后台异步写入宿主机剪贴板失败，回滚对应的防回环预登记标记，允许后续重试写入。
    pub fn rollback_remote_applied(&mut self, session_gen: u64, content: &NormalizedClipboard) {
        if let Some(prev) = &self.last_applied_remote
            && prev.matches(session_gen, content)
        {
            self.last_applied_remote = None;
        }
    }

    /// 处理头显发来的 `ClipboardUpdateEvent`（同步便捷入口，供单元测试及非运行时直接调用）。
    pub fn on_remote_event(
        &mut self,
        session_gen: u64,
        event: &ClipboardUpdateEvent,
    ) -> Result<RemoteClipboardOutcome, ClipboardError> {
        match self.prepare_remote_event(session_gen, event)? {
            RemoteClipboardPlan::Blocked => Ok(RemoteClipboardOutcome::Blocked),
            RemoteClipboardPlan::SuppressedDuplicate => {
                Ok(RemoteClipboardOutcome::SuppressedDuplicate)
            }
            RemoteClipboardPlan::ApplyToHost(normalized) => {
                if let Err(err) = self.backend.write_normalized(&normalized) {
                    self.rollback_remote_applied(session_gen, &normalized);
                    return Err(err);
                }
                Ok(RemoteClipboardOutcome::Applied)
            }
        }
    }

    /// 轮询/响应本地 Wayland 剪贴板变化；命中远端来源指纹时严格抑制回环。
    pub fn poll_local_change(
        &mut self,
        session_gen: u64,
    ) -> Result<LocalClipboardOutcome, ClipboardError> {
        if !self.enabled || !self.media_gate.is_frame_authorized(session_gen) {
            return Ok(LocalClipboardOutcome::Blocked);
        }
        let candidates = self.backend.read_candidates()?;
        self.on_local_candidates(session_gen, &candidates)
    }

    /// 直接处理一组本地剪贴板候选 MIME 项（便于事件驱动与单测边界覆盖）。
    pub fn on_local_candidates(
        &mut self,
        session_gen: u64,
        candidates: &[RawClipboardCandidate],
    ) -> Result<LocalClipboardOutcome, ClipboardError> {
        if !self.enabled || !self.media_gate.is_frame_authorized(session_gen) {
            return Ok(LocalClipboardOutcome::Blocked);
        }
        let Some(normalized) = NormalizedClipboard::select_preferred(candidates)? else {
            return Ok(LocalClipboardOutcome::Unchanged);
        };

        // 若本地读回的内容与刚写入的远端来源内容等价（含 MIME 别名归一化），直接抑制回环！
        if let Some(remote_stamp) = &self.last_applied_remote
            && remote_stamp.matches(session_gen, &normalized)
        {
            self.suppressed_loopback_count = self.suppressed_loopback_count.saturating_add(1);
            return Ok(LocalClipboardOutcome::SuppressedLoopback);
        }

        if let Some(local_stamp) = &self.last_emitted_local
            && local_stamp.matches(session_gen, &normalized)
        {
            return Ok(LocalClipboardOutcome::Unchanged);
        }

        let wire_event = normalized.to_wire_event()?;
        self.last_applied_remote = None;
        self.last_emitted_local = Some(SyncStamp {
            session_gen,
            fingerprint: normalized.fingerprint(),
            content: normalized,
        });
        Ok(LocalClipboardOutcome::EmitToPeer(wire_event))
    }
}
