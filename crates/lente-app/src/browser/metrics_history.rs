use std::{
    collections::VecDeque,
    time::{Duration, SystemTime},
};

use gpui_kit::component::{ActiveTheme, StyledExt, button::Button};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::resource_metrics::{ResourceMetric, ResourceUsage};

use super::{
    Browser,
    metrics::{mebibytes, millicores},
};

const WINDOW: Duration = Duration::from_secs(15 * 60);
const MAX_OBSERVATIONS: usize = 60;

#[derive(Clone, Copy)]
struct Observation {
    at: SystemTime,
    usage: ResourceUsage,
}

#[derive(Default, Debug, PartialEq, Eq)]
enum Source {
    #[default]
    Observed,
    Unchanged,
    Missing,
    Failed,
    Future,
}

#[derive(Default)]
pub(super) struct MetricsHistory {
    target: Option<(String, Option<String>)>,
    latest: Option<(Observation, String)>,
    observations: VecDeque<Observation>,
    source: Source,
}

impl MetricsHistory {
    pub(super) fn has_target(&self) -> bool {
        self.target.is_some()
    }

    pub(super) fn matches(&self, sample: &ResourceMetric) -> bool {
        self.target
            .as_ref()
            .is_some_and(|(name, namespace)| *name == sample.name && *namespace == sample.namespace)
    }

    pub(super) fn select(&mut self, sample: &ResourceMetric, now: SystemTime) -> bool {
        if self.matches(sample) {
            return false;
        }
        *self = Self {
            target: Some((sample.name.clone(), sample.namespace.clone())),
            ..Self::default()
        };
        self.record(Some(std::slice::from_ref(sample)), now);
        true
    }

    pub(super) fn record(&mut self, response: Option<&[ResourceMetric]>, now: SystemTime) {
        if !self.has_target() {
            return;
        }
        while self
            .observations
            .front()
            .is_some_and(|sample| now.duration_since(sample.at).is_ok_and(|age| age > WINDOW))
        {
            self.observations.pop_front();
        }
        let Some(response) = response else {
            self.source = Source::Failed;
            return;
        };
        let Some(sample) = response
            .iter()
            .filter(|sample| self.matches(sample))
            .max_by_key(|sample| sample.timestamp)
        else {
            self.source = Source::Missing;
            return;
        };
        let observation = Observation {
            at: sample.timestamp.into(),
            usage: sample.usage,
        };
        let Ok(age) = now.duration_since(observation.at) else {
            self.source = Source::Future;
            return;
        };
        if self
            .latest
            .as_ref()
            .is_some_and(|(latest, _)| observation.at <= latest.at)
        {
            self.source = Source::Unchanged;
            return;
        }
        self.latest = Some((observation, sample.timestamp.to_string()));
        self.source = Source::Observed;
        if age > WINDOW {
            return;
        }
        self.observations.push_back(observation);
        if self.observations.len() > MAX_OBSERVATIONS {
            self.observations.pop_front();
        }
    }

    fn points(&self, now: SystemTime) -> Vec<(f32, ResourceUsage)> {
        self.observations
            .iter()
            .filter_map(|sample| {
                let age = now.duration_since(sample.at).ok()?;
                (age <= WINDOW)
                    .then(|| (1. - age.as_secs_f32() / WINDOW.as_secs_f32(), sample.usage))
            })
            .collect()
    }

    pub(super) fn render(&self, cx: &Context<Browser>) -> Option<AnyElement> {
        let (name, _) = self.target.as_ref()?;
        let points = self.points(SystemTime::now());
        let theme = cx.theme();
        let status = match self.source {
            Source::Observed => None,
            Source::Unchanged => Some("The Metrics API returned no newer observation."),
            Source::Missing => {
                Some("The latest Metrics API response had no observation for this resource.")
            }
            Source::Failed => Some("The latest Metrics API read failed."),
            Source::Future => Some("The latest Metrics API timestamp is ahead of the local clock."),
        };
        let latest = self.latest.as_ref().map_or_else(
            || "No observation yet".into(),
            |(sample, time)| {
                format!(
                    "Latest observed · {time} · {} mCPU · {} MiB",
                    millicores(sample.usage.cpu_nanocores),
                    mebibytes(sample.usage.memory_bytes),
                )
            },
        );
        let plots = if points.is_empty() {
            div()
                .text_color(theme.muted_foreground)
                .child("No observations in the last 15 minutes.")
                .into_any_element()
        } else {
            div()
                .flex()
                .flex_wrap()
                .gap_3()
                .child(plot(
                    "CPU usage (mCPU)",
                    &points,
                    |usage| usage.cpu_nanocores,
                    millicores,
                    theme.primary,
                ))
                .child(plot(
                    "Memory usage (MiB)",
                    &points,
                    |usage| usage.memory_bytes,
                    mebibytes,
                    theme.primary,
                ))
                .into_any_element()
        };
        Some(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .border_y_1()
                .border_color(theme.border)
                .py_2()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_semibold()
                                .child(format!("{name} · Metrics history")),
                        )
                        .child(
                            Button::new("close-metrics-history")
                                .label("Close history")
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.close_metrics_history(cx)),
                                ),
                        ),
                )
                .child(
                    div()
                        .text_color(theme.muted_foreground)
                        .child("Source · Kubernetes Metrics API"),
                )
                .child(latest)
                .when_some(status, |view, status| {
                    view.child(
                        div()
                            .id("metrics-history-source-status")
                            .role(Role::Status)
                            .text_color(theme.muted_foreground)
                            .child(status),
                    )
                })
                .child(plots)
                .into_any_element(),
        )
    }
}

