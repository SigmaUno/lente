use std::{collections::VecDeque, sync::Arc, time::Duration};

use gpui_kit::component::{
    ActiveTheme, Disableable, IndexPath, Selectable,
    alert::Alert,
    button::Button,
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    scroll::Scrollbar,
    searchable_list::SearchableVec,
    select::{Select, SelectEvent, SelectState},
    tab::TabBar,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::{
    kubeconfig::TrustedKubeconfig,
    pod_details::{PodDetails, describe_pod},
    pod_logs::{PodLogOptions, stream_pod_logs},
};
use tokio::{runtime::Handle, sync::mpsc};

use super::{loading, run_on_tokio};

const LOG_BATCH: usize = 128;
const LOG_LINES: usize = 2_000;
const LOG_LINE_BYTES: usize = 4_096;
const LOG_ROW_HEIGHT: Pixels = px(22.);
const LOGS_TAB: usize = 2;

enum Details {
    Loading,
    Failed(String),
    Ready {
        status: String,
        events: Option<Entity<TextareaState>>,
        events_error: Option<String>,
        yaml: Entity<TextareaState>,
    },
}

#[derive(Default)]
enum LogStatus {
    #[default]
    Idle,
    Loading,
    Following,
    Paused,
    Complete,
    Ended,
    Failed(String),
}

#[derive(Default)]
struct Scrollback {
    lines: VecDeque<SharedString>,
    trimmed: bool,
}

impl Scrollback {
    fn append(&mut self, batch: &mut Vec<String>, query: &str) -> usize {
        let mut evicted_matches = 0;
        for mut line in batch.drain(..) {
            if line.len() > LOG_LINE_BYTES {
                line.truncate(line.floor_char_boundary(LOG_LINE_BYTES - '…'.len_utf8()));
                line.push('…');
                self.trimmed = true;
            }
            if self.lines.len() == LOG_LINES {
                if let Some(old) = self.lines.pop_front() {
                    evicted_matches += usize::from(old.contains(query));
                }
                self.trimmed = true;
            }
            self.lines.push_back(line.into());
        }
        evicted_matches
    }
}

pub(super) struct PodPanel {
    pub(super) name: String,
    kubeconfig: Arc<TrustedKubeconfig>,
    context: String,
    namespace: String,
    runtime: Handle,
    details: Details,
    _details_task: Task<()>,
    tab: usize,
    containers: Entity<SelectState<SearchableVec<String>>>,
    container: Option<String>,
    previous: bool,
    follow: bool,
    log_status: LogStatus,
    log_task: Option<Task<()>>,
    logs: Scrollback,
    log_scroll: UniformListScrollHandle,
    log_focus: FocusHandle,
    log_filter: Entity<InputState>,
    _subscriptions: [Subscription; 2],
}

impl PodPanel {
    pub(super) fn new(
        name: String,
        kubeconfig: Arc<TrustedKubeconfig>,
        context: String,
        namespace: String,
        runtime: Handle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let containers =
            cx.new(|cx| SelectState::new(SearchableVec::from(vec![]), None, window, cx));
        let log_filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter logs"));
        let subscriptions = [
            cx.subscribe_in(
                &containers,
                window,
                |this, _, SelectEvent::Confirm(container), _, cx| {
                    if this.container != *container {
                        this.container.clone_from(container);
                        this.start_logs(cx);
                    }
                },
            ),
            cx.subscribe(&log_filter, |this, _, event, cx| {
                if matches!(event, InputEvent::Change) {
                    this.log_scroll.scroll_to_item(0, ScrollStrategy::Top);
                    cx.notify();
                }
            }),
        ];

        let (config_source, ctx, ns, pod) = (
            kubeconfig.clone(),
            context.clone(),
            namespace.clone(),
            name.clone(),
        );
        let response = run_on_tokio(&runtime, async move {
            let config = config_source
                .select(Some(&ctx), Some(&ns))
                .map_err(|error| error.to_string())?;
            describe_pod(config, &pod)
                .await
                .map_err(|error| error.to_string())
        });
        let details_task = cx.spawn_in(window, async move |this, cx| {
            let result = response
                .await
                .unwrap_or_else(|_| Err("The request ended unexpectedly.".into()));
            let _ = this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(details) => this.show_details(details, window, cx),
                    Err(error) => this.details = Details::Failed(error),
                }
                cx.notify();
            });
        });

        Self {
            name,
            kubeconfig,
            context,
            namespace,
            runtime,
            details: Details::Loading,
            _details_task: details_task,
            tab: 0,
            containers,
            container: None,
            previous: false,
            follow: false,
            log_status: LogStatus::Idle,
            log_task: None,
            logs: Scrollback::default(),
            log_scroll: UniformListScrollHandle::new(),
            log_focus: cx.focus_handle().tab_stop(true),
            log_filter,
            _subscriptions: subscriptions,
        }
    }

    fn show_details(&mut self, details: PodDetails, window: &mut Window, cx: &mut Context<Self>) {
        self.container = details.containers.first().cloned();
        self.containers.update(cx, |state, cx| {
            state.set_items(SearchableVec::from(details.containers), window, cx);
            state.set_selected_index(
                self.container.as_ref().map(|_| IndexPath::new(0)),
                window,
                cx,
            );
        });
        let events = (!details.events.is_empty()).then(|| {
            let text = details
                .events
                .into_iter()
                .map(|event| {
                    format!(
                        "{}  {}  {}\n{}",
                        event.time, event.kind, event.reason, event.message
                    )
                })
                .collect::<Vec<_>>()
                .join("\n\n");
            cx.new(|cx| TextareaState::new(window, cx).default_value(text))
        });
        self.details = Details::Ready {
            status: details.status,
            events,
            events_error: details.events_error,
            yaml: cx.new(|cx| TextareaState::new(window, cx).default_value(details.yaml)),
        };
    }

    fn change_tab(&mut self, tab: usize, cx: &mut Context<Self>) {
        if self.tab == tab {
            return;
        }
        self.tab = tab;
        drop(self.log_task.take());
        if tab == LOGS_TAB {
            self.start_logs(cx);
        }
        cx.notify();
    }

    fn start_logs(&mut self, cx: &mut Context<Self>) {
        drop(self.log_task.take());
        self.logs = Scrollback::default();
        self.log_scroll = UniformListScrollHandle::new();
        self.log_status = LogStatus::Idle;
        cx.notify();
        let Some(container) = self.container.clone().filter(|_| self.tab == LOGS_TAB) else {
            return;
        };

        let (config_source, ctx, ns, pod) = (
            self.kubeconfig.clone(),
            self.context.clone(),
            self.namespace.clone(),
            self.name.clone(),
        );
        let follow = self.follow && !self.previous;
        let options = PodLogOptions {
            container,
            previous: self.previous,
            follow,
        };
        let (output, mut lines) = mpsc::channel(LOG_BATCH);
        let response = run_on_tokio(&self.runtime, async move {
            let config = config_source
                .select(Some(&ctx), Some(&ns))
                .map_err(|error| error.to_string())?;
            stream_pod_logs(config, &pod, options, output)
                .await
                .map_err(|error| error.to_string())
        });
        self.log_status = LogStatus::Loading;
        let executor = cx.background_executor().clone();
        self.log_task = Some(cx.spawn(async move |this, cx| {
            let mut batch = Vec::with_capacity(LOG_BATCH);
            while lines.recv_many(&mut batch, LOG_BATCH).await > 0 {
                if this
                    .update(cx, |this, cx| {
                        let query = this.log_filter.read(cx).value();
                        let at_end = follow && this.log_scroll.is_scrolled_to_end() != Some(false);
                        let evicted = this.logs.append(&mut batch, &query);
                        if at_end {
                            this.log_scroll.scroll_to_bottom();
                        } else if evicted > 0 {
                            let top = this.log_top_index();
                            this.log_scroll.scroll_to_item_strict(
                                top.saturating_sub(evicted),
                                ScrollStrategy::Top,
                            );
                        }
                        if follow {
                            this.log_status = LogStatus::Following;
                        }
                        cx.notify();
                    })
                    .is_err()
                {
                    return;
                }
                executor.timer(Duration::from_millis(30)).await;
            }
            let result = response.await;
            let _ = this.update(cx, |this, cx| {
                this.log_status = match result {
                    Ok(Ok(())) if follow => LogStatus::Ended,
                    Ok(Ok(())) => LogStatus::Complete,
                    Ok(Err(error)) => LogStatus::Failed(error),
                    Err(_) => LogStatus::Failed("The request ended unexpectedly.".into()),
                };
                cx.notify();
            });
        }));
    }

    fn toggle_follow(&mut self, cx: &mut Context<Self>) {
        self.follow = !self.follow;
        if self.follow {
            self.start_logs(cx);
        } else {
            drop(self.log_task.take());
            self.log_status = LogStatus::Paused;
            cx.notify();
        }
    }

    fn log_top_index(&self) -> usize {
        (-self.log_scroll.0.borrow().base_handle.offset().y / LOG_ROW_HEIGHT).floor() as usize
    }

    fn navigate_logs(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.modifiers != Modifiers::default() {
            return;
        }
        let handle = self.log_scroll.0.borrow().base_handle.clone();
        let page = (handle.bounds().size.height / LOG_ROW_HEIGHT)
            .floor()
            .max(1.) as usize;
        let top = self.log_top_index();
        let index = match event.keystroke.key.as_str() {
            "home" => 0,
            "end" => usize::MAX,
            "pageup" => top.saturating_sub(page),
            "pagedown" => top.saturating_add(page),
            "up" => top.saturating_sub(1),
            "down" => top.saturating_add(1),
            "left" | "right" => {
                let mut offset = handle.offset();
                let delta = if event.keystroke.key == "left" {
                    1.
                } else {
                    -1.
                };
                offset.x = (offset.x + px(48.) * delta).clamp(-handle.max_offset().x, px(0.));
                handle.set_offset(offset);
                cx.stop_propagation();
                cx.notify();
                return;
            }
            _ => return,
        };
        self.log_scroll
            .scroll_to_item_strict(index, ScrollStrategy::Top);
        cx.stop_propagation();
        cx.notify();
    }

    fn log_view(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let query = self.log_filter.read(cx).value();
        let visible = self
            .logs
            .lines
            .iter()
            .filter(|line| line.contains(query.as_str()))
            .cloned()
            .collect::<Vec<_>>();
        let widest = visible
            .iter()
            .enumerate()
            .max_by_key(|(_, line)| line.len())
            .map(|(index, _)| index);
        let empty = if self.logs.lines.is_empty() {
            "No log lines."
        } else {
            "No matching lines."
        };
        let status = match &self.log_status {
            LogStatus::Idle => "Select a container.",
            LogStatus::Loading => "Loading logs…",
            LogStatus::Following => "Following live logs",
            LogStatus::Paused => "Live follow paused",
            LogStatus::Complete => "Log request complete",
            LogStatus::Ended => "Live stream ended",
            LogStatus::Failed(_) => "Log request failed",
        };
        let has_container = self.container.is_some();
        let rows = uniform_list("log-lines", visible.len(), move |range, _, _| {
            range
                .map(|index| {
                    div()
                        .h(LOG_ROW_HEIGHT)
                        .px_2()
                        .flex()
                        .items_center()
                        .whitespace_nowrap()
                        .font_family("monospace")
                        .child(visible[index].clone())
                })
                .collect()
        })
        .with_width_from_item(widest)
        .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
        .track_scroll(&self.log_scroll)
        .size_full();
        let scroll = self.log_scroll.0.borrow().base_handle.clone();

        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_2()
            .min_h_0()
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(
                        Select::new(&self.containers)
                            .w(px(170.))
                            .placeholder("Container")
                            .accessibility_label("Log container")
                            .disabled(!has_container),
                    )
                    .children(
                        [(false, "Current"), (true, "Previous")].map(|(previous, label)| {
                            Button::new(("log-source", previous as usize))
                                .label(label)
                                .accessibility_label(format!("{label} container logs"))
                                .selected(self.previous == previous)
                                .disabled(!has_container)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if this.previous != previous {
                                        this.previous = previous;
                                        this.follow = false;
                                        this.start_logs(cx);
                                    }
                                }))
                        }),
                    )
                    .child(
                        Button::new("follow-logs")
                            .label(if self.follow {
                                "Pause follow"
                            } else {
                                "Follow live"
                            })
                            .disabled(!has_container || self.previous)
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_follow(cx))),
                    )
                    .child(
                        Button::new("reload-logs")
                            .label(if self.follow {
                                "Reconnect"
                            } else {
                                "Reload logs"
                            })
                            .disabled(
                                !has_container
                                    || matches!(
                                        self.log_status,
                                        LogStatus::Loading | LogStatus::Following
                                    ),
                            )
                            .on_click(cx.listener(|this, _, _, cx| this.start_logs(cx))),
                    )
                    .child(
                        div().min_w(px(120.)).flex_1().child(
                            Input::new(&self.log_filter).aria_label("Filter container logs"),
                        ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(status)
                    .when(self.logs.trimmed, |view| {
                        view.child("Scrollback limit reached")
                    }),
            )
            .when_some(
                match &self.log_status {
                    LogStatus::Failed(error) => Some(error),
                    _ => None,
                },
                |view, error| {
                    view.child(
                        Alert::error("log-error", error.clone())
                            .title("Could not read container logs"),
                    )
                },
            )
            .child(
                div()
                    .id("log-output")
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .border_1()
                    .border_color(theme.border)
                    .focus(|style| style.border_color(theme.ring))
                    .role(Role::Log)
                    .aria_label("Container log output")
                    .track_focus(&self.log_focus)
                    .on_key_down(cx.listener(Self::navigate_logs))
                    .when(widest.is_some(), |view| {
                        view.child(rows).child(Scrollbar::new(&scroll))
                    })
                    .when(
                        widest.is_none() && !matches!(self.log_status, LogStatus::Loading),
                        |view| view.child(div().p_2().child(empty)),
                    ),
            )
    }
}

