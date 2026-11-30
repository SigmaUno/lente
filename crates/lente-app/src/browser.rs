use std::{future::Future, sync::Arc};

use gpui_kit::component::{
    ActiveTheme, Disableable, IndexPath, Selectable, StyledExt,
    alert::Alert,
    button::Button,
    input::{Input, InputEvent, InputState},
    scroll::ScrollableElement,
    searchable_list::SearchableVec,
    select::{Select, SelectEvent, SelectState},
    spinner::Spinner,
    table::{Table, TableBody, TableCell, TableHead, TableHeader, TableRow},
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::{
    kubeconfig::{KubeconfigInputError, TrustedKubeconfig},
    pods::{PodListError, PodSummary, list_pods},
};
use tokio::{
    runtime::{Builder, Handle, Runtime},
    sync::oneshot,
};

mod pod_panel;
use pod_panel::PodPanel;

const NAMESPACE_ERROR: &str =
    "Use up to 63 lowercase letters, digits, or hyphens. Start and end with a letter or digit.";

enum PodView {
    LoadingConfig,
    NoContexts,
    ChooseContext,
    LoadingPods,
    Ready(Vec<PodSummary>),
    ListError(PodListError),
    Problem(&'static str, &'static str),
}

pub(crate) struct Browser {
    contexts: Entity<SelectState<SearchableVec<String>>>,
    namespace_input: Entity<InputState>,
    kubeconfig: Option<Arc<TrustedKubeconfig>>,
    context: Option<String>,
    namespace_override: Option<String>,
    effective_namespace: Option<String>,
    invalid_namespace: bool,
    view: PodView,
    pod: Option<Entity<PodPanel>>,
    request: Option<Task<()>>,
    runtime: Runtime,
    _theme_refresh: Task<()>,
    _subscriptions: [Subscription; 2],
}

impl Browser {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let contexts = cx.new(|cx| {
            SelectState::new(SearchableVec::from(Vec::new()), None, window, cx).searchable(true)
        });
        let namespace_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Use context default"));
        let subscriptions = [
            cx.subscribe_in(
                &contexts,
                window,
                |this, _, SelectEvent::Confirm(context), window, cx| {
                    if this.context != *context {
                        this.context.clone_from(context);
                        this.namespace_override = None;
                        this.effective_namespace = None;
                        this.invalid_namespace = false;
                        this.namespace_input
                            .update(cx, |input, cx| input.set_value("", window, cx));
                        this.refresh(cx);
                    }
                },
            ),
            cx.subscribe_in(&namespace_input, window, |this, _, event, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.apply_namespace(window, cx);
                }
            }),
        ];
        let mut this = Self {
            contexts,
            namespace_input,
            kubeconfig: None,
            context: None,
            namespace_override: None,
            effective_namespace: None,
            invalid_namespace: false,
            view: PodView::LoadingConfig,
            pod: None,
            request: None,
            runtime: Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .expect("start Kubernetes runtime"),
            _theme_refresh: crate::theme::watch(window, cx),
            _subscriptions: subscriptions,
        };
        this.load_config(window, cx);
        this
    }

    fn load_config(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.view = PodView::LoadingConfig;
        let load = cx.background_spawn(async { TrustedKubeconfig::load(None) });
        self.request = Some(cx.spawn_in(window, async move |this, cx| {
            let result = load.await;
            let _ = this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(kubeconfig) => {
                        let mut names = kubeconfig.contexts();
                        names.retain(|name| !name.is_empty());
                        let current = kubeconfig
                            .current_context()
                            .and_then(|current| names.iter().position(|name| name == current));
                        this.context = current.map(|index| names[index].clone());
                        if names.is_empty() {
                            this.view = PodView::NoContexts;
                        } else {
                            this.contexts.update(cx, |state, cx| {
                                state.set_items(SearchableVec::from(names), window, cx);
                                state.set_selected_index(current.map(IndexPath::new), window, cx);
                            });
                            this.kubeconfig = Some(Arc::new(kubeconfig));
                        }
                    }
                    Err(_) => {
                        this.view = PodView::Problem(
                            "Could not load kubeconfig",
                            "Check KUBECONFIG or ~/.kube/config, then reload.",
                        );
                    }
                }
                cx.notify();
                if this.kubeconfig.is_some() {
                    this.refresh(cx);
                }
            });
        }));
        cx.notify();
    }

    fn apply_namespace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.context.is_none() {
            return;
        }
        let value = self.namespace_input.read(cx).value();
        let Ok(namespace) = namespace_override(&value) else {
            self.invalid_namespace = true;
            cx.notify();
            return;
        };
        self.invalid_namespace = false;
        self.namespace_input.update(cx, |input, cx| {
            input.set_value(namespace.unwrap_or_default(), window, cx)
        });
        self.namespace_override = namespace.map(str::to_owned);
        self.effective_namespace
            .clone_from(&self.namespace_override);
        self.refresh(cx);
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.pod = None;
        drop(self.request.take());
        let (Some(kubeconfig), Some(context)) = (self.kubeconfig.clone(), self.context.clone())
        else {
            self.view = PodView::ChooseContext;
            cx.notify();
            return;
        };
        self.view = PodView::LoadingPods;
        let namespace = self.namespace_override.clone();
        let select =
            cx.background_spawn(
                async move { kubeconfig.select(Some(&context), namespace.as_deref()) },
            );
        let runtime = self.runtime.handle().clone();
        self.request = Some(cx.spawn(async move |this, cx| {
            let config = match select.await {
                Ok(config) => config,
                Err(error) => {
                    let _ = this.update(cx, |this, cx| {
                        this.view = config_problem(error);
                        cx.notify();
                    });
                    return;
                }
            };
            if this
                .update(cx, |this, cx| {
                    this.effective_namespace = Some(config.default_namespace.clone());
                    cx.notify();
                })
                .is_err()
            {
                return;
            }
            let result = run_on_tokio(&runtime, list_pods(config)).await;
            let _ = this.update(cx, |this, cx| {
                this.view = match result {
                    Ok(Ok(pods)) => PodView::Ready(pods),
                    Ok(Err(error)) => PodView::ListError(error),
                    Err(_) => PodView::Problem("Could not load pods", "Refresh to try again."),
                };
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn open_pod(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(&self.view, PodView::Ready(pods) if pods.iter().any(|pod| pod.name == name)) {
            return;
        }
        if self
            .pod
            .as_ref()
            .is_some_and(|pod| pod.read(cx).name == name)
        {
            return;
        }
        let (Some(kubeconfig), Some(context), Some(namespace)) = (
            self.kubeconfig.clone(),
            self.context.clone(),
            self.effective_namespace.clone(),
        ) else {
            return;
        };
        self.pod = Some(cx.new(|cx| {
            PodPanel::new(
                name.into(),
                kubeconfig,
                context,
                namespace,
                self.runtime.handle().clone(),
                window,
                cx,
            )
        }));
        cx.notify();
    }
}

impl Render for Browser {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let no_context = self.context.is_none();
        let can_reload = self.kubeconfig.is_none() && !matches!(self.view, PodView::LoadingConfig);
        let namespace = self.effective_namespace.as_deref().unwrap_or("—");
        let content = match &self.view {
            PodView::LoadingConfig => loading("Loading kubeconfig…"),
            PodView::NoContexts => Alert::info(
                "no-contexts",
                "Add a context to your kubeconfig, then reload.",
            )
            .title("No contexts found")
            .into_any_element(),
            PodView::ChooseContext => {
                Alert::info("choose-context", "Choose a context to list its pods.")
                    .into_any_element()
            }
            PodView::LoadingPods => loading("Loading pods…"),
            PodView::Ready(pods) if pods.is_empty() => {
                Alert::info("no-pods", "No pods in this namespace.").into_any_element()
            }
            PodView::Ready(pods) => {
                let selected = self.pod.as_ref().map(|pod| pod.read(cx).name.as_str());
                pod_table(pods, selected, cx).into_any_element()
            }
            PodView::ListError(PodListError::Forbidden) => Alert::error(
                "browser-error",
                "The selected credentials need permission to list pods in this namespace.",
            )
            .title("Permission denied")
            .into_any_element(),
            PodView::ListError(error) => Alert::error("browser-error", error.to_string())
                .title(match error {
                    PodListError::Unauthorized => "Authentication failed",
                    _ => "Could not load pods",
                })
                .into_any_element(),
            PodView::Problem(title, detail) => Alert::error("browser-error", *detail)
                .title(*title)
                .into_any_element(),
        };

        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_4()
            .p_4()
            .bg(theme.tokens.background)
            .text_color(theme.foreground)
            .text_sm()
            .child(
                div()
                    .flex()
                    .items_end()
                    .gap_3()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(div().mb_1().child("Context"))
                            .child(
                                Select::new(&self.contexts)
                                    .w_full()
                                    .placeholder("Choose context")
                                    .accessibility_label("Kubernetes context")
                                    .disabled(self.kubeconfig.is_none()),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(div().mb_1().child("Namespace override"))
                            .child(
                                Input::new(&self.namespace_input)
                                    .aria_label("Namespace override")
                                    .disabled(no_context),
                            ),
                    )
                    .child(
                        Button::new("apply-namespace")
                            .label("Apply")
                            .disabled(no_context)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.apply_namespace(window, cx)),
                            ),
                    ),
            )
            .when(self.invalid_namespace, |view| {
                view.child(
                    Alert::warning("invalid-namespace", NAMESPACE_ERROR).title("Invalid namespace"),
                )
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(div().text_lg().font_semibold().child("Pods"))
                            .child(div().truncate().child(format!("Namespace · {namespace}"))),
                    )
                    .child(if can_reload {
                        Button::new("reload-config")
                            .label("Reload kubeconfig")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.load_config(window, cx)),
                            )
                    } else {
                        Button::new("refresh-pods")
                            .label("Refresh")
                            .disabled(no_context)
                            .on_click(cx.listener(|this, _, _, cx| this.refresh(cx)))
                    }),
            )
            .child(
                div()
                    .id("pods")
                    .when(self.pod.is_none(), |list| list.flex_1())
                    .when(self.pod.is_some(), |list| list.h(relative(0.27)))
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(content),
            )
            .when_some(self.pod.as_ref(), |view, pod| {
                view.child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .flex()
                        .flex_col()
                        .border_t_1()
                        .border_color(theme.border)
                        .pt_2()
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
                                        .child(pod.read(cx).name.clone()),
                                )
                                .child(
                                    Button::new("close-pod")
                                        .label("Close pod details")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.pod = None;
                                            cx.notify();
                                        })),
                                ),
                        )
                        .child(pod.clone()),
                )
            })
    }
}

