use std::{collections::VecDeque, sync::Arc, time::Duration};

use gpui_kit::component::{ActiveTheme, alert::Alert, scroll::Scrollbar};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::deployment_logs::{DeploymentLogSource, DeploymentLogUpdate};
use tokio::sync::mpsc;

use super::{DeploymentPanel, TAB, export::FrozenOutput, run_on_tokio, scroll_table, source_label};

const LOG_BATCH: usize = 128;
const LOG_LINES: usize = 2_000;
const LOG_LINE_BYTES: usize = 4_096;
const SCROLLBACK_NOTICE: &str = "Scrollback limit reached.";

enum Status {
    Waiting,
    Receiving,
    Ended,
    Stopped,
    Failed(String),
}

impl Status {
    fn active(&self) -> bool {
        matches!(self, Self::Waiting | Self::Receiving)
    }

    fn label(&self) -> &'static str {
        match self {
            Self::Waiting => "Waiting for logs…",
            Self::Receiving => "Following",
            Self::Ended => "Stream ended",
            Self::Stopped => "Stopped",
            Self::Failed(_) => "Could not follow",
        }
    }
}

pub(super) struct LiveView {
    sources: Vec<(String, Status)>,
    lines: VecDeque<SharedString>,
    trimmed: bool,
    error: Option<String>,
    scroll: UniformListScrollHandle,
    focus: FocusHandle,
}

impl LiveView {
    fn new(selected: &[DeploymentLogSource], cx: &mut Context<DeploymentPanel>) -> Self {
        Self {
            sources: selected
                .iter()
                .map(|source| (source_label(source), Status::Waiting))
                .collect(),
            lines: VecDeque::new(),
            trimmed: false,
            error: None,
            scroll: UniformListScrollHandle::new(),
            focus: cx.focus_handle().tab_stop(true),
        }
    }

    pub(super) fn active(&self) -> bool {
        self.sources.iter().any(|(_, status)| status.active())
    }

    fn stop(&mut self) {
        for (_, status) in &mut self.sources {
            if status.active() {
                *status = Status::Stopped;
            }
        }
    }

    fn apply(&mut self, events: &mut Vec<DeploymentLogUpdate>) {
        let at_end = self.scroll.is_scrolled_to_end() != Some(false);
        let mut appended = false;
        for event in events.drain(..) {
            match event {
                DeploymentLogUpdate::Line { source, text } => {
                    let (label, status) = &mut self.sources[source];
                    *status = Status::Receiving;
                    let mut text = format!("[{label}] {text}");
                    if text.len() > LOG_LINE_BYTES {
                        text.truncate(text.floor_char_boundary(LOG_LINE_BYTES - '…'.len_utf8()));
                        text.push('…');
                        self.trimmed = true;
                    }
                    if self.lines.len() == LOG_LINES {
                        self.lines.pop_front();
                        self.trimmed = true;
                    }
                    self.lines.push_back(text.into());
                    appended = true;
                }
                DeploymentLogUpdate::Finished { source, error } => {
                    self.sources[source].1 = match error {
                        Some(error) => Status::Failed(error.to_string()),
                        None => Status::Ended,
                    };
                }
            }
        }
        if at_end && appended {
            self.scroll.scroll_to_bottom();
        }
    }

    pub(super) fn has_output(&self) -> bool {
        !self.lines.is_empty()
            || self.error.is_some()
            || !self.active()
            || self
                .sources
                .iter()
                .any(|(_, status)| matches!(status, Status::Failed(_)))
    }

    pub(super) fn freeze(&self) -> FrozenOutput {
        freeze_live(
            &self.sources,
            &self.lines,
            self.trimmed,
            self.error.as_deref(),
        )
    }

