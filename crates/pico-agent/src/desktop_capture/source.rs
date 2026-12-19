use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::time::Duration;

use wayland_client::Connection;

use super::ext_session::ExtImageCopyCaptureBackend;
use super::pipewire_backend::XdgPortalPipeWireBackend;
use super::types::{
    CapturedDesktopFrame, DesktopCaptureConfig, DesktopCaptureError, DesktopCaptureTier,
};
use super::wlr_screencopy::WlrScreencopyBackend;
use crate::cursor_style::CursorObserver;
use crate::gpu_vulkan::VulkanGpuContext;

// =============================================================================
// 统一路线 2 三级自适应桌面采集源 `DesktopCaptureSource`
// =============================================================================

enum DesktopCaptureBackend {
    ExtImageCopy(Box<ExtImageCopyCaptureBackend>),
    WlrScreencopy(Box<WlrScreencopyBackend>),
    XdgPortalPipeWire(Box<XdgPortalPipeWireBackend>),
}

/// 路线 2 三级自适应桌面采集源（零合成器名称硬编码，动态探测协议能力自动选路）。
pub struct DesktopCaptureSource {
    tier: DesktopCaptureTier,
    backend: DesktopCaptureBackend,
}

impl DesktopCaptureSource {
    fn open_wayland_tiers_reusing_connection(
        ctx: &Arc<VulkanGpuContext>,
        config: &DesktopCaptureConfig,
        errors: &mut Vec<String>,
    ) -> Option<Self> {
        Self::open_wayland_tiers_with_connector(ctx, config, errors, || {
            Connection::connect_to_env()
                .map_err(|e| DesktopCaptureError::WaylandUnavailable(e.to_string()))
        })
    }

    pub(super) fn open_wayland_tiers_with_connector<F>(
        ctx: &Arc<VulkanGpuContext>,
        config: &DesktopCaptureConfig,
        errors: &mut Vec<String>,
        connect_wayland: F,
    ) -> Option<Self>
    where
        F: Fn() -> Result<Connection, DesktopCaptureError>,
    {
        let conn = match connect_wayland() {
            Ok(c) => c,
            Err(msg) => {
                errors.push(format!("Tier1(ext-image-copy-capture-v1): {msg}"));
                errors.push(format!("Tier2(zwlr-screencopy-v1): {msg}"));
                return None;
            }
        };
        let caps = crate::capabilities::probe_wayland_globals_on_connection(&conn);
        let mut reusable_conn = Some(conn);
        if caps.wayland_image_copy_capture {
            let tier1_conn = reusable_conn.take().expect("initial Wayland connection");
            match ExtImageCopyCaptureBackend::open_with_connection(
                tier1_conn,
                Arc::clone(ctx),
                config,
            ) {
                Ok(b) => {
                    return Some(Self {
                        tier: DesktopCaptureTier::ExtImageCopyCapture,
                        backend: DesktopCaptureBackend::ExtImageCopy(Box::new(b)),
                    });
                }
                Err(err) => errors.push(format!("Tier1(ext-image-copy-capture-v1): {err}")),
            }
        } else {
            errors
                .push("Tier1(ext-image-copy-capture-v1): Wayland protocol unavailable".to_owned());
        }

        if caps.wayland_wlr_screencopy {
            let tier2_res = match reusable_conn.take() {
                Some(clean_conn) => {
                    WlrScreencopyBackend::open_with_connection(clean_conn, Arc::clone(ctx), config)
                }
                None => connect_wayland().and_then(|fresh| {
                    WlrScreencopyBackend::open_with_connection(fresh, Arc::clone(ctx), config)
                }),
            };
            match tier2_res {
                Ok(b) => {
                    return Some(Self {
                        tier: DesktopCaptureTier::WlrScreencopy,
                        backend: DesktopCaptureBackend::WlrScreencopy(Box::new(b)),
                    });
                }
                Err(err) => errors.push(format!("Tier2(zwlr-screencopy-v1): {err}")),
            }
        } else {
            errors.push("Tier2(zwlr-screencopy-v1): Wayland protocol unavailable".to_owned());
        }
        None
    }

    /// 按第一优先级 `ext-image-copy-capture-v1` → 第二优先级 `zwlr-screencopy-v1` →
    /// 第三优先级 `XDG Desktop Portal ScreenCast + PipeWire` 顺序自动动态选路。
    pub fn open_auto(
        ctx: Arc<VulkanGpuContext>,
        config: &DesktopCaptureConfig,
    ) -> Result<Self, DesktopCaptureError> {
        let mut errors = Vec::new();
        if let Some(wayland_src) =
            Self::open_wayland_tiers_reusing_connection(&ctx, config, &mut errors)
        {
            return Ok(wayland_src);
        }

        match XdgPortalPipeWireBackend::open(ctx, config) {
            Ok(b) => Ok(Self {
                tier: DesktopCaptureTier::XdgPortalPipeWire,
                backend: DesktopCaptureBackend::XdgPortalPipeWire(Box::new(b)),
            }),
            Err(err) => {
                errors.push(format!("Tier3(xdg-portal+pipewire): {err}"));
                Err(DesktopCaptureError::AllTiersUnavailable(errors.join("; ")))
            }
        }
    }

