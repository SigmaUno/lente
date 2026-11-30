use std::{future::Future, sync::Arc};

use gpui_kit::component::{
    ActiveTheme, Disableable, IndexPath, StyledExt,
    alert::Alert,
    button::Button,
    input::{Input, InputEvent, InputState},
    scroll::Scrollbar,
    searchable_list::SearchableVec,
    select::{Select, SelectEvent, SelectState},
    spinner::Spinner,
    tab::{Tab, TabBar},
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::{
    kubeconfig::{KubeconfigInputError, TrustedKubeconfig},
    pods::{PodListError, list_pods},
    resources::{ResourceListError, list_deployments, list_events, list_namespaces, list_services},
};
use tokio::{
    runtime::{Builder, Handle, Runtime},
    sync::oneshot,
};

mod pod_panel;
mod resources;
use pod_panel::PodPanel;
use resources::{ResourceKind, Resources, search_query};

const NAMESPACE_ERROR: &str =
    "Use up to 63 lowercase letters, digits, or hyphens. Start and end with a letter or digit.";

enum BrowserView {
    LoadingConfig,
    NoContexts,
    ChooseContext,
    LoadingResources,
    Ready(Resources),
    PodsError(PodListError),
    ResourceError(ResourceListError),
    Problem(&'static str, &'static str),
}

pub(crate) struct Browser {
    contexts: Entity<SelectState<SearchableVec<String>>>,
    namespace_input: Entity<InputState>,
    search_input: Entity<InputState>,
    kubeconfig: Option<Arc<TrustedKubeconfig>>,
    context: Option<String>,
    namespace_override: Option<String>,
    effective_namespace: Option<String>,
    invalid_namespace: bool,
    kind: ResourceKind,
    view: BrowserView,
    list_scroll: ScrollHandle,
    list_focus: FocusHandle,
    pod: Option<Entity<PodPanel>>,
    request: Option<Task<()>>,
    runtime: Runtime,
    _theme_refresh: Task<()>,
    _subscriptions: [Subscription; 3],
}

impl Browser {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let contexts = cx.new(|cx| {
            SelectState::new(SearchableVec::from(Vec::new()), None, window, cx).searchable(true)
        });
        let namespace_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Use context default"));
        let search_input = cx.new(|cx| InputState::new(window, cx).placeholder("Search by name"));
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
            cx.subscribe(&search_input, |this, _, event, cx| {
                if matches!(event, InputEvent::Change) {
                    this.list_scroll.set_offset(point(px(0.), px(0.)));
                    cx.notify();
                }
            }),
        ];
        let mut this = Self {
            contexts,
            namespace_input,
            search_input,
            kubeconfig: None,
            context: None,
            namespace_override: None,
            effective_namespace: None,
            invalid_namespace: false,
            kind: ResourceKind::Pods,
            view: BrowserView::LoadingConfig,
            list_scroll: ScrollHandle::default(),
            list_focus: cx.focus_handle().tab_stop(true),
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
        self.view = BrowserView::LoadingConfig;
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
                            this.view = BrowserView::NoContexts;
                        } else {
                            this.contexts.update(cx, |state, cx| {
                                state.set_items(SearchableVec::from(names), window, cx);
                                state.set_selected_index(current.map(IndexPath::new), window, cx);
                            });
                            this.kubeconfig = Some(Arc::new(kubeconfig));
                        }
                    }
                    Err(_) => {
                        this.view = BrowserView::Problem(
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
        self.set_namespace(namespace, window, cx);
    }

    fn set_namespace(
        &mut self,
        namespace: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.invalid_namespace = false;
        self.namespace_input.update(cx, |input, cx| {
            input.set_value(namespace.unwrap_or_default(), window, cx)
        });
        self.namespace_override = namespace.map(str::to_owned);
        self.effective_namespace
            .clone_from(&self.namespace_override);
        self.refresh(cx);
    }

    fn set_kind(&mut self, kind: ResourceKind, window: &mut Window, cx: &mut Context<Self>) {
        self.kind = kind;
        self.search_input
            .update(cx, |input, cx| input.set_value("", window, cx));
    }

    fn use_namespace(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        if namespace_override(name) != Ok(Some(name))
            || !matches!(&self.view, BrowserView::Ready(Resources::Namespaces(items))
                if items.iter().any(|item| item.name == name))
        {
            return;
        }
        self.set_kind(ResourceKind::Pods, window, cx);
        self.set_namespace(Some(name), window, cx);
        self.search_input
            .update(cx, |input, cx| input.focus(window, cx));
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.pod = None;
        self.list_scroll = ScrollHandle::default();
        drop(self.request.take());
        let (Some(kubeconfig), Some(context)) = (self.kubeconfig.clone(), self.context.clone())
        else {
            self.view = BrowserView::ChooseContext;
            cx.notify();
            return;
        };
        self.view = BrowserView::LoadingResources;
        let kind = self.kind;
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
            let result = run_on_tokio(&runtime, async move {
                match kind {
                    ResourceKind::Pods => list_pods(config)
                        .await
                        .map(Resources::Pods)
                        .map_err(BrowserView::PodsError),
                    ResourceKind::Deployments => list_deployments(config)
                        .await
                        .map(Resources::Deployments)
                        .map_err(BrowserView::ResourceError),
                    ResourceKind::Services => list_services(config)
                        .await
                        .map(Resources::Services)
                        .map_err(BrowserView::ResourceError),
                    ResourceKind::Namespaces => list_namespaces(config)
                        .await
                        .map(Resources::Namespaces)
                        .map_err(BrowserView::ResourceError),
                    ResourceKind::Events => list_events(config)
                        .await
                        .map(Resources::Events)
                        .map_err(BrowserView::ResourceError),
                }
                .map(BrowserView::Ready)
                .unwrap_or_else(|error| error)
            })
            .await;
            let _ = this.update(cx, |this, cx| {
                this.view = result.unwrap_or(BrowserView::Problem(
                    "Could not load resources",
                    "Refresh to try again.",
                ));
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn scroll_list(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.list_focus.is_focused(window) || event.keystroke.modifiers != Modifiers::default()
        {
            return;
        }
        let max = self.list_scroll.max_offset();
        let page = self.list_scroll.bounds().size.height;
        let mut offset = self.list_scroll.offset();
        match event.keystroke.key.as_str() {
            "up" => offset.y += px(32.),
            "down" => offset.y -= px(32.),
            "left" => offset.x += px(32.),
            "right" => offset.x -= px(32.),
            "pageup" => offset.y += page,
            "pagedown" => offset.y -= page,
            "home" => offset.y = px(0.),
            "end" => offset.y = -max.y,
            _ => return,
        }
        self.list_scroll.set_offset(point(
            offset.x.clamp(-max.x, px(0.)),
            offset.y.clamp(-max.y, px(0.)),
        ));
        cx.stop_propagation();
        cx.notify();
    }

    fn open_pod(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(&self.view, BrowserView::Ready(Resources::Pods(pods))
            if pods.iter().any(|pod| pod.name == name))
        {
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
        let can_reload =
            self.kubeconfig.is_none() && !matches!(self.view, BrowserView::LoadingConfig);
        let namespace = self.effective_namespace.as_deref().unwrap_or("—");
        let load_error = self.kind.error_title();
        let content = match &self.view {
            BrowserView::LoadingConfig => loading("Loading kubeconfig…"),
            BrowserView::NoContexts => Alert::info(
                "no-contexts",
                "Add a context to your kubeconfig, then reload.",
            )
            .title("No contexts found")
            .into_any_element(),
            BrowserView::ChooseContext => Alert::info(
                "choose-context",
                "Choose a context to browse its resources.",
            )
            .into_any_element(),
            BrowserView::LoadingResources => loading(self.kind.loading_label()),
            BrowserView::Ready(resources) => {
                let query = search_query(&self.search_input.read(cx).value());
                resources.render(&query, namespace, self.pod.as_ref(), cx)
            }
            BrowserView::PodsError(error) => Alert::error("browser-error", error.to_string())
                .title(match error {
                    PodListError::Unauthorized => "Authentication failed",
                    PodListError::Forbidden => "Permission denied",
                    PodListError::NotFound => "Resource unavailable",
                    PodListError::Connection | PodListError::Timeout => "Connection failed",
                    _ => load_error,
                })
                .into_any_element(),
            BrowserView::ResourceError(error) => {
                let mut detail = error.to_string();
                if self.kind == ResourceKind::Namespaces
                    && matches!(error, ResourceListError::Forbidden { .. })
                {
                    detail.push_str(
                        " Enter a namespace above to browse its pods, deployments, services, or events.",
                    );
                }
                Alert::error("browser-error", detail)
                    .title(match error {
                        ResourceListError::Unauthorized => "Authentication failed",
                        ResourceListError::Forbidden { .. } => "Permission denied",
                        ResourceListError::NotFound { .. } => "Resource unavailable",
                        ResourceListError::Connection | ResourceListError::Timeout(_) => {
                            "Connection failed"
                        }
                        _ => load_error,
                    })
                    .into_any_element()
            }
            BrowserView::Problem(title, detail) => Alert::error("browser-error", *detail)
                .title(*title)
                .into_any_element(),
        };

        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_3()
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
                TabBar::new("resource-tabs")
                    .children(
                        ResourceKind::ALL
                            .map(|kind| Tab::new().label(kind.label()).disabled(no_context)),
                    )
                    .selected_index(self.kind as usize)
                    .on_click(cx.listener(|this, index, window, cx| {
                        let kind = ResourceKind::ALL[*index];
                        if this.context.is_some() && this.kind != kind {
                            this.set_kind(kind, window, cx);
                            this.refresh(cx);
                        }
                    })),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .child(format!("Namespace · {namespace}")),
                    )
                    .child(
                        div().min_w_0().flex_1().child(
                            Input::new(&self.search_input)
                                .aria_label(format!("Search {} by name", self.kind.label()))
                                .disabled(no_context),
                        ),
                    )
                    .child(if can_reload {
                        Button::new("reload-config")
                            .label("Reload kubeconfig")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.load_config(window, cx)),
                            )
                    } else {
                        Button::new("refresh-resources")
                            .label("Refresh")
                            .disabled(no_context)
                            .on_click(cx.listener(|this, _, _, cx| this.refresh(cx)))
                    }),
            )
            .child(
                div()
                    .when(self.pod.is_none(), |list| list.flex_1())
                    .when(self.pod.is_some(), |list| list.h(relative(0.22)))
                    .min_h_0()
                    .relative()
                    .overflow_hidden()
                    .child(
                        div()
                            .id(("resources", self.kind as usize))
                            .size_full()
                            .overflow_scroll()
                            .track_scroll(&self.list_scroll)
                            .when(matches!(self.view, BrowserView::Ready(_)), |list| {
                                list.role(Role::Region)
                                    .aria_label(format!("{} results", self.kind.label()))
                                    .track_focus(&self.list_focus)
                                    .border_1()
                                    .border_color(transparent_black())
                                    .focus(|style| style.border_color(theme.ring))
                                    .on_key_down(cx.listener(Self::scroll_list))
                            })
                            .child(content),
                    )
                    .child(Scrollbar::new(&self.list_scroll)),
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

fn config_problem(error: KubeconfigInputError) -> BrowserView {
    match error {
        KubeconfigInputError::CredentialCommandRequiresApproval { .. } => BrowserView::Problem(
            "Credential command requires approval",
            "Choose a context that can authenticate without a credential command.",
        ),
        _ => BrowserView::Problem(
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