fn namespace_override(value: &str) -> Result<Option<&str>, ()> {
    let value = value.trim();
    let valid_edge = |byte: &u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    let bytes = value.as_bytes();
    if bytes.is_empty() {
        return Ok(None);
    }
    if bytes.len() > 63
        || !bytes.first().is_some_and(valid_edge)
        || !bytes.last().is_some_and(valid_edge)
        || !bytes.iter().all(|byte| valid_edge(byte) || *byte == b'-')
    {
        return Err(());
    }
    Ok(Some(value))
}

fn run_on_tokio<T: Send + 'static>(
    runtime: &Handle,
    work: impl Future<Output = T> + Send + 'static,
) -> oneshot::Receiver<T> {
    let (mut reply, response) = oneshot::channel();
    runtime.spawn(async move {
        tokio::select! {
            biased;
            _ = reply.closed() => {}
            result = work => { let _ = reply.send(result); }
        }
    });
    response
}

fn config_problem(error: KubeconfigInputError) -> PodView {
    match error {
        KubeconfigInputError::CredentialCommandRequiresApproval { .. } => PodView::Problem(
            "Credential command requires approval",
            "Choose a context that can authenticate without a credential command.",
        ),
        _ => PodView::Problem(
            "Could not use this context",
            "Check the cluster and credentials in your kubeconfig, or choose another context.",
        ),
    }
}

