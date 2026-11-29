//! 语义颜色（规格 1.2 品牌色）。页面里只用这些名字，不直接写色值。

use gpui_kit::component::theme::Theme;
use gpui_kit::component::Colorize as _;
use gpui_kit::*;

pub const BACKGROUND: u32 = 0xF0F2F5;
pub const SURFACE: u32 = 0xFFFFFF;
pub const SURFACE_MUTED: u32 = 0xF6F7F9;
pub const SIDEBAR: u32 = 0xF3F4F6;
pub const SELECTED: u32 = 0xE4EBF3;
pub const BORDER: u32 = 0xCBD2DA;
pub const TEXT: u32 = 0x1D2733;
pub const TEXT_SECONDARY: u32 = 0x5C6673;
pub const ACCENT: u32 = 0x1769AA;
pub const BRAND: u32 = 0x17324D;
pub const WARNING: u32 = 0xF3A84B;

pub fn color(hex: u32) -> Hsla {
    rgb(hex).into()
}

pub fn apply(cx: &mut gpui_kit::App) {
    let accent = color(ACCENT);
    let accent_hover = accent.mix_oklab(color(BRAND), 0.12);
    let accent_active = accent.mix_oklab(color(BRAND), 0.24);
    Theme::update(cx, |theme| {
        theme.primary = accent;
        theme.primary_hover = accent_hover;
        theme.primary_active = accent_active;
        theme.primary_foreground = color(SURFACE);
        theme.button_primary = accent;
        theme.button_primary_hover = accent_hover;
        theme.button_primary_active = accent_active;
        theme.button_primary_foreground = color(SURFACE);
        theme.background = color(BACKGROUND);
        theme.foreground = color(TEXT);
        theme.secondary = color(SURFACE_MUTED);
        theme.secondary_hover = color(SELECTED);
        theme.secondary_active = color(BORDER);
        theme.secondary_foreground = color(TEXT);
        theme.muted = color(SURFACE_MUTED);
        theme.muted_foreground = color(TEXT_SECONDARY);
        theme.border = color(BORDER);
        theme.input = color(BORDER);
        theme.popover = color(SURFACE);
        theme.popover_foreground = color(TEXT);
        theme.colors.list = color(SURFACE);
        theme.list_even = color(SURFACE_MUTED);
        theme.list_hover = color(SELECTED);
        theme.list_active = color(SELECTED);
        theme.list_head = color(SURFACE_MUTED);
        theme.sidebar = color(SIDEBAR);
        theme.sidebar_primary = color(SURFACE);
        theme.sidebar_primary_foreground = color(TEXT);
        theme.sidebar_accent = color(SELECTED);
        theme.sidebar_accent_foreground = color(TEXT);
        theme.tab_bar = color(SURFACE);
        theme.tab_active = color(SURFACE);
        theme.tab_foreground = color(TEXT_SECONDARY);
        theme.tab_active_foreground = color(TEXT);
        theme.table = color(SURFACE);
        theme.table_even = color(SURFACE_MUTED);
        theme.table_hover = color(SELECTED);
        theme.table_head = color(0xE8ECF1);
        theme.table_head_foreground = color(TEXT);
        theme.table_row_border = color(BORDER);
        theme.title_bar = color(SURFACE);
        theme.status_bar = color(SURFACE_MUTED);
        theme.status_bar_border = color(BORDER);
        theme.accent = color(SELECTED);
        theme.accent_foreground = color(ACCENT);
        theme.font_size = px(13.);
        theme.radius = px(3.);
        theme.radius_lg = px(5.);
        theme.shadow = false;
        theme.caret = accent;
        theme.selection = accent.opacity(0.16);
        theme.ring = accent;
    });
}
