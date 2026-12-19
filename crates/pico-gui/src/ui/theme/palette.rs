use std::sync::Arc;

use gpui_kit::component::{ActiveTheme as _, IconName};
use gpui_kit::*;
use pico_ipc::control::DiagnosticLogLevel;

/// OpenType 等宽数字特性（`tnum`），避免实时刷新指标数值、位姿与时间戳横向抖动。
pub fn tabular_nums_features() -> FontFeatures {
    FontFeatures(Arc::new(vec![("tnum".to_owned(), 1)]))
}

/// 原生 Windows PICO Connect v20.6.7.8 视觉主题 Token（默认启用浅色白卡语义）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NativePalette {
    pub window_bg: Hsla,
    pub sidebar_bg: Hsla,
    pub main_bg: Hsla,
    pub card_bg: Hsla,
    pub card_border: Hsla,
    pub divider: Hsla,
    pub nav_active_bg: Hsla,
    pub nav_hover_bg: Hsla,
    pub segmented_track_bg: Hsla,
    pub segmented_active_bg: Hsla,
    pub text_primary: Hsla,
    pub text_secondary: Hsla,
    pub text_tertiary: Hsla,
    pub primary_pill_bg: Hsla,
    pub primary_pill_hover: Hsla,
    pub primary_pill_fg: Hsla,
    pub secondary_pill_bg: Hsla,
    pub secondary_pill_hover: Hsla,
    pub secondary_pill_fg: Hsla,
    pub switch_blue: Hsla,
    pub link_blue: Hsla,
    pub battery_ok: Hsla,
    pub battery_low: Hsla,
    pub battery_empty: Hsla,
    pub disconnect_bg: Hsla,
    pub disconnect_hover_bg: Hsla,
    pub disconnect_fg: Hsla,
    pub modal_backdrop: Hsla,
    pub modal_surface: Hsla,
    pub toast_ok_bg: Hsla,
    pub toast_ok_fg: Hsla,
    pub toast_ok_border: Hsla,
    pub toast_err_bg: Hsla,
    pub toast_err_fg: Hsla,
    pub toast_err_border: Hsla,
}

impl NativePalette {
    /// 原生 Windows 浅色白卡语义配色（默认启用）。
    pub fn light() -> Self {
        Self {
            window_bg: srgb_hex(0xEBEBEB),
            sidebar_bg: srgb_hex(0xF5F6F8),
            main_bg: srgb_hex(0xFAFAFB),
            card_bg: srgb_hex(0xFFFFFF),
            card_border: srgb_hex(0xEAECEF),
            divider: srgb_hex(0xECEEF1),
            nav_active_bg: srgb_hex(0xEAECEF),
            nav_hover_bg: srgb_hex(0xF0F1F4),
            segmented_track_bg: srgb_hex(0xEFEFF2),
            segmented_active_bg: srgb_hex(0xFFFFFF),
            text_primary: srgb_hex(0x1F1F1F),
            text_secondary: srgb_hex(0x4E535A),
            text_tertiary: srgb_hex(0x636871),
            primary_pill_bg: srgb_hex(0x282828),
            primary_pill_hover: srgb_hex(0x3D3D3D),
            primary_pill_fg: srgb_hex(0xFFFFFF),
            secondary_pill_bg: srgb_hex(0xEAECEF),
            secondary_pill_hover: srgb_hex(0xDFE2E8),
            secondary_pill_fg: srgb_hex(0x18181B),
            switch_blue: srgb_hex(0x3D8BFF),
            link_blue: srgb_hex(0x1D63DC),
            battery_ok: srgb_hex(0x08CB6D),
            battery_low: srgb_hex(0xFF5752),
            battery_empty: srgb_hex(0xD9DCE0),
            disconnect_bg: srgb_hex(0xEFEFF2),
            disconnect_hover_bg: srgb_hex(0xFEE2E2),
            disconnect_fg: srgb_hex(0xC81E1E),
            modal_backdrop: Hsla::from(Rgba {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.32,
            }),
            modal_surface: srgb_hex(0xFFFFFF),
            toast_ok_bg: srgb_hex(0xDCFCE7),
            toast_ok_fg: srgb_hex(0x14532D),
            toast_ok_border: srgb_hex(0x15803D),
            toast_err_bg: srgb_hex(0xFEE2E2),
            toast_err_fg: srgb_hex(0x7F1D1D),
            toast_err_border: srgb_hex(0xDC2626),
        }
    }

    pub fn current() -> Self {
        Self::light()
    }

