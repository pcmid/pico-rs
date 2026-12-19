use std::collections::{HashMap, VecDeque};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::Arc;

use ash::vk;
use pipewire as pw;
use pipewire::spa::buffer::DataType;
use pipewire::spa::param::video::{VideoFormat, VideoInfoRaw};
use pipewire::spa::pod::Pod;
use pipewire::spa::pod::serialize::PodSerializer;
use pipewire::spa::utils::{Fraction, Rectangle};

use super::types::DesktopCaptureError;
use crate::cursor_style::{
    CursorBitmapSample, CursorObservation, CursorObserver, CursorPixelFormat,
};
use crate::gpu_vulkan::{ImportedExternalVkImage, VulkanGpuContext};

pub(super) fn map_spa_video_format_to_vk(fmt: VideoFormat) -> Option<(vk::Format, bool)> {
    match fmt {
        VideoFormat::BGRx | VideoFormat::BGRA => Some((vk::Format::B8G8R8A8_UNORM, false)),
        VideoFormat::RGBx | VideoFormat::RGBA => Some((vk::Format::R8G8B8A8_UNORM, false)),
        _ => None,
    }
}

/// PipeWire 单格式 DMA-BUF 修饰符报价项（用于按优先级构造 `SPA_PARAM_EnumFormat`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PipeWireFormatOffer {
    pub format: VideoFormat,
    pub modifiers: Vec<u64>,
}

/// PipeWire `param_changed(SPA_PARAM_Format)` 解析结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParsedPipeWireVideoFormat {
    pub spa_format: VideoFormat,
    pub width: u32,
    pub height: u32,
    pub vk_format: vk::Format,
    pub swap_rb: bool,
    /// `Some(modifier)` 表示已协商 DMA-BUF 修饰符（含 `DONT_FIXATE` 阶段的首选值），
    /// `None` 表示当前为 SHM / 内存帧格式。
    pub negotiated_modifier: Option<u64>,
    /// `true` 表示服务端仍在 `SPA_POD_PROP_FLAG_DONT_FIXATE` 协商阶段，客户端应回传固定化 modifier。
    pub needs_modifier_fixation: bool,
}

fn build_single_pipewire_format_pod(
    format_prop: pw::spa::pod::Property,
    modifier_prop: Option<pw::spa::pod::Property>,
) -> Result<Vec<u8>, DesktopCaptureError> {
    let mut properties = vec![
        pw::spa::pod::Property {
            key: pw::spa::param::format::FormatProperties::MediaType.as_raw(),
            flags: pw::spa::pod::PropertyFlags::empty(),
            value: pw::spa::pod::Value::Id(pw::spa::utils::Id(
                pw::spa::param::format::MediaType::Video.as_raw(),
            )),
        },
        pw::spa::pod::Property {
            key: pw::spa::param::format::FormatProperties::MediaSubtype.as_raw(),
            flags: pw::spa::pod::PropertyFlags::empty(),
            value: pw::spa::pod::Value::Id(pw::spa::utils::Id(
                pw::spa::param::format::MediaSubtype::Raw.as_raw(),
            )),
        },
        format_prop,
    ];
    if let Some(m) = modifier_prop {
        properties.push(m);
    }
    properties.push(pw::spa::pod::Property {
        key: pw::spa::param::format::FormatProperties::VideoSize.as_raw(),
        flags: pw::spa::pod::PropertyFlags::empty(),
        value: pw::spa::pod::Value::Choice(pw::spa::pod::ChoiceValue::Rectangle(
            pw::spa::utils::Choice(
                pw::spa::utils::ChoiceFlags::empty(),
                pw::spa::utils::ChoiceEnum::Range {
                    default: Rectangle {
                        width: 1920,
                        height: 1080,
                    },
                    min: Rectangle {
                        width: 16,
                        height: 16,
                    },
                    max: Rectangle {
                        width: 7680,
                        height: 4320,
                    },
                },
            ),
        )),
    });
    properties.push(pw::spa::pod::Property {
        key: pw::spa::param::format::FormatProperties::VideoFramerate.as_raw(),
        flags: pw::spa::pod::PropertyFlags::empty(),
        value: pw::spa::pod::Value::Choice(pw::spa::pod::ChoiceValue::Fraction(
            pw::spa::utils::Choice(
                pw::spa::utils::ChoiceFlags::empty(),
                pw::spa::utils::ChoiceEnum::Range {
                    default: Fraction { num: 60, denom: 1 },
                    min: Fraction { num: 0, denom: 1 },
                    max: Fraction { num: 240, denom: 1 },
                },
            ),
        )),
    });

    let obj = pw::spa::pod::Object {
        type_: pw::spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: pw::spa::param::ParamType::EnumFormat.as_raw(),
        properties,
    };

    PodSerializer::serialize(
        io::Cursor::new(Vec::new()),
        &pw::spa::pod::Value::Object(obj),
    )
    .map(|(cursor, _)| cursor.into_inner())
    .map_err(|e| {
        DesktopCaptureError::PipeWire(format!(
            "failed to serialize PipeWire video format pod: {e:?}"
        ))
    })
}

