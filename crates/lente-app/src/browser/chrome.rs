use gpui_kit::component::{
    ActiveTheme, Disableable, IconName, Selectable, StyledExt,
    button::{Button, ButtonVariants},
    input::Input,
    select::Select,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::{Browser, ResourceKind, command_palette::palette_button};

const SECTIONS: &[(&str, &[(ResourceKind, IconName)])] = &[
    (
        "Cluster",
        &[
            (ResourceKind::Overview, IconName::LayoutDashboard),
            (ResourceKind::Nodes, IconName::HardDrive),
            (ResourceKind::Namespaces, IconName::Folder),
            (ResourceKind::Events, IconName::Bell),
            (ResourceKind::Metrics, IconName::ChartPie),
        ],
    ),
    (
        "Workloads",
        &[
            (ResourceKind::Applications, IconName::Frame),
            (ResourceKind::Pods, IconName::Cpu),
            (ResourceKind::Deployments, IconName::GalleryVerticalEnd),
        ],
    ),
    ("Network", &[(ResourceKind::Services, IconName::Network)]),
    (
        "Configuration",
        &[
            (ResourceKind::Secrets, IconName::EyeOff),
            (ResourceKind::Helm, IconName::Inbox),
            (ResourceKind::Generic, IconName::Inspector),
        ],
    ),
];

impl Browser {
    pub(super) fn navigation(
        &self,
        no_context: bool,
        scope_locked: bool,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let accent = theme.primary;
        div()
            .id("navigation-sidebar")
            .role(Role::Region)
            .aria_label("Cluster navigation")
            .w(if window.viewport_size().width < px(850.) {
                px(164.)
            } else {
                px(208.)
            })
            .flex_shrink_0()
            .flex()
            .flex_col()
            .border_r_1()
            .border_color(theme.sidebar_border)
            .bg(theme.sidebar)
            .child(
                div()
                    .flex_shrink_0()
                    .p_3()
                    .border_b_1()
                    .border_color(theme.sidebar_border)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2p5()
                            .mb_3()
                            .child(
                                div()
                                    .size_7()
                                    .rounded_lg()
                                    .bg(accent.opacity(0.16))
                                    .border_1()
                                    .border_color(accent.opacity(0.32))
                                    .text_color(accent)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(IconName::Network),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_base()
                                            .font_semibold()
                                            .line_height(px(18.))
                                            .child("Lente"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .truncate()
                                            .child("Kubernetes workbench"),
                                    ),
                            ),
                    )
                    .child(
                        Select::new(&self.contexts)
                            .w_full()
                            .placeholder("Choose context")
                            .accessibility_label("Kubernetes context")
                            .disabled(self.kubeconfig.is_none() || scope_locked),
                    ),
            )
            .child(
                div()
                    .id("cluster-navigation")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p_2()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .children(SECTIONS.iter().map(|(section, entries)| {
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .px_2()
                                    .text_xs()
                                    .font_semibold()
                                    .text_color(theme.muted_foreground)
                                    .child(*section),
                            )
                            .children(entries.iter().cloned().map(|(kind, icon)| {
                                let active = self.kind == kind;
                                Button::new(("resource-navigation", kind as usize))
                                    .ghost()
                                    .w_full()
                                    .h_8()
                                    .rounded_md()
                                    .selected(active)
                                    .disabled(no_context || scope_locked)
                                    .accessibility_label(kind.label())
                                    .when(active, |button| {
                                        button
                                            .bg(accent.opacity(0.15))
                                            .border_1()
                                            .border_color(accent.opacity(0.28))
                                            .text_color(theme.foreground)
                                    })
                                    .child(
                                        div()
                                            .w_full()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(div().w(px(3.)).h_4().rounded_full().bg(
                                                if active { accent } else { transparent_black() },
                                            ))
                                            .child(
                                                div()
                                                    .flex()
                                                    .text_color(if active {
                                                        accent
                                                    } else {
                                                        theme.muted_foreground
                                                    })
                                                    .child(icon),
                                            )
                                            .child(
                                                div()
                                                    .truncate()
                                                    .when(active, |label| label.font_medium())
                                                    .child(kind.label()),
                                            ),
                                    )
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.show_kind(kind, window, cx);
                                    }))
                            }))
                    }))
                    .when_some(self.kubeconfig.as_ref(), |nav, loaded| {
                        nav.child(
                            div()
                                .flex_shrink_0()
                                .border_t_1()
                                .border_color(theme.sidebar_border)
                                .pt_2()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child(
                                    div()
                                        .px_2()
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(theme.muted_foreground)
                                        .child("Pinned contexts"),
                                )
                                .child(self.context_hotbar(&loaded.hotbar, cx))
                                .child(self.hotbar_preference_controls(cx)),
                        )
                    }),
            )
    }

    pub(super) fn workspace_header(
        &self,
        no_context: bool,
        scope_locked: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let dot_color = if no_context {
            theme.muted_foreground
        } else {
            theme.success
        };
        div()
            .flex_shrink_0()
            .flex()
            .flex_wrap()
            .items_end()
            .gap_3()
            .pb_3()
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex_1()
                    .min_w(px(160.))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(
                                div()
                                    .size_1p5()
                                    .flex_shrink_0()
                                    .rounded_full()
                                    .bg(dot_color),
                            )
                            .child(
                                div().truncate().child(
                                    self.context
                                        .clone()
                                        .unwrap_or_else(|| "No active context".into()),
                                ),
                            ),
                    )
                    .child(div().text_xl().font_semibold().child(self.kind.label())),
            )
            .child(
                div()
                    .flex()
                    .items_end()
                    .gap_2()
                    .child(
                        div()
                            .w(px(164.))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .mb_1()
                                    .child("Namespace override"),
                            )
                            .child(
                                Input::new(&self.namespace_input)
                                    .aria_label("Namespace override")
                                    .disabled(no_context || scope_locked),
                            ),
                    )
                    .child(
                        Button::new("apply-namespace")
                            .label("Apply")
                            .disabled(no_context || scope_locked)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.apply_namespace(window, cx);
                            })),
                    ),
            )
            .child(
                palette_button(self.locale).on_click(cx.listener(|this, _, window, cx| {
                    this.open_command_palette(window, cx);
                })),
            )
    }
}
