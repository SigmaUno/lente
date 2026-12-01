use gpui_kit::component::{
    Disableable, IconName, Selectable, StyledExt,
    button::{Button, ButtonVariants},
    input::Input,
    select::Select,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::{Browser, ResourceKind, command_palette::palette_button};
use crate::ui::{SurfaceTokens, meta_chip, section_eyebrow};

const SECTIONS: &[(&str, &[(ResourceKind, IconName)])] = &[
    (
        "CLUSTER",
        &[
            (ResourceKind::Overview, IconName::LayoutDashboard),
            (ResourceKind::Nodes, IconName::HardDrive),
            (ResourceKind::Namespaces, IconName::Folder),
            (ResourceKind::Events, IconName::Bell),
            (ResourceKind::Metrics, IconName::ChartPie),
        ],
    ),
    (
        "WORKLOADS",
        &[
            (ResourceKind::Applications, IconName::Frame),
            (ResourceKind::Pods, IconName::Cpu),
            (ResourceKind::Deployments, IconName::GalleryVerticalEnd),
        ],
    ),
    ("NETWORK", &[(ResourceKind::Services, IconName::Network)]),
    (
        "CONFIGURATION",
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
        let tokens = SurfaceTokens::from_app(cx);
        let accent = tokens.accent;
        let width = if window.viewport_size().width < px(850.) {
            self.sidebar_width.min(px(176.))
        } else {
            self.sidebar_width
        };
        div()
            .id("navigation-sidebar")
            .role(Role::Region)
            .aria_label("Cluster navigation")
            .w(width)
            .flex_shrink_0()
            .flex()
            .flex_col()
            .bg(tokens.sidebar)
            .child(
                div()
                    .flex_shrink_0()
                    .px_3()
                    .py_3()
                    .border_b_1()
                    .border_color(tokens.hairline)
                    .flex()
                    .flex_col()
                    .gap_2p5()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .size_6()
                                            .rounded_md()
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
                                                    .text_sm()
                                                    .font_semibold()
                                                    .line_height(px(16.))
                                                    .text_color(tokens.text)
                                                    .child("Lente"),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(tokens.muted)
                                                    .truncate()
                                                    .child("Kubernetes studio"),
                                            ),
                                    ),
                            )
                            .child(div().size_2().flex_shrink_0().rounded_full().bg(
                                if no_context {
                                    tokens.muted.opacity(0.5)
                                } else {
                                    tokens.success
                                },
                            )),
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
                    .px_2()
                    .py_2p5()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .children(SECTIONS.iter().map(|(section, entries)| {
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(div().pb_1().child(section_eyebrow(*section, cx)))
                            .children(entries.iter().cloned().map(|(kind, icon)| {
                                let active = self.kind == kind;
                                Button::new(("resource-navigation", kind as usize))
                                    .ghost()
                                    .w_full()
                                    .h_7()
                                    .rounded_md()
                                    .selected(active)
                                    .disabled(no_context || scope_locked)
                                    .accessibility_label(kind.label())
                                    .when(active, |button| {
                                        button
                                            .bg(tokens.pane_elevated)
                                            .border_1()
                                            .border_color(tokens.hairline_strong)
                                            .text_color(tokens.text)
                                    })
                                    .child(
                                        div()
                                            .w_full()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(div().w(px(2.5)).h_3p5().rounded_full().bg(
                                                if active { accent } else { transparent_black() },
                                            ))
                                            .child(
                                                div()
                                                    .flex()
                                                    .text_color(if active {
                                                        accent
                                                    } else {
                                                        tokens.muted
                                                    })
                                                    .child(icon),
                                            )
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_xs()
                                                    .when(active, |label| label.font_semibold())
                                                    .when(!active, |label| {
                                                        label.text_color(tokens.text.opacity(0.88))
                                                    })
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
                                .border_color(tokens.hairline)
                                .pt_2p5()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child(section_eyebrow("PINNED CONTEXTS", cx))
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
        let tokens = SurfaceTokens::from_app(cx);
        let dot_color = if no_context {
            tokens.muted
        } else {
            tokens.success
        };
        let active_namespace = self
            .effective_namespace
            .as_deref()
            .filter(|ns| !ns.is_empty());

        div()
            .flex_shrink_0()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_3()
            .pb_3()
            .border_b_1()
            .border_color(tokens.hairline)
            .child(
                div()
                    .flex_1()
                    .min_w(px(180.))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .text_xs()
                            .text_color(tokens.muted)
                            .child(
                                div()
                                    .size(px(6.))
                                    .flex_shrink_0()
                                    .rounded_full()
                                    .bg(dot_color),
                            )
                            .child(
                                div().truncate().font_family("monospace").child(
                                    self.context
                                        .clone()
                                        .unwrap_or_else(|| "No active context".into()),
                                ),
                            )
                            .when_some(active_namespace, |row, ns| {
                                row.child(div().text_color(tokens.muted.opacity(0.5)).child("/"))
                                    .child(meta_chip(ns.to_owned(), cx))
                            }),
                    )
                    .child(
                        div()
                            .text_lg()
                            .font_semibold()
                            .text_color(tokens.text)
                            .child(self.kind.label()),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(
                        div().w(px(164.)).child(
                            Input::new(&self.namespace_input)
                                .aria_label("Namespace override")
                                .disabled(no_context || scope_locked),
                        ),
                    )
                    .child(
                        Button::new("apply-namespace")
                            .ghost()
                            .label("Apply ns")
                            .disabled(no_context || scope_locked)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.apply_namespace(window, cx);
                            })),
                    )
                    .child(palette_button(self.locale).on_click(cx.listener(
                        |this, _, window, cx| {
                            this.open_command_palette(window, cx);
                        },
                    ))),
            )
    }
}