/// 构造 PipeWire `SPA_PARAM_EnumFormat` Pod 列表（严格按优先级：先 DMA-BUF 修饰符 Pod，再 SHM 兜底 Pod）：
/// - 对 `dmabuf_offers` 中每个有可用 modifier 的格式，生成携带 `SPA_FORMAT_VIDEO_modifier`
///   （flags = `MANDATORY | DONT_FIXATE`，值为 `SPA_CHOICE_Enum` 64-bit modifier 列表）的零拷贝协商 Pod；
/// - 末尾始终追加一个不含 `VideoModifier` 的标准 SHM 兜底 Pod。
pub fn build_pipewire_enum_format_pods(
    dmabuf_offers: &[PipeWireFormatOffer],
) -> Result<Vec<Vec<u8>>, DesktopCaptureError> {
    let mut pods = Vec::with_capacity(dmabuf_offers.len() + 1);

    for offer in dmabuf_offers {
        if offer.modifiers.is_empty() {
            continue;
        }
        let fmt_prop = pw::spa::pod::Property {
            key: pw::spa::param::format::FormatProperties::VideoFormat.as_raw(),
            flags: pw::spa::pod::PropertyFlags::empty(),
            value: pw::spa::pod::Value::Id(pw::spa::utils::Id(offer.format.as_raw())),
        };
        let alternatives: Vec<i64> = offer.modifiers.iter().map(|&m| m as i64).collect();
        let mod_prop = pw::spa::pod::Property {
            key: pw::spa::param::format::FormatProperties::VideoModifier.as_raw(),
            flags: pw::spa::pod::PropertyFlags::from_bits_retain(
                pw::spa::sys::SPA_POD_PROP_FLAG_MANDATORY
                    | pw::spa::sys::SPA_POD_PROP_FLAG_DONT_FIXATE,
            ),
            value: pw::spa::pod::Value::Choice(pw::spa::pod::ChoiceValue::Long(
                pw::spa::utils::Choice(
                    pw::spa::utils::ChoiceFlags::empty(),
                    pw::spa::utils::ChoiceEnum::Enum {
                        default: alternatives[0],
                        alternatives,
                    },
                ),
            )),
        };
        pods.push(build_single_pipewire_format_pod(fmt_prop, Some(mod_prop))?);
    }

    // SHM 兜底格式 Pod（不携带 SPA_FORMAT_VIDEO_modifier）
    let shm_fmt_prop = pw::spa::pod::Property {
        key: pw::spa::param::format::FormatProperties::VideoFormat.as_raw(),
        flags: pw::spa::pod::PropertyFlags::empty(),
        value: pw::spa::pod::Value::Choice(pw::spa::pod::ChoiceValue::Id(pw::spa::utils::Choice(
            pw::spa::utils::ChoiceFlags::empty(),
            pw::spa::utils::ChoiceEnum::Enum {
                default: pw::spa::utils::Id(VideoFormat::BGRx.as_raw()),
                alternatives: vec![
                    pw::spa::utils::Id(VideoFormat::BGRx.as_raw()),
                    pw::spa::utils::Id(VideoFormat::BGRA.as_raw()),
                    pw::spa::utils::Id(VideoFormat::RGBx.as_raw()),
                    pw::spa::utils::Id(VideoFormat::RGBA.as_raw()),
                ],
            },
        ))),
    };
    pods.push(build_single_pipewire_format_pod(shm_fmt_prop, None)?);
    Ok(pods)
}