    /// 返回指定原生按钮类型在当前主题下的完整状态实色定义（静止/悬停/按下全部 `alpha = 1.0`）。
    pub fn button_colors(self, kind: NativeButtonKind) -> NativeButtonColors {
        match kind {
            NativeButtonKind::Primary => NativeButtonColors {
                idle_bg: self.primary_pill_bg,
                idle_fg: self.primary_pill_fg,
                idle_border: self.primary_pill_bg,
                hover_bg: self.primary_pill_hover,
                hover_fg: self.primary_pill_fg,
                hover_border: self.primary_pill_hover,
                active_bg: srgb_hex(0x1B1B1B),
                active_fg: self.primary_pill_fg,
                active_border: srgb_hex(0x1B1B1B),
                // 禁用态采用清晰柔和的中灰实底 + 纯白字（对比度 > 4.8:1），确保倒计时/处理中文案清晰可读
                disabled_bg: srgb_hex(0x6B7280),
                disabled_fg: self.primary_pill_fg,
                disabled_border: srgb_hex(0x6B7280),
                disabled_opacity: 1.0,
            },
            NativeButtonKind::Secondary => NativeButtonColors {
                idle_bg: self.secondary_pill_bg,
                idle_fg: self.secondary_pill_fg,
                idle_border: srgb_hex(0xD6D9E0),
                hover_bg: self.secondary_pill_hover,
                hover_fg: self.secondary_pill_fg,
                hover_border: srgb_hex(0xC8CDD6),
                active_bg: srgb_hex(0xD2D6DE),
                active_fg: self.secondary_pill_fg,
                active_border: srgb_hex(0xB8BEC9),
                disabled_bg: self.secondary_pill_bg,
                disabled_fg: self.secondary_pill_fg,
                disabled_border: srgb_hex(0xD6D9E0),
                disabled_opacity: 0.4,
            },
            NativeButtonKind::Disconnect => NativeButtonColors {
                idle_bg: self.disconnect_bg,
                idle_fg: self.disconnect_fg,
                idle_border: srgb_hex(0xD8DCE3),
                hover_bg: self.disconnect_hover_bg,
                hover_fg: srgb_hex(0xB91C1C),
                hover_border: srgb_hex(0xFCA5A5),
                active_bg: srgb_hex(0xFECACA),
                active_fg: srgb_hex(0x991B1B),
                active_border: srgb_hex(0xF87171),
                disabled_bg: self.disconnect_bg,
                disabled_fg: self.disconnect_fg,
                disabled_border: srgb_hex(0xD8DCE3),
                disabled_opacity: 0.4,
            },
        }
    }
}

/// 三类原生实色胶囊按钮类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeButtonKind {
    Primary,
    Secondary,
    Disconnect,
}

impl NativeButtonKind {
    pub const ALL: [Self; 3] = [Self::Primary, Self::Secondary, Self::Disconnect];
}

/// 单个原生按钮在静止态（idle）、悬停态（hover）、按下态（active）与禁用态（disabled）下的
/// 真实渲染配色定义。静止态/悬停态/按下态填充色均为 `alpha = 1.0` 实色，不经过
/// `gpui-component` 的 `ButtonCustomVariant` 20% 透明混合路径。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NativeButtonColors {
    pub idle_bg: Hsla,
    pub idle_fg: Hsla,
    pub idle_border: Hsla,
    pub hover_bg: Hsla,
    pub hover_fg: Hsla,
    pub hover_border: Hsla,
    pub active_bg: Hsla,
    pub active_fg: Hsla,
    pub active_border: Hsla,
    pub disabled_bg: Hsla,
    pub disabled_fg: Hsla,
    pub disabled_border: Hsla,
    pub disabled_opacity: f32,
}

/// `NativeButton::render` 依据 `disabled` / `loading` / `open || selected` 解析出的各状态前背景。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NativeButtonVisualState {
    pub interactive: bool,
    pub base_bg: Hsla,
    pub base_fg: Hsla,
    pub base_border: Hsla,
    pub hover_override: Option<(Hsla, Hsla, Hsla)>,
    pub active_override: Option<(Hsla, Hsla, Hsla)>,
    pub opacity: Option<f32>,
}

