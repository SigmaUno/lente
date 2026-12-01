use std::fmt::Display;

use gpui_kit::component::{
    ActiveTheme, IconName, StyledExt,
    button::{Button, ButtonVariants},
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::{
    cluster_overview::{ClusterOverview, DeploymentTotals, Readiness},
    resource_metrics::{MetricsError, ResourceMetric},
};

use super::{Browser, ResourceKind};

pub(super) fn render(overview: &ClusterOverview, cx: &Context<Browser>) -> AnyElement {
    let theme = cx.theme();
    let pods = overview.pods.as_ref();
    let deployments = overview.deployments.as_ref();
    let nodes = overview.nodes.as_ref();
    let panels = [
        pods.ok().map(ReadinessCounts::from),
        deployments.ok().map(ReadinessCounts::from),
        nodes.ok().map(ReadinessCounts::from),
    ];
    let not_ready: usize = panels.iter().flatten().map(|counts| counts.not_ready).sum();
    let unknown: usize = panels.iter().flatten().map(|counts| counts.unknown).sum();
    let unavailable = panels.iter().filter(|counts| counts.is_none()).count();
    let has_ready_resources = panels.iter().flatten().any(|counts| counts.ready > 0);
    let (heading, icon, color) = if not_ready > 0 {
        (
            "Resources need attention",
            IconName::TriangleAlert,
            theme.warning,
        )
    } else if unknown > 0 || unavailable > 0 {
        (
            "Readiness data is incomplete",
            IconName::Info,
            theme.warning,
        )
    } else if has_ready_resources {
        (
            "Reported resources are ready",
            IconName::CircleCheck,
            theme.success,
        )
    } else {
        (
            "No active resources in this snapshot",
            IconName::Info,
            theme.muted_foreground,
        )
    };

    div()
        .flex()
        .flex_col()
        .gap_3()
        .child(node_usage(&overview.node_metrics, cx))
        .child(
            div()
                .w_full()
                .flex()
                .flex_wrap()
                .gap_3()
                .child(card(
                    ResourceKind::Pods,
                    IconName::Cpu,
                    &overview.namespace,
                    pods,
                    readiness_lines,
                    cx,
                ))
                .child(card(
                    ResourceKind::Deployments,
                    IconName::GalleryVerticalEnd,
                    &overview.namespace,
                    deployments,
                    deployment_lines,
                    cx,
                ))
                .child(card(
                    ResourceKind::Nodes,
                    IconName::HardDrive,
                    "Cluster-wide",
                    nodes,
                    readiness_lines,
                    cx,
                )),
        )
        .child(
            div()
                .p_4()
                .rounded_lg()
                .bg(theme.sidebar)
                .border_1()
                .border_color(theme.border)
                .flex()
                .flex_col()
                .gap_3()
                .child(div().text_xs().text_color(theme.muted_foreground).child("Readiness"))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(div().flex().text_color(color).child(icon))
                        .child(div().text_lg().font_semibold().child(heading)),
                )
                .child(div().text_color(theme.muted_foreground).child(format!(
                    "{not_ready} not ready · {unknown} unknown · {unavailable} inventories unavailable"
                )))
                .child(div().flex().flex_wrap().gap_2()
                    .child(open(ResourceKind::Events, "View Events", cx))
                    .child(open(ResourceKind::Metrics, "Open Metrics", cx))),
        )
        .into_any_element()
}

fn node_usage(result: &Result<Vec<ResourceMetric>, MetricsError>, cx: &Context<Browser>) -> Div {
    let theme = cx.theme();
    let body = match result {
        Ok(samples) if samples.is_empty() => div()
            .text_color(theme.muted_foreground)
            .child("No node samples reported."),
        Ok(samples) => div()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!(
                        "{} nodes reporting · highest usage by node",
                        samples.len()
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_4()
                    .child(usage_chart(
                        "CPU",
                        "cores",
                        samples,
                        |sample| sample.usage.cpu_nanocores,
                        1_000_000_000.,
                        theme.primary,
                        cx,
                    ))
                    .child(usage_chart(
                        "Memory",
                        "GiB",
                        samples,
                        |sample| sample.usage.memory_bytes,
                        1_073_741_824.,
                        theme.success,
                        cx,
                    )),
            ),
        Err(error) => div()
            .text_color(theme.muted_foreground)
            .child(error.to_string()),
    };
    div()
        .flex()
        .flex_col()
        .gap_2()
        .p_4()
        .rounded_lg()
        .bg(theme.sidebar)
        .border_1()
        .border_color(theme.border)
        .child(div().font_semibold().child("Node usage snapshot"))
        .child(body)
}

fn usage_chart(
    label: &'static str,
    unit: &'static str,
    samples: &[ResourceMetric],
    value: impl Fn(&ResourceMetric) -> u64,
    units: f64,
    color: Hsla,
    cx: &Context<Browser>,
) -> Div {
    let theme = cx.theme();
    let mut ranked: Vec<_> = samples
        .iter()
        .map(|sample| (&sample.name, value(sample)))
        .collect();
    let total: u128 = ranked.iter().map(|(_, amount)| u128::from(*amount)).sum();
    ranked.sort_unstable_by(|(left_name, left), (right_name, right)| {
        right.cmp(left).then_with(|| left_name.cmp(right_name))
    });
    let largest = ranked.first().map_or(1, |(_, amount)| (*amount).max(1));
    div()
        .min_w(px(220.))
        .flex_1()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .flex()
                .items_baseline()
                .justify_between()
                .gap_2()
                .child(div().font_semibold().child(label))
                .child(
                    div()
                        .text_sm()
                        .child(format!("{:.2} {unit} total", total as f64 / units)),
                ),
        )
        .children(ranked.into_iter().take(4).map(|(name, amount)| {
            div()
                .flex()
                .items_center()
                .gap_2()
                .text_xs()
                .child(
                    div()
                        .w(px(100.))
                        .truncate()
                        .text_color(theme.muted_foreground)
                        .child(name.clone()),
                )
                .child(
                    div()
                        .flex_1()
                        .h_2()
                        .bg(theme.muted)
                        .rounded_md()
                        .overflow_hidden()
                        .child(
                            div()
                                .h_full()
                                .w(relative((amount as f64 / largest as f64) as f32))
                                .bg(color),
                        ),
                )
                .child(
                    div()
                        .w(px(52.))
                        .text_right()
                        .child(format!("{:.2}", amount as f64 / units)),
                )
        }))
}