    /// Open a native Wayland output (such as a compositor headless virtual output) strictly via
    /// Tier 1 (`ext-image-copy-capture-v1`) or Tier 2 (`zwlr-screencopy-v1`) without falling back
    /// to an interactive XDG Portal monitor dialog.
    pub fn open_wayland_output(
        ctx: Arc<VulkanGpuContext>,
        config: &DesktopCaptureConfig,
    ) -> Result<Self, DesktopCaptureError> {
        let mut strict_cfg = config.clone();
        if strict_cfg.connector_name.is_some() {
            strict_cfg.strict_connector_match = true;
        }
        let mut errors = Vec::new();
        if let Some(wayland_src) =
            Self::open_wayland_tiers_reusing_connection(&ctx, &strict_cfg, &mut errors)
        {
            return Ok(wayland_src);
        }
        Err(DesktopCaptureError::AllTiersUnavailable(errors.join("; ")))
    }

    /// Attach zero-copy PipeWire capture directly to a live PipeWire video node (e.g. an XDG
    /// ScreenCast Portal `VIRTUAL` output managed by `VirtualDisplayManager`).
    pub fn open_pipewire_node(
        ctx: Arc<VulkanGpuContext>,
        pw_fd: OwnedFd,
        node_id: u32,
        cursor_observer: Option<CursorObserver>,
    ) -> Result<Self, DesktopCaptureError> {
        let backend = XdgPortalPipeWireBackend::open_existing_pipewire_node(
            ctx,
            pw_fd,
            node_id,
            cursor_observer,
        )?;
        Ok(Self {
            tier: DesktopCaptureTier::XdgPortalPipeWire,
            backend: DesktopCaptureBackend::XdgPortalPipeWire(Box::new(backend)),
        })
    }

    /// 显式打开指定层级的采集后端（用于分层测试与调试）。
    pub fn open_tier(
        ctx: Arc<VulkanGpuContext>,
        tier: DesktopCaptureTier,
        config: &DesktopCaptureConfig,
    ) -> Result<Self, DesktopCaptureError> {
        let backend = match tier {
            DesktopCaptureTier::ExtImageCopyCapture => DesktopCaptureBackend::ExtImageCopy(
                Box::new(ExtImageCopyCaptureBackend::open(ctx, config)?),
            ),
            DesktopCaptureTier::WlrScreencopy => DesktopCaptureBackend::WlrScreencopy(Box::new(
                WlrScreencopyBackend::open(ctx, config)?,
            )),
            DesktopCaptureTier::XdgPortalPipeWire => DesktopCaptureBackend::XdgPortalPipeWire(
                Box::new(XdgPortalPipeWireBackend::open(ctx, config)?),
            ),
        };
        Ok(Self { tier, backend })
    }

    pub const fn tier(&self) -> DesktopCaptureTier {
        self.tier
    }

    /// Live-toggle whether the desktop video stream paints the embedded compositor cursor
    /// (`false` during PCH unified 3D cursor mode to eliminate ghosting, `true` in local desktop mode).
    pub fn set_paint_cursors(&mut self, paint_cursors: bool) {
        match &mut self.backend {
            DesktopCaptureBackend::ExtImageCopy(b) => b.set_paint_cursors(paint_cursors),
            DesktopCaptureBackend::WlrScreencopy(b) => b.paint_cursors = paint_cursors,
            DesktopCaptureBackend::XdgPortalPipeWire(_) => {
                // Portal ScreenCast cursor mode is negotiated at session creation; avoid re-prompting.
            }
        }
    }

    /// 捕获下一帧桌面画面（超时无画面更新时返回 `Ok(None)`，不无限阻塞）。
    pub fn capture_next_frame(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<CapturedDesktopFrame>, DesktopCaptureError> {
        match &mut self.backend {
            DesktopCaptureBackend::ExtImageCopy(b) => b.capture_next_frame(timeout),
            DesktopCaptureBackend::WlrScreencopy(b) => b.capture_next_frame(timeout),
            DesktopCaptureBackend::XdgPortalPipeWire(b) => b.capture_next_frame(timeout),
        }
    }
}

/// 验证当前环境在 `wayland-client` 上是否存在 `ext-image-copy-capture-v1` / `zwlr-screencopy-v1` 协议。
pub fn probe_wayland_capture_tiers_from_env() -> Vec<DesktopCaptureTier> {
    let mut tiers = Vec::new();
    let Ok(conn) = Connection::connect_to_env() else {
        return tiers;
    };
    let probed = crate::capabilities::probe_wayland_globals_on_connection(&conn);
    if probed.wayland_image_copy_capture {
        tiers.push(DesktopCaptureTier::ExtImageCopyCapture);
    }
    if probed.wayland_wlr_screencopy {
        tiers.push(DesktopCaptureTier::WlrScreencopy);
    }
    tiers
}
