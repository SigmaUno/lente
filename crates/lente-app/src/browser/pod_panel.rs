use std::{collections::VecDeque, future::Future, time::Duration};

use gpui_kit::component::{
    ActiveTheme, Disableable, IconName, IndexPath, Selectable, StyledExt,
    alert::Alert,
    button::{Button, ButtonVariants},
    checkbox::Checkbox,
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    popover::Popover,
    scroll::{ScrollableElement, Scrollbar},
    searchable_list::SearchableVec,
    select::{Select, SelectEvent, SelectState},
    tab::TabBar,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::{
    ollama::{LOG_EXCERPT_BYTES, LOG_EXCERPT_LIMIT, LogEvidenceRedactor, RedactedLogExcerpt},
    pod_details::{PodDetails, PodEvidence, PodOwnerEvidence},
    pod_logs::PodLogOptions,
    pods::PodSummary,
};
use tokio::{
    runtime::Handle,
    sync::{mpsc, oneshot},
};

use super::{loading, read_access::ReadAccess, run_on_tokio};

mod delete;
mod eviction;
mod evidence;
mod log_export;
mod port_forward;
mod prometheus;
mod sessions;
mod trivy;
mod volumes;

use delete::DeleteAction;
pub(super) use delete::PodDeleteEvent;
use eviction::{EVICTION_TAB, EvictionAction};
use evidence::EvidencePreview;
use log_export::LogExport;
use port_forward::{PORT_FORWARD_TAB, PortForwardView};
use prometheus::{PROMETHEUS_TAB, PrometheusView};
use sessions::{SESSIONS_TAB, SessionView};
use trivy::{TRIVY_TAB, TrivyView};
use volumes::{VOLUMES_TAB, VolumeUsageView};

const MAX_LOG_SOURCES: usize = 4;
const LOG_BATCH: usize = 128;
const LOG_LINES: usize = 2_000;
const LOG_LINE_BYTES: usize = 4_096;
const LOG_ROW_HEIGHT: Pixels = px(22.);
const LOGS_TAB: usize = 2;

enum Details {
    Loading,
    Failed(String),
    Ready {
        uid: String,
        status: String,
        evidence: Box<PodEvidence>,
        events: Option<Entity<TextareaState>>,
        events_error: Option<String>,
        yaml_raw: String,
        yaml_scroll: ScrollHandle,
    },
}

enum LogStatus {
    Loading,
    Following,
    Paused,
    Complete,
    Ended,
    Failed(String),
}

impl LogStatus {
    fn label(&self) -> &'static str {
        match self {
            Self::Loading => "Loading logs…",
            Self::Following => "Following live logs",
            Self::Paused => "Live follow paused",
            Self::Complete => "Log request complete",
            Self::Ended => "Live stream ended",
            Self::Failed(_) => "Log request failed",
        }
    }

    fn active(&self) -> bool {
        matches!(self, Self::Loading | Self::Following)
    }
}

struct LogSource {
    container: String,
    status: LogStatus,
}

fn start_log_stream<F>(
    runtime: &Handle,
    work: impl FnOnce(mpsc::Sender<String>) -> F,
) -> (
    mpsc::Receiver<String>,
    oneshot::Receiver<Result<(), String>>,
)
where
    F: Future<Output = Result<(), String>> + Send + 'static,
{
    let (send, receive) = mpsc::channel(LOG_BATCH);
    (receive, run_on_tokio(runtime, work(send)))
}

fn update_selection(selected: &mut Vec<String>, container: &str, checked: bool) -> bool {
    match (checked, selected.iter().position(|name| name == container)) {
        (true, None) if selected.len() < MAX_LOG_SOURCES => {
            selected.push(container.to_owned());
            true
        }
        (false, Some(index)) => {
            selected.remove(index);
            true
        }
        _ => false,
    }
}

#[derive(Clone)]
struct LogLine {
    id: usize,
    text: SharedString,
    container: SharedString,
    sensitive: bool,
}

#[derive(Default)]
struct Scrollback {
    lines: VecDeque<LogLine>,
    trimmed: bool,
    next_id: usize,
    selected: Vec<usize>,
}

impl Scrollback {
    fn clear(&mut self) {
        self.lines.clear();
        self.selected.clear();
        self.trimmed = false;
    }

    fn select(&mut self, id: usize, checked: bool) {
        if checked {
            if self.selected.len() < LOG_EXCERPT_LIMIT
                && !self.selected.contains(&id)
                && self.lines.iter().any(|line| line.id == id)
            {
                self.selected.push(id);
            }
        } else {
            self.selected.retain(|selected| *selected != id);
        }
    }