#[derive(Clone, Copy)]
struct ReadinessCounts {
    ready: usize,
    total: usize,
    not_ready: usize,
    unknown: usize,
}

impl From<&Readiness> for ReadinessCounts {
    fn from(value: &Readiness) -> Self {
        Self {
            ready: value.ready,
            total: value.total,
            not_ready: value.not_ready,
            unknown: value.unknown,
        }
    }
}

impl From<&DeploymentTotals> for ReadinessCounts {
    fn from(value: &DeploymentTotals) -> Self {
        Self {
            ready: value.ready,
            total: value.total,
            not_ready: value.not_ready,
            unknown: value.unknown,
        }
    }
}

fn readiness_lines(counts: &Readiness) -> Vec<String> {
    vec![
        format!("{} ready of {}", counts.ready, counts.total),
        format!(
            "{} not ready · {} unknown",
            counts.not_ready, counts.unknown
        ),
    ]
}

fn deployment_lines(counts: &DeploymentTotals) -> Vec<String> {
    let ready_replicas = counts
        .ready_replicas
        .map_or_else(|| "Unreported".into(), |ready| ready.to_string());
    vec![
        format!("{} ready · {} total", counts.ready, counts.total),
        format!(
            "{} not ready · {} unknown · {} with zero desired",
            counts.not_ready, counts.unknown, counts.desired_zero
        ),
        format!("Ready replicas · {ready_replicas}"),
        format!("Desired replicas · {}", counts.desired_replicas),
    ]
}

fn card<'a, T, E: Display>(
    kind: ResourceKind,
    icon: IconName,
    scope: &str,
    result: Result<&'a T, &E>,
    lines: impl FnOnce(&T) -> Vec<String>,
    cx: &Context<Browser>,
) -> Div
where
    ReadinessCounts: From<&'a T>,
{
    let theme = cx.theme();
    let body = match result {
        Ok(values) => {
            let counts = ReadinessCounts::from(values);
            let remaining = counts
                .total
                .saturating_sub(counts.ready + counts.not_ready + counts.unknown);
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .items_baseline()
                        .gap_1()
                        .child(
                            div()
                                .text_2xl()
                                .font_semibold()
                                .child(counts.ready.to_string()),
                        )
                        .child(
                            div()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child(format!("/ {} ready", counts.total)),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .h_2()
                        .rounded_md()
                        .overflow_hidden()
                        .bg(theme.muted)
                        .children(
                            [
                                (counts.ready, theme.success),
                                (counts.not_ready, theme.warning),
                                (counts.unknown, theme.muted_foreground),
                                (remaining, theme.muted),
                            ]
                            .into_iter()
                            .filter(|(count, _)| *count > 0)
                            .map(|(count, color)| div().w_0().flex_grow(count as f32).bg(color)),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .flex()
                        .flex_col()
                        .gap_1()
                        .children(lines(values).into_iter().skip(1)),
                )
        }
        Err(error) => div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .font_semibold()
                    .text_color(theme.warning)
                    .child("Unavailable"),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(error.to_string()),
            ),
    };
    div()
        .min_w(px(174.))
        .flex_1()
        .border_1()
        .border_color(theme.border)
        .bg(theme.sidebar)
        .rounded_lg()
        .p_4()
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .flex()
                .items_center()
                .gap_2p5()
                .child(
                    div()
                        .size_8()
                        .rounded_md()
                        .bg(theme.primary.opacity(0.14))
                        .border_1()
                        .border_color(theme.primary.opacity(0.24))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(theme.primary)
                        .child(icon),
                )
                .child(
                    div()
                        .min_w_0()
                        .child(div().font_semibold().child(kind.label()))
                        .child(
                            div()
                                .truncate()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(scope.to_owned()),
                        ),
                ),
        )
        .child(div().flex_1().child(body))
        .child(
            div()
                .flex()
                .child(open(kind, format!("Open {}", kind.label()), cx)),
        )
}

fn open(kind: ResourceKind, label: impl Into<SharedString>, cx: &Context<Browser>) -> Button {
    Button::new(("overview-open", kind as usize))
        .ghost()
        .label(label)
        .on_click(cx.listener(move |this, _, window, cx| this.show_kind(kind, window, cx)))
}

#[cfg(test)]
mod tests {
    use lente_kube::cluster_overview::{DeploymentTotals, Readiness};

    use super::{deployment_lines, readiness_lines};

    #[test]
    fn known_zeroes_and_unreported_replicas_display_differently() {
        assert_eq!(readiness_lines(&Readiness::default())[0], "0 ready of 0");
        let mut counts = DeploymentTotals {
            ready_replicas: Some(0),
            ..DeploymentTotals::default()
        };
        assert!(deployment_lines(&counts).contains(&"Ready replicas · 0".into()));
        counts.ready_replicas = None;
        assert!(deployment_lines(&counts).contains(&"Ready replicas · Unreported".into()));
    }
}
