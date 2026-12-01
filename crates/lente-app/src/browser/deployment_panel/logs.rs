use std::{fmt::Write, sync::Arc};

use gpui_kit::component::{
    ActiveTheme, Disableable, StyledExt,
    alert::Alert,
    button::Button,
    checkbox::Checkbox,
    input::{Textarea, TextareaState},
    scroll::{ScrollableElement, Scrollbar},
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::deployment_logs::{
    DeploymentLogSnapshot, DeploymentLogSource, DeploymentLogSources, MAX_SELECTED_SOURCES,
    combined_snapshot_lines,
};
use tokio::runtime::Handle;

use super::{
    DeploymentPanel, DeploymentSelection, DetailState, ReadAccess, loading, run_on_tokio,
    scroll_table,
};

mod export;
mod live;
use export::LogExport;
use live::LiveView;

pub(super) const TAB: usize = 3;

#[derive(Default)]
struct Query {
    revision: u64,
    selected: Vec<DeploymentLogSource>,
}

impl Query {
    fn is_current(&self, revision: u64) -> bool {
        self.revision == revision
    }

    fn clear(&mut self) {
        self.advance();
        self.selected.clear();
    }

    fn advance(&mut self) -> u64 {
        self.revision = self.revision.wrapping_add(1);
        self.revision
    }

    fn toggle(&mut self, revision: u64, source: &DeploymentLogSource, checked: bool) -> bool {
        if !self.is_current(revision) {
            return false;
        }
        match (
            checked,
            self.selected.iter().position(|item| item == source),
        ) {
            (true, None) if self.selected.len() < MAX_SELECTED_SOURCES => {
                self.selected.push(source.clone());
            }
            (false, Some(index)) => {
                self.selected.remove(index);
            }
            _ => return false,
        }
        self.advance();
        true
    }

    fn begin_read(&mut self, revision: u64) -> Option<(u64, Vec<DeploymentLogSource>)> {
        if !self.is_current(revision) || self.selected.is_empty() {
            return None;
        }
        Some((self.advance(), self.selected.clone()))
    }
}

pub(super) struct DeploymentLogs {
    access: ReadAccess,
    runtime: Handle,
    query: Query,
    sources: Option<Result<Arc<DeploymentLogSources>, String>>,
    snapshots: Option<Result<SnapshotBatch, String>>,
    show_combined: bool,
    live: Option<LiveView>,
    show_live: bool,
    task: Option<Task<()>>,
    export: LogExport,
    scroll: ScrollHandle,
    focus: FocusHandle,
}

impl DeploymentLogs {
    pub(super) fn new(
        access: ReadAccess,
        runtime: Handle,
        cx: &mut Context<DeploymentPanel>,
    ) -> Self {
        Self {
            access,
            runtime,
            query: Query::default(),
            sources: None,
            snapshots: None,
            show_combined: false,
            live: None,
            show_live: false,
            task: None,
            export: LogExport::default(),
            scroll: ScrollHandle::default(),
            focus: cx.focus_handle().tab_stop(true),
        }
    }

    pub(super) fn clear(&mut self) {
        self.query.clear();
        self.sources = None;
        self.show_combined = false;
        self.clear_output();
    }

    fn clear_output(&mut self) {
        self.task = None;
        self.export.clear();
        self.snapshots = None;
        self.live = None;
        self.show_live = false;
        self.scroll = ScrollHandle::default();
    }

    pub(super) fn view(&self, cx: &Context<DeploymentPanel>) -> AnyElement {
        let revision = self.query.revision;
        let selected = &self.query.selected;
        let panel = cx.weak_entity();
        let following = self.task.is_some() && self.live.as_ref().is_some_and(LiveView::active);
        let scope = format!(
            "Context {} · Namespace {}",
            self.access.context_name(),
            self.access.namespace_name(),
        );
        let controls = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(
                Button::new("deployment-log-refresh-sources")
                    .label("Reload sources")
                    .disabled(self.sources.is_none())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if this.logs_current(revision) {
                            this.load_log_sources(window, cx);
                            cx.notify();
                        }
                    })),
            )
            .child(
                Button::new("deployment-log-load")
                    .label("Load current logs")
                    .disabled(selected.is_empty() || self.task.is_some())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.load_current_logs(revision, window, cx);
                    })),
            )
            .child(
                Button::new("deployment-log-follow")
                    .label(if following {
                        "Stop following"
                    } else {
                        "Follow live"
                    })
                    .disabled(!following && (selected.is_empty() || self.task.is_some()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if following {
                            this.stop_log_follow(revision, cx);
                        } else {
                            this.follow_logs(revision, cx);
                        }
                    })),
            )
            .when(self.live.is_some() && self.snapshots.is_some(), |bar| {
                bar.child(
                    Checkbox::new("deployment-log-show-live")
                        .label("Show live output")
                        .checked(self.show_live)
                        .on_change(cx.listener(move |this, checked, _, cx| {
                            if this.logs_current(revision) && this.logs.show_live != *checked {
                                this.logs.export.clear();
                                this.logs.show_live = *checked;
                                cx.notify();
                            }
                        })),
                )
            })
            .child(
                Button::new("deployment-log-export")
                    .label("Export visible output")
                    .disabled(!self.can_export())
                    .on_click(cx.listener(move |this, _, _, cx| this.export_logs(revision, cx))),
            )
            .child(format!(
                "{} of {MAX_SELECTED_SOURCES} selected",
                selected.len()
            ))
            .when(
                !self.show_live && matches!(self.snapshots, Some(Ok(_))),
                |controls| {
                    controls.child(
                        Checkbox::new("deployment-log-combined")
                            .label("Combine by timestamp")
                            .checked(self.show_combined)
                            .on_change(cx.listener(move |this, checked, _, cx| {
                                if this.logs_current(revision)
                                    && this.logs.show_combined != *checked
                                {
                                    this.logs.export.clear();
                                    this.logs.show_combined = *checked;
                                    this.logs.scroll = ScrollHandle::default();
                                    cx.notify();
                                }
                            })),
                    )
                },
            );

        let sources = match &self.sources {
            None => loading("Loading owned log sources…"),
            Some(Err(error)) => Alert::error("deployment-log-source-error", error.clone())
                .title("Could not load Deployment log sources")
                .into_any_element(),
            Some(Ok(catalog)) if catalog.sources().is_empty() => div()
                .child("No owned Pod containers are available.")
                .into_any_element(),
            Some(Ok(catalog)) => div()
                .flex()
                .flex_col()
                .gap_1()
                .when_some(source_limit_notice(catalog), |view, notice| {
                    view.child(notice)
                })
                .child(
                    div()
                        .id("deployment-log-sources")
                        .role(Role::Region)
                        .aria_label("Deployment log sources")
                        .max_h(px(150.))
                        .overflow_y_scrollbar()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .children(catalog.sources().iter().enumerate().map(|(index, source)| {
                            let panel = panel.clone();
                            let source = source.clone();
                            let checked = selected.contains(&source);
                            Checkbox::new(("deployment-log-source", index))
                                .label(source_label(&source))
                                .checked(checked)
                                .disabled(!checked && selected.len() >= MAX_SELECTED_SOURCES)
                                .on_change(move |checked, _, cx| {
                                    let _ = panel.update(cx, |this, cx| {
                                        if this.logs_current(revision)
                                            && this.logs.query.toggle(revision, &source, *checked)
                                        {
                                            this.logs.clear_output();
                                            cx.notify();
                                        }
                                    });
                                })
                        })),
                )
                .into_any_element(),
        };

        let results = if let Some(live) = self.live.as_ref().filter(|_| self.show_live) {
            live.render(cx)
        } else {
            self.snapshot_results(cx)
        };
        div()
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_2()
            .child(scope)
            .child(controls)
            .when_some(self.export.notice(), |view, notice| view.child(notice))
            .child(sources)
            .child(div().flex_1().min_h_0().child(results))
            .into_any_element()
    }

    fn snapshot_results(&self, cx: &Context<DeploymentPanel>) -> AnyElement {
        match &self.snapshots {
            None if self.live.is_none() && self.sources.is_some() && self.task.is_some() => {
                loading("Loading current logs…")
            }
            None => div().into_any_element(),
            Some(Err(error)) => Alert::error("deployment-log-snapshot-error", error.clone())
                .title("Could not load Deployment logs")
                .into_any_element(),
            Some(Ok(snapshots)) => div()
                .relative()
                .size_full()
                .overflow_hidden()
                .child(
                    div()
                        .id("deployment-log-results")
                        .size_full()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .overflow_scroll()
                        .track_scroll(&self.scroll)
                        .track_focus(&self.focus)
                        .role(Role::Region)
                        .aria_label("Deployment log snapshots")
                        .border_1()
                        .border_color(transparent_black())
                        .focus(|style| style.border_color(cx.theme().ring))
                        .on_key_down(cx.listener(|this, event, window, cx| {
                            scroll_table(&this.logs.scroll, &this.logs.focus, event, window, cx);
                        }))
                        .children(
                            snapshots
                                .sources
                                .iter()
                                .enumerate()
                                .filter(|(_, snapshot)| snapshot.visible(!self.show_combined))
                                .map(|(index, snapshot)| {
                                    snapshot.render(index, !self.show_combined)
                                }),
                        )
                        .when(self.show_combined, |view| {
                            view.child(snapshots.combined.render())
                        }),
                )
                .child(Scrollbar::new(&self.scroll))
                .into_any_element(),
        }
    }
}