pub(super) fn build_pipewire_fixated_modifier_pod(
    format: VideoFormat,
    modifier: u64,
) -> Result<Vec<u8>, DesktopCaptureError> {
    let fmt_prop = pw::spa::pod::Property {
        key: pw::spa::param::format::FormatProperties::VideoFormat.as_raw(),
        flags: pw::spa::pod::PropertyFlags::empty(),
        value: pw::spa::pod::Value::Id(pw::spa::utils::Id(format.as_raw())),
    };
    let mod_prop = pw::spa::pod::Property {
        key: pw::spa::param::format::FormatProperties::VideoModifier.as_raw(),
        flags: pw::spa::pod::PropertyFlags::MANDATORY,
        value: pw::spa::pod::Value::Long(modifier as i64),
    };
    build_single_pipewire_format_pod(fmt_prop, Some(mod_prop))
}

/// 解析 PipeWire `param_changed(SPA_PARAM_Format)` 下发的格式 Pod，提取尺寸、像素格式、
/// 是否包含 `SPA_FORMAT_VIDEO_modifier` 以及协商出的真实 64-bit DRM modifier。
pub fn parse_pipewire_negotiated_format_pod(param: &Pod) -> Option<ParsedPipeWireVideoFormat> {
    let mut info = VideoInfoRaw::new();
    if info.parse(param).is_err() {
        return None;
    }
    let spa_format = info.format();
    let (vk_format, swap_rb) = map_spa_video_format_to_vk(spa_format)?;
    let size = info.size();

    let mut negotiated_modifier: Option<u64> = None;
    let mut needs_modifier_fixation = false;

    if let Ok((_, pw::spa::pod::Value::Object(obj))) =
        pw::spa::pod::deserialize::PodDeserializer::deserialize_any_from(param.as_bytes())
        && let Some(mod_prop) = obj
            .properties
            .iter()
            .find(|p| p.key == pw::spa::param::format::FormatProperties::VideoModifier.as_raw())
    {
        needs_modifier_fixation =
            (mod_prop.flags.bits() & pw::spa::sys::SPA_POD_PROP_FLAG_DONT_FIXATE) != 0;
        match &mod_prop.value {
            pw::spa::pod::Value::Long(m) => {
                negotiated_modifier = Some(*m as u64);
            }
            pw::spa::pod::Value::Choice(pw::spa::pod::ChoiceValue::Long(choice)) => {
                let picked = match &choice.1 {
                    pw::spa::utils::ChoiceEnum::None(v) => Some(*v),
                    pw::spa::utils::ChoiceEnum::Enum {
                        default,
                        alternatives,
                    } => alternatives.first().copied().or(Some(*default)),
                    pw::spa::utils::ChoiceEnum::Range { default, .. } => Some(*default),
                    pw::spa::utils::ChoiceEnum::Step { default, .. } => Some(*default),
                    pw::spa::utils::ChoiceEnum::Flags { default, .. } => Some(*default),
                };
                negotiated_modifier = picked.map(|v| v as u64);
            }
            _ => {}
        }
    }

    Some(ParsedPipeWireVideoFormat {
        spa_format,
        width: size.width,
        height: size.height,
        vk_format,
        swap_rb,
        negotiated_modifier,
        needs_modifier_fixation,
    })
}