    fn excerpts(&self, previous: bool) -> Vec<RedactedLogExcerpt> {
        self.lines
            .iter()
            .filter(|line| self.selected.contains(&line.id))
            .filter_map(|line| {
                RedactedLogExcerpt::new(
                    line.id,
                    &line.container,
                    previous,
                    &line.text,
                    line.sensitive,
                )
            })
            .collect()
    }

    fn matching(&self, query: &str) -> impl Iterator<Item = &LogLine> {
        self.lines
            .iter()
            .filter(move |line| line.text.contains(query))
    }

    fn filtered(&self, query: &str) -> Vec<SharedString> {
        self.matching(query).map(|line| line.text.clone()).collect()
    }

    fn append(
        &mut self,
        batch: &mut Vec<String>,
        source: &SharedString,
        tagged: bool,
        query: &str,
        redactor: &mut LogEvidenceRedactor,
    ) -> usize {
        let mut evicted_matches = 0;
        for mut line in batch.drain(..) {
            let sensitive = redactor.is_sensitive(&line);
            if tagged {
                line = format!("[{source}] {line}");
            }
            if line.len() > LOG_LINE_BYTES {
                line.truncate(line.floor_char_boundary(LOG_LINE_BYTES - '…'.len_utf8()));
                line.push('…');
                self.trimmed = true;
            }
            if self.lines.len() == LOG_LINES {
                if let Some(old) = self.lines.pop_front() {
                    evicted_matches += usize::from(old.text.contains(query));
                    self.select(old.id, false);
                }
                self.trimmed = true;
            }
            self.next_id += 1;
            self.lines.push_back(LogLine {
                id: self.next_id,
                text: line.into(),
                container: source.clone(),
                sensitive,
            });
        }
        evicted_matches
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct PodTarget {
    pub(super) name: String,
    pub(super) expected_uid: Option<String>,
}

impl PodTarget {
    pub(super) fn matches_summary(&self, pod: &PodSummary) -> bool {
        self.name == pod.name
            && self
                .expected_uid
                .as_ref()
                .is_none_or(|uid| pod.uid.as_ref() == Some(uid))
    }

    fn verified_action_uid(&self, details_uid: &str) -> Option<&str> {
        self.expected_uid
            .as_deref()
            .filter(|uid| *uid == details_uid && lente_kube::resources::valid_resource_uid(uid))
    }

    fn validate_uid(&self, uid: &str) -> Result<(), &'static str> {
        if self
            .expected_uid
            .as_deref()
            .is_some_and(|expected| expected != uid)
        {
            return Err("This pod was replaced. Select it again from a current pod list.");
        }
        Ok(())
    }
}

pub(super) struct PodPanel {
    pub(super) target: PodTarget,
    access: ReadAccess,
    runtime: Handle,
    details: Details,
    _details_task: Task<()>,
    evidence: EvidencePreview,
    eviction: EvictionAction,
    delete: DeleteAction,
    show_delete: bool,
    prometheus: PrometheusView,
    volumes: VolumeUsageView,
    trivy: TrivyView,
    session: SessionView,
    port_forward: PortForwardView,
    tab: usize,
    containers: Entity<SelectState<SearchableVec<String>>>,
    container: Option<String>,
    available_containers: Vec<String>,
    multiple: Option<Vec<String>>,
    previous: bool,
    follow: bool,
    log_sources: Vec<LogSource>,
    log_tasks: Vec<Task<()>>,
    log_revision: u64,
    logs: Scrollback,
    log_export: LogExport,
    log_scroll: UniformListScrollHandle,
    log_focus: FocusHandle,
    log_filter: Entity<InputState>,
    _subscriptions: [Subscription; 2],
}

impl PodPanel {
    pub(super) fn new(
        target: PodTarget,
        access: ReadAccess,
        runtime: Handle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let containers =
            cx.new(|cx| SelectState::new(SearchableVec::from(vec![]), None, window, cx));
        let log_filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter logs"));
        let prometheus = PrometheusView::new(window, cx);
        let volumes = VolumeUsageView::new(window, cx);
        let session = SessionView::new(window, cx);
        let port_forward = PortForwardView::new(window, cx);
        let subscriptions = [
            cx.subscribe_in(
                &containers,
                window,
                |this, _, SelectEvent::Confirm(container), _, cx| {
                    if this.multiple.is_none() && this.container != *container {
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

        let read = access.clone();
        let pod = target.clone();
        let response = run_on_tokio(&runtime, async move {
            let details = read.describe_pod(&pod.name).await?;
            pod.validate_uid(&details.uid).map_err(str::to_owned)?;
            Ok(details)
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
            target,
            access,
            runtime,
            details: Details::Loading,
            _details_task: details_task,
            evidence: EvidencePreview::default(),
            eviction: EvictionAction::default(),
            delete: DeleteAction::default(),
            show_delete: false,
            prometheus,
            volumes,
            trivy: TrivyView::new(cx),
            session,
            port_forward,
            tab: 0,
            containers,
            container: None,
            available_containers: Vec::new(),
            multiple: None,
            previous: false,
            follow: false,
            log_sources: Vec::new(),
            log_tasks: Vec::new(),
            log_revision: 0,
            logs: Scrollback::default(),
            log_export: LogExport::default(),
            log_scroll: UniformListScrollHandle::new(),
            log_focus: cx.focus_handle().tab_stop(true),
            log_filter,
            _subscriptions: subscriptions,
        }
    }

    fn show_details(&mut self, details: PodDetails, window: &mut Window, cx: &mut Context<Self>) {
        self.volumes
            .set_claims(details.persistent_volume_claims, window, cx);
        self.container = details.containers.first().cloned();
        self.session.set_default_container(self.container.clone());
        self.available_containers = details.containers.clone();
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
            uid: details.uid,
            status: details.status,
            evidence: Box::new(details.evidence),
            events,
            events_error: details.events_error,
            yaml_raw: details.yaml,
            yaml_scroll: ScrollHandle::default(),
        };
        if self.tab == LOGS_TAB {
            self.start_logs(cx);
        }
    }

    fn verified_action_uid(&self) -> Option<&str> {
        match &self.details {
            Details::Ready { uid, .. } => self.target.verified_action_uid(uid),
            _ => None,
        }
    }

    pub(super) fn dock_terminal(&self, window: &Window, cx: &Context<Self>) -> AnyElement {
        self.session_view(window, cx)
    }

    pub(super) fn dock_ai(&self, cx: &Context<Self>) -> AnyElement {
        if self.evidence.is_open() {
            return self.evidence_view(cx);
        }
        let tokens = crate::ui::SurfaceTokens::from_app(cx);
        let ready =
            matches!(&self.details, Details::Ready { uid, .. } if self.evidence.permits(uid));
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .p_4()
            .child(
                div()
                    .w_full()
                    .max_w(px(460.))
                    .p_5()
                    .rounded_lg()
                    .bg(tokens.pane)
                    .border_1()
                    .border_color(tokens.hairline)
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_3()
                    .child(crate::ui::meta_chip("LENTE LOCAL AI · OLLAMA", cx))
                    .child(
                        div()
                            .text_base()
                            .font_semibold()
                            .text_color(tokens.text)
                            .child(format!("Diagnose {}", self.target.name)),
                    )
                    .child(
                        div()
                            .text_center()
                            .text_xs()
                            .text_color(tokens.muted)
                            .child(
                                "Assemble bounded, redacted status, events, and selected log excerpts and review everything locally before sending to Ollama.",
                            ),
                    )
                    .child(
                        Button::new("dock-open-pod-evidence")
                            .icon(IconName::Bot)
                            .label(if ready {
                                "Prepare Pod evidence"
                            } else {
                                "Loading Pod details…"
                            })
                            .disabled(!ready)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_evidence(window, cx);
                            })),
                    ),
            )
            .into_any_element()
    }

    pub(super) fn inspect_logs_button(pod: Entity<Self>, locked: bool) -> Button {
        Button::new("inspect-pod-logs")
            .label("Logs")
            .icon(IconName::FileText)
            .accessibility_label("Open container logs")
            .disabled(locked)
            .on_click(move |_, _, cx| {
                pod.update(cx, |this, cx| this.change_tab(LOGS_TAB, cx));
            })
    }

    fn summary(&self, status: &str, evidence: &PodEvidence, cx: &Context<Self>) -> Div {
        let theme = cx.theme();
        let owner = match &evidence.owner {
            PodOwnerEvidence::NoController => "Standalone Pod".into(),
            PodOwnerEvidence::Controller { kind, name } => format!("{kind} / {name}"),
            PodOwnerEvidence::Unavailable => "Unavailable".into(),
        };
        let containers = if self.available_containers.is_empty() {
            "None reported".into()
        } else {
            self.available_containers.join(", ")
        };
        div()
            .flex()
            .flex_col()
            .border_1()
            .border_color(theme.border)
            .rounded_md()
            .bg(theme.sidebar)
            .children(
                [
                    ("Status", status.to_owned()),
                    ("Namespace", self.access.namespace_name().to_owned()),
                    ("Controller", owner),
                    ("Containers", containers),
                ]
                .into_iter()
                .map(|(label, value)| {
                    div()
                        .flex()
                        .gap_2()
                        .px_3()
                        .py_2()
                        .child(
                            div()
                                .w(px(90.))
                                .flex_shrink_0()
                                .text_color(theme.muted_foreground)
                                .child(label),
                        )
                        .child(div().min_w_0().flex_1().child(value))
                }),
            )
    }

    fn change_tab(&mut self, tab: usize, cx: &mut Context<Self>) {
        if self.tab == tab || self.delete.applying() {
            return;
        }
        if self.tab == EVICTION_TAB {
            self.eviction.discard_preview();
            self.delete.discard_preview();
        }
        if self.tab == PROMETHEUS_TAB {
            self.prometheus.cancel();
        }
        if self.tab == VOLUMES_TAB {
            self.volumes.cancel();
        }
        if self.tab == TRIVY_TAB {
            self.trivy.cancel();
        }
        self.evidence.close();
        self.tab = tab;
        if tab == TRIVY_TAB {
            self.load_trivy_links(cx);
        }
        if tab == LOGS_TAB {
            self.start_logs(cx);
        } else {
            self.stop_logs();
            cx.notify();
        }
    }

    pub(super) fn cancel(&mut self) {
        if self.delete.applying() {
            return;
        }
        self.evidence.close();
        self.logs.clear();
        self.tab = 0;
        self.stop_logs();
        self.eviction.cancel();
        self.delete.cancel();
        self.prometheus.cancel();
        self.volumes.cancel();
        self.trivy.cancel();
        self.session.cancel();
        self.port_forward.cancel();
    }

    pub(super) fn reconcile_target(&mut self, pods: &[PodSummary]) -> bool {
        let missing = !pods.iter().any(|pod| {
            pod.namespace == self.access.namespace_name() && self.target.matches_summary(pod)
        });
        let eviction_changed = self.eviction.set_missing(missing);
        let delete_changed = self.delete.set_missing(missing);
        let history_changed = self.prometheus.set_missing(missing);
        let evidence_changed = self.observe_evidence_pod(pods);
        self.volumes.set_missing(missing)
            || history_changed
            || eviction_changed
            || delete_changed
            || evidence_changed
    }

    fn stop_logs(&mut self) {
        self.log_revision = self.log_revision.wrapping_add(1);
        self.log_tasks.clear();
    }

    fn toggle_multiple(&mut self, cx: &mut Context<Self>) {
        if self.available_containers.len() < 2 || self.tab != LOGS_TAB {
            return;
        }
        self.multiple = self.multiple.is_none().then(Vec::new);
        self.follow = false;
        self.start_logs(cx);
    }

    fn choose_log_source(&mut self, container: &str, checked: bool, cx: &mut Context<Self>) {
        if self.tab == LOGS_TAB
            && self
                .available_containers
                .iter()
                .any(|name| name == container)
            && let Some(selected) = &mut self.multiple
            && update_selection(selected, container, checked)
        {
            self.start_logs(cx);
        }
    }

    fn start_logs(&mut self, cx: &mut Context<Self>) {
        self.stop_logs();
        self.logs.clear();
        self.log_scroll = UniformListScrollHandle::new();
        self.log_sources.clear();
        cx.notify();
        let Details::Ready { uid, .. } = &self.details else {
            return;
        };
        if self.tab != LOGS_TAB {
            return;
        }

        let containers = self
            .multiple
            .clone()
            .unwrap_or_else(|| self.container.iter().cloned().collect());
        let tagged = self.multiple.is_some();
        let previous = !tagged && self.previous;
        let follow = self.follow && !previous;
        let revision = self.log_revision;
        for (index, container) in containers.into_iter().enumerate() {
            self.log_sources.push(LogSource {
                container: container.clone(),
                status: LogStatus::Loading,
            });
            let access = self.access.clone();
            let pod = self.target.name.clone();
            let options = PodLogOptions {
                container: container.clone(),
                previous,
                follow,
                expected_uid: Some(uid.clone()),
            };
            let container = SharedString::from(container);
            let (mut lines, response) = start_log_stream(&self.runtime, |output| async move {
                access.stream_logs(&pod, options, output).await
            });
            let executor = cx.background_executor().clone();
            self.log_tasks.push(cx.spawn(async move |this, cx| {
                let mut batch = Vec::with_capacity(LOG_BATCH);
                let mut redactor = LogEvidenceRedactor::default();
                while lines.recv_many(&mut batch, LOG_BATCH).await > 0 {
                    let keep = this.update(cx, |this, cx| {
                        if this.log_revision != revision {
                            return false;
                        }
                        let query = this.log_filter.read(cx).value();
                        let at_end = follow && this.log_scroll.is_scrolled_to_end() != Some(false);
                        let evicted =
                            this.logs
                                .append(&mut batch, &container, tagged, &query, &mut redactor);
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
                            this.log_sources[index].status = LogStatus::Following;
                        }
                        cx.notify();
                        true
                    });
                    if keep.ok() != Some(true) {
                        return;
                    }
                    executor.timer(Duration::from_millis(30)).await;
                }
                let result = response.await;
                let _ = this.update(cx, |this, cx| {
                    if this.log_revision != revision {
                        return;
                    }
                    this.log_sources[index].status = match result {
                        Ok(Ok(())) if follow => LogStatus::Ended,
                        Ok(Ok(())) => LogStatus::Complete,
                        Ok(Err(error)) => LogStatus::Failed(error),
                        Err(_) => LogStatus::Failed("The request ended unexpectedly.".into()),
                    };
                    cx.notify();
                });
            }));
        }
    }

