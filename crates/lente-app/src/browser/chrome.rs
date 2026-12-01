use gpui_kit::component::{
    Disableable, Icon, IconName, Selectable, StyledExt,
    button::{Button, ButtonVariants},
    input::Input,
    select::Select,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::{Browser, ResourceKind, command_palette::palette_button, dock::DockTab};
use crate::ui::{SurfaceTokens, section_eyebrow};

enum NavNode {
    Item(ResourceKind, IconName),
    Group {
        id: &'static str,
        label: &'static str,
        icon: IconName,
        children: &'static [ResourceKind],
    },
}

const CLUSTER_TREE: &[NavNode] = &[
    NavNode::Item(ResourceKind::Overview, IconName::LayoutDashboard),
    NavNode::Item(ResourceKind::Applications, IconName::Frame),
    NavNode::Item(ResourceKind::Nodes, IconName::HardDrive),
    NavNode::Group {
        id: "Workloads",
        label: "Workloads",
        icon: IconName::Cpu,
        children: &[
            ResourceKind::Pods,
            ResourceKind::Deployments,
            ResourceKind::DaemonSets,
            ResourceKind::ReplicaSets,
            ResourceKind::StatefulSets,
            ResourceKind::ReplicationControllers,
            ResourceKind::Jobs,
            ResourceKind::CronJobs,
        ],
    },
    NavNode::Group {
        id: "Config",
        label: "Config",
        icon: IconName::Settings2,
        children: &[
            ResourceKind::ConfigMaps,
            ResourceKind::Secrets,
            ResourceKind::ResourceQuotas,
            ResourceKind::LimitRanges,
        ],
    },
    NavNode::Group {
        id: "Autoscaling",
        label: "Autoscaling",
        icon: IconName::ChevronsUpDown,
        children: &[
            ResourceKind::HorizontalPodAutoscalers,
            ResourceKind::PodDisruptionBudgets,
        ],
    },
    NavNode::Group {
        id: "Network",
        label: "Network",
        icon: IconName::Network,
        children: &[
            ResourceKind::Services,
            ResourceKind::EndpointSlices,
            ResourceKind::Endpoints,
            ResourceKind::Ingresses,
            ResourceKind::IngressClasses,
            ResourceKind::NetworkPolicies,
        ],
    },
    NavNode::Group {
        id: "Gateway API",
        label: "Gateway API",
        icon: IconName::Globe,
        children: &[
            ResourceKind::GatewayClasses,
            ResourceKind::Gateways,
            ResourceKind::HttpRoutes,
            ResourceKind::BackendTlsPolicies,
            ResourceKind::GrpcRoutes,
            ResourceKind::ReferenceGrants,
            ResourceKind::TlsRoutes,
        ],
    },
    NavNode::Group {
        id: "Storage",
        label: "Storage",
        icon: IconName::MemoryStick,
        children: &[
            ResourceKind::PersistentVolumeClaims,
            ResourceKind::PersistentVolumes,
            ResourceKind::StorageClasses,
        ],
    },
    NavNode::Group {
        id: "Device Resources",
        label: "Device Resources",
        icon: IconName::HardDrive,
        children: &[
            ResourceKind::ResourceSlices,
            ResourceKind::DeviceClasses,
            ResourceKind::ResourceClaims,
        ],
    },
    NavNode::Item(ResourceKind::Namespaces, IconName::Folder),
    NavNode::Item(ResourceKind::Events, IconName::Bell),
    NavNode::Item(ResourceKind::Helm, IconName::Inbox),
    NavNode::Group {
        id: "Access Control",
        label: "Access Control",
        icon: IconName::CircleUser,
        children: &[
            ResourceKind::ServiceAccounts,
            ResourceKind::ClusterRoles,
            ResourceKind::Roles,
            ResourceKind::ClusterRoleBindings,
            ResourceKind::RoleBindings,
        ],
    },
    NavNode::Item(ResourceKind::Metrics, IconName::ChartPie),
];

/// Sections that start collapsed so the cluster tree stays compact and scannable
/// on first open (any section containing the active resource auto-expands).
pub(super) const DEFAULT_COLLAPSED_GROUPS: &[&str] = &[
    "Autoscaling",
    "Gateway API",
    "Device Resources",
    "Access Control",
    "Custom Resources",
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
            self.sidebar_width.min(px(184.))
        } else {
            self.sidebar_width
        };
        let clusters: Vec<String> = self
            .kubeconfig
            .as_ref()
            .map(|loaded| loaded.config.contexts())
            .unwrap_or_default();

        div()
            .id("navigation-sidebar")
            .role(Role::Region)
            .aria_label("Cluster navigator")
            .w(width)
            .flex_shrink_0()
            .flex()
            .flex_col()
            .bg(tokens.sidebar)
            .child(
                div()
                    .h(px(38.))
                    .flex_shrink_0()
                    .px_3()
                    .border_b_1()
                    .border_color(tokens.hairline)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .size_5()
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
                                    .text_sm()
                                    .font_semibold()
                                    .text_color(tokens.text)
                                    .child("Navigator"),
                            ),
                    )
                    .child(
                        div()
                            .size_2()
                            .flex_shrink_0()
                            .rounded_full()
                            .bg(if no_context {
                                tokens.muted.opacity(0.45)
                            } else {
                                tokens.success
                            }),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .px_2()
                    .py_2()
                    .border_b_1()
                    .border_color(tokens.hairline)
                    .child(
                        Select::new(&self.contexts)
                            .w_full()
                            .placeholder("Local Kubeconfigs")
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
                    .px_1p5()
                    .py_2()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .px_1p5()
                            .pb_1()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .text_xs()
                            .font_semibold()
                            .text_color(tokens.muted)
                            .child(Icon::new(IconName::FolderOpen).text_color(tokens.muted))
                            .child("Local Kubeconfigs"),
                    )
                    .children(clusters.into_iter().enumerate().map(|(idx, cluster_name)| {
                        let is_active = self.context.as_deref() == Some(cluster_name.as_str());
                        let target = cluster_name.clone();
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                Button::new(("nav-cluster", idx))
                                    .ghost()
                                    .w_full()
                                    .h_7()
                                    .px_1p5()
                                    .rounded_md()
                                    .disabled(scope_locked)
                                    .when(is_active, |btn| btn.bg(tokens.pane.opacity(0.65)))
                                    .child(
                                        div()
                                            .w_full()
                                            .min_w_0()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .gap_1p5()
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .flex_1()
                                                    .flex()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .child(
                                                        Icon::new(if is_active {
                                                            IconName::ChevronDown
                                                        } else {
                                                            IconName::ChevronRight
                                                        })
                                                        .text_color(tokens.muted),
                                                    )
                                                    .child(Icon::new(IconName::Globe).text_color(
                                                        if is_active {
                                                            accent
                                                        } else {
                                                            tokens.muted
                                                        },
                                                    ))
                                                    .child(
                                                        div()
                                                            .min_w_0()
                                                            .truncate()
                                                            .text_xs()
                                                            .when(is_active, |t| {
                                                                t.font_semibold()
                                                                    .text_color(tokens.text)
                                                            })
                                                            .when(!is_active, |t| {
                                                                t.text_color(
                                                                    tokens.text.opacity(0.82),
                                                                )
                                                            })
                                                            .child(cluster_name),
                                                    ),
                                            )
                                            .when(is_active, |row| {
                                                row.child(
                                                    div()
                                                        .size(px(6.))
                                                        .flex_shrink_0()
                                                        .rounded_full()
                                                        .bg(tokens.success),
                                                )
                                            }),
                                    )
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if this.switch_context(Some(target.clone()), window, cx) {
                                            this.contexts.update(cx, |picker, cx| {
                                                picker.set_selected_value(&target, window, cx);
                                            });
                                        }
                                    })),
                            )
                            .when(is_active, |cluster_node| {
                                cluster_node.child(self.render_cluster_tree(
                                    no_context,
                                    scope_locked,
                                    cx,
                                ))
                            })
                    }))
                    .when_some(self.kubeconfig.as_ref(), |nav, loaded| {
                        nav.child(
                            div()
                                .flex_shrink_0()
                                .mt_2()
                                .border_t_1()
                                .border_color(tokens.hairline)
                                .pt_2()
                                .flex()
                                .flex_col()
                                .gap_1p5()
                                .child(section_eyebrow("PINNED", cx))
                                .child(self.context_hotbar(&loaded.hotbar, cx))
                                .child(self.hotbar_preference_controls(cx)),
                        )
                    }),
            )
    }

    fn render_cluster_tree(
        &self,
        no_context: bool,
        scope_locked: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let tokens = SurfaceTokens::from_app(cx);
        let accent = tokens.accent;
        div()
            .ml_3()
            .pl_2()
            .border_l_1()
            .border_color(tokens.hairline)
            .flex()
            .flex_col()
            .gap_0p5()
            .children(
                CLUSTER_TREE
                    .iter()
                    .enumerate()
                    .map(|(idx, node)| match node {
                        NavNode::Item(kind, icon) => {
                            let kind = *kind;
                            let active = self.kind == kind;
                            Button::new(("resource-navigation", kind as usize))
                                .ghost()
                                .w_full()
                                .h_7()
                                .px_1p5()
                                .rounded_md()
                                .selected(active)
                                .disabled(no_context || scope_locked)
                                .accessibility_label(kind.label())
                                .when(active, |btn| {
                                    btn.bg(tokens.pane_elevated)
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
                                        .child(Icon::new(icon.clone()).text_color(if active {
                                            accent
                                        } else {
                                            tokens.muted
                                        }))
                                        .child(
                                            div()
                                                .truncate()
                                                .text_xs()
                                                .when(active, |l| l.font_semibold())
                                                .when(!active, |l| {
                                                    l.text_color(tokens.text.opacity(0.86))
                                                })
                                                .child(kind.label()),
                                        ),
                                )
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.show_kind(kind, window, cx);
                                }))
                                .into_any_element()
                        }
                        NavNode::Group {
                            id,
                            label,
                            icon,
                            children,
                        } => {
                            let group_id = *id;
                            let contains_active = children.contains(&self.kind);
                            let collapsed =
                                self.collapsed_sections.contains(group_id) && !contains_active;
                            div()
                                .flex_shrink_0()
                                .flex()
                                .flex_col()
                                .gap_0p5()
                                .child(
                                    Button::new(("nav-group", idx))
                                        .ghost()
                                        .w_full()
                                        .h_7()
                                        .px_1()
                                        .rounded_md()
                                        .child(
                                            div()
                                                .w_full()
                                                .flex()
                                                .items_center()
                                                .gap_1p5()
                                                .child(
                                                    Icon::new(if collapsed {
                                                        IconName::ChevronRight
                                                    } else {
                                                        IconName::ChevronDown
                                                    })
                                                    .text_color(tokens.muted.opacity(0.75)),
                                                )
                                                .child(Icon::new(icon.clone()).text_color(
                                                    if contains_active {
                                                        accent
                                                    } else {
                                                        tokens.muted
                                                    },
                                                ))
                                                .child(
                                                    div()
                                                        .truncate()
                                                        .text_xs()
                                                        .when(contains_active, |t| {
                                                            t.font_semibold()
                                                                .text_color(tokens.text)
                                                        })
                                                        .when(!contains_active, |t| {
                                                            t.text_color(tokens.text.opacity(0.86))
                                                        })
                                                        .child(*label),
                                                ),
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if !this.collapsed_sections.remove(group_id) {
                                                this.collapsed_sections.insert(group_id);
                                            }
                                            cx.notify();
                                        })),
                                )
                                .when(!collapsed, |group| {
                                    group.child(
                                        div()
                                            .ml_3()
                                            .pl_2()
                                            .border_l_1()
                                            .border_color(tokens.hairline)
                                            .flex()
                                            .flex_col()
                                            .gap_0p5()
                                            .children(children.iter().copied().map(|kind| {
                                                let active = self.kind == kind;
                                                Button::new(("resource-navigation", kind as usize))
                                                    .ghost()
                                                    .w_full()
                                                    .h_7()
                                                    .px_2()
                                                    .rounded_md()
                                                    .selected(active)
                                                    .disabled(no_context || scope_locked)
                                                    .accessibility_label(kind.label())
                                                    .when(active, |btn| {
                                                        btn.bg(tokens.pane_elevated)
                                                            .border_1()
                                                            .border_color(tokens.hairline_strong)
                                                            .text_color(tokens.text)
                                                    })
                                                    .child(
                                                        div()
                                                            .w_full()
                                                            .flex()
                                                            .items_center()
                                                            .gap_1p5()
                                                            .child(
                                                                div()
                                                                    .w(px(2.5))
                                                                    .h_3()
                                                                    .rounded_full()
                                                                    .bg(if active {
                                                                        accent
                                                                    } else {
                                                                        transparent_black()
                                                                    }),
                                                            )
                                                            .child(
                                                                div()
                                                                    .truncate()
                                                                    .text_xs()
                                                                    .when(active, |l| {
                                                                        l.font_semibold()
                                                                    })
                                                                    .when(!active, |l| {
                                                                        l.text_color(
                                                                            tokens
                                                                                .text
                                                                                .opacity(0.84),
                                                                        )
                                                                    })
                                                                    .child(kind.label()),
                                                            ),
                                                    )
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.show_kind(kind, window, cx);
                                                        },
                                                    ))
                                            })),
                                    )
                                })
                                .into_any_element()
                        }
                    }),
            )
            .child(self.render_custom_resources_tree(no_context, scope_locked, cx))
    }

    fn render_custom_resources_tree(
        &self,
        no_context: bool,
        scope_locked: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let tokens = SurfaceTokens::from_app(cx);
        let accent = tokens.accent;
        let contains_active = matches!(
            self.kind,
            ResourceKind::CustomResourceDefinitions | ResourceKind::Generic
        ) || self.active_crd.is_some();
        let collapsed = self.collapsed_sections.contains("Custom Resources") && !contains_active;
        let definitions_active = self.kind == ResourceKind::CustomResourceDefinitions;
        let all_api_active = self.kind == ResourceKind::Generic && self.active_crd.is_none();

        div()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap_0p5()
            .child(
                Button::new("nav-group-custom-resources")
                    .ghost()
                    .w_full()
                    .h_7()
                    .px_1()
                    .rounded_md()
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                Icon::new(if collapsed {
                                    IconName::ChevronRight
                                } else {
                                    IconName::ChevronDown
                                })
                                .text_color(tokens.muted.opacity(0.75)),
                            )
                            .child(
                                Icon::new(IconName::Inspector).text_color(if contains_active {
                                    accent
                                } else {
                                    tokens.muted
                                }),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_xs()
                                    .when(contains_active, |t| {
                                        t.font_semibold().text_color(tokens.text)
                                    })
                                    .when(!contains_active, |t| {
                                        t.text_color(tokens.text.opacity(0.86))
                                    })
                                    .child("Custom Resources"),
                            ),
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        if !this.collapsed_sections.remove("Custom Resources") {
                            this.collapsed_sections.insert("Custom Resources");
                        }
                        cx.notify();
                    })),
            )
            .when(!collapsed, |group| {
                group.child(
                    div()
                        .ml_3()
                        .pl_2()
                        .border_l_1()
                        .border_color(tokens.hairline)
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .child(
                            Button::new("nav-crd-definitions")
                                .ghost()
                                .w_full()
                                .h_7()
                                .px_2()
                                .rounded_md()
                                .selected(definitions_active)
                                .disabled(no_context || scope_locked)
                                .when(definitions_active, |btn| {
                                    btn.bg(tokens.pane_elevated)
                                        .border_1()
                                        .border_color(tokens.hairline_strong)
                                        .text_color(tokens.text)
                                })
                                .child(
                                    div()
                                        .w_full()
                                        .flex()
                                        .items_center()
                                        .gap_1p5()
                                        .child(div().w(px(2.5)).h_3().rounded_full().bg(
                                            if definitions_active {
                                                accent
                                            } else {
                                                transparent_black()
                                            },
                                        ))
                                        .child(
                                            div()
                                                .truncate()
                                                .text_xs()
                                                .when(definitions_active, |l| l.font_semibold())
                                                .when(!definitions_active, |l| {
                                                    l.text_color(tokens.text.opacity(0.84))
                                                })
                                                .child("Definitions"),
                                        ),
                                )
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.show_kind(
                                        ResourceKind::CustomResourceDefinitions,
                                        window,
                                        cx,
                                    );
                                })),
                        )
                        .children(self.discovered_crd_groups.iter().enumerate().map(
                            |(group_idx, (group_name, items))| {
                                let expanded = self.expanded_crd_groups.contains(group_name)
                                    || self
                                        .active_crd
                                        .as_ref()
                                        .is_some_and(|c| c.api.group == *group_name);
                                let toggle_group = group_name.clone();
                                div()
                                    .flex_shrink_0()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(
                                        Button::new(("nav-crd-group", group_idx))
                                            .ghost()
                                            .w_full()
                                            .h_7()
                                            .px_1()
                                            .rounded_md()
                                            .child(
                                                div()
                                                    .w_full()
                                                    .flex()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .child(
                                                        Icon::new(if expanded {
                                                            IconName::ChevronDown
                                                        } else {
                                                            IconName::ChevronRight
                                                        })
                                                        .text_color(tokens.muted.opacity(0.75)),
                                                    )
                                                    .child(
                                                        div()
                                                            .min_w_0()
                                                            .truncate()
                                                            .text_xs()
                                                            .text_color(tokens.text.opacity(0.82))
                                                            .child(group_name.clone()),
                                                    ),
                                            )
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if !this.expanded_crd_groups.remove(&toggle_group) {
                                                    this.expanded_crd_groups
                                                        .insert(toggle_group.clone());
                                                }
                                                cx.notify();
                                            })),
                                    )
                                    .when(expanded, |sub| {
                                        sub.child(
                                            div()
                                                .ml_3()
                                                .pl_2()
                                                .border_l_1()
                                                .border_color(tokens.hairline)
                                                .flex()
                                                .flex_col()
                                                .gap_0p5()
                                                .children(items.iter().enumerate().map(
                                                    |(item_idx, res)| {
                                                        let active =
                                                            self.active_crd.as_ref() == Some(res);
                                                        let target = res.clone();
                                                        Button::new((
                                                            "nav-crd-item",
                                                            group_idx * 1024 + item_idx,
                                                        ))
                                                        .ghost()
                                                        .w_full()
                                                        .h_7()
                                                        .px_2()
                                                        .rounded_md()
                                                        .selected(active)
                                                        .disabled(no_context || scope_locked)
                                                        .when(active, |btn| {
                                                            btn.bg(tokens.pane_elevated)
                                                                .border_1()
                                                                .border_color(
                                                                    tokens.hairline_strong,
                                                                )
                                                                .text_color(tokens.text)
                                                        })
                                                        .child(
                                                            div()
                                                                .w_full()
                                                                .truncate()
                                                                .text_xs()
                                                                .when(active, |l| l.font_semibold())
                                                                .when(!active, |l| {
                                                                    l.text_color(
                                                                        tokens.text.opacity(0.84),
                                                                    )
                                                                })
                                                                .child(res.api.kind.clone()),
                                                        )
                                                        .on_click(cx.listener(
                                                            move |this, _, window, cx| {
                                                                this.open_discovered_crd(
                                                                    target.clone(),
                                                                    window,
                                                                    cx,
                                                                );
                                                            },
                                                        ))
                                                    },
                                                )),
                                        )
                                    })
                            },
                        ))
                        .child(
                            Button::new("nav-all-api-resources")
                                .ghost()
                                .w_full()
                                .h_7()
                                .px_2()
                                .rounded_md()
                                .selected(all_api_active)
                                .disabled(no_context || scope_locked)
                                .when(all_api_active, |btn| {
                                    btn.bg(tokens.pane_elevated)
                                        .border_1()
                                        .border_color(tokens.hairline_strong)
                                        .text_color(tokens.text)
                                })
                                .child(
                                    div()
                                        .w_full()
                                        .truncate()
                                        .text_xs()
                                        .text_color(tokens.muted)
                                        .child("All API resources…"),
                                )
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.show_kind(ResourceKind::Generic, window, cx);
                                })),
                        ),
                )
            })
    }

    /// Top Lens-style browser tab bar (`Ingresses - do-fra1-k8s-sigmauno ×`)
    /// plus quick Terminal / AI dock buttons and Command Palette trigger.
    pub(super) fn top_tab_bar(&self, scope_locked: bool, cx: &Context<Self>) -> impl IntoElement {
        let tokens = SurfaceTokens::from_app(cx);
        let active_ctx = self.context.as_deref();
        div()
            .h(px(38.))
            .flex_shrink_0()
            .px_2()
            .bg(tokens.sidebar)
            .border_b_1()
            .border_color(tokens.hairline)
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_1()
                    .overflow_hidden()
                    .children(self.open_tabs.iter().enumerate().map(|(idx, tab)| {
                        let is_active =
                            active_ctx == Some(tab.context.as_str()) && self.kind == tab.kind;
                        let select_tab = tab.clone();
                        let close_tab = tab.clone();
                        let title = format!("{} - {}", tab.kind.label(), tab.context);
                        div()
                            .id(("workspace-tab", idx))
                            .flex()
                            .items_center()
                            .h(px(28.))
                            .pl_2p5()
                            .pr_1()
                            .gap_1p5()
                            .rounded_md()
                            .bg(if is_active {
                                tokens.canvas
                            } else {
                                transparent_black()
                            })
                            .border_1()
                            .border_color(if is_active {
                                tokens.hairline_strong
                            } else {
                                transparent_black()
                            })
                            .child(
                                Button::new(("workspace-tab-select", idx))
                                    .ghost()
                                    .h_5()
                                    .px_0p5()
                                    .disabled(scope_locked)
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1p5()
                                            .text_xs()
                                            .text_color(if is_active {
                                                tokens.text
                                            } else {
                                                tokens.muted
                                            })
                                            .child(div().size(px(6.)).rounded_full().bg(
                                                if is_active {
                                                    tokens.accent
                                                } else {
                                                    tokens.muted.opacity(0.45)
                                                },
                                            ))
                                            .child(title),
                                    )
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.activate_tab(&select_tab, window, cx);
                                    })),
                            )
                            .when(self.open_tabs.len() > 1, |pill| {
                                pill.child(
                                    Button::new(("workspace-tab-close", idx))
                                        .ghost()
                                        .h_5()
                                        .w_5()
                                        .icon(IconName::Close)
                                        .accessibility_label("Close tab")
                                        .disabled(scope_locked)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.close_tab(&close_tab, window, cx);
                                        })),
                                )
                            })
                    })),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        Button::new("topbar-terminal")
                            .ghost()
                            .h_7()
                            .icon(IconName::SquareTerminal)
                            .label("Terminal")
                            .tooltip("Open local terminal")
                            .selected(self.dock.open && self.dock.active == DockTab::Terminal)
                            .on_click(cx.listener(|this, _, window, cx| {
                                if this.dock.open && this.dock.active == DockTab::Terminal {
                                    this.dock.toggle_open();
                                    cx.notify();
                                } else {
                                    this.open_dock_terminal(window, cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("topbar-ai")
                            .ghost()
                            .h_7()
                            .icon(IconName::Bot)
                            .label("AI")
                            .tooltip("Open AI CLI terminal (codex, agy, claude…)")
                            .selected(self.dock.open && self.dock.active == DockTab::Ai)
                            .on_click(cx.listener(|this, _, window, cx| {
                                if this.dock.open && this.dock.active == DockTab::Ai {
                                    this.dock.toggle_open();
                                    cx.notify();
                                } else {
                                    this.open_dock_ai(window, cx);
                                }
                            })),
                    )
                    .child(palette_button(self.locale).on_click(cx.listener(
                        |this, _, window, cx| {
                            this.open_command_palette(window, cx);
                        },
                    ))),
            )
    }

    /// Compact inline namespace picker + optional custom override toggle used
    /// inside the single-row Lens filter bar.
    pub(super) fn namespace_controls(
        &self,
        no_context: bool,
        scope_locked: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap_1p5()
            .when(!self.custom_namespace_open, |bar| {
                bar.child(
                    div().w(px(192.)).child(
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
            .when(
                self.namespace_override.is_some() || self.all_namespaces,
                |bar| {
                    bar.child(
                        Button::new("reset-namespace")
                            .ghost()
                            .h_7()
                            .w_7()
                            .icon(IconName::Close)
                            .tooltip("Reset to context default namespace")
                            .accessibility_label("Reset to context default namespace")
                            .disabled(no_context || scope_locked)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.set_namespace(None, window, cx);
                            })),
                    )
                },
            )
            .child(
                Button::new("toggle-custom-namespace")
                    .ghost()
                    .h_7()
                    .w_7()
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
    }
}