/// 按是否协商出 `SPA_FORMAT_VIDEO_modifier` 构造精确的 `SPA_PARAM_Buffers` `dataType` 参数 Pod：
/// - `use_dmabuf == true`：精确请求 `1 << SPA_DATA_DmaBuf`；
/// - `use_dmabuf == false`：请求 `(1 << SPA_DATA_MemFd) | (1 << SPA_DATA_MemPtr)`。
pub fn build_pipewire_buffers_param_pod(use_dmabuf: bool) -> Result<Vec<u8>, DesktopCaptureError> {
    let data_types_mask = if use_dmabuf {
        1i32 << DataType::DmaBuf.as_raw()
    } else {
        (1i32 << DataType::MemFd.as_raw()) | (1i32 << DataType::MemPtr.as_raw())
    };
    let obj = pw::spa::pod::Object {
        type_: pw::spa::utils::SpaTypes::ObjectParamBuffers.as_raw(),
        id: pw::spa::param::ParamType::Buffers.as_raw(),
        properties: vec![pw::spa::pod::Property {
            key: pw::spa::sys::SPA_PARAM_BUFFERS_dataType,
            flags: pw::spa::pod::PropertyFlags::empty(),
            value: pw::spa::pod::Value::Choice(pw::spa::pod::ChoiceValue::Int(
                pw::spa::utils::Choice(
                    pw::spa::utils::ChoiceFlags::empty(),
                    pw::spa::utils::ChoiceEnum::Flags {
                        default: data_types_mask,
                        flags: vec![data_types_mask],
                    },
                ),
            )),
        }],
    };
    PodSerializer::serialize(
        io::Cursor::new(Vec::new()),
        &pw::spa::pod::Value::Object(obj),
    )
    .map(|(cursor, _)| cursor.into_inner())
    .map_err(|e| {
        DesktopCaptureError::PipeWire(format!(
            "failed to serialize PipeWire buffer param pod: {e:?}"
        ))
    })
}

/// Build a PipeWire `SPA_PARAM_Meta` Pod advertising support for `SPA_META_Cursor`.
pub fn build_pipewire_meta_cursor_param_pod() -> Result<Vec<u8>, DesktopCaptureError> {
    let min_size = (std::mem::size_of::<pw::spa::sys::spa_meta_cursor>()
        + std::mem::size_of::<pw::spa::sys::spa_meta_bitmap>()
        + 64 * 64 * 4) as i32;
    let max_size = (std::mem::size_of::<pw::spa::sys::spa_meta_cursor>()
        + std::mem::size_of::<pw::spa::sys::spa_meta_bitmap>()
        + 256 * 256 * 4) as i32;

    let obj = pw::spa::pod::Object {
        type_: pw::spa::utils::SpaTypes::ObjectParamMeta.as_raw(),
        id: pw::spa::param::ParamType::Meta.as_raw(),
        properties: vec![
            pw::spa::pod::Property {
                key: pw::spa::sys::SPA_PARAM_META_type,
                flags: pw::spa::pod::PropertyFlags::empty(),
                value: pw::spa::pod::Value::Id(pw::spa::utils::Id(pw::spa::sys::SPA_META_Cursor)),
            },
            pw::spa::pod::Property {
                key: pw::spa::sys::SPA_PARAM_META_size,
                flags: pw::spa::pod::PropertyFlags::empty(),
                value: pw::spa::pod::Value::Choice(pw::spa::pod::ChoiceValue::Int(
                    pw::spa::utils::Choice(
                        pw::spa::utils::ChoiceFlags::empty(),
                        pw::spa::utils::ChoiceEnum::Range {
                            default: min_size,
                            min: min_size,
                            max: max_size,
                        },
                    ),
                )),
            },
        ],
    };
    PodSerializer::serialize(
        io::Cursor::new(Vec::new()),
        &pw::spa::pod::Value::Object(obj),
    )
    .map(|(cursor, _)| cursor.into_inner())
    .map_err(|e| {
        DesktopCaptureError::PipeWire(format!(
            "failed to serialize PipeWire MetaCursor param pod: {e:?}"
        ))
    })
}

fn map_spa_cursor_bitmap_format(fmt: VideoFormat) -> Option<CursorPixelFormat> {
    match fmt {
        VideoFormat::BGRA | VideoFormat::BGRx => Some(CursorPixelFormat::BgraPremul),
        VideoFormat::RGBA | VideoFormat::RGBx => Some(CursorPixelFormat::RgbaPremul),
        _ => None,
    }
}

pub(super) fn is_pipewire_cursor_bitmap_fully_transparent(
    fmt: VideoFormat,
    width: u32,
    height: u32,
    stride_bytes: u32,
    data: &[u8],
) -> bool {
    if !matches!(fmt, VideoFormat::BGRA | VideoFormat::RGBA) {
        // BGRx / RGBx carry undefined X padding bytes and are always opaque.
        return false;
    }
    let row_bytes = (width as usize).saturating_mul(4);
    if row_bytes == 0 || height == 0 {
        return true;
    }
    let stride = (stride_bytes as usize).max(row_bytes);
    for row in 0..(height as usize) {
        let Some(start) = row.checked_mul(stride) else {
            break;
        };
        let end = start.saturating_add(row_bytes).min(data.len());
        if start >= end {
            break;
        }
        for px in data[start..end].as_chunks::<4>().0 {
            if px[3] != 0 {
                return false;
            }
        }
    }
    true
}