impl DeploymentPanel {
    fn logs_current(&self, revision: u64) -> bool {
        self.tab == TAB && self.logs.query.is_current(revision)
    }

    pub(super) fn load_log_sources(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let DetailState::Ready { details, .. } = &self.state else {
            return;
        };
        let selection = DeploymentSelection {
            name: details.summary.name.clone(),
            namespace: details.summary.namespace.clone(),
            uid: details.uid.clone(),
        };
        self.logs.clear();
        let revision = self.logs.query.revision;
        let access = self.logs.access.clone();
        let response = run_on_tokio(&self.logs.runtime, async move {
            access
                .deployment_log_sources(&selection)
                .await
                .map(Arc::new)
        });
        self.logs.task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = response
                .await
                .unwrap_or_else(|_| Err("The request ended unexpectedly.".into()));
            let _ = this.update_in(cx, |this, _, cx| {
                if this.logs_current(revision) {
                    this.logs.sources = Some(result);
                    this.logs.task = None;
                    cx.notify();
                }
            });
        }));
    }

    fn load_current_logs(&mut self, revision: u64, window: &mut Window, cx: &mut Context<Self>) {
        if self.tab != TAB || self.logs.task.is_some() {
            return;
        }
        let Some(Ok(catalog)) = &self.logs.sources else {
            return;
        };
        let Some((revision, selected)) = self.logs.query.begin_read(revision) else {
            return;
        };
        let catalog = Arc::clone(catalog);
        self.logs.clear_output();
        let response = run_on_tokio(&self.logs.runtime, async move {
            catalog
                .snapshot(&selected)
                .await
                .map(|snapshots| {
                    let combined = CombinedText::new(&snapshots);
                    (snapshots, combined)
                })
                .map_err(|error| error.to_string())
        });
        self.logs.task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = response
                .await
                .unwrap_or_else(|_| Err("The request ended unexpectedly.".into()));
            let _ = this.update_in(cx, |this, window, cx| {
                if this.logs_current(revision) {
                    this.logs.snapshots = Some(result.map(|(snapshots, combined)| {
                        SnapshotBatch {
                            sources: snapshots
                                .into_iter()
                                .map(|snapshot| SnapshotView::new(snapshot, window, cx))
                                .collect(),
                            combined: CombinedView::new(combined, window, cx),
                        }
                    }));
                    this.logs.task = None;
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }
}

fn source_limit_notice(catalog: &DeploymentLogSources) -> Option<String> {
    catalog
        .truncated()
        .then(|| format!("Showing the first {} sources.", catalog.sources().len()))
}

fn source_label(source: &DeploymentLogSource) -> String {
    format!("{} / {}", source.pod, source.container)
}

struct SnapshotBatch {
    sources: Vec<SnapshotView>,
    combined: CombinedView,
}

struct CombinedText {
    lines: String,
    unavailable: usize,
}

impl CombinedText {
    fn new(snapshots: &[DeploymentLogSnapshot]) -> Self {
        let mut lines = String::new();
        let mut unavailable = 0;
        for line in combined_snapshot_lines(snapshots) {
            if !lines.is_empty() {
                lines.push('\n');
            }
            let _ = write!(lines, "[{}] ", source_label(line.source));
            if line.timestamp.is_none() {
                unavailable += 1;
                lines.push_str("[timestamp unavailable] ");
            }
            lines.push_str(line.text);
        }
        Self { lines, unavailable }
    }
}

struct CombinedView {
    logs: Option<Entity<TextareaState>>,
    unavailable: usize,
}

impl CombinedView {
    fn new(combined: CombinedText, window: &mut Window, cx: &mut Context<DeploymentPanel>) -> Self {
        Self {
            logs: (!combined.lines.is_empty())
                .then(|| cx.new(|cx| TextareaState::new(window, cx).default_value(combined.lines))),
            unavailable: combined.unavailable,
        }
    }

    fn timestamp_notice(&self) -> Option<String> {
        (self.unavailable > 0).then(|| {
            format!(
                "Lines with missing or invalid timestamps appear last ({}).",
                self.unavailable
            )
        })
    }

    fn render(&self) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap_1()
            .flex_shrink_0()
            .child(div().font_semibold().child("Combined logs · oldest first"))
            .when_some(self.timestamp_notice(), |view, notice| view.child(notice))
            .when_some(self.logs.as_ref(), |view, logs| {
                view.child(
                    Textarea::new(logs)
                        .h(px(300.))
                        .readonly(true)
                        .font_family("monospace")
                        .aria_label("Combined Deployment log snapshot"),
                )
            })
            .when(self.logs.is_none(), |view| view.child("No log lines."))
    }
}

struct SnapshotView {
    label: String,
    logs: Option<Entity<TextareaState>>,
    error: Option<String>,
}

impl SnapshotView {
    fn new(
        snapshot: DeploymentLogSnapshot,
        window: &mut Window,
        cx: &mut Context<DeploymentPanel>,
    ) -> Self {
        Self {
            label: source_label(&snapshot.source),
            logs: (!snapshot.lines.is_empty()).then(|| {
                cx.new(|cx| TextareaState::new(window, cx).default_value(snapshot.lines.join("\n")))
            }),
            error: snapshot.error.map(|error| error.to_string()),
        }
    }

    fn visible(&self, show_lines: bool) -> bool {
        show_lines || self.error.is_some() || self.logs.is_none()
    }

    fn render(&self, index: usize, show_lines: bool) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap_1()
            .flex_shrink_0()
            .child(div().font_semibold().child(self.label.clone()))
            .when_some(self.error.as_ref(), |view, error| {
                view.child(Alert::warning(
                    ("deployment-log-error", index),
                    error.clone(),
                ))
            })
            .when_some(self.logs.as_ref().filter(|_| show_lines), |view, logs| {
                view.child(
                    Textarea::new(logs)
                        .h(px(130.))
                        .readonly(true)
                        .font_family("monospace")
                        .aria_label(format!("Current logs for {}", self.label)),
                )
            })
            .when(self.logs.is_none() && self.error.is_none(), |view| {
                view.child("No log lines.")
            })
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CombinedText, DeploymentLogSnapshot, DeploymentLogSource, MAX_SELECTED_SOURCES, Query,
        source_label,
    };

    fn source(pod: &str, uid: &str, container: &str) -> DeploymentLogSource {
        DeploymentLogSource {
            pod: pod.into(),
            pod_uid: uid.into(),
            container: container.into(),
        }
    }

    #[test]
    fn combined_text_labels_every_row_and_marks_missing_times_without_losing_text() {
        let snapshots = [
            DeploymentLogSnapshot {
                source: source("web-a", "pod-a", "app"),
                lines: vec!["no clock".into(), "2026-11-30T00:00:01Z second".into()],
                error: None,
            },
            DeploymentLogSnapshot {
                source: source("web-b", "pod-b", "setup"),
                lines: vec!["2026-11-30T00:00:00Z first".into(), "".into()],
                error: None,
            },
        ];
        let combined = CombinedText::new(&snapshots);
        assert_eq!(combined.unavailable, 2);
        assert_eq!(
            combined.lines.lines().collect::<Vec<_>>(),
            [
                "[web-b / setup] 2026-11-30T00:00:00Z first",
                "[web-a / app] 2026-11-30T00:00:01Z second",
                "[web-a / app] [timestamp unavailable] no clock",
                "[web-b / setup] [timestamp unavailable] ",
            ]
        );
        assert_eq!(snapshots[0].lines[0], "no clock");
    }

    #[test]
    fn explicit_snapshot_freezes_four_distinct_pod_container_identities() {
        let mut query = Query::default();
        assert!(query.begin_read(query.revision).is_none());
        let sources = [
            source("web-a", "pod-a", "app"),
            source("web-a", "pod-a", "setup"),
            source("web-b", "pod-b", "app"),
            source("web-b", "pod-b", "setup"),
        ];
        for source in &sources {
            assert!(query.toggle(query.revision, source, true));
        }
        assert!(!query.toggle(query.revision, &sources[0], true));
        assert!(!query.toggle(query.revision, &source("web-c", "pod-c", "app"), true));
        let old = query.revision;
        let (pending, snapshot) = query.begin_read(old).unwrap();
        assert_eq!(snapshot, sources);
        assert_eq!(source_label(&snapshot[1]), "web-a / setup");
        assert!(query.begin_read(old).is_none());

        assert!(query.toggle(pending, &sources[1], false));
        assert!(!query.is_current(pending));
        assert_eq!(snapshot.len(), MAX_SELECTED_SOURCES);
        assert_eq!(query.selected.len(), MAX_SELECTED_SOURCES - 1);
    }

    #[test]
    fn clearing_scope_rejects_old_results_and_same_name_source_callbacks() {
        let original = source("web", "old", "app");
        let replacement = source("web", "new", "app");
        let mut query = Query::default();
        assert!(query.toggle(query.revision, &original, true));
        let (pending, _) = query.begin_read(query.revision).unwrap();

        query.clear();
        assert!(!query.is_current(pending));
        assert!(!query.toggle(pending, &original, true));
        assert!(query.begin_read(query.revision).is_none());
        assert!(query.toggle(query.revision, &replacement, true));
        assert_eq!(query.begin_read(query.revision).unwrap().1, [replacement]);
        assert!(!query.is_current(pending));
    }
}