    pub(super) fn render(&self, cx: &Context<DeploymentPanel>) -> AnyElement {
        let theme = cx.theme();
        let lines: Vec<_> = self.lines.iter().cloned().collect();
        let widest = lines
            .iter()
            .enumerate()
            .max_by_key(|(_, text)| text.len())
            .map(|(index, _)| index);
        let rows = uniform_list("deployment-live-rows", lines.len(), move |range, _, _| {
            range
                .map(|index| {
                    div()
                        .h(px(22.))
                        .px_2()
                        .whitespace_nowrap()
                        .font_family("monospace")
                        .child(lines[index].clone())
                })
                .collect()
        })
        .with_width_from_item(widest)
        .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
        .track_scroll(&self.scroll)
        .size_full();
        let scroll = self.scroll.0.borrow().base_handle.clone();
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_2()
            .child("Live logs · arrival order")
            .when(self.trimmed, |view| view.child(SCROLLBACK_NOTICE))
            .when_some(self.error.as_ref(), |view, error| {
                view.child(
                    Alert::error("deployment-live-error", error.clone())
                        .title("Could not follow Deployment logs"),
                )
            })
            .children(
                self.sources
                    .iter()
                    .enumerate()
                    .map(|(index, (source, status))| {
                        let label = format!("{source} · {}", status.label());
                        match status {
                            Status::Failed(error) => {
                                Alert::warning(("deployment-live-source", index), error.clone())
                                    .title(label)
                                    .into_any_element()
                            }
                            _ => div().child(label).into_any_element(),
                        }
                    }),
            )
            .child(
                div()
                    .id("deployment-live-output")
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .border_1()
                    .border_color(theme.border)
                    .focus(|style| style.border_color(theme.ring))
                    .role(Role::Log)
                    .aria_label("Deployment live log output in arrival order")
                    .track_focus(&self.focus)
                    .on_key_down(cx.listener(|this, event, window, cx| {
                        if let Some(live) = &this.logs.live {
                            scroll_table(
                                &live.scroll.0.borrow().base_handle,
                                &live.focus,
                                event,
                                window,
                                cx,
                            );
                        }
                    }))
                    .when(widest.is_some(), |view| {
                        view.child(rows).child(Scrollbar::new(&scroll))
                    })
                    .when(widest.is_none() && !self.active(), |view| {
                        view.child("No log lines.")
                    }),
            )
            .into_any_element()
    }
}

fn freeze_live(
    sources: &[(String, Status)],
    lines: &VecDeque<SharedString>,
    trimmed: bool,
    error: Option<&str>,
) -> FrozenOutput {
    let mut output = FrozenOutput::new("Live logs · arrival order");
    if trimmed {
        output.line(SCROLLBACK_NOTICE);
    }
    if let Some(error) = error {
        output.line("Could not follow Deployment logs");
        output.line(error);
    }
    for (source, status) in sources {
        output.line(&format!("{source} · {}", status.label()));
        if let Status::Failed(error) = status {
            output.line(error);
        }
    }
    output.line("");
    for line in lines {
        output.line(line.as_str());
    }
    if lines.is_empty() && !sources.iter().any(|(_, status)| status.active()) {
        output.line("No log lines.");
    }
    output
}

impl DeploymentPanel {
    pub(super) fn follow_logs(&mut self, revision: u64, cx: &mut Context<Self>) {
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
        self.logs.export.clear();
        self.logs.live = Some(LiveView::new(&selected, cx));
        self.logs.show_live = true;
        let (output, mut events) = mpsc::channel(LOG_BATCH);
        let response = run_on_tokio(&self.logs.runtime, async move {
            catalog
                .follow(&selected, output)
                .await
                .map_err(|error| error.to_string())
        });
        let executor = cx.background_executor().clone();
        self.logs.task = Some(cx.spawn(async move |this, cx| {
            let mut batch = Vec::with_capacity(LOG_BATCH);
            while events.recv_many(&mut batch, LOG_BATCH).await > 0 {
                let updated = this.update(cx, |this, cx| {
                    if !this.logs_current(revision) {
                        return false;
                    }
                    let Some(live) = &mut this.logs.live else {
                        return false;
                    };
                    live.apply(&mut batch);
                    cx.notify();
                    true
                });
                if updated.ok() != Some(true) {
                    return;
                }
                executor.timer(Duration::from_millis(30)).await;
            }
            let result = response
                .await
                .unwrap_or_else(|_| Err("The request ended unexpectedly.".into()));
            let _ = this.update(cx, |this, cx| {
                if this.logs_current(revision) {
                    if let Some(live) = &mut this.logs.live {
                        live.error = result.err();
                        live.stop();
                    }
                    this.logs.task = None;
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    pub(super) fn stop_log_follow(&mut self, revision: u64, cx: &mut Context<Self>) {
        if !self.logs_current(revision) {
            return;
        }
        if let Some(live) = &mut self.logs.live {
            self.logs.query.advance();
            self.logs.task = None;
            live.stop();
            cx.notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::{Status, freeze_live};

    #[test]
    fn freezes_live_arrival_order_and_visible_source_errors_and_limits() {
        let mut statuses = [
            ("web-a / app".into(), Status::Receiving),
            (
                "web-b / setup".into(),
                Status::Failed("Permission denied.".into()),
            ),
        ];
        let mut lines = VecDeque::from([
            "[web-a / app] 2026-11-30T00:00:02Z first…".into(),
            "[web-b / setup] 2026-11-30T00:00:01Z second".into(),
        ]);
        let frozen = freeze_live(&statuses, &lines, true, None);
        statuses[0].1 = Status::Stopped;
        lines.push_back("[web-a / app] after picker".into());
        assert_eq!(
            frozen.text,
            concat!(
                "Scrollback limit reached.\n",
                "web-a / app · Following\n",
                "web-b / setup · Could not follow\n",
                "Permission denied.\n\n",
                "[web-a / app] 2026-11-30T00:00:02Z first…\n",
                "[web-b / setup] 2026-11-30T00:00:01Z second\n",
            )
        );
    }
}