impl NativeButtonColors {
    /// 纯函数解析按钮当前的基础/悬停/按下前背景与透明度：
    /// - `disabled`：不可交互，使用 `disabled_*` 与单层 `disabled_opacity`（< 1.0 时生效），无悬停/按下覆盖；
    /// - `loading`：不可交互，保持常规前背景并柔和降透（0.85），无悬停/按下覆盖；
    /// - `open_or_selected`（如下拉框展开）：保持 `active_*`，且 `hover_override = None` 防止悬停覆盖已展开态；
    /// - 正常静止态：基础为 `idle_*`，悬停为 `hover_*`，按下为 `active_*`。
    pub fn resolve_visual_state(
        self,
        disabled: bool,
        loading: bool,
        open_or_selected: bool,
    ) -> NativeButtonVisualState {
        let interactive = !disabled && !loading;
        let (base_bg, base_fg, base_border) = if disabled {
            (self.disabled_bg, self.disabled_fg, self.disabled_border)
        } else if open_or_selected {
            (self.active_bg, self.active_fg, self.active_border)
        } else {
            (self.idle_bg, self.idle_fg, self.idle_border)
        };
        let hover_override = if interactive && !open_or_selected {
            Some((self.hover_bg, self.hover_fg, self.hover_border))
        } else {
            None
        };
        let active_override =
            interactive.then_some((self.active_bg, self.active_fg, self.active_border));
        let opacity = if disabled {
            (self.disabled_opacity < 0.999).then_some(self.disabled_opacity)
        } else if loading {
            Some(0.85)
        } else {
            None
        };
        NativeButtonVisualState {
            interactive,
            base_bg,
            base_fg,
            base_border,
            hover_override,
            active_override,
            opacity,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusTone {
    Neutral,
    Info,
    Success,
    Warning,
    Danger,
}

/// 单个状态语义色组（高对比度实色前景、柔和实色底色与清晰边框，避免透明叠加导致对比度坍塌）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ToneColors {
    pub bg: Hsla,
    pub fg: Hsla,
    pub border: Hsla,
}

/// 按亮/暗模式划分的高对比度语义调色板（确保各类文字在所有容器底色上满足 WCAG 2.1 >= 5.5:1）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SemanticPalette {
    pub neutral: ToneColors,
    pub info: ToneColors,
    pub success: ToneColors,
    pub warning: ToneColors,
    pub danger: ToneColors,
    pub secondary_text: Hsla,
    pub log_error: Hsla,
    pub log_warn: Hsla,
    pub log_info: Hsla,
    pub log_debug: Hsla,
    pub log_trace: Hsla,
}

#[inline]
pub fn srgb_hex(hex: u32) -> Hsla {
    rgb(hex).into()
}

/// 按标准 source-over 将半透明前景色合成到不透明底色上，返回实际渲染像素色。
pub fn composite_over(fg: Rgba, bg: Rgba) -> Rgba {
    let a = fg.a.clamp(0.0, 1.0);
    Rgba {
        r: fg.r * a + bg.r * (1.0 - a),
        g: fg.g * a + bg.g * (1.0 - a),
        b: fg.b * a + bg.b * (1.0 - a),
        a: 1.0,
    }
}

/// 按 WCAG 2.1 标准将 sRGB 通道转换至线性光并计算相对亮度 `L ∈ [0, 1]`。
pub fn relative_luminance(color: Rgba) -> f64 {
    fn channel_to_linear(c: f32) -> f64 {
        let c = f64::from(c.clamp(0.0, 1.0));
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    }

    let r = channel_to_linear(color.r);
    let g = channel_to_linear(color.g);
    let b = channel_to_linear(color.b);
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

/// 计算前景与背景的 WCAG 2.1 对比度比值（若前景带透明通道则先合成在背景上）。
pub fn wcag_contrast_ratio(fg: Hsla, bg: Hsla) -> f64 {
    let bg_rgb = bg.to_rgb();
    let fg_rgb = fg.to_rgb();
    let effective_fg = if fg_rgb.a < 1.0 {
        composite_over(fg_rgb, bg_rgb)
    } else {
        fg_rgb
    };
    let l1 = relative_luminance(effective_fg);
    let l2 = relative_luminance(bg_rgb);
    let (lighter, darker) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
    (lighter + 0.05) / (darker + 0.05)
}

/// 根据背景相对亮度判断当前表面是否属于暗色背景。
pub fn is_dark_background(bg: Hsla) -> bool {
    relative_luminance(bg.to_rgb()) < 0.25
}

/// 综合主题模式标记与背景相对亮度判定当前是否为暗色主题。
pub fn is_dark_theme(cx: &App) -> bool {
    let theme = cx.theme();
    theme.mode.is_dark() || is_dark_background(theme.background)
}

impl SemanticPalette {
    pub fn for_mode(is_dark: bool) -> Self {
        if is_dark {
            Self {
                neutral: ToneColors {
                    bg: srgb_hex(0x1E293B),
                    fg: srgb_hex(0xE2E8F0),
                    border: srgb_hex(0x94A3B8),
                },
                info: ToneColors {
                    bg: srgb_hex(0x082F49),
                    fg: srgb_hex(0xBAE6FD),
                    border: srgb_hex(0x38BDF8),
                },
                success: ToneColors {
                    bg: srgb_hex(0x052E16),
                    fg: srgb_hex(0xBBF7D0),
                    border: srgb_hex(0x4ADE80),
                },
                warning: ToneColors {
                    bg: srgb_hex(0x451A03),
                    fg: srgb_hex(0xFDE68A),
                    border: srgb_hex(0xF59E0B),
                },
                danger: ToneColors {
                    bg: srgb_hex(0x450A0A),
                    fg: srgb_hex(0xFECACA),
                    border: srgb_hex(0xF87171),
                },
                secondary_text: srgb_hex(0x94A3B8),
                log_error: srgb_hex(0xFECACA),
                log_warn: srgb_hex(0xFDE68A),
                log_info: srgb_hex(0xBAE6FD),
                log_debug: srgb_hex(0xBFDBFE),
                log_trace: srgb_hex(0xCBD5E1),
            }
        } else {
            Self {
                neutral: ToneColors {
                    bg: srgb_hex(0xF1F5F9),
                    fg: srgb_hex(0x334155),
                    border: srgb_hex(0x64748B),
                },
                info: ToneColors {
                    bg: srgb_hex(0xE0F2FE),
                    fg: srgb_hex(0x0C4A6E),
                    border: srgb_hex(0x0284C7),
                },
                success: ToneColors {
                    bg: srgb_hex(0xDCFCE7),
                    fg: srgb_hex(0x14532D),
                    border: srgb_hex(0x15803D),
                },
                warning: ToneColors {
                    bg: srgb_hex(0xFEF3C7),
                    fg: srgb_hex(0x78350F),
                    border: srgb_hex(0xB45309),
                },
                danger: ToneColors {
                    bg: srgb_hex(0xFEE2E2),
                    fg: srgb_hex(0x7F1D1D),
                    border: srgb_hex(0xDC2626),
                },
                secondary_text: srgb_hex(0x475569),
                log_error: srgb_hex(0x7F1D1D),
                log_warn: srgb_hex(0x78350F),
                log_info: srgb_hex(0x0C4A6E),
                log_debug: srgb_hex(0x1E3A8A),
                log_trace: srgb_hex(0x334155),
            }
        }
    }

    pub fn for_app(cx: &App) -> Self {
        Self::for_mode(is_dark_theme(cx))
    }

    pub const fn tone(self, tone: StatusTone) -> ToneColors {
        match tone {
            StatusTone::Neutral => self.neutral,
            StatusTone::Info => self.info,
            StatusTone::Success => self.success,
            StatusTone::Warning => self.warning,
            StatusTone::Danger => self.danger,
        }
    }

    pub const fn log_level_fg(self, level: DiagnosticLogLevel) -> Hsla {
        match level {
            DiagnosticLogLevel::Error => self.log_error,
            DiagnosticLogLevel::Warn => self.log_warn,
            DiagnosticLogLevel::Info => self.log_info,
            DiagnosticLogLevel::Debug => self.log_debug,
            DiagnosticLogLevel::Trace => self.log_trace,
        }
    }
}

impl StatusTone {
    pub const ALL: [Self; 5] = [
        Self::Neutral,
        Self::Info,
        Self::Success,
        Self::Warning,
        Self::Danger,
    ];

    pub fn colors_for_mode(self, is_dark: bool) -> (Hsla, Hsla, Hsla) {
        let tone = SemanticPalette::for_mode(is_dark).tone(self);
        (tone.bg, tone.fg, tone.border)
    }

    pub fn colors(self, cx: &App) -> (Hsla, Hsla, Hsla) {
        self.colors_for_mode(is_dark_theme(cx))
    }

    pub fn text_color(self, cx: &App) -> Hsla {
        self.colors(cx).1
    }

    pub(super) fn icon_name(self) -> IconName {
        match self {
            Self::Neutral | Self::Info => IconName::Info,
            Self::Success => IconName::CircleCheck,
            Self::Warning => IconName::TriangleAlert,
            Self::Danger => IconName::CircleX,
        }
    }
}

pub fn log_level_text_color(level: DiagnosticLogLevel, cx: &App) -> Hsla {
    SemanticPalette::for_app(cx).log_level_fg(level)
}