    fn toggle_follow(&mut self, cx: &mut Context<Self>) {
        if self.tab != LOGS_TAB
            || self.log_sources.is_empty()
            || (self.multiple.is_none() && self.previous)
        {
            return;
        }
        self.follow = !self.follow;
        if self.follow {
            self.start_logs(cx);
        } else {
            self.stop_logs();
            for source in &mut self.log_sources {
                if source.status.active() {
                    source.status = LogStatus::Paused;
                }
            }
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

    fn multiple_picker(&self, selected: &[String], cx: &Context<Self>) -> Popover {
        let selected = selected.to_vec();
        let available = self.available_containers.clone();
        let panel = cx.weak_entity();
        Popover::new("log-source-picker")
            .trigger(
                Button::new("choose-log-sources")
                    .label(format!("Containers · {}/{MAX_LOG_SOURCES}", selected.len())),
            )
            .content(move |_, _, _| {
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .w(px(235.))
                    .max_h(px(180.))
                    .overflow_y_scrollbar()
                    .children(available.iter().map(|name| {
                        let checked = selected.contains(name);
                        let panel = panel.clone();
                        let container = name.clone();
                        Checkbox::new(SharedString::from(format!("log-source-{name}")))
                            .label(name.clone())
                            .checked(checked)
                            .disabled(!checked && selected.len() == MAX_LOG_SOURCES)
                            .on_change(move |checked, _, cx| {
                                let _ = panel.update(cx, |this, cx| {
                                    this.choose_log_source(&container, *checked, cx)
                                });
                            })
                    }))
            })
    }

    fn log_view(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let query = self.log_filter.read(cx).value();
        let visible: Vec<_> = self.logs.matching(query.as_str()).cloned().collect();
        let exporting = self.log_export.task.is_some();
        let widest = visible
            .iter()
            .enumerate()
            .max_by_key(|(_, line)| line.text.len())
            .map(|(index, _)| index);
        let empty = if self.logs.lines.is_empty() {
            "No log lines."
        } else {
            "No matching lines."
        };
        let multiple = self.multiple.is_some();
        let has_container = self
            .multiple
            .as_ref()
            .map_or(self.container.is_some(), |sources| !sources.is_empty());
        let previous = self.previous && !multiple;
        let active = self.log_sources.iter().any(|source| source.status.active());
        let loading_logs = self
            .log_sources
            .iter()
            .any(|source| matches!(source.status, LogStatus::Loading));
        let panel = cx.weak_entity();
        let revision = self.log_revision;
        let verified =
            matches!(&self.details, Details::Ready { uid, .. } if self.evidence.permits(uid));
        let selected = self.logs.selected.clone();
        let rows = uniform_list("log-lines", visible.len(), move |range, _, _| {
            range
                .map(|index| {
                    let line = &visible[index];
                    let id = line.id;
                    let panel = panel.clone();
                    let checked = selected.contains(&id);
                    div()
                        .h(LOG_ROW_HEIGHT)
                        .px_2()
                        .flex()
                        .items_center()
                        .whitespace_nowrap()
                        .font_family("monospace")
                        .gap_2()
                        .child(
                            Checkbox::new(("log-excerpt", id))
                                .accessibility_label(format!("Include log-{id} from {} in Pod evidence", line.container))
                                .checked(checked)
                                .disabled(!verified || (!checked && selected.len() >= LOG_EXCERPT_LIMIT))
                                .on_change(move |checked, _, cx| {
                                    let _ = panel.update(cx, |this, cx| {
                                        if this.tab == LOGS_TAB && this.log_revision == revision
                                            && matches!(&this.details, Details::Ready { uid, .. } if this.evidence.permits(uid))
                                        {
                                            this.logs.select(id, *checked);
                                            cx.notify();
                                        }
                                    });
                                }),
                        )
                        .child(line.text.clone())
                })
                .collect()
        })
        .with_width_from_item(widest)
        .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
        .track_scroll(&self.log_scroll)
        .size_full();
        let scroll = self.log_scroll.0.borrow().base_handle.clone();

        div()
            .id("pod-log-view")
            .size_full()
            .flex()
            .flex_col()
            .gap_2()
            .min_h_0()
            .overflow_y_scroll()
            .child(
                div()
                    .id("pod-log-source-controls")
                    .w_full()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .overflow_x_scroll()
                    .when_some(self.multiple.as_ref(), |bar, selected| {
                        bar.child(self.multiple_picker(selected, cx))
                            .child("Current logs")
                    })
                    .when(!multiple, |bar| {
                        bar.child(
                            div().w(px(150.)).flex_shrink_0().child(
                                Select::new(&self.containers)
                                    .w_full()
                                    .placeholder("Container")
                                    .accessibility_label("Log container")
                                    .disabled(!has_container),
                            ),
                        )
                        .children(
                            [(false, "Current"), (true, "Previous")].map(|(previous, label)| {
                                Button::new(("log-source", previous as usize))
                                    .label(label)
                                    .accessibility_label(format!("{label} container logs"))
                                    .selected(self.previous == previous)
                                    .disabled(!has_container)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if this.multiple.is_none() && this.previous != previous {
                                            this.previous = previous;
                                            this.follow = false;
                                            this.start_logs(cx);
                                        }
                                    }))
                            }),
                        )
                    })
                    .when(self.available_containers.len() > 1, |bar| {
                        bar.child(
                            Button::new("toggle-log-source-mode")
                                .label(if multiple {
                                    "Single container"
                                } else {
                                    "Multiple containers"
                                })
                                .on_click(cx.listener(|this, _, _, cx| this.toggle_multiple(cx))),
                        )
                    }),
            )
            .child(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("follow-logs")
                            .label(if self.follow {
                                "Pause follow"
                            } else {
                                "Follow live"
                            })
                            .disabled(!has_container || previous)
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_follow(cx))),
                    )
                    .child(
                        Button::new("reload-logs")
                            .label(if self.follow {
                                "Reconnect"
                            } else {
                                "Reload logs"
                            })
                            .disabled(!has_container || active)
                            .on_click(cx.listener(|this, _, _, cx| this.start_logs(cx))),
                    )
                    .child(
                        Button::new("export-visible-logs")
                            .label(if exporting {
                                "Exporting…"
                            } else {
                                "Export visible logs…"
                            })
                            .disabled(widest.is_none() || exporting)
                            .on_click(cx.listener(|this, _, _, cx| this.export_logs(cx))),
                    )
            )
            .child(
                div().flex_shrink_0().child(
                    Input::new(&self.log_filter).aria_label("Filter container logs"),
                ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .when(self.log_sources.is_empty(), |bar| {
                        bar.child(if multiple {
                            "Select containers to combine their logs."
                        } else {
                            "Select a container."
                        })
                    })
                    .children(self.log_sources.iter().map(|source| {
                        let label = source.status.label();
                        let status = if multiple {
                            format!("{} · {label}", source.container)
                        } else {
                            label.into()
                        };
                        if multiple && let LogStatus::Failed(error) = &source.status {
                            let error = error.clone();
                            Popover::new(SharedString::from(format!(
                                "log-error-{}",
                                source.container
                            )))
                            .trigger(
                                Button::new(SharedString::from(format!(
                                    "show-log-error-{}",
                                    source.container
                                )))
                                .label(status)
                                .accessibility_label(format!(
                                    "Show log error for {}",
                                    source.container
                                ))
                                .text_color(theme.tokens.danger),
                            )
                            .content(move |_, _, _| div().max_w(px(320.)).child(error.clone()))
                            .into_any_element()
                        } else {
                            div()
                                .id(SharedString::from(format!(
                                    "log-status-{}",
                                    source.container
                                )))
                                .role(Role::Status)
                                .child(status)
                                .into_any_element()
                        }
                    }))
                    .when(self.logs.trimmed, |view| {
                        view.child("Scrollback limit reached")
                    }),
            )
            .when_some(
                self.log_sources
                    .first()
                    .and_then(|source| match &source.status {
                        LogStatus::Failed(error) if !multiple => Some(error),
                        _ => None,
                    }),
                |view, error| {
                    view.child(
                        Alert::error("log-error", error.clone())
                            .title("Could not read container logs"),
                    )
                },
            )
            .child(
                div().flex_shrink_0().flex().flex_wrap().items_center().gap_2()
                    .child(format!("Explanation excerpts · {}/{LOG_EXCERPT_LIMIT} selected · {LOG_EXCERPT_BYTES} bytes per line", self.logs.selected.len()))
                    .when(!self.logs.selected.is_empty(), |bar| bar.child(
                        Button::new("review-selected-log-excerpts")
                            .label("Review Pod evidence")
                            .on_click(cx.listener(|this, _, window, cx| {
                                if this.tab == LOGS_TAB {
                                    this.change_tab(0, cx);
                                    this.open_evidence(window, cx);
                                }
                            })),
                    )),
            )
            .when_some(self.log_export.notice(), |view, notice| view.child(notice))
            .child(
                div()
                    .id("log-output")
                    .relative()
                    .flex_1()
                    .min_h(px(72.))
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
                    .when(widest.is_none() && !loading_logs, |view| {
                        view.child(div().p_2().child(empty))
                    }),
            )
    }
}