fn loading(label: &'static str) -> AnyElement {
    div()
        .flex()
        .items_center()
        .gap_2()
        .p_3()
        .child(Spinner::new())
        .child(label)
        .into_any_element()
}

fn pod_table(pods: &[PodSummary], selected: Option<&str>, cx: &Context<Browser>) -> Table {
    let status_width = px(160.);
    let restarts_width = px(90.);
    Table::new()
        .accessibility_label("Pods in the selected namespace")
        .child(
            TableHeader::new().child(
                TableRow::new()
                    .child(TableHead::new().flex_1().min_w_0().child("Name"))
                    .child(TableHead::new().w(status_width).child("Status"))
                    .child(
                        TableHead::new()
                            .w(restarts_width)
                            .text_right()
                            .child("Restarts"),
                    ),
            ),
        )
        .child(TableBody::new().children(pods.iter().map(|pod| {
            TableRow::new()
                .child(
                    TableCell::new().flex_1().min_w_0().child(
                        Button::new(SharedString::from(format!("pod-{}", pod.name)))
                            .label(pod.name.clone())
                            .accessibility_label(format!(
                                "Open pod {}, {}, {} restarts",
                                pod.name, pod.status, pod.restarts
                            ))
                            .w_full()
                            .min_w_0()
                            .justify_start()
                            .selected(selected == Some(pod.name.as_str()))
                            .on_click(cx.listener({
                                let name = pod.name.clone();
                                move |this, _, window, cx| this.open_pod(&name, window, cx)
                            })),
                    ),
                )
                .child(
                    TableCell::new()
                        .w(status_width)
                        .child(div().truncate().child(pod.status.clone())),
                )
                .child(
                    TableCell::new()
                        .w(restarts_width)
                        .text_right()
                        .child(pod.restarts.to_string()),
                )
        })))
}

#[cfg(test)]
mod tests {
    use super::{namespace_override, run_on_tokio};
    use tokio::{runtime::Handle, sync::oneshot};

    #[test]
    fn namespace_override_accepts_only_namespace_names_or_reset() {
        assert_eq!(namespace_override(" team-2 "), Ok(Some("team-2")));
        assert_eq!(namespace_override(" "), Ok(None));
        for invalid in [
            "-team",
            "team-",
            "Team",
            "team/other",
            "team%2Fother",
            "team.other",
        ] {
            assert_eq!(namespace_override(invalid), Err(()));
        }
        assert_eq!(namespace_override(&"a".repeat(64)), Err(()));
    }

    #[tokio::test]
    async fn dropping_request_cancels_in_flight_work() {
        let (started, wait_for_start) = oneshot::channel();
        let (mut work_held, released) = oneshot::channel::<()>();
        let old = run_on_tokio(&Handle::current(), async move {
            let _ = started.send(());
            let _ = released.await;
            "old pods"
        });
        wait_for_start.await.unwrap();
        drop(old);
        tokio::time::timeout(std::time::Duration::from_secs(1), work_held.closed())
            .await
            .expect("old request should be canceled");
        let new = run_on_tokio(&Handle::current(), async { "new pods" });
        assert_eq!(new.await.unwrap(), "new pods");
    }
}