impl Render for PodPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (status, events, events_error, yaml) = match &self.details {
            Details::Loading => return loading("Loading pod details…"),
            Details::Failed(error) => {
                return Alert::error("pod-details-error", error.clone())
                    .title("Could not load pod details")
                    .into_any_element();
            }
            Details::Ready {
                status,
                events,
                events_error,
                yaml,
            } => (status, events, events_error, yaml),
        };
        let content = match self.tab {
            LOGS_TAB => self.log_view(cx).into_any_element(),
            1 => Textarea::new(yaml)
                .h(relative(1.))
                .readonly(true)
                .font_family("monospace")
                .aria_label("Pod YAML, read only")
                .into_any_element(),
            _ => div()
                .size_full()
                .flex()
                .flex_col()
                .gap_2()
                .child(format!("Status · {status}"))
                .when_some(events_error.as_ref(), |view, error| {
                    view.child(
                        Alert::warning("pod-events-error", error.clone()).title("Related events"),
                    )
                })
                .when(events.is_none() && events_error.is_none(), |view| {
                    view.child("No related events.")
                })
                .when_some(events.as_ref(), |view, events| {
                    view.child(
                        div().flex_1().min_h_0().child(
                            Textarea::new(events)
                                .h(relative(1.))
                                .readonly(true)
                                .aria_label("Related pod events"),
                        ),
                    )
                })
                .into_any_element(),
        };

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                TabBar::new("pod-tabs")
                    .children(["Status and events", "YAML", "Logs"])
                    .selected_index(self.tab)
                    .on_click(cx.listener(|this, tab, _, cx| this.change_tab(*tab, cx))),
            )
            .child(div().flex_1().min_h_0().child(content))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fixture_log_requests_cancel_and_keep_bounded_scrollback() {
        let (send, mut receive) = mpsc::channel(1);
        let (started, ready) = tokio::sync::oneshot::channel();
        let (mut keep_open, open) = tokio::sync::oneshot::channel::<()>();
        let old = run_on_tokio(&Handle::current(), async move {
            send.send("old scope".to_string()).await.unwrap();
            started.send(()).unwrap();
            let _ = open.await;
        });
        ready.await.unwrap();
        assert_eq!(receive.recv().await.as_deref(), Some("old scope"));
        drop((old, receive));
        tokio::time::timeout(Duration::from_secs(1), keep_open.closed())
            .await
            .unwrap();

        let mut logs = Scrollback::default();
        let mut lines = (0..LOG_LINES + 1)
            .map(|i| format!("current scope {i}"))
            .collect();
        assert_eq!(logs.append(&mut lines, "current"), 1);
        assert_eq!(logs.lines.len(), LOG_LINES);
        assert_eq!(logs.lines[0].as_str(), "current scope 1");
        let mut long = vec!["🦀".repeat(LOG_LINE_BYTES)];
        logs.append(&mut long, "");
        assert!(logs.trimmed);
        let last = logs.lines.back().unwrap();
        assert!(last.len() <= LOG_LINE_BYTES);
        assert!(last.ends_with('…'));
    }
}