impl Render for PodPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (status, evidence, events, events_error, yaml_raw, yaml_scroll) = match &self.details {
            Details::Loading => return loading("Loading pod details…"),
            Details::Failed(error) => {
                return Alert::error("pod-details-error", error.clone())
                    .title("Could not load pod details")
                    .into_any_element();
            }
            Details::Ready {
                status,
                evidence,
                events,
                events_error,
                yaml_raw,
                yaml_scroll,
                ..
            } => (
                status,
                evidence,
                events,
                events_error,
                yaml_raw,
                yaml_scroll,
            ),
        };
        let content = match self.tab {
            LOGS_TAB => self.log_view(cx).into_any_element(),
            EVICTION_TAB => self.actions_view(cx),
            PROMETHEUS_TAB => self.prometheus_view(cx),
            VOLUMES_TAB => self.volume_usage_view(cx),
            TRIVY_TAB => self.trivy.render(cx),
            SESSIONS_TAB => self.session_view(window, cx),
            PORT_FORWARD_TAB => self.port_forward_view(cx),
            1 => {
                let copy_yaml = yaml_raw.clone();
                let line_count = yaml_raw.lines().count();
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(crate::ui::meta_chip(
                                format!("YAML · {line_count} lines · read-only"),
                                cx,
                            ))
                            .child(
                                Button::new("copy-pod-yaml")
                                    .ghost()
                                    .icon(IconName::Copy)
                                    .label("Copy YAML")
                                    .on_click(move |_, window, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            copy_yaml.clone(),
                                        ));
                                        crate::ui::toast_success(
                                            "YAML copied",
                                            "Copied Pod manifest to clipboard.",
                                            window,
                                            cx,
                                        );
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .relative()
                            .child(crate::ui::yaml::render_yaml_viewer(
                                "pod-yaml-viewer",
                                yaml_raw,
                                yaml_scroll,
                                cx,
                            ))
                            .child(Scrollbar::new(yaml_scroll)),
                    )
                    .into_any_element()
            }
            _ if self.evidence.is_open() => self.evidence_view(cx),
            _ => div()
                .id("pod-summary")
                .size_full()
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap_2()
                .child(self.summary(status, evidence, cx))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(div().font_semibold().child("Related events"))
                        .child(self.explain_button(cx)),
                )
                .when_some(events_error.as_ref(), |view, error| {
                    view.child(
                        Alert::warning("pod-events-error", error.clone())
                            .title("Could not read related events"),
                    )
                })
                .when(events.is_none() && events_error.is_none(), |view| {
                    view.child("No related events.")
                })
                .when_some(events.as_ref(), |view, events| {
                    view.child(
                        div().flex_1().min_h(px(100.)).child(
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
                    .menu(true)
                    .children([
                        "Summary",
                        "YAML",
                        "Logs",
                        "Actions",
                        "Prometheus history",
                        "Volume usage",
                        "Security reports",
                        "Sessions",
                        "Port Forward",
                    ])
                    .selected_index(self.tab)
                    .on_click(cx.listener(|this, tab, _, cx| this.change_tab(*tab, cx))),
            )
            .child(div().flex_1().min_h_0().child(content))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        LOG_BATCH, LOG_LINE_BYTES, LOG_LINES, LogEvidenceRedactor, MAX_LOG_SOURCES, PodSummary,
        PodTarget, Scrollback, run_on_tokio, start_log_stream, update_selection,
    };
    use std::time::Duration;
    use tokio::{runtime::Handle, sync::mpsc};

    #[test]
    fn rejects_a_same_name_replacement_for_an_owned_pod() {
        let mut target = PodTarget {
            name: "web-pod".into(),
            expected_uid: Some("original".into()),
        };
        assert!(target.validate_uid("original").is_ok());
        assert!(target.validate_uid("replacement").is_err());
        let replacement = PodSummary {
            name: "web-pod".into(),
            uid: Some("replacement".into()),
            namespace: "team".into(),
            status: "Running".into(),
            restarts: 0,
        };
        assert!(!target.matches_summary(&replacement));

        target.expected_uid = None;
        assert!(target.validate_uid("replacement").is_ok());
        assert!(target.matches_summary(&replacement));
    }

    #[test]
    fn combined_selection_and_scrollback_are_bounded_and_source_labelled() {
        let mut selected = Vec::new();
        for index in 0..MAX_LOG_SOURCES {
            assert!(update_selection(
                &mut selected,
                &format!("container-{index}"),
                true
            ));
        }
        assert!(!update_selection(&mut selected, "extra", true));
        assert!(!update_selection(&mut selected, "container-0", true));
        assert!(update_selection(&mut selected, "container-0", false));
        assert!(update_selection(&mut selected, "extra", true));

        let mut logs = Scrollback::default();
        logs.append(
            &mut vec!["line".into()],
            &"extra".into(),
            true,
            "",
            &mut LogEvidenceRedactor::default(),
        );
        logs.append(
            &mut vec!["line".into()],
            &"container-1".into(),
            true,
            "",
            &mut LogEvidenceRedactor::default(),
        );
        assert_eq!(logs.lines[0].text.as_str(), "[extra] line");
        assert_eq!(logs.lines[1].text.as_str(), "[container-1] line");
        logs.append(
            &mut vec!["🦀".repeat(LOG_LINE_BYTES)],
            &"extra".into(),
            true,
            "",
            &mut LogEvidenceRedactor::default(),
        );
        let tagged = &logs.lines.back().unwrap().text;
        assert!(tagged.starts_with("[extra] "));
        assert!(tagged.len() <= LOG_LINE_BYTES);
    }

    #[test]
    fn excerpt_selection_is_capped_and_limited_to_the_current_scrollback() {
        use lente_kube::ollama::LOG_EXCERPT_LIMIT;

        let mut logs = Scrollback::default();
        let mut redactor = LogEvidenceRedactor::default();
        let mut batch = vec!["same text".to_owned(); LOG_EXCERPT_LIMIT + 1];
        logs.append(&mut batch, &"main".into(), false, "", &mut redactor);
        for id in 1..=LOG_EXCERPT_LIMIT + 1 {
            logs.select(id, true);
        }
        assert_eq!(logs.selected, (1..=LOG_EXCERPT_LIMIT).collect::<Vec<_>>());
        assert_eq!(logs.excerpts(false).len(), LOG_EXCERPT_LIMIT);
        logs.select(2, false);
        logs.select(LOG_EXCERPT_LIMIT + 1, true);
        assert_eq!(logs.selected, [1, 3, 4, 5]);
        let mut batch = vec!["later".to_owned(); LOG_LINES];
        logs.append(&mut batch, &"main".into(), false, "", &mut redactor);
        assert!(logs.selected.is_empty());
        logs.select(LOG_EXCERPT_LIMIT + 2, true);
        assert_eq!(logs.excerpts(false).len(), 1);
        logs.clear();
        logs.append(
            &mut vec!["new source".into()],
            &"sidecar".into(),
            false,
            "",
            &mut redactor,
        );
        logs.select(LOG_EXCERPT_LIMIT + 2, true);
        assert!(logs.excerpts(false).is_empty());
    }

    #[tokio::test]
    async fn failed_source_does_not_stop_its_peers_and_discard_cancels_them() {
        let runtime = Handle::current();
        let (mut failed_lines, failed) = start_log_stream(&runtime, |send| async move {
            send.send("before failure".into()).await.unwrap();
            Err("fixture failure".into())
        });
        let mut peers = Vec::new();
        let mut lifetimes = Vec::new();
        for name in ["app", "sidecar"] {
            let (lifetime, held) = tokio::sync::oneshot::channel::<()>();
            let (advance, next) = tokio::sync::oneshot::channel::<()>();
            let (lines, response) = start_log_stream(&runtime, move |send| async move {
                send.send(format!("{name} first")).await.unwrap();
                next.await.unwrap();
                send.send(format!("{name} second")).await.unwrap();
                let _ = held.await;
                Ok(())
            });
            assert_eq!(lines.max_capacity(), LOG_BATCH);
            peers.push((name, lines, response, advance));
            lifetimes.push(lifetime);
        }
        assert_eq!(failed_lines.recv().await.as_deref(), Some("before failure"));
        assert_eq!(failed.await.unwrap(), Err("fixture failure".into()));
        for (name, mut lines, response, advance) in peers {
            assert_eq!(lines.recv().await.unwrap(), format!("{name} first"));
            advance.send(()).unwrap();
            assert_eq!(lines.recv().await.unwrap(), format!("{name} second"));
            drop((lines, response));
        }
        for mut lifetime in lifetimes {
            tokio::time::timeout(Duration::from_secs(1), lifetime.closed())
                .await
                .unwrap();
        }
    }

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
        assert_eq!(
            logs.append(
                &mut lines,
                &"main".into(),
                false,
                "current",
                &mut LogEvidenceRedactor::default()
            ),
            1
        );
        assert_eq!(logs.lines.len(), LOG_LINES);
        assert_eq!(logs.lines[0].text.as_str(), "current scope 1");
        let mut long = vec!["🦀".repeat(LOG_LINE_BYTES)];
        logs.append(
            &mut long,
            &"main".into(),
            false,
            "",
            &mut LogEvidenceRedactor::default(),
        );
        assert!(logs.trimmed);
        let last = &logs.lines.back().unwrap().text;
        assert!(last.len() <= LOG_LINE_BYTES);
        assert!(last.ends_with('…'));
    }
}
