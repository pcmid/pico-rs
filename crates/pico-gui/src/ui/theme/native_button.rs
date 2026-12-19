use std::rc::Rc;

use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Icon, Selectable, Sizable as _, Size, StyledExt as _, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::palette::{NativeButtonColors, NativeButtonKind, NativePalette};

type NativeButtonClickHandler = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

/// 自研实色胶囊/圆角按钮元素（基于 GPUI 原生 `Stateful<Div>`），绕开 `gpui-component 1.0.0`
/// `ButtonCustomVariant` 将未悬停静止态填充色经 `mix_oklab(transparent, 0.2)` 压至 20% 透明度
/// 以及 `ButtonVariant::Primary::disabled` 将禁用态压至 15% 透明底色的限制。
///
/// 完整支持：静止/悬停/按下实色反馈、禁用态弱化与点击拦截、加载态 `Spinner`、图标与自定义子节点、
/// `Tooltip` 提示，以及 `Selectable`（可直接作为 `Popover::trigger` 下拉触发器）。
#[derive(IntoElement)]
pub struct NativeButton {
    id: ElementId,
    colors: NativeButtonColors,
    label: Option<SharedString>,
    icon: Option<Icon>,
    children: Vec<AnyElement>,
    style: StyleRefinement,
    xsmall: bool,
    disabled: bool,
    loading: bool,
    selected: bool,
    open: bool,
    tooltip: Option<SharedString>,
    on_click: Option<NativeButtonClickHandler>,
}

impl NativeButton {
    pub fn new(id: impl Into<ElementId>, kind: NativeButtonKind, p: NativePalette) -> Self {
        Self {
            id: id.into(),
            colors: p.button_colors(kind),
            label: None,
            icon: None,
            children: Vec::new(),
            style: StyleRefinement::default(),
            xsmall: false,
            disabled: false,
            loading: false,
            selected: false,
            open: false,
            tooltip: None,
            on_click: None,
        }
    }

    pub fn colors(&self) -> NativeButtonColors {
        self.colors
    }

    pub fn xsmall(mut self) -> Self {
        self.xsmall = true;
        self
    }

    pub fn label(mut self, label: impl Into<SharedString>) -> Self {
        self.label = Some(label.into());
        self
    }

    pub fn icon(mut self, icon: Icon) -> Self {
        self.icon = Some(icon);
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    pub fn loading(mut self, loading: bool) -> Self {
        self.loading = loading;
        self
    }

    pub fn tooltip(mut self, tooltip: impl Into<SharedString>) -> Self {
        self.tooltip = Some(tooltip.into());
        self
    }

    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Rc::new(handler));
        self
    }
}

impl Styled for NativeButton {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

impl ParentElement for NativeButton {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements);
    }
}

impl Selectable for NativeButton {
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    fn is_selected(&self) -> bool {
        self.selected
    }

    fn open(mut self, open: bool) -> Self {
        self.open = open;
        self
    }

    fn is_open(&self) -> bool {
        self.open
    }
}

impl RenderOnce for NativeButton {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let open_or_selected = self.open || self.selected;
        let vis = self
            .colors
            .resolve_visual_state(self.disabled, self.loading, open_or_selected);
        let interactive = vis.interactive;
        let spinner_size = if self.xsmall {
            Size::XSmall
        } else {
            Size::Small
        };
        let icon_only = self.icon.is_some() && self.label.is_none() && self.children.is_empty();

        h_flex()
            .id(self.id)
            .role(Role::Button)
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .whitespace_nowrap()
            .font_weight(FontWeight::MEDIUM)
            .when(self.xsmall && icon_only, |d| d.size(px(28.)).text_xs())
            .when(self.xsmall && !icon_only, |d| {
                d.h(px(28.)).px_2p5().gap_1().text_xs()
            })
            .when(!self.xsmall && icon_only, |d| d.size(px(36.)).text_sm())
            .when(!self.xsmall && !icon_only, |d| {
                d.h(px(36.)).px_4().gap_2().text_sm()
            })
            .rounded_full()
            .border_1()
            .border_color(vis.base_border)
            .bg(vis.base_bg)
            .text_color(vis.base_fg)
            .when(self.disabled, |d| d.cursor_not_allowed())
            .when(self.loading && !self.disabled, |d| d.cursor_default())
            .when_some(vis.opacity, |d, alpha| d.opacity(alpha))
            .when(interactive, |d| {
                d.cursor_pointer().when_some(
                    vis.active_override,
                    |d, (active_bg, active_fg, active_border)| {
                        d.active(move |s| {
                            s.bg(active_bg)
                                .border_color(active_border)
                                .text_color(active_fg)
                        })
                    },
                )
            })
            // 始终注册 `.hover(...)` 以确保 GPUI 在指针移出或状态切换后及时刷新缓存的 hover_state；
            // 仅在可交互且非 open/selected 时覆写悬停配色，避免覆盖已展开下拉按钮的 active_bg。
            .hover(move |s| {
                if let Some((hover_bg, hover_fg, hover_border)) = vis.hover_override {
                    s.bg(hover_bg)
                        .border_color(hover_border)
                        .text_color(hover_fg)
                } else {
                    s
                }
            })
            .refine_style(&self.style)
            .when(interactive, |d| {
                d.on_mouse_down(MouseButton::Left, |_, window, _| {
                    window.prevent_default();
                })
                .when_some(self.on_click, |d, handler| {
                    d.on_click(move |event, window, cx| handler(event, window, cx))
                })
            })
            .when(!interactive, |d| {
                d.on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(|_, _, cx| {
                    cx.stop_propagation();
                })
            })
            .when_some(self.tooltip, |d, tip| {
                d.tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
            })
            .when(self.loading, |d| {
                d.child(Spinner::new().with_size(spinner_size).color(vis.base_fg))
            })
            .when(!self.loading, |d| {
                // 不硬编码 `.text_color(...)`，让图标与文字直接继承外层 `h_flex()` 的 `fg` / `hover_fg` / `active_fg`
                d.when_some(self.icon, |d, icon| d.child(icon))
            })
            .when_some(self.label, |d, label| {
                d.child(div().min_w_0().whitespace_nowrap().truncate().child(label))
            })
            .children(self.children)
    }
}

/// 原生深炭黑 `#282828` 实色主行动胶囊按钮（未悬停静止态即 100% 实色）。
pub fn native_primary_button(id: impl Into<ElementId>, p: NativePalette) -> NativeButton {
    NativeButton::new(id, NativeButtonKind::Primary, p)
}

/// 原生浅灰实色次要/取消/重置胶囊按钮（未悬停静止态在纯白底上清晰可辨）。
pub fn native_secondary_button(id: impl Into<ElementId>, p: NativePalette) -> NativeButton {
    NativeButton::new(id, NativeButtonKind::Secondary, p)
}

/// 原生红字实底断开/危险确认胶囊按钮（未悬停静止态红字与浅灰实底对比清晰）。
pub fn native_disconnect_button(id: impl Into<ElementId>, p: NativePalette) -> NativeButton {
    NativeButton::new(id, NativeButtonKind::Disconnect, p)
}