fn plot(
    title: &'static str,
    points: &[(f32, ResourceUsage)],
    measure: impl Fn(ResourceUsage) -> u64,
    format: impl Fn(u64) -> String,
    color: Hsla,
) -> impl IntoElement {
    let points: Vec<_> = points
        .iter()
        .map(|(x, usage)| (*x, measure(*usage)))
        .collect();
    let peak = points.iter().map(|(_, value)| *value).max().unwrap_or(0);
    let plot = canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let dot = px(4.);
            let width = (bounds.size.width - dot).max(px(0.));
            let height = (bounds.size.height - dot).max(px(0.));
            for (x, value) in points {
                let y = (value as f64 / peak.max(1) as f64) as f32;
                window.paint_quad(fill(
                    Bounds {
                        origin: point(
                            bounds.origin.x + width * x,
                            bounds.origin.y + height * (1. - y),
                        ),
                        size: size(dot, dot),
                    },
                    color,
                ));
            }
        },
    )
    .w_full()
    .h(px(42.));
    div()
        .flex_1()
        .min_w(px(160.))
        .flex()
        .flex_col()
        .child(format!("{title} · Peak {}", format(peak)))
        .child(plot)
        .child(
            div()
                .flex()
                .justify_between()
                .child("15 min ago")
                .child("Now"),
        )
}

#[cfg(test)]
mod tests {
    use super::{
        Duration, MAX_OBSERVATIONS, MetricsHistory, ResourceMetric, ResourceUsage, Source,
        SystemTime, WINDOW,
    };

    fn sample(seconds: u64, cpu_nanocores: u64) -> ResourceMetric {
        ResourceMetric {
            name: "web".into(),
            namespace: Some("team".into()),
            timestamp: time(seconds).try_into().unwrap(),
            window: "15s".into(),
            usage: ResourceUsage {
                cpu_nanocores,
                memory_bytes: 4096,
            },
        }
    }

    fn time(seconds: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)
    }

    #[test]
    fn retains_observations_across_source_gaps_without_adding_zeroes_or_duplicates() {
        let mut history = MetricsHistory::default();
        let first = sample(100, 6);
        assert!(history.select(&first, time(100)));
        assert!(!history.select(&first, time(101)));
        history.record(Some(&[sample(100, 98), sample(90, 99)]), time(105));
        assert_eq!(history.source, Source::Unchanged);
        assert_eq!(history.observations.len(), 1);
        let mut other_namespace = first.clone();
        other_namespace.namespace = Some("other".into());
        history.record(Some(&[other_namespace]), time(110));
        assert_eq!(history.source, Source::Missing);
        history.record(None, time(120));
        assert_eq!(history.source, Source::Failed);
        history.record(Some(&[sample(1_000, 99)]), time(140));
        assert_eq!(history.source, Source::Future);
        history.record(Some(&[sample(160, 4)]), time(160));
        assert_eq!(history.source, Source::Observed);
        let points = history.points(time(160));
        assert_eq!(
            points
                .iter()
                .map(|(_, point)| point.cpu_nanocores)
                .collect::<Vec<_>>(),
            [6, 4]
        );
        assert!(points[0].0 < points[1].0);
        assert_eq!(
            history.latest.as_ref().unwrap().1,
            sample(160, 0).timestamp.to_string()
        );
    }

    #[test]
    fn bounds_retention_and_clears_previous_selection() {
        let mut history = MetricsHistory::default();
        history.select(&sample(100, 1), time(100));
        for seconds in 101..=200 {
            history.record(Some(&[sample(seconds, 1)]), time(seconds));
        }
        assert_eq!(history.observations.len(), MAX_OBSERVATIONS);
        let expired = time(201) + WINDOW;
        history.record(None, expired);
        assert!(history.points(expired).is_empty());
        assert!(history.observations.is_empty());
        assert_eq!(history.latest.as_ref().unwrap().0.at, time(200));
        let mut node = sample(1_500, 0);
        node.namespace = None;
        assert!(history.select(&node, time(1_500)));
        assert_eq!(history.observations.len(), 1);
        assert_eq!(history.observations[0].usage.cpu_nanocores, 0);
    }
}
