use gpui_kit::component::{
    ActiveTheme, StyledExt,
    alert::Alert,
    button::Button,
    input::{Textarea, TextareaState},
    scroll::Scrollbar,
    tab::TabBar,
    table::TableRow,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::deployment_details::{DeploymentDetails, DeploymentSelection, OwnedPodSummary};
use tokio::runtime::Handle;

use super::{
    loading,
    read_access::ReadAccess,
    resources::{cell, name_cell, table},
    run_on_tokio, scroll_table,
};

mod actions;
mod logs;
use actions::DeploymentActions;
use logs::DeploymentLogs;

#[derive(Clone, PartialEq, Eq)]
pub(super) enum DeploymentTarget {
    Named(String),
    Selected(DeploymentSelection),
}

impl DeploymentTarget {
    pub(super) fn name(&self) -> &str {
        match self {
            Self::Named(name) => name,
            Self::Selected(selection) => &selection.name,
        }
    }
}

#[allow(clippy::large_enum_variant)]
enum DetailState {
    Loading,
    Failed(String),
    Ready {
        details: DeploymentDetails,
        yaml: Entity<TextareaState>,
    },
}

pub(super) struct DeploymentPanel {
    pub(super) target: DeploymentTarget,
    state: DetailState,
    tab: usize,
    pods_scroll: ScrollHandle,
    pods_focus: FocusHandle,
    request: Option<Task<()>>,
    actions: DeploymentActions,
    logs: DeploymentLogs,
}

impl EventEmitter<OwnedPodSummary> for DeploymentPanel {}

impl DeploymentPanel {
    pub(super) fn new(
        target: DeploymentTarget,
        access: ReadAccess,
        runtime: &Handle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let deployment = target.clone();
        let actions = DeploymentActions::new(access.clone(), runtime.clone(), window, cx);
        let logs = DeploymentLogs::new(access.clone(), runtime.clone(), cx);
        let response = run_on_tokio(runtime, async move {
            let selection = match &deployment {
                DeploymentTarget::Named(_) => None,
                DeploymentTarget::Selected(selection) => Some(selection),
            };
            access
                .describe_deployment(deployment.name(), selection)
                .await
        });
        let request = cx.spawn_in(window, async move |this, cx| {
            let result = response
                .await
                .unwrap_or_else(|_| Err("The request ended unexpectedly.".into()));
            let _ = this.update_in(cx, |this, window, cx| {
                this.state = match result {
                    Ok(mut details) => {
                        this.actions
                            .set_replicas(details.summary.desired_replicas, window, cx);
                        let manifest = std::mem::take(&mut details.yaml);
                        DetailState::Ready {
                            details,
                            yaml: cx
                                .new(|cx| TextareaState::new(window, cx).default_value(manifest)),
                        }
                    }
                    Err(error) => DetailState::Failed(error),
                };
                cx.notify();
            });
        });
        Self {
            target,
            state: DetailState::Loading,
            tab: 0,
            pods_scroll: ScrollHandle::default(),
            pods_focus: cx.focus_handle().tab_stop(true),
            request: Some(request),
            actions,
            logs,
        }
    }

    pub(super) fn cancel_actions(&mut self) {
        self.actions.cancel();
        if self.tab == actions::TAB {
            self.tab = 0;
        }
    }

    pub(super) fn cancel(&mut self) {
        self.request = None;
        self.state = DetailState::Loading;
        self.cancel_actions();
        self.logs.clear();
    }

    fn summary(&self, details: &DeploymentDetails, cx: &Context<Self>) -> AnyElement {
        let summary = &details.summary;
        let status = px(160.);
        let replica_set = px(210.);
        let theme = cx.theme();
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_2()
            .child(format!(
                "Replicas · {} desired · {} ready · {} available",
                summary.desired_replicas, summary.ready_replicas, summary.available_replicas,
            ))
            .child(div().font_semibold().child("Owned pods"))
            .child(if let Some(error) = details.pods_error.as_ref() {
                Alert::warning("deployment-pods-error", error.clone()).into_any_element()
            } else {
                let rows = details.pods.iter().map(|pod| {
                    TableRow::new()
                        .child(name_cell(
                            Button::new(SharedString::from(format!("owned-pod-{}", pod.uid)))
                                .label(pod.name.clone())
                                .accessibility_label(format!(
                                    "Open pod {}, {}, ReplicaSet {}",
                                    pod.name, pod.status, pod.replica_set,
                                ))
                                .w_full()
                                .min_w_0()
                                .justify_start()
                                .on_click(cx.listener({
                                    let pod = pod.clone();
                                    move |_, _, _, cx| cx.emit(pod.clone())
                                })),
                        ))
                        .child(cell(status, pod.status.clone()))
                        .child(cell(replica_set, pod.replica_set.clone()))
                });
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .child(
                        div()
                            .id("owned-pods")
                            .size_full()
                            .overflow_scroll()
                            .track_scroll(&self.pods_scroll)
                            .role(Role::Region)
                            .aria_label("Owned pods")
                            .track_focus(&self.pods_focus)
                            .border_1()
                            .border_color(transparent_black())
                            .focus(|style| style.border_color(theme.ring))
                            .on_key_down(cx.listener(|this, event, window, cx| {
                                scroll_table(
                                    &this.pods_scroll,
                                    &this.pods_focus,
                                    event,
                                    window,
                                    cx,
                                );
                            }))
                            .child(table(
                                "Pods owned by this deployment",
                                "This deployment has no owned pods.",
                                details.pods.is_empty(),
                                &[("Status", status), ("ReplicaSet", replica_set)],
                                rows,
                            )),
                    )
                    .child(Scrollbar::new(&self.pods_scroll))
                    .into_any_element()
            })
            .into_any_element()
    }
}

impl Render for DeploymentPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (details, yaml) = match &self.state {
            DetailState::Loading => return loading("Loading deployment details…"),
            DetailState::Failed(error) => {
                return Alert::error("deployment-details-error", error.clone())
                    .title("Could not load deployment details")
                    .into_any_element();
            }
            DetailState::Ready { details, yaml } => (details, yaml),
        };
        let content = match self.tab {
            0 => self.summary(details, cx),
            actions::TAB => self.actions.view(cx),
            logs::TAB => self.logs.view(cx),
            _ => Textarea::new(yaml)
                .h(relative(1.))
                .readonly(true)
                .font_family("monospace")
                .aria_label("Deployment YAML, read only")
                .into_any_element(),
        };
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                TabBar::new("deployment-tabs")
                    .children(["Summary and pods", "YAML", "Actions", "Logs"])
                    .selected_index(self.tab)
                    .on_click(cx.listener(|this, tab, window, cx| {
                        if this.tab == *tab {
                            return;
                        }
                        if this.tab == actions::TAB {
                            this.actions.clear_preview();
                        }
                        if this.tab == logs::TAB {
                            this.logs.clear();
                        }
                        this.tab = *tab;
                        if *tab == logs::TAB {
                            this.load_log_sources(window, cx);
                        }
                        cx.notify();
                    })),
            )
            .child(div().flex_1().min_h_0().child(content))
            .into_any_element()
    }
}