#[derive(Debug, Default)]
pub(crate) struct PipeWireCursorVisibilityTracker {
    visible: std::cell::Cell<Option<bool>>,
}

impl PipeWireCursorVisibilityTracker {
    pub(crate) fn process_meta_cursor(
        &self,
        cursor_meta: &pw::spa::buffer::meta::MetaCursor,
        output_size: Option<(u32, u32)>,
        observer: &CursorObserver,
    ) {
        // Per `<spa/buffer/meta.h>`: `spa_meta_cursor.id == 0` (`!is_valid()`) means
        // "there is no new cursor data" on this video frame — preserve prior visibility & position.
        if !cursor_meta.is_valid() {
            return;
        }
        let cursor_obs = decode_pipewire_meta_cursor(cursor_meta);
        let pos = output_size.and_then(|(width, height)| {
            if width > 0 && height > 0 {
                let p = cursor_meta.position();
                Some((p.x, p.y, width, height))
            } else {
                None
            }
        });
        self.process_frame(cursor_obs, pos, observer);
    }

    pub(crate) fn process_frame(
        &self,
        bitmap_obs: Option<CursorObservation>,
        position: Option<(i32, i32, u32, u32)>,
        observer: &CursorObserver,
    ) {
        match bitmap_obs {
            Some(CursorObservation::Hidden) => {
                if self.visible.get() != Some(false) {
                    self.visible.set(Some(false));
                    observer.notify(CursorObservation::Hidden);
                }
            }
            Some(CursorObservation::Bitmap(sample)) => {
                self.visible.set(Some(true));
                observer.notify(CursorObservation::Bitmap(sample));
            }
            Some(CursorObservation::Position { .. }) | None => {}
        }

        if self.visible.get() == Some(true)
            && let Some((x, y, output_width, output_height)) = position
            && output_width > 0
            && output_height > 0
        {
            observer.notify(CursorObservation::Position {
                x,
                y,
                output_width,
                output_height,
            });
        }
    }
}

pub(super) fn decode_pipewire_meta_cursor(
    cursor: &pw::spa::buffer::meta::MetaCursor,
) -> Option<CursorObservation> {
    // `<spa/buffer/meta.h>`:
    // - `cursor.id == 0` (`!cursor.is_valid()`) -> no new cursor data on this frame (`None`);
    // - `cursor.bitmap_offset == 0` (`cursor.bitmap().is_none()`) -> no new bitmap info (`None`);
    // - `bitmap.format == 0` (`!bitmap.is_valid()`) -> no new bitmap info (`None`);
    // - `bitmap.offset == 0` (`< sizeof(spa_meta_bitmap)`) -> no image data / invisible (`Hidden`).
    if !cursor.is_valid() {
        return None;
    }
    let bitmap = cursor.bitmap()?;
    if !bitmap.is_valid() {
        return None;
    }
    if (bitmap.offset() as usize) < std::mem::size_of::<pw::spa::sys::spa_meta_bitmap>() {
        return Some(CursorObservation::Hidden);
    }
    let size = bitmap.size();
    if size.width == 0 || size.height == 0 {
        return Some(CursorObservation::Hidden);
    }
    let Some(data) = bitmap.bitmap_data() else {
        return Some(CursorObservation::Hidden);
    };
    if data.is_empty() {
        return Some(CursorObservation::Hidden);
    }
    let spa_fmt = bitmap.format();
    let pixel_fmt = map_spa_cursor_bitmap_format(spa_fmt)?;
    let stride = bitmap.stride().unsigned_abs();
    if is_pipewire_cursor_bitmap_fully_transparent(spa_fmt, size.width, size.height, stride, data) {
        return Some(CursorObservation::Hidden);
    }
    let hotspot = cursor.hotspot();
    Some(CursorObservation::Bitmap(CursorBitmapSample {
        width: size.width,
        height: size.height,
        stride,
        hotspot_x: hotspot.x,
        hotspot_y: hotspot.y,
        format: pixel_fmt,
        pixels: data.to_vec(),
    }))
}

