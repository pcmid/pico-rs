use crate::error::ProtocolError;
use crate::messages::ClipboardUpdateEvent;

pub const MAX_CLIPBOARD_PAYLOAD_BYTES: usize = 1_000_000;

/// 标准 PNG 文件头 8 字节魔数（防止将未转码的 JPEG 等图像字节伪装成 `image/png` 发送）。
pub const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

/// 标准 JPEG 文件头 3 字节 SOI 魔数（用于校验头显入站 `image/jpeg` 剪贴板图片）。
pub const JPEG_SIGNATURE: [u8; 3] = [0xFF, 0xD8, 0xFF];

/// 校验字节流是否为真实 PNG 图像（以标准 8 字节 PNG 签名开头）。
pub fn is_valid_png_bytes(bytes: &[u8]) -> bool {
    bytes.starts_with(&PNG_SIGNATURE)
}

/// 校验字节流是否为真实 JPEG 图像（以标准 3 字节 SOI 魔数 `FF D8 FF` 开头）。
pub fn is_valid_jpeg_bytes(bytes: &[u8]) -> bool {
    bytes.starts_with(&JPEG_SIGNATURE)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ClipboardMimeKind {
    TextPlain,
    ApplicationRtf,
    TextHtml,
    ImageJpeg,
    ImagePng,
}

impl ClipboardMimeKind {
    pub const fn wire_mime(self) -> &'static str {
        match self {
            Self::ImagePng => "image/png",
            Self::ImageJpeg => "image/jpeg",
            Self::TextHtml => "text/html",
            Self::ApplicationRtf => "application/rtf",
            Self::TextPlain => "text/plain",
        }
    }

    pub const fn priority_rank(self) -> u8 {
        match self {
            Self::ImagePng => 5,
            Self::ImageJpeg => 4,
            Self::TextHtml => 3,
            Self::ApplicationRtf => 2,
            Self::TextPlain => 1,
        }
    }

    /// 识别本机外发（`PC -> HMD`）支持的剪贴板 MIME；对非 PNG 图像（如 `image/jpeg`、`image/webp`）返回 `None`，
    /// 避免将未转码的非 PNG 字节贴上 `"image/png"` 头发送给头显导致解码失败。
    pub fn try_from_os_mime(raw_mime: &str) -> Option<Self> {
        let base = raw_mime
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        match base.as_str() {
            "image/png" => Some(Self::ImagePng),
            "text/html" => Some(Self::TextHtml),
            "application/rtf" | "text/rtf" => Some(Self::ApplicationRtf),
            "text/plain" | "" => Some(Self::TextPlain),
            other if other.starts_with("image/") => None,
            _ => Some(Self::TextPlain),
        }
    }

    /// 识别头显入站（`HMD -> PC`）线缆剪贴板 MIME：同时接受官方支持的 `"image/png"` 与 `"image/jpeg"`。
    pub fn try_from_wire_mime(raw_mime: &str) -> Option<Self> {
        let base = raw_mime
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        match base.as_str() {
            "image/png" => Some(Self::ImagePng),
            "image/jpeg" | "image/jpg" => Some(Self::ImageJpeg),
            "text/html" => Some(Self::TextHtml),
            "application/rtf" | "text/rtf" => Some(Self::ApplicationRtf),
            "text/plain" | "" => Some(Self::TextPlain),
            other if other.starts_with("image/") => None,
            _ => Some(Self::TextPlain),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ClipboardFingerprint(pub u64);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawClipboardCandidate {
    pub raw_mime: String,
    pub plain_text: String,
    pub payload_bytes: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NormalizedClipboard {
    pub kind: ClipboardMimeKind,
    pub plain_text: String,
    pub data: Vec<u8>,
}

impl NormalizedClipboard {
    fn normalize_with_kind(
        kind: ClipboardMimeKind,
        plain_text: &str,
        payload_bytes: &[u8],
    ) -> Result<Self, ProtocolError> {
        let (norm_text, norm_data) = match kind {
            ClipboardMimeKind::ImagePng => {
                if !payload_bytes.is_empty() && !is_valid_png_bytes(payload_bytes) {
                    return Err(ProtocolError::InvalidClipboardPayload(
                        "image/png clipboard payload does not start with valid PNG signature",
                    ));
                }
                (String::new(), payload_bytes.to_vec())
            }
            ClipboardMimeKind::ImageJpeg => {
                if !payload_bytes.is_empty() && !is_valid_jpeg_bytes(payload_bytes) {
                    return Err(ProtocolError::InvalidClipboardPayload(
                        "image/jpeg clipboard payload does not start with valid JPEG signature",
                    ));
                }
                (String::new(), payload_bytes.to_vec())
            }
            ClipboardMimeKind::TextHtml | ClipboardMimeKind::ApplicationRtf => {
                (plain_text.to_owned(), payload_bytes.to_vec())
            }
            ClipboardMimeKind::TextPlain => {
                let text = if !plain_text.is_empty() || payload_bytes.is_empty() {
                    plain_text.to_owned()
                } else {
                    String::from_utf8_lossy(payload_bytes).into_owned()
                };
                (text, Vec::new())
            }
        };

        validate_clipboard_size(&norm_text, &norm_data)?;

        Ok(Self {
            kind,
            plain_text: norm_text,
            data: norm_data,
        })
    }

    /// 归一化本机剪贴板候选内容（`PC -> HMD` 外发路径：严格拒绝非 PNG 图像，不将 JPEG 伪装成 PNG）。
    pub fn normalize(
        raw_mime: &str,
        plain_text: &str,
        payload_bytes: &[u8],
    ) -> Result<Self, ProtocolError> {
        let kind = ClipboardMimeKind::try_from_os_mime(raw_mime).ok_or(
            ProtocolError::InvalidClipboardPayload(
                "unsupported non-PNG image MIME cannot be sent as image/png without transcoding",
            ),
        )?;
        Self::normalize_with_kind(kind, plain_text, payload_bytes)
    }

    pub fn select_preferred(
        candidates: &[RawClipboardCandidate],
    ) -> Result<Option<Self>, ProtocolError> {
        let mut supported: Vec<(&RawClipboardCandidate, ClipboardMimeKind)> = candidates
            .iter()
            .filter_map(|c| {
                let kind = ClipboardMimeKind::try_from_os_mime(&c.raw_mime)?;
                if kind == ClipboardMimeKind::ImagePng
                    && !c.payload_bytes.is_empty()
                    && !is_valid_png_bytes(&c.payload_bytes)
                {
                    return None;
                }
                Some((c, kind))
            })
            .collect();
        supported.sort_by_key(|(_, kind)| std::cmp::Reverse(kind.priority_rank()));
        match supported.first() {
            Some((c, _)) => Self::normalize(&c.raw_mime, &c.plain_text, &c.payload_bytes).map(Some),
            None => Ok(None),
        }
    }

    /// 解析头显入站（`HMD -> PC`）剪贴板事件：同时接受经魔数校验的 `image/png` 与 `image/jpeg`。
    pub fn from_wire_event(ev: &ClipboardUpdateEvent) -> Result<Self, ProtocolError> {
        validate_clipboard_size(&ev.text, &ev.data)?;
        let kind = ClipboardMimeKind::try_from_wire_mime(&ev.mime_type).ok_or(
            ProtocolError::InvalidClipboardPayload("unsupported inbound clipboard image MIME"),
        )?;
        Self::normalize_with_kind(kind, &ev.text, &ev.data)
    }

    pub fn to_wire_event(&self) -> Result<ClipboardUpdateEvent, ProtocolError> {
        validate_clipboard_size(&self.plain_text, &self.data)?;
        Ok(ClipboardUpdateEvent {
            index: 0,
            mime_type: self.kind.wire_mime().to_owned(),
            text: self.plain_text.clone(),
            data: self.data.clone(),
        })
    }

    pub fn fingerprint(&self) -> ClipboardFingerprint {
        const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
        const FNV_PRIME: u64 = 0x0100_0000_01b3;

        let mut hash = FNV_OFFSET;
        for &b in self.kind.wire_mime().as_bytes() {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(FNV_PRIME);
        }
        hash ^= 0xFF;
        hash = hash.wrapping_mul(FNV_PRIME);
        for &b in self.plain_text.as_bytes() {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(FNV_PRIME);
        }
        hash ^= 0xFE;
        hash = hash.wrapping_mul(FNV_PRIME);
        for &b in &self.data {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(FNV_PRIME);
        }
        ClipboardFingerprint(hash)
    }

    pub fn content_eq(&self, other: &Self) -> bool {
        self.kind == other.kind && self.plain_text == other.plain_text && self.data == other.data
    }
}

fn validate_clipboard_size(text: &str, data: &[u8]) -> Result<(), ProtocolError> {
    if text.len() >= MAX_CLIPBOARD_PAYLOAD_BYTES {
        return Err(ProtocolError::ClipboardTooLarge {
            len: text.len(),
            max: MAX_CLIPBOARD_PAYLOAD_BYTES,
        });
    }
    if data.len() >= MAX_CLIPBOARD_PAYLOAD_BYTES {
        return Err(ProtocolError::ClipboardTooLarge {
            len: data.len(),
            max: MAX_CLIPBOARD_PAYLOAD_BYTES,
        });
    }
    Ok(())
}
