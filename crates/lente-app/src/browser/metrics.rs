use std::time::{Duration, SystemTime};

use gpui_kit::component::{
    ActiveTheme,
    alert::Alert,
    tab::{Tab, TabBar},
    table::TableRow,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::{
    kubeconfig::KubeconfigInputError,
    resource_metrics::{MetricsError, ResourceMetric},
    resources::ResourceListError,
};

use super::{
    Browser, BrowserView, ResourceKind, config_problem,
    metrics_history::MetricsHistory,
    read_access::ReadAccess,
    resources::{SortableColumn, mono_cell, name_cell, row_button, sortable_table},
    run_on_tokio,
    table_sort::{TableSort, sort_metrics},
};

const POLL_INTERVAL: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum MetricsKind {
    #[default]
    Pod,
    Node,
}

impl MetricsKind {
    const ALL: [Self; 2] = [Self::Pod, Self::Node];

    fn tab_label(self) -> &'static str {
        match self {
            Self::Pod => "Pod metrics",
            Self::Node => "Node metrics",
        }
    }

    fn can_publish(self, request_revision: u64, browser: &Browser) -> bool {
        browser.kind == ResourceKind::Metrics
            && browser.metrics_kind == self
            && browser.metrics_revision == request_revision
    }
}

pub(super) enum MetricsReadError {
    Config(KubeconfigInputError),
    Api(MetricsError),
}

impl Browser {
    pub(super) fn fetch_metrics(&mut self, access: ReadAccess, cx: &mut Context<Self>) {
        let kind = self.metrics_kind;
        let revision = self.metrics_revision;
        let repeat = self.metrics_history.has_target();
        let runtime = self.runtime.handle().clone();
        let executor = cx.background_executor().clone();
        self.request = Some(cx.spawn(async move |this, cx| {
            loop {
                let result = run_on_tokio(&runtime, access.clone().list_metrics(kind)).await;
                let keep_polling = this
                    .update(cx, |this, cx| {
                        if !kind.can_publish(revision, this) {
                            return false;
                        }
                        let retryable =
                            matches!(&result, Ok(Ok(_) | Err(MetricsReadError::Api(_))));
                        let samples = result.as_ref().ok().and_then(|result| result.as_ref().ok());
                        this.metrics_history
                            .record(samples.map(Vec::as_slice), SystemTime::now());
                        this.view = match result {
                            Ok(Ok(rows)) => BrowserView::Metrics(Ok(rows)),
                            Ok(Err(MetricsReadError::Api(error))) => {
                                BrowserView::Metrics(Err(error))
                            }
                            Ok(Err(MetricsReadError::Config(error))) => config_problem(error),
                            Err(_) => BrowserView::Problem(
                                "Could not load metrics",
                                "Refresh to try again.",
                            ),
                        };
                        cx.notify();
                        repeat && retryable
                    })
                    .unwrap_or(false);
                if !keep_polling {
                    break;
                }
                executor.timer(POLL_INTERVAL).await;
            }
        }));
        cx.notify();
    }

    fn open_metrics_history(&mut self, kind: MetricsKind, name: &str, cx: &mut Context<Self>) {
        if self.kind != ResourceKind::Metrics || self.metrics_kind != kind {
            return;
        }
        let BrowserView::Metrics(Ok(rows)) = &self.view else {
            return;
        };
        let Some(sample) = rows
            .iter()
            .filter(|sample| sample.name == name)
            .max_by_key(|sample| sample.timestamp)
        else {
            return;
        };
        let Some(access) = self.read_access() else {
            return;
        };
        if self.metrics_history.select(sample, SystemTime::now()) {
            self.metrics_revision = self.metrics_revision.wrapping_add(1);
            drop(self.request.take());
            self.fetch_metrics(access, cx);
        }
    }

    pub(super) fn close_metrics_history(&mut self, cx: &mut Context<Self>) {
        self.metrics_history = MetricsHistory::default();
        self.metrics_revision = self.metrics_revision.wrapping_add(1);
        drop(self.request.take());
        cx.notify();
    }
}

pub(super) fn selector(
    kind: MetricsKind,
    namespace: &str,
    cx: &Context<Browser>,
) -> impl IntoElement {
    let scope = match kind {
        MetricsKind::Pod => format!("Scope · Namespace {namespace}"),
        MetricsKind::Node => "Scope · Cluster".into(),
    };
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            TabBar::new("metrics-tabs")
                .children(MetricsKind::ALL.map(|kind| Tab::new().label(kind.tab_label())))
                .selected_index(kind as usize)
                .on_click(cx.listener(|this, index, _, cx| {
                    let next = MetricsKind::ALL[*index];
                    if this.kind == ResourceKind::Metrics && this.metrics_kind != next {
                        this.metrics_kind = next;
                        this.metrics_history = MetricsHistory::default();
                        this.load_resources(false, cx);
                    }
                })),
        )
        .child(div().min_w_0().truncate().child(scope))
}

