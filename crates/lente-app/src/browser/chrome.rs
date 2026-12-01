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
            (ResourceKind::DaemonSets, IconName::Square),
            (ResourceKind::ReplicaSets, IconName::Copy),
            (ResourceKind::StatefulSets, IconName::HardDrive),
            (ResourceKind::Jobs, IconName::Play),
            (ResourceKind::CronJobs, IconName::Calendar),
        ],
    ),
    (
        "CONFIG",
        &[
            (ResourceKind::ConfigMaps, IconName::FileText),
            (ResourceKind::Secrets, IconName::EyeOff),
            (ResourceKind::ResourceQuotas, IconName::ChartPie),
            (ResourceKind::LimitRanges, IconName::Settings2),
            (ResourceKind::Helm, IconName::Inbox),
            (ResourceKind::Generic, IconName::Inspector),
        ],
    ),
    (
        "NETWORK",
        &[
            (ResourceKind::Services, IconName::Network),
            (ResourceKind::Endpoints, IconName::ArrowRight),
            (ResourceKind::Ingresses, IconName::Globe),
            (ResourceKind::IngressClasses, IconName::Map),
            (ResourceKind::NetworkPolicies, IconName::Ban),
        ],
    ),
    (
        "GATEWAY API",
        &[
            (ResourceKind::GatewayClasses, IconName::Map),
            (ResourceKind::Gateways, IconName::Globe),
            (ResourceKind::HttpRoutes, IconName::ExternalLink),
            (ResourceKind::GrpcRoutes, IconName::Network),
        ],
    ),
    (
        "STORAGE",
        &[
            (ResourceKind::PersistentVolumeClaims, IconName::FolderOpen),
            (ResourceKind::PersistentVolumes, IconName::HardDrive),
            (ResourceKind::StorageClasses, IconName::MemoryStick),
        ],
    ),
    (
        "ACCESS CONTROL",
        &[
            (ResourceKind::ServiceAccounts, IconName::CircleUser),
            (ResourceKind::ClusterRoles, IconName::User),
            (ResourceKind::Roles, IconName::User),
            (ResourceKind::ClusterRoleBindings, IconName::Settings),
            (ResourceKind::RoleBindings, IconName::Settings),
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
                    .children(SECTIONS.iter().enumerate().map(
                        |(section_idx, (section, entries))| {
                            let section_name = *section;
                            let collapsed = self.collapsed_sections.contains(section_name);
                            div()
                                .flex_shrink_0()
                                .flex()
                                .flex_col()
                                .gap_0p5()
                                .child(
                                    Button::new(("sidebar-section", section_idx))
                                        .ghost()
                                        .w_full()
                                        .h_6()
                                        .px_1p5()
                                        .rounded_md()
                                        .justify_between()
                                        .child(
                                            div()
                                                .w_full()
                                                .flex()
                                                .items_center()
                                                .justify_between()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_semibold()
                                                        .text_color(tokens.muted.opacity(0.85))
                                                        .child(section_name),
                                                )
                                                .child(
                                                    div()
                                                        .flex()
                                                        .text_color(tokens.muted.opacity(0.65))
                                                        .child(if collapsed {
                                                            IconName::ChevronRight
                                                        } else {
                                                            IconName::ChevronDown
                                                        }),
                                                ),
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if !this.collapsed_sections.remove(section_name) {
                                                this.collapsed_sections.insert(section_name);
                                            }
                                            cx.notify();
                                        })),
                                )
                                .when(!collapsed, |group| {
                                    group.children(entries.iter().cloned().map(|(kind, icon)| {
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
                                                    .child(
                                                        div().w(px(2.5)).h_3p5().rounded_full().bg(
                                                            if active {
                                                                accent
                                                            } else {
                                                                transparent_black()
                                                            },
                                                        ),
                                                    )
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
                                                            .when(active, |label| {
                                                                label.font_semibold()
                                                            })
                                                            .when(!active, |label| {
                                                                label.text_color(
                                                                    tokens.text.opacity(0.88),
                                                                )
                                                            })
                                                            .child(kind.label()),
                                                    ),
                                            )
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.show_kind(kind, window, cx);
                                            }))
                                    }))
                                })
                        },
                    ))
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
                    .when(!self.custom_namespace_open, |bar| {
                        bar.child(
                            div().w(px(196.)).child(
                                Select::new(&self.namespace_picker)
                                    .w_full()
                                    .placeholder("Choose namespace")
                                    .accessibility_label("Kubernetes namespace")
                                    .disabled(no_context || scope_locked),
                            ),
                        )
                    })
                    .when(self.custom_namespace_open, |bar| {
                        bar.child(
                            div().w(px(164.)).child(
                                Input::new(&self.namespace_input)
                                    .aria_label("Custom namespace override")
                                    .disabled(no_context || scope_locked),
                            ),
                        )
                        .child(
                            Button::new("apply-namespace")
                                .ghost()
                                .label("Apply")
                                .disabled(no_context || scope_locked)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.apply_namespace(window, cx);
                                })),
                        )
                    })
                    .when(self.namespace_override.is_some(), |bar| {
                        bar.child(
                            Button::new("reset-namespace")
                                .ghost()
                                .icon(IconName::Close)
                                .tooltip("Reset to context default namespace")
                                .accessibility_label("Reset to context default namespace")
                                .disabled(no_context || scope_locked)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.set_namespace(None, window, cx);
                                })),
                        )
                    })
                    .child(
                        Button::new("toggle-custom-namespace")
                            .ghost()
                            .icon(if self.custom_namespace_open {
                                IconName::Folder
                            } else {
                                IconName::Settings2
                            })
                            .tooltip(if self.custom_namespace_open {
                                "Pick from available namespaces"
                            } else {
                                "Enter custom namespace name"
                            })
                            .accessibility_label(if self.custom_namespace_open {
                                "Pick from available namespaces"
                            } else {
                                "Enter custom namespace name"
                            })
                            .disabled(no_context || scope_locked)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.custom_namespace_open = !this.custom_namespace_open;
                                if this.custom_namespace_open {
                                    this.namespace_input
                                        .update(cx, |input, cx| input.focus(window, cx));
                                } else {
                                    this.namespace_picker
                                        .update(cx, |picker, cx| picker.focus(window, cx));
                                }
                                cx.notify();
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
