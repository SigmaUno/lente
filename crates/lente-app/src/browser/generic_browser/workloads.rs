use std::fmt::Display;

use gpui_kit::component::{StyledExt, alert::Alert, button::Button, table::TableRow};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::{
    discovery::{DiscoveredResource, verbs},
    generic_resources::GenericObjectSummary,
    pods::PodSummary,
    resources::valid_resource_uid,
    workload_summary::{WorkloadDetails, WorkloadSummary, supports_workload_summary},
};

use super::{GenericBrowser, Load, ObjectSummary, cell, name_cell, reported_list, table};

impl EventEmitter<PodSummary> for GenericBrowser {}

impl GenericBrowser {
    fn open_workload_pod(&self, pod: &PodSummary, revision: u64, cx: &mut Context<Self>) {
        if self.row_revision != revision || !self.show_summary {
            return;
        }
        if let Load::Ready(ObjectSummary::Workload(summary)) = &self.summary
            && self.selected.as_ref() == Some(&summary.object)
            && pod.namespace == self.namespace
            && pod.uid.as_deref().is_some_and(valid_resource_uid)
            && summary.pods.as_ref().is_ok_and(|pods| pods.contains(pod))
        {
            cx.emit(pod.clone());
        }
    }
}

pub(super) fn eligible(
    resource: &DiscoveredResource,
    object: &GenericObjectSummary,
    namespace: &str,
) -> bool {
    supports_workload_summary(resource)
        && resource.read_verbs.contains(&verbs::GET)
        && object.namespace.as_deref() == Some(namespace)
        && object.uid.as_deref().is_some_and(valid_resource_uid)
}

pub(super) fn render(
    summary: &WorkloadSummary,
    revision: u64,
    cx: &Context<GenericBrowser>,
) -> AnyElement {
    let pods = match &summary.pods {
        Ok(pods) => {
            let columns = [("Status", px(155.)), ("Restarts", px(90.))];
            table(
                "Related Pods",
                "This workload has no related Pods.",
                pods.is_empty(),
                &columns,
                pods.iter().map(|pod| {
                    let target = pod.clone();
                    TableRow::new()
                        .child(name_cell(
                            Button::new(SharedString::from(format!("workload-pod-{}", pod.name)))
                                .label(pod.name.clone())
                                .accessibility_label(format!("Open Pod {}", pod.name))
                                .w_full()
                                .min_w_0()
                                .justify_start()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.open_workload_pod(&target, revision, cx);
                                })),
                        ))
                        .child(cell(columns[0].1, pod.status.clone()))
                        .child(cell(columns[1].1, pod.restarts.to_string()))
                }),
            )
        }
        Err(error) => Alert::warning("workload-pods-error", error.clone())
            .title("Related Pods unavailable")
            .into_any_element(),
    };
    overview(summary)
        .child(div().font_semibold().child("Related Pods"))
        .child(pods)
        .into_any_element()
}

fn overview(summary: &WorkloadSummary) -> Div {
    let pane = div().flex().flex_col().gap_3().p_2().child(
        div()
            .flex()
            .flex_wrap()
            .gap_3()
            .when(
                matches!(
                    summary.details,
                    WorkloadDetails::StatefulSet { .. } | WorkloadDetails::DaemonSet(_)
                ),
                |row| row.child(field("Update strategy", summary.update_strategy.as_deref())),
            )
            .child(field("Generation", summary.generation)),
    );
    match &summary.details {
        WorkloadDetails::StatefulSet {
            desired_replicas,
            rolling_partition,
            status,
        } => {
            let pane = pane.child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_3()
                    .child(field("Desired replicas", *desired_replicas))
                    .child(field("Rolling update partition", *rolling_partition)),
            );
            let Some(status) = status else {
                return pane.child("Status has not been reported.");
            };
            pane.child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_3()
                    .child(field("Total replicas", status.replicas))
                    .child(field(
                        "Replicas at current revision",
                        status.current_replicas,
                    ))
                    .child(field("Ready replicas", status.ready_replicas))
                    .child(field("Available replicas", status.available_replicas))
                    .child(field("Updated replicas", status.updated_replicas)),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_3()
                    .child(field("Observed generation", status.observed_generation))
                    .child(field(
                        "Current revision",
                        status.current_revision.as_deref(),
                    ))
                    .child(field("Update revision", status.update_revision.as_deref())),
            )
        }
        WorkloadDetails::DaemonSet(None) => pane.child("Status has not been reported."),
        WorkloadDetails::DaemonSet(Some(status)) => pane
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_3()
                    .child(field("Desired nodes", status.desired_number_scheduled))
                    .child(field(
                        "Currently scheduled nodes",
                        status.current_number_scheduled,
                    ))
                    .child(field("Ready nodes", status.number_ready))
                    .child(field("Available nodes", status.number_available))
                    .child(field("Updated nodes", status.updated_number_scheduled))
                    .child(field("Unavailable nodes", status.number_unavailable))
                    .child(field("Misscheduled nodes", status.number_misscheduled)),
            )
            .child(field("Observed generation", status.observed_generation)),
        WorkloadDetails::ReplicaSet {
            desired_replicas,
            status,
            controller,
        } => {
            let owner = controller.as_ref().map(|owner| {
                format!(
                    "{} {} ({}) · UID {}",
                    owner.kind, owner.name, owner.api_version, owner.uid
                )
            });
            let pane = pane
                .child(field("Reported controller", owner))
                .child(field("Desired replicas", *desired_replicas));
            if let Some(status) = status {
                pane.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_3()
                        .child(field("Observed replicas", status.replicas))
                        .child(field("Ready replicas", status.ready_replicas))
                        .child(field("Available replicas", status.available_replicas)),
                )
                .child(field("Observed generation", status.observed_generation))
            } else {
                pane.child("Status has not been reported.")
            }
        }
        WorkloadDetails::Job {
            desired_completions,
            status,
        } => {
            let pane = pane.child(field("Desired completions", *desired_completions));
            let Some(status) = status else {
                return pane.child("Status has not been reported.");
            };
            pane.child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_3()
                    .child(field("Succeeded Pods", status.succeeded))
                    .child(field("Failed Pods", status.failed))
                    .child(field("Active Pods", status.active)),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_3()
                    .child(field(
                        "Started at",
                        status.start_time.as_ref().map(|time| time.0),
                    ))
                    .child(field(
                        "Completed successfully at",
                        status.completion_time.as_ref().map(|time| time.0),
                    )),
            )
            .child(div().font_semibold().child("Conditions"))
            .child(reported_list(
                status.conditions.as_deref(),
                "Conditions have not been reported.",
                "No conditions.",
                |condition| {
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_3()
                        .child(format!(
                            "{} · {}",
                            condition.condition_type, condition.status
                        ))
                        .when_some(condition.reason.as_ref(), |row, reason| {
                            row.child(reason.clone())
                        })
                },
            ))
        }
    }
}

fn field(label: &str, value: Option<impl Display>) -> String {
    match value {
        Some(value) => format!("{label} · {value}"),
        None => format!("{label} · Unreported"),
    }
}

#[cfg(test)]
mod tests {
    use super::field;

    #[test]
    fn reported_zero_has_a_distinct_label() {
        assert_eq!(
            field("Available replicas", None::<u32>),
            "Available replicas · Unreported"
        );
        assert_eq!(
            field("Available replicas", Some(0)),
            "Available replicas · 0"
        );
    }
}
