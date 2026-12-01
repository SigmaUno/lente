use gpui_kit::component::{
    ActiveTheme, Disableable,
    alert::Alert,
    button::Button,
    table::{TableCell, TableRow},
};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, Context, SharedString, px};
pub(super) use lente_kube::node_inventory::list_nodes;
use lente_kube::node_inventory::{NodeInventoryError, NodeReadyState, NodeSummary};

use super::{
    Browser,
    resources::{
        ResourceKind, SortableColumn, badge, cell, mono_cell, name_cell, row_button,
        sortable_table, status_pill,
    },
    table_sort::{TableSort, sort_nodes},
};

mod actions;
mod requests;
pub(super) use actions::NodeActions;
use actions::Target;
pub(super) use requests::NodeRequests;

pub(super) const COLUMNS: [&str; 9] = [
    "Name",
    "Readiness",
    "Scheduling",
    "Kubelet",
    "OS",
    "Architecture",
    "Region",
    "Zone",
    "Node pool",
];

pub(super) fn matches_node(node: &NodeSummary, query: &str) -> bool {
    node.name.contains(query)
}

pub(super) fn row_values<'a>(node: &'a NodeSummary, missing: &'static str) -> [&'a str; 9] {
    [
        &node.name,
        ready_label(node.ready),
        scheduling_label(node.schedulable),
        node.kubelet_version.as_deref().unwrap_or(missing),
        node.operating_system.as_deref().unwrap_or(missing),
        node.architecture.as_deref().unwrap_or(missing),
        node.region.as_deref().unwrap_or(missing),
        node.zone.as_deref().unwrap_or(missing),
        node.node_pool.as_deref().unwrap_or(missing),
    ]
}

pub(super) enum NodeView {
    Rows(Vec<NodeSummary>),
    Error(NodeInventoryError),
}

impl From<Result<Vec<NodeSummary>, NodeInventoryError>> for NodeView {
    fn from(result: Result<Vec<NodeSummary>, NodeInventoryError>) -> Self {
        match result {
            Ok(rows) => Self::Rows(rows),
            Err(error) => Self::Error(error),
        }
    }
}

