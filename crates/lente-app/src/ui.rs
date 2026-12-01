//! Recur-inspired native design system layer over `gpui-kit`.
//!
//! Derives layered elevation surfaces, hairline borders, compact chrome widgets,
//! toast notifications, syntax-highlighted YAML, native Markdown, and a full
//! `alacritty_terminal` VT100 emulator from the active Omarchy theme.

pub(crate) mod local_pty;
pub(crate) mod markdown;
pub(crate) mod terminal;
pub(crate) mod yaml;

use gpui_kit::component::{
    ActiveTheme, Icon, IconName, StyledExt, WindowExt, notification::Notification,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

/// Layered surface palette derived from the active `gpui-kit` / Omarchy theme.
#[derive(Clone, Copy)]
pub(crate) struct SurfaceTokens {
    pub(crate) canvas: Hsla,
    pub(crate) sidebar: Hsla,
    pub(crate) pane: Hsla,
    pub(crate) pane_elevated: Hsla,
    pub(crate) hairline: Hsla,
    pub(crate) hairline_strong: Hsla,
    pub(crate) accent: Hsla,
    pub(crate) text: Hsla,
    pub(crate) muted: Hsla,
    pub(crate) success: Hsla,
    pub(crate) warning: Hsla,
    pub(crate) info: Hsla,
}

impl SurfaceTokens {
    pub(crate) fn from_app(cx: &App) -> Self {
        let theme = cx.theme();
        let canvas = theme.background;
        let sidebar = theme.sidebar;
        let pane = theme.list_even;
        let pane_elevated = theme.muted;
        let hairline = theme.border.opacity(0.68);
        let hairline_strong = theme.border;
        Self {
            canvas,
            sidebar,
            pane,
            pane_elevated,
            hairline,
            hairline_strong,
            accent: theme.primary,
            text: theme.foreground,
            muted: theme.muted_foreground,
            success: theme.success,
            warning: theme.warning,
            info: theme.info,
        }
    }
}

/// Compact uppercase-style eyebrow label used for sidebar sections and card headers.
pub(crate) fn section_eyebrow(label: impl Into<SharedString>, cx: &App) -> Div {
    let tokens = SurfaceTokens::from_app(cx);
    div()
        .px_2()
        .text_xs()
        .font_semibold()
        .text_color(tokens.muted.opacity(0.85))
        .child(label.into())
}

/// Inline keyboard shortcut keycap (`Ctrl+Shift+P`, `Esc`, `R`).
pub(crate) fn keycap(label: impl Into<SharedString>, cx: &App) -> Div {
    let tokens = SurfaceTokens::from_app(cx);
    div()
        .px_1p5()
        .py(px(1.))
        .rounded(px(4.))
        .bg(tokens.pane_elevated)
        .border_1()
        .border_color(tokens.hairline_strong)
        .font_family("monospace")
        .text_xs()
        .text_color(tokens.muted)
        .child(label.into())
}

/// Elevated Recur-style surface card with a 1px hairline border and subtle tint.
pub(crate) fn surface_card(cx: &App) -> Div {
    let tokens = SurfaceTokens::from_app(cx);
    div()
        .rounded_lg()
        .bg(tokens.pane)
        .border_1()
        .border_color(tokens.hairline)
        .p_3()
}

/// Compact status chip with an indicator dot and tinted border.
pub(crate) fn status_chip(label: impl Into<SharedString>, tone: Hsla) -> Div {
    div()
        .flex()
        .items_center()
        .gap_1p5()
        .px_2()
        .py(px(2.))
        .rounded_full()
        .bg(tone.opacity(0.14))
        .border_1()
        .border_color(tone.opacity(0.32))
        .text_xs()
        .font_medium()
        .text_color(tone)
        .child(div().size(px(6.)).flex_shrink_0().rounded_full().bg(tone))
        .child(label.into())
}

/// Compact metric / metadata tag chip without a dot.
pub(crate) fn meta_chip(label: impl Into<SharedString>, cx: &App) -> Div {
    let tokens = SurfaceTokens::from_app(cx);
    div()
        .flex()
        .items_center()
        .px_2()
        .py(px(2.))
        .rounded_md()
        .bg(tokens.pane_elevated)
        .border_1()
        .border_color(tokens.hairline)
        .font_family("monospace")
        .text_xs()
        .text_color(tokens.muted)
        .child(label.into())
}

/// Centered Recur-style empty state card with an icon medallion, title, and description.
pub(crate) fn empty_state(
    icon: IconName,
    title: impl Into<SharedString>,
    detail: impl Into<SharedString>,
    cx: &App,
) -> Div {
    let tokens = SurfaceTokens::from_app(cx);
    div()
        .w_full()
        .py_10()
        .px_6()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap_2p5()
        .child(
            div()
                .size_10()
                .rounded_lg()
                .bg(tokens.accent.opacity(0.12))
                .border_1()
                .border_color(tokens.accent.opacity(0.28))
                .text_color(tokens.accent)
                .flex()
                .items_center()
                .justify_center()
                .child(Icon::new(icon)),
        )
        .child(
            div()
                .text_sm()
                .font_semibold()
                .text_color(tokens.text)
                .child(title.into()),
        )
        .child(
            div()
                .max_w(px(420.))
                .text_center()
                .text_xs()
                .text_color(tokens.muted)
                .child(detail.into()),
        )
}

/// Push a quiet in-app success toast via `gpui-kit`'s notification layer.
pub(crate) fn toast_success(
    title: impl Into<SharedString>,
    message: impl Into<SharedString>,
    window: &mut Window,
    cx: &mut App,
) {
    window.push_notification(Notification::success(message).title(title), cx);
}

/// Push a quiet in-app informational toast via `gpui-kit`'s notification layer.
pub(crate) fn toast_info(
    title: impl Into<SharedString>,
    message: impl Into<SharedString>,
    window: &mut Window,
    cx: &mut App,
) {
    window.push_notification(Notification::info(message).title(title), cx);
}
