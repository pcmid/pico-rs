//! 100% 自研极简几何线框矢量图标（绝不复制任何 PICO 专有图片、SVG 或字体素材）。

use gpui_kit::component::Icon;
use gpui_kit::{Hsla, Pixels, Styled as _};

/// 72×72 电脑显示器几何线框图（用于设备页等待接入主视觉）。
pub const COMPUTER_WIREFRAME_SVG: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 72 72" fill="none">
  <rect x="8" y="13" width="56" height="36" rx="5" stroke="currentColor" stroke-width="2.5"/>
  <rect x="13" y="18" width="46" height="26" rx="2" stroke="currentColor" stroke-width="1.5" stroke-opacity="0.45"/>
  <path d="M29 49L26 59H46L43 49" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round"/>
  <path d="M21 59H51" stroke="currentColor" stroke-width="2.5" stroke-linecap="round"/>
</svg>"##;

/// 72×72 VR 一体机头显几何线框图（用于等待接入与已连接主视觉）。
pub const HEADSET_WIREFRAME_SVG: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 72 72" fill="none">
  <rect x="10" y="21" width="52" height="30" rx="11" stroke="currentColor" stroke-width="2.5"/>
  <path d="M10 31H6C4.9 31 4 31.9 4 33V39C4 40.1 4.9 41 6 41H10" stroke="currentColor" stroke-width="2.2" stroke-linecap="round"/>
  <path d="M62 31H66C67.1 31 68 31.9 68 33V39C68 40.1 67.1 41 66 41H62" stroke="currentColor" stroke-width="2.2" stroke-linecap="round"/>
  <path d="M28 51C29.5 46.5 32.5 44.5 36 44.5C39.5 44.5 42.5 46.5 44 51" stroke="currentColor" stroke-width="2.2" stroke-linecap="round"/>
  <rect x="18" y="28" width="36" height="12" rx="6" stroke="currentColor" stroke-width="1.6" stroke-opacity="0.45"/>
</svg>"##;

/// 左手柄几何线框图（用于已连接页三设备电量区）。
pub const LEFT_CONTROLLER_SVG: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 60 60" fill="none">
  <circle cx="29" cy="20" r="11" stroke="currentColor" stroke-width="2.3"/>
  <circle cx="29" cy="20" r="4" stroke="currentColor" stroke-width="1.6" stroke-opacity="0.5"/>
  <path d="M24 30L21 48C20.7 50.2 22.4 52 24.6 52H31.5C33.5 52 35.1 50.4 35.1 48.4V31" stroke="currentColor" stroke-width="2.3" stroke-linecap="round" stroke-linejoin="round"/>
  <path d="M26 39H31" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/>
</svg>"##;

/// 右手柄几何线框图（用于已连接页三设备电量区）。
pub const RIGHT_CONTROLLER_SVG: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 60 60" fill="none">
  <circle cx="31" cy="20" r="11" stroke="currentColor" stroke-width="2.3"/>
  <circle cx="31" cy="20" r="4" stroke="currentColor" stroke-width="1.6" stroke-opacity="0.5"/>
  <path d="M36 30L39 48C39.3 50.2 37.6 52 35.4 52H28.5C26.5 52 24.9 50.4 24.9 48.4V31" stroke="currentColor" stroke-width="2.3" stroke-linecap="round" stroke-linejoin="round"/>
  <path d="M29 39H34" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/>
</svg>"##;

/// 24×24 免登录访客几何头像图标（用于左栏底部访客状态栏）。
pub const GUEST_AVATAR_SVG: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none">
  <circle cx="12" cy="12" r="10.5" stroke="currentColor" stroke-width="1.6"/>
  <circle cx="12" cy="9.2" r="3.2" stroke="currentColor" stroke-width="1.6"/>
  <path d="M6.5 18.6C7.6 15.8 9.6 14.5 12 14.5C14.4 14.5 16.4 15.8 17.5 18.6" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/>
</svg>"##;

/// Wi-Fi 连接卡片图标。
pub const WIFI_CARD_SVG: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none">
  <path d="M3.5 9.2C8.3 4.8 15.7 4.8 20.5 9.2" stroke="currentColor" stroke-width="2" stroke-linecap="round"/>
  <path d="M6.8 12.8C9.8 10 14.2 10 17.2 12.8" stroke="currentColor" stroke-width="2" stroke-linecap="round"/>
  <path d="M10 16.3C11.2 15.2 12.8 15.2 14 16.3" stroke="currentColor" stroke-width="2" stroke-linecap="round"/>
  <circle cx="12" cy="19.2" r="1.4" fill="currentColor"/>
</svg>"##;

/// DP 直连卡片图标。
pub const DP_CARD_SVG: &[u8] =
    br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none">
  <path d="M4 7H17L20 10V17H4V7Z" stroke="currentColor" stroke-width="1.9" stroke-linejoin="round"/>
  <path d="M8 11H16" stroke="currentColor" stroke-width="1.9" stroke-linecap="round"/>
  <path d="M8 14H13" stroke="currentColor" stroke-width="1.9" stroke-linecap="round"/>
</svg>"##;

/// USB 连接卡片图标。
pub const USB_CARD_SVG: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none">
  <path d="M12 4V19" stroke="currentColor" stroke-width="1.9" stroke-linecap="round"/>
  <path d="M9.5 6.5L12 4L14.5 6.5" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"/>
  <path d="M12 15L8 12V9.5" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>
  <path d="M12 13L16 10.5V8.5" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>
  <circle cx="8" cy="8.5" r="1.3" fill="currentColor"/>
  <rect x="14.7" y="7" width="2.6" height="2.6" rx="0.5" fill="currentColor"/>
  <circle cx="12" cy="19.2" r="1.8" fill="currentColor"/>
</svg>"##;

/// 顶部自定义窗口栏「最小化」图标。
pub const WINDOW_MINIMIZE_SVG: &[u8] =
    br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none">
  <path d="M3.5 8.5H12.5" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/>
</svg>"##;

/// 顶部自定义窗口栏「关闭」图标。
pub const WINDOW_CLOSE_SVG: &[u8] =
    br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none">
  <path d="M4 4L12 12M12 4L4 12" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/>
</svg>"##;

/// 构造指定宽高与颜色的自绘矢量图标。
pub fn custom_svg_icon(bytes: &[u8], width: Pixels, height: Pixels, color: Hsla) -> Icon {
    Icon::default()
        .data(bytes)
        .w(width)
        .h(height)
        .text_color(color)
}