pub(super) fn dup_fd_cloexec(raw: RawFd) -> Option<OwnedFd> {
    if raw < 0 {
        return None;
    }
    let dup = unsafe { libc::fcntl(raw, libc::F_DUPFD_CLOEXEC, 0) };
    if dup < 0 {
        None
    } else {
        Some(unsafe { OwnedFd::from_raw_fd(dup) })
    }
}

const MAX_PIPEWIRE_DMABUF_CACHE_SLOTS: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct PipeWireDmaBufCacheKey {
    st_dev: u64,
    st_ino: u64,
    width: u32,
    height: u32,
    vk_format_raw: i32,
    modifier: u64,
    stride: u32,
    offset: u32,
}

fn dmabuf_inode_id(fd: RawFd) -> Option<(u64, u64)> {
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstat(fd, &raw mut stat) };
    if rc == 0 && stat.st_ino != 0 {
        Some((stat.st_dev, stat.st_ino))
    } else {
        None
    }
}

/// Tier 3 PipeWire DMA-BUF 导入槽位缓存：按 Linux DMA-BUF 底层 inode + 尺寸/格式/修饰符缓存
/// `VkImage` / `VkDeviceMemory` / `VkImageView`，在格式世代变化或停止时统一释放，消除每帧重复导入销毁。
pub(crate) struct PipeWireDmaBufSlotCache {
    ctx: Arc<VulkanGpuContext>,
    current_epoch: u64,
    entries: HashMap<PipeWireDmaBufCacheKey, Arc<ImportedExternalVkImage>>,
    insertion_order: VecDeque<PipeWireDmaBufCacheKey>,
}

impl PipeWireDmaBufSlotCache {
    pub(crate) fn new(ctx: Arc<VulkanGpuContext>) -> Self {
        Self {
            ctx,
            current_epoch: 0,
            entries: HashMap::new(),
            insertion_order: VecDeque::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn clear(&mut self) {
        if !self.entries.is_empty() {
            self.ctx.wait_graphics_compute_idle();
            self.entries.clear();
            self.insertion_order.clear();
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn get_or_import(
        &mut self,
        format_epoch: u64,
        fd: OwnedFd,
        width: u32,
        height: u32,
        vk_format: vk::Format,
        modifier: u64,
        stride: u32,
        offset: u32,
    ) -> Result<Arc<ImportedExternalVkImage>, DesktopCaptureError> {
        if format_epoch != self.current_epoch {
            self.clear();
            self.current_epoch = format_epoch;
        }
        let Some((st_dev, st_ino)) = dmabuf_inode_id(fd.as_raw_fd()) else {
            let imported = self
                .ctx
                .import_dmabuf_image(fd, width, height, vk_format, modifier, stride, offset)?;
            return Ok(Arc::new(imported));
        };
        let key = PipeWireDmaBufCacheKey {
            st_dev,
            st_ino,
            width,
            height,
            vk_format_raw: vk_format.as_raw(),
            modifier,
            stride,
            offset,
        };
        if let Some(cached) = self.entries.get(&key) {
            return Ok(Arc::clone(cached));
        }

        // 若单世代内槽位尺寸/格式发生变更（未触发 epoch 递增的异常情形），清空旧条目避免显存驻留。
        if let Some(existing_key) = self.insertion_order.front().copied()
            && (existing_key.width != width
                || existing_key.height != height
                || existing_key.vk_format_raw != vk_format.as_raw())
        {
            self.clear();
        }

        while self.entries.len() >= MAX_PIPEWIRE_DMABUF_CACHE_SLOTS {
            if let Some(oldest) = self.insertion_order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }

        let imported = Arc::new(
            self.ctx
                .import_dmabuf_image(fd, width, height, vk_format, modifier, stride, offset)?,
        );
        self.entries.insert(key, Arc::clone(&imported));
        self.insertion_order.push_back(key);
        Ok(imported)
    }
}

impl Drop for PipeWireDmaBufSlotCache {
    fn drop(&mut self) {
        self.clear();
    }
}