pub(super) fn content(
    kind: MetricsKind,
    query: &str,
    sort: TableSort,
    result: &Result<Vec<ResourceMetric>, MetricsError>,
    history: &MetricsHistory,
    cx: &Context<Browser>,
) -> AnyElement {
    let theme = cx.theme();
    let samples = match result {
        Ok(samples) => samples,
        Err(error) => {
            return Alert::error("metrics-error", error.to_string())
                .title(error_title(error))
                .into_any_element();
        }
    };
    let cpu = px(120.);
    let memory = px(128.);
    let timestamp = px(247.);
    let window = px(100.);
    let empty = match kind {
        MetricsKind::Pod => "No pod metrics were reported in this namespace.",
        MetricsKind::Node => "No node metrics were reported in this cluster.",
    };
    let mut visible: Vec<_> = samples
        .iter()
        .filter(|sample| sample.name.contains(query))
        .collect();
    sort_metrics(&mut visible, sort);
    sortable_table(
        ResourceKind::Metrics,
        sort,
        kind.tab_label(),
        empty,
        samples.is_empty(),
        &[
            SortableColumn::desc("CPU (mCPU)", cpu),
            SortableColumn::desc("Memory (MiB)", memory),
            SortableColumn::desc("Observed (UTC)", timestamp),
            SortableColumn::asc("Window", window),
        ],
        visible.into_iter().map(|sample| {
            let name = sample.name.clone();
            let is_selected = history.matches(sample);
            TableRow::new()
                .when(is_selected, |row| row.bg(theme.primary.opacity(0.13)))
                .child(name_cell(
                    row_button(
                        SharedString::from(format!("metrics-history-{name}")),
                        name.clone(),
                        format!("Show metrics history for {name}"),
                        is_selected,
                        false,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_metrics_history(kind, &name, cx);
                    })),
                ))
                .child(mono_cell(cpu, millicores(sample.usage.cpu_nanocores)))
                .child(mono_cell(memory, mebibytes(sample.usage.memory_bytes)))
                .child(mono_cell(timestamp, sample.timestamp.to_string()))
                .child(mono_cell(window, sample.window.clone()))
        }),
        cx,
    )
}

fn error_title(error: &MetricsError) -> &'static str {
    match error {
        MetricsError::ApiAbsent => "Metrics API not served",
        MetricsError::ApiUnavailable => "Metrics API temporarily unavailable",
        MetricsError::Forbidden(_) => "Permission denied",
        MetricsError::Request(ResourceListError::Unauthorized) => "Authentication failed",
        _ => "Could not load metrics",
    }
}

pub(super) fn millicores(nanocores: u64) -> String {
    const NANOS_PER_MILLI: u64 = 1_000_000;
    format!(
        "{}.{:06}",
        nanocores / NANOS_PER_MILLI,
        nanocores % NANOS_PER_MILLI,
    )
    .trim_end_matches('0')
    .trim_end_matches('.')
    .to_owned()
}

pub(super) fn mebibytes(bytes: u64) -> String {
    const BYTES_PER_MIB: u64 = 1024 * 1024;
    let hundredths = bytes / BYTES_PER_MIB * 100 + (bytes % BYTES_PER_MIB * 100) / BYTES_PER_MIB;
    if bytes > 0 && hundredths == 0 {
        "<0.01".into()
    } else {
        format!("{}.{:02}", hundredths / 100, hundredths % 100)
    }
}

#[cfg(test)]
mod tests {
    use super::{MetricsError, error_title, mebibytes, millicores};

    #[test]
    fn preserves_small_samples_and_distinguishes_metrics_endpoint_states() {
        assert_eq!(millicores(0), "0");
        assert_eq!(millicores(1), "0.000001");
        assert_eq!(millicores(12_500_000), "12.5");
        assert_eq!(millicores(u64::MAX), "18446744073709.551615");
        assert_eq!(mebibytes(0), "0.00");
        assert_eq!(mebibytes(1), "<0.01");
        assert_eq!(mebibytes(3 * 1024 * 1024 / 2), "1.50");
        assert!(mebibytes(u64::MAX).starts_with("17592186044415."));
        assert_eq!(
            error_title(&MetricsError::ApiAbsent),
            "Metrics API not served"
        );
        assert_eq!(
            error_title(&MetricsError::ApiUnavailable),
            "Metrics API temporarily unavailable"
        );
        assert_eq!(
            error_title(&MetricsError::Forbidden("nodes")),
            "Permission denied"
        );
    }
}