impl NodeView {
    pub(super) fn render(
        &self,
        query: &str,
        sort: TableSort,
        actions: &NodeActions,
        requests: &NodeRequests,
        cx: &Context<Browser>,
    ) -> AnyElement {
        let theme = cx.theme();
        match self {
            Self::Error(error) => Alert::error("node-list-error", error.to_string())
                .title(error_title(error))
                .into_any_element(),
            Self::Rows(nodes) => {
                let ready = px(112.);
                let scheduling = px(136.);
                let kubelet = px(136.);
                let os = px(90.);
                let arch = px(112.);
                let region = px(130.);
                let zone = px(142.);
                let pool = px(144.);
                let action = px(310.);
                let revision = actions.revision();
                let requests_revision = requests.revision();
                let locked = actions.locked();
                let [
                    _,
                    readiness,
                    scheduling_title,
                    kubelet_title,
                    os_title,
                    arch_title,
                    region_title,
                    zone_title,
                    pool_title,
                ] = COLUMNS;
                let mut visible: Vec<_> = nodes
                    .iter()
                    .filter(|node| matches_node(node, query))
                    .collect();
                sort_nodes(&mut visible, sort);
                sortable_table(
                    ResourceKind::Nodes,
                    sort,
                    "Nodes at cluster scope",
                    "No nodes in this cluster.",
                    nodes.is_empty(),
                    &[
                        SortableColumn::asc(readiness, ready),
                        SortableColumn::asc(scheduling_title, scheduling),
                        SortableColumn::fixed("Actions", action),
                        SortableColumn::asc(kubelet_title, kubelet),
                        SortableColumn::asc(os_title, os),
                        SortableColumn::asc(arch_title, arch),
                        SortableColumn::asc(region_title, region),
                        SortableColumn::asc(zone_title, zone),
                        SortableColumn::asc(pool_title, pool),
                    ],
                    visible.into_iter().map(|node| {
                        let target = Target::from_row(node);
                        let drain_target = target.clone();
                        let disabled = locked || target.is_none();
                        let label = if node.schedulable {
                            "Preview cordon"
                        } else {
                            "Preview uncordon"
                        };
                        let ready_color = match node.ready {
                            NodeReadyState::Ready => theme.success,
                            NodeReadyState::NotReady => theme.danger,
                            NodeReadyState::Unknown => theme.muted_foreground,
                        };
                        let sched_color = if node.schedulable {
                            theme.primary
                        } else {
                            theme.warning
                        };
                        let [
                            name,
                            ready_value,
                            scheduling_value,
                            kubelet_value,
                            os_value,
                            arch_value,
                            region_value,
                            zone_value,
                            pool_value,
                        ] = row_values(node, "—");
                        let name_target = (node.name.clone(), node.uid.clone());
                        TableRow::new()
                            .child(name_cell(
                                row_button(
                                    SharedString::from(format!("node-requests-{name}")),
                                    name.to_owned(),
                                    format!("View resource requests for Node {name}"),
                                    false,
                                    disabled,
                                )
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.open_node_requests(
                                            requests_revision,
                                            &name_target.0,
                                            &name_target.1,
                                            cx,
                                        );
                                    },
                                )),
                            ))
                            .child(
                                TableCell::new()
                                    .w(ready)
                                    .flex_shrink_0()
                                    .child(status_pill(ready_value, ready_color)),
                            )
                            .child(
                                TableCell::new()
                                    .w(scheduling)
                                    .flex_shrink_0()
                                    .child(badge(scheduling_value, sched_color)),
                            )
                            .child(
                                TableCell::new().w(action).flex_shrink_0().child(
                                    gpui_kit::div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            Button::new(SharedString::from(format!(
                                                "preview-node-scheduling-{}",
                                                node.name
                                            )))
                                            .label(label)
                                            .accessibility_label(format!(
                                                "{label} for {}",
                                                node.name
                                            ))
                                            .disabled(disabled)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Some(target) = &target {
                                                    this.preview_node(revision, target.clone(), cx);
                                                }
                                            })),
                                        )
                                        .child(
                                            Button::new(SharedString::from(format!(
                                                "preview-node-drain-{}",
                                                node.name
                                            )))
                                            .label("Preview drain")
                                            .accessibility_label(format!(
                                                "Preview drain for {}",
                                                node.name
                                            ))
                                            .disabled(disabled)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Some(target) = &drain_target {
                                                    this.preview_node_drain(
                                                        revision,
                                                        target.clone(),
                                                        cx,
                                                    );
                                                }
                                            })),
                                        ),
                                ),
                            )
                            .child(mono_cell(kubelet, kubelet_value.into()))
                            .child(cell(os, os_value.into()))
                            .child(mono_cell(arch, arch_value.into()))
                            .child(cell(region, region_value.into()))
                            .child(cell(zone, zone_value.into()))
                            .child(cell(pool, pool_value.into()))
                    }),
                    cx,
                )
            }
        }
    }
}

fn ready_label(state: NodeReadyState) -> &'static str {
    match state {
        NodeReadyState::Ready => "Ready",
        NodeReadyState::NotReady => "Not ready",
        NodeReadyState::Unknown => "Unknown",
    }
}

fn scheduling_label(schedulable: bool) -> &'static str {
    if schedulable {
        "Schedulable"
    } else {
        "Unschedulable"
    }
}

fn error_title(error: &NodeInventoryError) -> &'static str {
    match error {
        NodeInventoryError::Forbidden => "Permission denied",
        NodeInventoryError::IncompleteSnapshot => "Incomplete Node inventory",
        _ => "Could not load nodes",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::ResourceKind;

    #[test]
    fn nodes_use_typed_navigation_and_show_distinct_readiness_and_scheduling() {
        let navigation = ResourceKind::ALL[ResourceKind::Nodes as usize];
        assert_eq!(navigation.label(), "Nodes");
        assert_eq!(navigation.loading_label(), "Loading nodes…");

        for (state, label) in [
            (NodeReadyState::Ready, "Ready"),
            (NodeReadyState::NotReady, "Not ready"),
            (NodeReadyState::Unknown, "Unknown"),
        ] {
            assert_eq!(
                (ready_label(state), scheduling_label(true)),
                (label, "Schedulable")
            );
            assert_eq!(
                (ready_label(state), scheduling_label(false)),
                (label, "Unschedulable")
            );
        }
        assert!(matches!(NodeView::from(Ok(Vec::new())), NodeView::Rows(rows) if rows.is_empty()));
        assert_eq!(
            error_title(&NodeInventoryError::Forbidden),
            "Permission denied"
        );
        assert_eq!(
            error_title(&NodeInventoryError::IncompleteSnapshot),
            "Incomplete Node inventory"
        );
    }
}
