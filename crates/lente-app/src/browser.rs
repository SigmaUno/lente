use std::{
    collections::{BTreeMap, HashMap, HashSet},
    future::Future,
    path::PathBuf,
    sync::Arc,
};

use gpui_kit::component::{
    ActiveTheme, Disableable, IconName, IndexPath, Selectable, StyledExt,
    alert::Alert,
    button::{Button, ButtonVariants},
    input::{Input, InputEvent, InputState},
    resizable::resize_handle,
    scroll::Scrollbar,
    searchable_list::SearchableVec,
    select::{SelectEvent, SelectState},
    spinner::Spinner,
    tooltip::Tooltip,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::{
    application_groups::{ApplicationGrouping, list_application_groups},
    cluster_overview::{ClusterOverview, load_overview},
    discovery::DiscoveredResource,
    event_watch::watch_events,
    generic_resources::GenericObjectSummary,
    kubeconfig::{KubeconfigInputError, TrustedKubeconfig},
    pod_watch::{watch_pods_all_namespaces_from_config, watch_pods_from_config},
    resource_metrics::{MetricsError, ResourceMetric},
    resource_watch::{
        ResourceWatchState, ResourceWatchStatus, watch_deployments,
        watch_deployments_all_namespaces, watch_helm_revisions, watch_namespaces, watch_nodes,
        watch_secret_metadata, watch_services, watch_services_all_namespaces,
    },
    resources::{ResourceListError, ServiceSummary, list_events, list_events_all_namespaces},
    session::KubeSession,
    watch_cache::{WatchCache, WatchScopeKey, WatchedResource},
};
use tokio::{
    runtime::{Builder, Handle, Runtime},
    sync::oneshot,
};

mod applications;
mod chrome;
mod cluster_overview;
mod command_palette;
mod config_update;
mod configmap_panel;
mod credential_approval;
mod csv_export;
mod deployment_panel;
mod dock;
mod events_refresh;
mod file_export;
mod generic_browser;
mod helm_view;
mod hotbar;
mod locale;
mod metrics;
mod metrics_history;
mod node_view;
mod pod_panel;
mod pod_watch_view;
mod preferences;
mod read_access;
mod resources;
mod secret_view;
mod service_panel;
mod support_diagnostics;
mod table_sort;
pub(crate) use command_palette::init_keybindings;
use command_palette::{BROWSER_CONTEXT, OpenCommandPalette};
use config_update::ConfigUpdate;
use credential_approval::CredentialApproval;
use csv_export::CsvExport;
use deployment_panel::{DeploymentPanel, DeploymentTarget};
use dock::{DockResizeDrag, WorkbenchDock};
use events_refresh::EventsRefresh;
use generic_browser::{FilterNamespaceEvent, GenericBrowser};
use helm_view::HelmView;
use hotbar::{
    ContextHotbar,
    persistence::{self as hotbar_persistence, HotbarPreferences},
};
use locale::Locale;
use metrics::MetricsKind;
use metrics_history::MetricsHistory;
use node_view::{NodeActions, NodeRequests, NodeView};
use pod_panel::{PodDeleteEvent, PodPanel, PodTarget};
use preferences::Preferences;
use read_access::ReadAccess;
use resources::{EventScope, ResourceKind, Resources, search_query, status_pill};
use secret_view::SecretView;
use service_panel::{ServicePanel, same_service};
use table_sort::{SortDirection, TableSort};

const NAMESPACE_ERROR: &str =
    "Use up to 63 lowercase letters, digits, or hyphens. Start and end with a letter or digit.";
pub(super) const ALL_NAMESPACES_OPTION: &str = "All namespaces";

enum BrowserView {
    LoadingConfig,
    NoContexts,
    ChooseContext,
    LoadingResources,
    CredentialsRequired,
    Generic,
    Overview(ClusterOverview),
    Applications(ApplicationGrouping),
    Metrics(Result<Vec<ResourceMetric>, MetricsError>),
    Nodes(NodeView),
    Secrets(SecretView),
    Helm(HelmView),
    Ready(Resources),
    ResourceError(ResourceListError),
    WatchError(String),
    Problem(&'static str, &'static str),
}

struct SelectedDeployment {
    panel: Entity<DeploymentPanel>,
    _pod_opened: Subscription,
}

struct LoadedKubeconfig {
    config: Arc<TrustedKubeconfig>,
    path: Option<PathBuf>,
    hotbar: ContextHotbar,
}

enum ConfigLoadMode {
    Replace,
    Reload,
}

enum ConfigLoadError {
    Unreadable,
    NoContexts,
}

impl LoadedKubeconfig {
    fn load(path: Option<PathBuf>) -> Result<(Self, Vec<String>), ConfigLoadError> {
        let config =
            TrustedKubeconfig::load(path.as_deref()).map_err(|_| ConfigLoadError::Unreadable)?;
        let contexts = config.contexts();
        if contexts.is_empty() {
            return Err(ConfigLoadError::NoContexts);
        }
        Ok((
            Self {
                config: Arc::new(config),
                path,
                hotbar: ContextHotbar::default(),
            },
            contexts,
        ))
    }
    fn workspace_after_load(
        &self,
        names: &[String],
        previous: Option<(&str, WorkspaceChoice)>,
    ) -> (Option<usize>, WorkspaceChoice) {
        if let Some((context, choice)) = previous
            && let Some(index) = names.iter().position(|name| name == context)
        {
            return (Some(index), choice);
        }
        let default = self
            .config
            .current_context()
            .and_then(|context| names.iter().position(|name| name == context));
        (default, WorkspaceChoice::default())
    }
}

struct WorkspaceChoice {
    kind: ResourceKind,
    namespace_override: Option<String>,
    search_text: SharedString,
}

impl Default for WorkspaceChoice {
    fn default() -> Self {
        Self {
            kind: ResourceKind::Overview,
            namespace_override: None,
            search_text: SharedString::default(),
        }
    }
}

#[derive(Default)]
struct ContextWorkspaces(HashMap<String, WorkspaceChoice>);

impl ContextWorkspaces {
    fn switch(
        &mut self,
        previous: Option<(String, WorkspaceChoice)>,
        next: Option<&str>,
    ) -> WorkspaceChoice {
        if let Some((context, choice)) = previous {
            self.0.insert(context, choice);
        }
        next.and_then(|context| self.0.remove(context))
            .unwrap_or_default()
    }
}

const DEFAULT_SIDEBAR_WIDTH: Pixels = px(220.);
const MIN_SIDEBAR_WIDTH: Pixels = px(172.);
const MAX_SIDEBAR_WIDTH: Pixels = px(320.);
const DEFAULT_INSPECTOR_WIDTH: Pixels = px(560.);
const MIN_INSPECTOR_WIDTH: Pixels = px(340.);

#[derive(Clone)]
struct SidebarResizeDrag;

impl Render for SidebarResizeDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Empty
    }
}

#[derive(Clone)]
struct InspectorResizeDrag;

impl Render for InspectorResizeDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Empty
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WorkspaceTab {
    context: String,
    kind: ResourceKind,
}

const MAX_OPEN_TABS: usize = 8;

pub(crate) struct Browser {
    focus: FocusHandle,
    locale: Locale,
    sidebar_width: Pixels,
    inspector_width: Pixels,
    collapsed_sections: HashSet<&'static str>,
    expanded_crd_groups: HashSet<String>,
    discovered_crd_groups: Vec<(String, Vec<DiscoveredResource>)>,
    crd_discovery_task: Option<Task<()>>,
    active_crd: Option<DiscoveredResource>,
    open_tabs: Vec<WorkspaceTab>,
    dock: WorkbenchDock,
    contexts: Entity<SelectState<SearchableVec<String>>>,
    namespace_picker: Entity<SelectState<SearchableVec<String>>>,
    available_namespaces: Vec<String>,
    namespace_list_context: Option<String>,
    namespace_list_revision: u64,
    namespace_list_task: Option<Task<()>>,
    namespace_picker_dirty: bool,
    custom_namespace_open: bool,
    namespace_input: Entity<InputState>,
    search_input: Entity<InputState>,
    kubeconfig: Option<LoadedKubeconfig>,
    config_task: Option<Task<()>>,
    config_error: Option<&'static str>,
    config_update: ConfigUpdate,
    preferences: Preferences,
    hotbar_preferences: HotbarPreferences,
    csv_export: CsvExport,
    credentials: CredentialApproval,
    context: Option<String>,
    workspaces: ContextWorkspaces,
    all_namespaces: bool,
    namespace_override: Option<String>,
    effective_namespace: Option<String>,
    invalid_namespace: bool,
    kind: ResourceKind,
    table_sorts: HashMap<ResourceKind, TableSort>,
    event_scope: EventScope,
    events_refresh: EventsRefresh,
    metrics_kind: MetricsKind,
    metrics_revision: u64,
    resource_revision: u64,
    watch_cache: WatchCache,
    resource_watch_status: Option<ResourceWatchStatus>,
    metrics_history: MetricsHistory,
    node_actions: NodeActions,
    node_requests: NodeRequests,
    view: BrowserView,
    list_scroll: ScrollHandle,
    list_focus: FocusHandle,
    deployment: Option<SelectedDeployment>,
    service: Option<Entity<ServicePanel>>,
    generic: Option<Entity<GenericBrowser>>,
    _generic_pod_opened: Option<Subscription>,
    _generic_namespace_filtered: Option<Subscription>,
    pod: Option<Entity<PodPanel>>,
    pod_delete_events: Option<Subscription>,
    request: Option<Task<()>>,
    runtime: Runtime,
    _theme_refresh: Task<()>,
    _context_selection: Subscription,
    _namespace_picker_selection: Subscription,
    _namespace_subscription: Subscription,
    _search_subscription: Subscription,
}

impl Browser {
    pub(crate) fn can_close(&self, cx: &App) -> bool {
        !self.mutation_scope_locked(cx)
    }

    fn table_sort(&self, kind: ResourceKind) -> TableSort {
        self.table_sorts
            .get(&kind)
            .copied()
            .unwrap_or_else(|| TableSort::default_for(kind))
    }

    fn toggle_table_sort(
        &mut self,
        kind: ResourceKind,
        column: usize,
        default_direction: SortDirection,
        cx: &mut Context<Self>,
    ) {
        let next = self.table_sort(kind).toggle(column, default_direction);
        self.table_sorts.insert(kind, next);
        cx.notify();
    }

    fn pod_delete_locked(&self, cx: &App) -> bool {
        self.pod
            .as_ref()
            .is_some_and(|pod| pod.read(cx).delete_applying())
    }

    fn mutation_scope_locked(&self, cx: &App) -> bool {
        self.node_actions.drain_scope_locked() || self.pod_delete_locked(cx)
    }

    pub(crate) fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let (contexts, context_selection) = Self::context_picker(Vec::new(), None, window, cx);
        let (namespace_picker, namespace_picker_selection) =
            Self::namespace_picker(Vec::new(), None, window, cx);
        let namespace_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Custom namespace"));
        let (search_input, search_subscription) =
            Self::new_search_input(SharedString::default(), window, cx);
        let namespace_subscription =
            cx.subscribe_in(&namespace_input, window, |this, _, event, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.apply_namespace(window, cx);
                }
            });
        let mut this = Self {
            focus,
            locale: Locale::load(),
            sidebar_width: DEFAULT_SIDEBAR_WIDTH,
            inspector_width: DEFAULT_INSPECTOR_WIDTH,
            collapsed_sections: chrome::DEFAULT_COLLAPSED_GROUPS.iter().copied().collect(),
            expanded_crd_groups: HashSet::new(),
            discovered_crd_groups: Vec::new(),
            crd_discovery_task: None,
            active_crd: None,
            open_tabs: Vec::new(),
            dock: WorkbenchDock::new(window, cx),
            contexts,
            namespace_picker,
            available_namespaces: Vec::new(),
            namespace_list_context: None,
            namespace_list_revision: 0,
            namespace_list_task: None,
            namespace_picker_dirty: false,
            custom_namespace_open: false,
            namespace_input,
            search_input,
            kubeconfig: None,
            config_task: None,
            config_error: None,
            config_update: ConfigUpdate::default(),
            preferences: Preferences::new(),
            hotbar_preferences: HotbarPreferences::default(),
            csv_export: CsvExport::default(),
            credentials: CredentialApproval::default(),
            context: None,
            workspaces: ContextWorkspaces::default(),
            all_namespaces: false,
            namespace_override: None,
            effective_namespace: None,
            invalid_namespace: false,
            kind: ResourceKind::Overview,
            table_sorts: HashMap::new(),
            event_scope: EventScope::default(),
            events_refresh: EventsRefresh::default(),
            metrics_kind: MetricsKind::default(),
            metrics_revision: 0,
            resource_revision: 0,
            watch_cache: WatchCache::new(),
            resource_watch_status: None,
            metrics_history: MetricsHistory::default(),
            node_actions: NodeActions::default(),
            node_requests: NodeRequests::default(),
            view: BrowserView::LoadingConfig,
            list_scroll: ScrollHandle::default(),
            list_focus: cx.focus_handle().tab_stop(true),
            deployment: None,
            service: None,
            generic: None,
            _generic_pod_opened: None,
            _generic_namespace_filtered: None,
            pod: None,
            pod_delete_events: None,
            request: None,
            runtime: Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .expect("start Kubernetes runtime"),
            _theme_refresh: crate::theme::watch(window, cx),
            _context_selection: context_selection,
            _namespace_picker_selection: namespace_picker_selection,
            _namespace_subscription: namespace_subscription,
            _search_subscription: search_subscription,
        };
        this.load_config(None, ConfigLoadMode::Replace, window, cx);
        this
    }

    fn context_picker(
        names: Vec<String>,
        current: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Entity<SelectState<SearchableVec<String>>>, Subscription) {
        let picker = cx.new(|cx| {
            SelectState::new(
                SearchableVec::from(names),
                current.map(IndexPath::new),
                window,
                cx,
            )
            .searchable(true)
        });
        let selection = cx.subscribe_in(
            &picker,
            window,
            |this, source, SelectEvent::Confirm(context), window, cx| {
                if this.contexts.entity_id() == source.entity_id() {
                    this.switch_context(context.clone(), window, cx);
                }
            },
        );
        (picker, selection)
    }

    fn namespace_picker(
        names: Vec<String>,
        current: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Entity<SelectState<SearchableVec<String>>>, Subscription) {
        let picker = cx.new(|cx| {
            SelectState::new(
                SearchableVec::from(names),
                current.map(IndexPath::new),
                window,
                cx,
            )
            .searchable(true)
        });
        let selection = cx.subscribe_in(
            &picker,
            window,
            |this, source, SelectEvent::Confirm(chosen), window, cx| {
                if this.namespace_picker.entity_id() == source.entity_id()
                    && let Some(name) = chosen.as_deref()
                {
                    if name == ALL_NAMESPACES_OPTION {
                        if !this.all_namespaces {
                            this.set_all_namespaces(true, window, cx);
                        }
                    } else if namespace_override(name) == Ok(Some(name))
                        && (this.all_namespaces
                            || this.effective_namespace.as_deref() != Some(name))
                    {
                        this.set_namespace(Some(name), window, cx);
                    }
                }
            },
        );
        (picker, selection)
    }

    fn reset_context_namespaces(&mut self) {
        self.namespace_list_revision = self.namespace_list_revision.wrapping_add(1);
        self.namespace_list_task = None;
        self.available_namespaces.clear();
        self.discovered_crd_groups.clear();
        self.expanded_crd_groups.clear();
        self.crd_discovery_task = None;
        self.active_crd = None;
        self.namespace_list_context = self.context.clone();
        self.namespace_picker_dirty = true;
    }

    fn set_effective_namespace(&mut self, namespace: String, cx: &mut Context<Self>) {
        if self.effective_namespace.as_deref() != Some(namespace.as_str()) {
            self.effective_namespace = Some(namespace);
            self.namespace_picker_dirty = true;
        }
        self.ensure_available_namespaces(cx);
        self.ensure_discovered_crds(cx);
    }

    fn ensure_discovered_crds(&mut self, cx: &mut Context<Self>) {
        if !self.discovered_crd_groups.is_empty() || self.crd_discovery_task.is_some() {
            return;
        }
        let Some(access) = self.read_access() else {
            return;
        };
        let revision = self.namespace_list_revision;
        let response = run_on_tokio(self.runtime.handle(), access.discover());
        self.crd_discovery_task = Some(cx.spawn(async move |this, cx| {
            let result = response.await;
            let _ = this.update(cx, |this, cx| {
                if this.namespace_list_revision != revision {
                    return;
                }
                this.crd_discovery_task = None;
                if let Ok(Ok(catalog)) = result {
                    this.discovered_crd_groups = group_custom_resources(catalog.resources);
                    cx.notify();
                }
            });
        }));
    }

    fn open_discovered_crd(
        &mut self,
        resource: DiscoveredResource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.mutation_scope_locked(cx) || self.context.is_none() {
            return;
        }
        self.active_crd = Some(resource.clone());
        let reuse_generic = self.kind.uses_generic_browser()
            && matches!(self.view, BrowserView::Generic)
            && self.generic.is_some();
        self.set_kind(ResourceKind::Generic, window, cx);
        self.ensure_active_tab();
        if reuse_generic {
            self.clear_pod(cx);
            if let Some(generic) = self.generic.clone() {
                generic.update(cx, |g, cx| g.set_discovered(resource, cx));
            }
            cx.notify();
        } else {
            self.load_resources(false, cx);
        }
    }

    fn ensure_available_namespaces(&mut self, cx: &mut Context<Self>) {
        let Some(context) = self.context.clone() else {
            return;
        };
        if self.namespace_list_context.as_deref() != Some(context.as_str()) {
            self.reset_context_namespaces();
        }
        if !self.available_namespaces.is_empty() || self.namespace_list_task.is_some() {
            return;
        }
        let Some(access) = self.read_access() else {
            return;
        };
        self.namespace_list_revision = self.namespace_list_revision.wrapping_add(1);
        let revision = self.namespace_list_revision;
        let response = run_on_tokio(self.runtime.handle(), access.list_namespace_names());
        self.namespace_list_task = Some(cx.spawn(async move |this, cx| {
            let result = response.await;
            let _ = this.update(cx, |this, cx| {
                if this.namespace_list_revision != revision {
                    return;
                }
                this.namespace_list_task = None;
                if let Ok(Ok(names)) = result
                    && !names.is_empty()
                {
                    this.available_namespaces = names;
                    this.namespace_picker_dirty = true;
                    cx.notify();
                }
            });
        }));
    }

    fn sync_namespace_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.namespace_picker_dirty = false;
        let options = build_namespace_options(
            &self.available_namespaces,
            self.namespace_override.as_deref(),
            self.effective_namespace.as_deref(),
        );
        let active = if self.all_namespaces {
            Some(ALL_NAMESPACES_OPTION.to_owned())
        } else {
            self.namespace_override
                .clone()
                .or_else(|| self.effective_namespace.clone())
        };
        self.namespace_picker.update(cx, |picker, cx| {
            picker.set_items(SearchableVec::from(options), window, cx);
            if let Some(active) = active {
                picker.set_selected_value(&active, window, cx);
            } else {
                picker.set_selected_index(None, window, cx);
            }
        });
    }

    fn new_search_input(
        text: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Entity<InputState>, Subscription) {
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Search by name")
                .default_value(text)
        });
        let subscription = cx.subscribe(&input, |this, source, event, cx| {
            if current_search_change(this.search_input.entity_id(), source.entity_id(), event) {
                if let BrowserView::Helm(HelmView::Rows(rows)) = &mut this.view {
                    rows.select(None);
                }
                if this.kind.uses_generic_browser()
                    && let Some(generic) = this.generic.clone()
                {
                    let query = this.search_input.read(cx).value();
                    generic.update(cx, |g, cx| g.set_search_query(query, cx));
                }
                this.list_scroll.set_offset(point(px(0.), px(0.)));
                cx.notify();
            }
        });
        (input, subscription)
    }

    fn switch_context(
        &mut self,
        context: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.mutation_scope_locked(cx) || self.context == context {
            return false;
        }
        let previous = self
            .context
            .take()
            .map(|context| (context, self.workspace_choice(cx)));
        let choice = self.workspaces.switch(previous, context.as_deref());
        self.context = context;
        self.load_workspace(choice, window, cx);
        true
    }

    fn workspace_choice(&self, cx: &Context<Self>) -> WorkspaceChoice {
        WorkspaceChoice {
            kind: self.kind,
            namespace_override: self.namespace_override.clone(),
            search_text: self.search_input.read(cx).value(),
        }
    }

    fn load_workspace(
        &mut self,
        mut choice: WorkspaceChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.context.is_some()
            && let Some(kind) = self.preferences.pending_startup_view.take()
        {
            choice.kind = kind;
        }
        self.clear_scope_data();
        if self.namespace_list_context != self.context {
            self.reset_context_namespaces();
        }
        self.metrics_kind = MetricsKind::default();
        self.namespace_override = choice.namespace_override;
        self.effective_namespace
            .clone_from(&self.namespace_override);
        self.namespace_picker_dirty = true;
        self.custom_namespace_open = false;
        self.invalid_namespace = false;
        self.namespace_input.update(cx, |input, cx| {
            input.set_value(
                self.namespace_override.as_deref().unwrap_or_default(),
                window,
                cx,
            )
        });
        self.kind = choice.kind;
        self.ensure_active_tab();
        (self.search_input, self._search_subscription) =
            Self::new_search_input(choice.search_text, window, cx);
        self.load_resources(false, cx);
    }

    fn ensure_active_tab(&mut self) {
        let Some(context) = self.context.clone() else {
            return;
        };
        let tab = WorkspaceTab {
            context,
            kind: self.kind,
        };
        if !self.open_tabs.contains(&tab) {
            if self.open_tabs.len() >= MAX_OPEN_TABS {
                self.open_tabs.remove(0);
            }
            self.open_tabs.push(tab);
        }
    }

    fn activate_tab(&mut self, tab: &WorkspaceTab, window: &mut Window, cx: &mut Context<Self>) {
        if self.mutation_scope_locked(cx) {
            return;
        }
        if self.context.as_deref() != Some(tab.context.as_str()) {
            let target_ctx = tab.context.clone();
            let target_kind = tab.kind;
            if self.switch_context(Some(target_ctx.clone()), window, cx) {
                self.contexts.update(cx, |picker, cx| {
                    picker.set_selected_value(&target_ctx, window, cx);
                });
                if self.kind != target_kind {
                    self.show_kind(target_kind, window, cx);
                }
            }
        } else if self.kind != tab.kind {
            self.show_kind(tab.kind, window, cx);
        }
    }

    fn close_tab(&mut self, tab: &WorkspaceTab, window: &mut Window, cx: &mut Context<Self>) {
        if self.mutation_scope_locked(cx) || self.open_tabs.len() <= 1 {
            return;
        }
        let Some(pos) = self.open_tabs.iter().position(|existing| existing == tab) else {
            return;
        };
        let closing_active =
            self.context.as_deref() == Some(tab.context.as_str()) && self.kind == tab.kind;
        self.open_tabs.remove(pos);
        if closing_active {
            let fallback_idx = pos.min(self.open_tabs.len().saturating_sub(1));
            if let Some(next) = self.open_tabs.get(fallback_idx).cloned() {
                self.activate_tab(&next, window, cx);
            }
        }
        cx.notify();
    }

    fn clear_scope_data(&mut self) {
        self.watch_cache.clear_all();
        self.resource_watch_status = None;
        self.table_sorts.clear();
        self.event_scope = EventScope::default();
        self.credentials.clear();
        self.metrics_history = MetricsHistory::default();
        self.csv_export = CsvExport::default();
        self.node_requests.clear();
    }

    fn can_load_config(&self, cx: &App) -> bool {
        self.config_task.is_none()
            && self.hotbar_preferences.task.is_none()
            && !self.mutation_scope_locked(cx)
    }

    fn reload_config(&mut self, window: &Window, cx: &mut Context<Self>) {
        if let Some(loaded) = &self.kubeconfig {
            self.load_config(loaded.path.clone(), ConfigLoadMode::Reload, window, cx);
        }
    }

    fn choose_config(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !self.can_load_config(cx) {
            return;
        }
        self.config_error = None;
        let response = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose a kubeconfig file".into()),
        });
        self.config_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = response.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.config_task = None;
                match result {
                    Ok(Ok(paths)) => {
                        if let Some(path) = paths.and_then(|paths| paths.into_iter().next()) {
                            this.load_config(Some(path), ConfigLoadMode::Replace, window, cx);
                        }
                    }
                    _ => this.config_error = Some("The file picker was unavailable. Try again."),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn load_config(
        &mut self,
        path: Option<PathBuf>,
        mode: ConfigLoadMode,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_load_config(cx) {
            return;
        }
        self.config_error = None;
        if self.kubeconfig.is_none() {
            self.view = BrowserView::LoadingConfig;
        }
        let explicit = path.is_some();
        let preferences_path = if self.kubeconfig.is_none() {
            self.preferences.path.clone()
        } else {
            None
        };
        let pins_path = self
            .preferences
            .path
            .as_deref()
            .map(hotbar_persistence::pins_path);
        let load = cx.background_spawn(async move {
            LoadedKubeconfig::load(path).map(|(mut loaded, names)| {
                if let Some(path) = pins_path {
                    loaded.hotbar = hotbar_persistence::restore(&path, &loaded.config, &names);
                }
                let startup_view = preferences_path
                    .as_deref()
                    .and_then(preferences::read_startup_view);
                (loaded, names, startup_view)
            })
        });
        self.config_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = load.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.config_task = None;
                match result {
                    Ok((loaded, names, startup_view)) => {
                        let previous = match mode {
                            ConfigLoadMode::Reload => this.context.as_deref().map(|context| {
                                (context, this.workspace_choice(cx))
                            }),
                            ConfigLoadMode::Replace => None,
                        };
                        let (current, choice) = loaded.workspace_after_load(&names, previous);
                        this.context = current.map(|index| names[index].clone());
                        (this.contexts, this._context_selection) =
                            Self::context_picker(names, current, window, cx);
                        this.kubeconfig = Some(loaded);
                        this.watch_config_source(cx);
                        this.workspaces = ContextWorkspaces::default();
                        this.hotbar_preferences = HotbarPreferences::default();
                        this.preferences.pending_startup_view = startup_view;
                        this.load_workspace(choice, window, cx);
                        this.contexts.update(cx, |picker, cx| picker.focus(window, cx));
                    }
                    Err(ConfigLoadError::NoContexts) if this.kubeconfig.is_none() => {
                        this.view = BrowserView::NoContexts;
                    }
                    Err(error) => {
                        let message = match error {
                            ConfigLoadError::NoContexts => "The requested kubeconfig has no contexts.",
                            ConfigLoadError::Unreadable if explicit => {
                                "Check that the chosen file is readable and contains a valid kubeconfig."
                            }
                            ConfigLoadError::Unreadable => {
                                "Check KUBECONFIG or ~/.kube/config, then try again."
                            }
                        };
                        if this.kubeconfig.is_some() {
                            this.config_error = Some(message);
                        } else {
                            this.view = BrowserView::Problem("Could not load kubeconfig", message);
                        }
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn kubeconfig(&self) -> Option<Arc<TrustedKubeconfig>> {
        self.kubeconfig.as_ref().map(|loaded| loaded.config.clone())
    }

    fn config_source(&self, cx: &Context<Self>) -> impl IntoElement {
        let changing = self.config_task.is_some();
        let disabled = !self.can_load_config(cx);
        let path = self
            .kubeconfig
            .as_ref()
            .and_then(|loaded| loaded.path.as_ref());
        let label = match path {
            Some(path) => format!("Kubeconfig · {}", path.display()),
            None if self.kubeconfig.is_some() => "Kubeconfig · KUBECONFIG or ~/.kube/config".into(),
            None => "No kubeconfig loaded".into(),
        };
        div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                div()
                    .id("kubeconfig-source")
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(label.clone())
                    .when(path.is_some(), |view| {
                        view.tooltip(move |window, cx| {
                            Tooltip::new(label.clone()).build(window, cx)
                        })
                    }),
            )
            .when(changing && self.kubeconfig.is_some(), |view| {
                view.child(Spinner::new())
            })
            .child(
                Button::new("choose-kubeconfig")
                    .label("Choose kubeconfig…")
                    .disabled(disabled)
                    .on_click(cx.listener(|this, _, window, cx| this.choose_config(window, cx))),
            )
            .when(path.is_some() || self.kubeconfig.is_none(), |view| {
                view.child(
                    Button::new("default-kubeconfig")
                        .label("Use defaults")
                        .disabled(disabled)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.load_config(None, ConfigLoadMode::Replace, window, cx)
                        })),
                )
            })
    }

    fn apply_namespace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.context.is_none() || self.mutation_scope_locked(cx) {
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

    fn set_all_namespaces(&mut self, all: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.mutation_scope_locked(cx) {
            return;
        }
        if self.all_namespaces == all {
            return;
        }
        self.invalid_namespace = false;
        self.clear_scope_data();
        self.all_namespaces = all;
        if all {
            self.event_scope = EventScope::AllNamespaces;
        } else {
            self.event_scope = EventScope::ActiveNamespace;
        }
        self.namespace_picker_dirty = true;
        self.custom_namespace_open = false;
        self.namespace_input.update(cx, |input, cx| {
            input.set_value(
                if all {
                    ""
                } else {
                    self.namespace_override.as_deref().unwrap_or_default()
                },
                window,
                cx,
            )
        });
        self.load_resources(false, cx);
    }

    fn set_namespace(
        &mut self,
        namespace: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.mutation_scope_locked(cx) {
            return;
        }
        self.invalid_namespace = false;
        self.namespace_input.update(cx, |input, cx| {
            input.set_value(namespace.unwrap_or_default(), window, cx)
        });
        let scope_changed = self.all_namespaces || self.namespace_override.as_deref() != namespace;
        if scope_changed {
            self.clear_scope_data();
            self.all_namespaces = false;
            self.event_scope = EventScope::ActiveNamespace;
            self.namespace_override = namespace.map(str::to_owned);
            self.effective_namespace
                .clone_from(&self.namespace_override);
            self.namespace_picker_dirty = true;
            self.custom_namespace_open = false;
            self.load_resources(false, cx);
        } else {
            self.custom_namespace_open = false;
            self.refresh(cx);
        }
    }

    fn set_kind(&mut self, kind: ResourceKind, window: &mut Window, cx: &mut Context<Self>) {
        if self.kind == ResourceKind::Events {
            self.csv_export = CsvExport::default();
        }
        self.kind = kind;
        self.event_scope = EventScope::default();
        self.search_input
            .update(cx, |input, cx| input.set_value("", window, cx));
    }

    fn show_kind(&mut self, kind: ResourceKind, window: &mut Window, cx: &mut Context<Self>) {
        if !self.mutation_scope_locked(cx) && self.context.is_some() && self.kind != kind {
            self.active_crd = None;
            let reuse_generic = self.kind.uses_generic_browser()
                && kind.uses_generic_browser()
                && matches!(self.view, BrowserView::Generic)
                && self.generic.is_some();
            self.set_kind(kind, window, cx);
            self.ensure_active_tab();
            if reuse_generic {
                self.clear_pod(cx);
                if let Some(generic) = self.generic.clone() {
                    generic.update(cx, |g, cx| g.set_pinned(kind.pinned_resource(), window, cx));
                }
                cx.notify();
            } else {
                self.load_resources(false, cx);
            }
        }
    }

    fn set_event_scope(&mut self, scope: EventScope, cx: &mut Context<Self>) {
        if self.kind != ResourceKind::Events
            || self.context.is_none()
            || self.mutation_scope_locked(cx)
            || self.event_scope == scope
        {
            return;
        }
        self.event_scope = scope;
        self.csv_export = CsvExport::default();
        self.load_resources(false, cx);
    }

    fn use_namespace(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.mutation_scope_locked(cx)
            || namespace_override(name) != Ok(Some(name))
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
        if self.node_actions.applying() || self.mutation_scope_locked(cx) {
            return;
        }
        if self.kind == ResourceKind::Events && self.events_refresh.request_now() {
            return;
        }
        let restart = (self.kind == ResourceKind::Pods
            && matches!(self.view, BrowserView::Ready(Resources::Pods(_))))
            || is_cached_watch_kind(self.kind);
        self.load_resources(restart, cx);
    }

    fn load_resources(&mut self, restart_watch: bool, cx: &mut Context<Self>) {
        if self.mutation_scope_locked(cx) {
            return;
        }
        self.node_requests.clear();
        self.node_actions.clear();
        self.metrics_revision = self.metrics_revision.wrapping_add(1);
        let metrics_revision = self.metrics_revision;
        self.resource_revision = self.resource_revision.wrapping_add(1);
        let resource_revision = self.resource_revision;
        if !restart_watch {
            self.clear_deployment(cx);
            self.clear_service(cx);
            self.clear_pod(cx);
            self.list_scroll = ScrollHandle::default();
        }
        self.clear_generic(cx);
        self.events_refresh = EventsRefresh::default();
        self.resource_watch_status = None;
        drop(self.request.take());
        let (Some(kubeconfig), Some(context)) = (self.kubeconfig(), self.context.clone()) else {
            self.view = BrowserView::ChooseContext;
            cx.notify();
            return;
        };
        if restart_watch && let BrowserView::Ready(Resources::Pods(watch)) = &mut self.view {
            watch.restarting();
        } else {
            self.view = BrowserView::LoadingResources;
        }
        let kind = self.kind;
        let all_namespaces = self.all_namespaces;
        let event_scope = if all_namespaces {
            EventScope::AllNamespaces
        } else {
            self.event_scope
        };
        let session = self.credentials.session().filter(|session| {
            let scope = session.scope();
            scope.context == context
                && self
                    .namespace_override
                    .as_deref()
                    .is_none_or(|namespace| scope.namespace == namespace)
        });
        if let Some(session) = session.cloned() {
            let namespace = session.scope().namespace.to_owned();
            self.set_effective_namespace(namespace.clone(), cx);
            if kind == ResourceKind::Pods {
                self.watch_pods(
                    move |updates| async move {
                        if all_namespaces {
                            session.watch_pods_all_namespaces(updates).await
                        } else {
                            session.watch_pods(updates).await
                        }
                    },
                    cx,
                );
                return;
            }
            if is_cached_watch_kind(kind) {
                self.start_cached_watch(
                    kind,
                    context,
                    namespace,
                    all_namespaces,
                    restart_watch,
                    WatchSource::Session(session),
                    cx,
                );
                return;
            }
            if kind == ResourceKind::Metrics {
                self.fetch_metrics(ReadAccess::Approved(session), cx);
                return;
            }
            if kind == ResourceKind::Events {
                let watch_session = session.clone();
                self.fetch_events(
                    event_scope,
                    move || {
                        let session = session.clone();
                        async move {
                            match event_scope {
                                EventScope::ActiveNamespace => session.list_events().await,
                                EventScope::AllNamespaces => {
                                    session.list_events_all_namespaces().await
                                }
                            }
                        }
                    },
                    move |updates| {
                        let session = watch_session.clone();
                        async move {
                            session
                                .watch_events(event_scope == EventScope::AllNamespaces, updates)
                                .await
                        }
                    },
                    cx,
                );
                return;
            }
            let response = run_on_tokio(self.runtime.handle(), list_session(kind, session));
            self.request = Some(cx.spawn(async move |this, cx| {
                let result = response.await;
                let _ = this.update(cx, |this, cx| {
                    if this.resource_revision != resource_revision {
                        return;
                    }
                    this.view = result.unwrap_or(BrowserView::Problem(
                        "Could not load resources",
                        "Refresh to try again.",
                    ));
                    cx.notify();
                });
            }));
            cx.notify();
            return;
        }
        let namespace = self.namespace_override.clone();
        let select_context = context.clone();
        let select = cx.background_spawn(async move {
            kubeconfig.select(Some(&select_context), namespace.as_deref())
        });
        let runtime = self.runtime.handle().clone();
        self.request = Some(cx.spawn(async move |this, cx| {
            let config = match select.await {
                Ok(config) => config,
                Err(error) => {
                    let _ = this.update(cx, |this, cx| {
                        if this.resource_revision != resource_revision
                            || (kind == ResourceKind::Metrics
                                && (this.kind != ResourceKind::Metrics
                                    || this.metrics_revision != metrics_revision))
                        {
                            return;
                        }
                        this.clear_pod(cx);
                        this.view = config_problem(error);
                        cx.notify();
                    });
                    return;
                }
            };
            let namespace = config.default_namespace.clone();
            if kind == ResourceKind::Pods {
                let _ = this.update(cx, |this, cx| {
                    if this.resource_revision == resource_revision {
                        this.set_effective_namespace(namespace, cx);
                        this.watch_pods(
                            move |updates| async move {
                                if all_namespaces {
                                    watch_pods_all_namespaces_from_config(config, updates).await
                                } else {
                                    watch_pods_from_config(config, updates).await
                                }
                            },
                            cx,
                        );
                    }
                });
                return;
            }
            if is_cached_watch_kind(kind) {
                let _ = this.update(cx, |this, cx| {
                    if this.resource_revision == resource_revision {
                        this.set_effective_namespace(namespace.clone(), cx);
                        this.start_cached_watch(
                            kind,
                            context,
                            namespace,
                            all_namespaces,
                            restart_watch,
                            WatchSource::Config(Box::new(config)),
                            cx,
                        );
                    }
                });
                return;
            }
            if kind == ResourceKind::Metrics {
                let _ = this.update(cx, |this, cx| {
                    if this.kind != ResourceKind::Metrics
                        || this.metrics_revision != metrics_revision
                    {
                        return;
                    }
                    this.set_effective_namespace(namespace, cx);
                    if let Some(access) = this.read_access() {
                        this.fetch_metrics(access, cx);
                    } else {
                        this.view =
                            BrowserView::Problem("Could not load metrics", "Refresh to try again.");
                        cx.notify();
                    }
                });
                return;
            }
            if kind == ResourceKind::Events {
                let _ = this.update(cx, |this, cx| {
                    if this.resource_revision == resource_revision {
                        this.set_effective_namespace(namespace, cx);
                        let watch_config = config.clone();
                        this.fetch_events(
                            event_scope,
                            move || {
                                let config = config.clone();
                                async move {
                                    match event_scope {
                                        EventScope::ActiveNamespace => list_events(config).await,
                                        EventScope::AllNamespaces => {
                                            list_events_all_namespaces(config).await
                                        }
                                    }
                                }
                            },
                            move |updates| {
                                let config = watch_config.clone();
                                async move {
                                    watch_events(
                                        config,
                                        event_scope == EventScope::AllNamespaces,
                                        updates,
                                    )
                                    .await
                                }
                            },
                            cx,
                        );
                    }
                });
                return;
            }
            if !matches!(
                this.update(cx, |this, cx| {
                    if this.resource_revision != resource_revision {
                        return false;
                    }
                    this.set_effective_namespace(namespace, cx);
                    cx.notify();
                    true
                }),
                Ok(true)
            ) {
                return;
            }
            let result = run_on_tokio(&runtime, async move {
                match kind {
                    ResourceKind::Overview => load_overview(config)
                        .await
                        .map_or_else(BrowserView::ResourceError, BrowserView::Overview),
                    ResourceKind::Applications => {
                        applications::from_result(list_application_groups(config).await)
                    }
                    k if k.uses_generic_browser() => BrowserView::Generic,
                    _ => unreachable!("watched resources use WatchCache or dedicated refresh"),
                }
            })
            .await;
            let _ = this.update(cx, |this, cx| {
                if this.resource_revision != resource_revision {
                    return;
                }
                this.view = result.unwrap_or(BrowserView::Problem(
                    "Could not load resources",
                    "Refresh to try again.",
                ));
                cx.notify();
            });
        }));
        cx.notify();
    }

    #[allow(clippy::too_many_arguments)]
    fn start_cached_watch(
        &mut self,
        kind: ResourceKind,
        context: String,
        namespace: String,
        all_namespaces: bool,
        restart: bool,
        source: WatchSource,
        cx: &mut Context<Self>,
    ) {
        match kind {
            ResourceKind::Deployments => {
                let key = if all_namespaces {
                    WatchScopeKey::all_namespaces(context, WatchedResource::Deployments)
                } else {
                    WatchScopeKey::namespaced(context, namespace, WatchedResource::Deployments)
                };
                self.subscribe_cached_watch(
                    key,
                    restart,
                    move |tx| async move {
                        match (all_namespaces, source) {
                            (true, WatchSource::Session(s)) => {
                                s.watch_deployments_all_namespaces(tx).await
                            }
                            (true, WatchSource::Config(c)) => {
                                watch_deployments_all_namespaces(*c, tx).await
                            }
                            (false, WatchSource::Session(s)) => s.watch_deployments(tx).await,
                            (false, WatchSource::Config(c)) => watch_deployments(*c, tx).await,
                        }
                    },
                    |items| BrowserView::Ready(Resources::Deployments(items.to_vec())),
                    cx,
                );
            }
            ResourceKind::Services => {
                let key = if all_namespaces {
                    WatchScopeKey::all_namespaces(context, WatchedResource::Services)
                } else {
                    WatchScopeKey::namespaced(context, namespace, WatchedResource::Services)
                };
                self.subscribe_cached_watch(
                    key,
                    restart,
                    move |tx| async move {
                        match (all_namespaces, source) {
                            (true, WatchSource::Session(s)) => {
                                s.watch_services_all_namespaces(tx).await
                            }
                            (true, WatchSource::Config(c)) => {
                                watch_services_all_namespaces(*c, tx).await
                            }
                            (false, WatchSource::Session(s)) => s.watch_services(tx).await,
                            (false, WatchSource::Config(c)) => watch_services(*c, tx).await,
                        }
                    },
                    |items| BrowserView::Ready(Resources::Services(items.to_vec())),
                    cx,
                );
            }
            ResourceKind::Namespaces => {
                let key = WatchScopeKey::cluster(context, WatchedResource::Namespaces);
                self.subscribe_cached_watch(
                    key,
                    restart,
                    move |tx| async move {
                        match source {
                            WatchSource::Session(s) => s.watch_namespaces(tx).await,
                            WatchSource::Config(c) => watch_namespaces(*c, tx).await,
                        }
                    },
                    |items| BrowserView::Ready(Resources::Namespaces(items.to_vec())),
                    cx,
                );
            }
            ResourceKind::Nodes => {
                let key = WatchScopeKey::cluster(context, WatchedResource::Nodes);
                self.subscribe_cached_watch(
                    key,
                    restart,
                    move |tx| async move {
                        match source {
                            WatchSource::Session(s) => s.watch_nodes(tx).await,
                            WatchSource::Config(c) => watch_nodes(*c, tx).await,
                        }
                    },
                    |items| BrowserView::Nodes(Ok(items.to_vec()).into()),
                    cx,
                );
            }
            ResourceKind::Secrets => {
                let key = WatchScopeKey::namespaced(context, namespace, WatchedResource::Secrets);
                self.subscribe_cached_watch(
                    key,
                    restart,
                    move |tx| async move {
                        match source {
                            WatchSource::Session(s) => s.watch_secret_metadata(tx).await,
                            WatchSource::Config(c) => watch_secret_metadata(*c, tx).await,
                        }
                    },
                    |items| BrowserView::Secrets(Ok(items.to_vec()).into()),
                    cx,
                );
            }
            ResourceKind::Helm => {
                let key = WatchScopeKey::namespaced(context, namespace, WatchedResource::Helm);
                self.subscribe_cached_watch(
                    key,
                    restart,
                    move |tx| async move {
                        match source {
                            WatchSource::Session(s) => s.watch_helm_revisions(tx).await,
                            WatchSource::Config(c) => watch_helm_revisions(*c, tx).await,
                        }
                    },
                    |items| BrowserView::Helm(Ok(items.to_vec()).into()),
                    cx,
                );
            }
            _ => {}
        }
    }

    fn subscribe_cached_watch<T, Fut>(
        &mut self,
        key: WatchScopeKey,
        restart: bool,
        runner: impl FnOnce(tokio::sync::watch::Sender<ResourceWatchState<T>>) -> Fut,
        map_items: impl Fn(&[T]) -> BrowserView + 'static,
        cx: &mut Context<Self>,
    ) where
        T: Clone + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        if restart {
            self.watch_cache.invalidate(&key);
        }
        let revision = self.resource_revision;
        let _guard = self.runtime.handle().enter();
        let mut subscription = self.watch_cache.subscribe(key, runner);
        drop(_guard);

        let initial = subscription.latest();
        self.apply_watch_state(initial, &map_items);
        self.request = Some(cx.spawn(async move |this, cx| {
            let runtime = match this.update(cx, |this, _| this.runtime.handle().clone()) {
                Ok(handle) => handle,
                Err(_) => return,
            };
            loop {
                let next = run_on_tokio(&runtime, async move {
                    let changed = subscription.receiver().changed().await;
                    (changed.is_ok(), subscription)
                })
                .await;
                let Ok((true, sub)) = next else {
                    break;
                };
                subscription = sub;
                let state = subscription.latest();
                let keep = this
                    .update(cx, |this, cx| {
                        if this.resource_revision != revision {
                            return false;
                        }
                        this.apply_watch_state(state, &map_items);
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        }));
        cx.notify();
    }

    fn apply_watch_state<T>(
        &mut self,
        state: ResourceWatchState<T>,
        map_items: &impl Fn(&[T]) -> BrowserView,
    ) {
        self.resource_watch_status = Some(state.status.clone());
        if let Some(items) = state.items {
            let next_view = map_items(&items);
            if let BrowserView::Ready(Resources::Namespaces(namespaces)) = &next_view {
                let mut names: Vec<String> = namespaces.iter().map(|ns| ns.name.clone()).collect();
                names.sort();
                names.dedup();
                if names != self.available_namespaces {
                    self.available_namespaces = names;
                    self.namespace_picker_dirty = true;
                }
            }
            self.view = next_view;
        } else if let ResourceWatchStatus::Failed(error) = state.status {
            self.view = BrowserView::WatchError(error);
        }
    }

    fn read_access(&self) -> Option<ReadAccess> {
        let namespace = self.effective_namespace.as_deref()?;
        self.read_access_for_namespace(namespace)
    }

    fn read_access_for_namespace(&self, namespace: &str) -> Option<ReadAccess> {
        let context = self.context.as_ref()?;
        if let Some(session) = self.credentials.session() {
            let scope = session.scope();
            return (scope.context == *context && scope.namespace == namespace)
                .then(|| ReadAccess::Approved(session.clone()));
        }
        Some(ReadAccess::Static {
            kubeconfig: self.kubeconfig()?,
            context: context.clone(),
            namespace: namespace.to_owned(),
        })
    }

    fn scroll_list(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        scroll_table(&self.list_scroll, &self.list_focus, event, window, cx);
    }

    fn open_pod(
        &mut self,
        name: &str,
        namespace: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let BrowserView::Ready(Resources::Pods(watch)) = &self.view else {
            return;
        };
        let Some(pod) = watch.snapshot().and_then(|pods| {
            pods.iter()
                .find(|pod| pod.name == name && namespace.is_none_or(|ns| pod.namespace == ns))
        }) else {
            return;
        };
        let target_ns = pod.namespace.clone();
        self.inspect_pod_in_namespace(
            PodTarget {
                name: name.into(),
                expected_uid: pod.uid.clone(),
            },
            Some(&target_ns),
            window,
            cx,
        );
    }

    fn inspect_pod(&mut self, target: PodTarget, window: &mut Window, cx: &mut Context<Self>) {
        self.inspect_pod_in_namespace(target, None, window, cx);
    }

    fn inspect_pod_in_namespace(
        &mut self,
        target: PodTarget,
        namespace: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pod_delete_locked(cx) {
            return;
        }
        if self
            .pod
            .as_ref()
            .is_some_and(|pod| pod.read(cx).target == target)
        {
            return;
        }
        let Some(access) = namespace
            .and_then(|ns| self.read_access_for_namespace(ns))
            .or_else(|| self.read_access())
        else {
            return;
        };
        self.clear_pod(cx);
        let pod =
            cx.new(|cx| PodPanel::new(target, access, self.runtime.handle().clone(), window, cx));
        self.pod_delete_events = Some(cx.subscribe(&pod, |this, source, event, cx| {
            if !this
                .pod
                .as_ref()
                .is_some_and(|panel| panel.entity_id() == source.entity_id())
            {
                return;
            }
            if let PodDeleteEvent::Confirm(revision) = event {
                if this.config_task.is_some() || this.mutation_scope_locked(cx) {
                    return;
                }
                source.update(cx, |panel, cx| {
                    panel.confirm_delete(
                        *revision,
                        this.context.as_deref(),
                        this.effective_namespace.as_deref(),
                        cx,
                    );
                });
            }
            cx.notify();
        }));
        self.pod = Some(pod);
        cx.notify();
    }

    fn clear_pod(&mut self, cx: &mut Context<Self>) -> bool {
        if self.pod_delete_locked(cx) {
            return false;
        }
        self.pod_delete_events = None;
        if let Some(pod) = self.pod.take() {
            pod.update(cx, |pod, _| pod.cancel());
            return true;
        }
        false
    }

    fn clear_deployment(&mut self, cx: &mut Context<Self>) {
        if let Some(deployment) = self.deployment.take() {
            deployment.panel.update(cx, |panel, _| panel.cancel());
        }
    }

    fn clear_service(&mut self, cx: &mut Context<Self>) {
        if let Some(panel) = self.service.take() {
            panel.update(cx, |panel, _| panel.cancel());
        }
    }

    fn clear_generic(&mut self, cx: &mut Context<Self>) {
        if let Some(generic) = self.generic.take() {
            self._generic_pod_opened = None;
            self._generic_namespace_filtered = None;
            generic.update(cx, |generic, cx| generic.cancel(cx));
        }
    }

    fn inspect_application_workload(
        &mut self,
        resource: DiscoveredResource,
        object: GenericObjectSummary,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pod_delete_locked(cx) {
            return;
        }
        if self.generic.as_ref().is_some_and(|panel| {
            panel.read(cx).application_workload() == Some((&resource, &object))
        }) {
            if self.clear_pod(cx) {
                cx.notify();
            }
            return;
        }
        let Some(access) = self.read_access() else {
            return;
        };
        self.clear_pod(cx);
        self.clear_deployment(cx);
        self.clear_service(cx);
        self.clear_generic(cx);
        let runtime = self.runtime.handle().clone();
        let panel = cx.new(|cx| {
            GenericBrowser::for_application_workload(access, runtime, resource, object, window, cx)
        });
        self.install_generic(panel, window, cx);
        cx.notify();
    }

    fn open_deployment(
        &mut self,
        name: &str,
        namespace: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target_ns = match &self.view {
            BrowserView::Ready(Resources::Deployments(items)) => items
                .iter()
                .find(|item| item.name == name && namespace.is_none_or(|ns| item.namespace == ns))
                .map(|item| item.namespace.clone()),
            _ => None,
        };
        let Some(target_ns) = target_ns else {
            return;
        };
        self.inspect_deployment_in_namespace(
            DeploymentTarget::Named(name.into()),
            Some(&target_ns),
            window,
            cx,
        );
    }

    fn inspect_deployment(
        &mut self,
        target: DeploymentTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.inspect_deployment_in_namespace(target, None, window, cx);
    }

    fn inspect_deployment_in_namespace(
        &mut self,
        target: DeploymentTarget,
        namespace: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pod_delete_locked(cx) {
            return;
        }
        if self
            .deployment
            .as_ref()
            .is_some_and(|deployment| deployment.panel.read(cx).target == target)
        {
            if self.clear_pod(cx) {
                cx.notify();
            }
            return;
        }
        let Some(access) = namespace
            .and_then(|ns| self.read_access_for_namespace(ns))
            .or_else(|| self.read_access())
        else {
            return;
        };
        self.clear_pod(cx);
        self.clear_service(cx);
        self.clear_deployment(cx);
        self.clear_generic(cx);
        let panel =
            cx.new(|cx| DeploymentPanel::new(target, access, self.runtime.handle(), window, cx));
        let pod_opened = cx.subscribe_in(&panel, window, |this, source, pod, window, cx| {
            if matches!(
                this.kind,
                ResourceKind::Deployments | ResourceKind::Applications
            ) && this
                .deployment
                .as_ref()
                .is_some_and(|selected| selected.panel.entity_id() == source.entity_id())
                && this.effective_namespace.as_deref() == Some(pod.namespace.as_str())
            {
                source.update(cx, |panel, _| panel.cancel_actions());
                this.list_focus.focus(window, cx);
                this.inspect_pod(
                    PodTarget {
                        name: pod.name.clone(),
                        expected_uid: Some(pod.uid.clone()),
                    },
                    window,
                    cx,
                );
            }
        });
        self.deployment = Some(SelectedDeployment {
            panel,
            _pod_opened: pod_opened,
        });
        cx.notify();
    }

    fn open_service(
        &mut self,
        clicked: &ServiceSummary,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let BrowserView::Ready(Resources::Services(items)) = &self.view else {
            return;
        };
        let Some(selected) = items.iter().find(|item| same_service(item, clicked)) else {
            return;
        };
        if self.effective_namespace.as_deref() != Some(selected.namespace.as_str()) {
            return;
        }
        self.inspect_service(selected.clone(), window, cx);
    }

    fn inspect_service(
        &mut self,
        selected: ServiceSummary,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pod_delete_locked(cx) {
            return;
        }
        if self
            .service
            .as_ref()
            .is_some_and(|panel| same_service(&panel.read(cx).selection, &selected))
        {
            return;
        }
        let Some(access) = self
            .read_access_for_namespace(&selected.namespace)
            .or_else(|| self.read_access())
        else {
            return;
        };
        self.clear_pod(cx);
        self.clear_deployment(cx);
        self.clear_service(cx);
        self.clear_generic(cx);
        self.service = Some(
            cx.new(|cx| ServicePanel::new(selected, access, self.runtime.handle(), window, cx)),
        );
        cx.notify();
    }
    fn install_generic(
        &mut self,
        generic: Entity<GenericBrowser>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self._generic_pod_opened = Some(cx.subscribe_in(
            &generic,
            window,
            |this, source, pod: &lente_kube::pods::PodSummary, window, cx| {
                if matches!(
                    this.view,
                    BrowserView::Generic | BrowserView::Applications(_)
                ) && this
                    .generic
                    .as_ref()
                    .is_some_and(|active| active.entity_id() == source.entity_id())
                    && (this.all_namespaces
                        || this.effective_namespace.as_deref() == Some(pod.namespace.as_str()))
                    && let Some(uid) = &pod.uid
                {
                    this.inspect_pod_in_namespace(
                        PodTarget {
                            name: pod.name.clone(),
                            expected_uid: Some(uid.clone()),
                        },
                        Some(&pod.namespace),
                        window,
                        cx,
                    );
                }
            },
        ));
        self._generic_namespace_filtered = Some(cx.subscribe_in(
            &generic,
            window,
            |this, source, FilterNamespaceEvent(ns), window, cx| {
                if this
                    .generic
                    .as_ref()
                    .is_some_and(|active| active.entity_id() == source.entity_id())
                    && namespace_override(ns) == Ok(Some(ns.as_str()))
                {
                    this.set_namespace(Some(ns), window, cx);
                }
            },
        ));
        self.generic = Some(generic);
    }
}

impl Render for Browser {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.namespace_picker_dirty {
            self.sync_namespace_picker(window, cx);
        }
        if matches!(self.view, BrowserView::Generic)
            && self.generic.is_none()
            && let (Some(access), Some(namespace)) =
                (self.read_access(), self.effective_namespace.clone())
        {
            let runtime = self.runtime.handle().clone();
            let pinned = self.kind.pinned_resource();
            let active_crd = self.active_crd.clone();
            let all_namespaces = self.all_namespaces;
            let generic = cx.new(|cx| {
                let mut g = GenericBrowser::new(
                    access,
                    namespace,
                    all_namespaces,
                    pinned,
                    runtime,
                    window,
                    cx,
                );
                if pinned.is_none()
                    && let Some(crd) = active_crd
                {
                    g.set_discovered(crd, cx);
                }
                g
            });
            self.install_generic(generic, window, cx);
        }
        self.node_requests
            .retain_current(self.context.as_deref(), &self.view);
        let theme = cx.theme();
        let no_context = self.context.is_none();
        let scope_locked = self.mutation_scope_locked(cx);
        let namespace = self.effective_namespace.as_deref().unwrap_or("—");
        let scope_label = if self.kind == ResourceKind::Nodes {
            "Cluster scope".to_owned()
        } else if self.kind == ResourceKind::Events && self.event_scope == EventScope::AllNamespaces
        {
            "Events · All namespaces".to_owned()
        } else {
            format!("Namespace · {namespace}")
        };
        let deployment_name = self
            .deployment
            .as_ref()
            .map(|selection| selection.panel.read(cx).target.name());
        let closing_pod = self.pod.is_some();
        let service = self.service.as_ref().map(|panel| &panel.read(cx).selection);
        let closing_service = service.is_some();
        let workload = self.generic.as_ref().and_then(|panel| {
            let (_, object) = panel.read(cx).application_workload()?;
            Some((panel, object.name.as_str()))
        });
        let closing_workload = workload.is_some();
        let node_panel = self.node_actions.panel(self.config_task.is_some(), cx);
        let closing_node = node_panel.as_ref().map(|_| self.node_actions.revision());
        let requests_panel = self.node_requests.panel();
        let closing_requests = requests_panel
            .as_ref()
            .map(|_| self.node_requests.revision());
        let node_details = node_panel.or(requests_panel);
        let details = if node_details.is_some() {
            node_details
        } else if let Some(pod) = &self.pod {
            Some((
                pod.read(cx).target.name.clone(),
                pod.clone().into_any_element(),
                if self.deployment.is_some() {
                    "Back to deployment"
                } else if closing_workload {
                    "Back to workload"
                } else {
                    "Close pod details"
                },
            ))
        } else if let Some(panel) = &self.service {
            Some((
                panel.read(cx).selection.name.clone(),
                panel.clone().into_any_element(),
                "Close Service details",
            ))
        } else if let Some((panel, name)) = workload {
            Some((
                name.to_owned(),
                panel.clone().into_any_element(),
                "Close workload details",
            ))
        } else {
            self.deployment.as_ref().map(|selection| {
                (
                    selection.panel.read(cx).target.name().to_owned(),
                    selection.panel.clone().into_any_element(),
                    "Close deployment details",
                )
            })
        };
        let watch = match &self.view {
            BrowserView::Ready(Resources::Pods(watch)) => Some(watch),
            _ => None,
        };
        let selected_pod_missing = self.pod.as_ref().is_some_and(|pod| {
            watch
                .and_then(|watch| watch.snapshot())
                .is_some_and(|rows| {
                    let target = &pod.read(cx).target;
                    rows.iter().all(|row| !target.matches_summary(row))
                })
        });
        let load_error = self.kind.error_title();
        let content = match &self.view {
            BrowserView::LoadingConfig => loading("Loading kubeconfig…"),
            BrowserView::NoContexts => Alert::info(
                "no-contexts",
                "Choose a kubeconfig with at least one context.",
            )
            .title("No contexts found")
            .into_any_element(),
            BrowserView::ChooseContext => Alert::info(
                "choose-context",
                "Choose a context to browse its resources.",
            )
            .into_any_element(),
            BrowserView::LoadingResources => loading(self.kind.loading_label()),
            BrowserView::CredentialsRequired => self.credentials.view(cx),
            BrowserView::Generic => self.generic.as_ref().map_or_else(
                || {
                    Alert::warning("discovery-access", "Refresh to prepare API discovery.")
                        .into_any_element()
                },
                |generic| generic.clone().into_any_element(),
            ),
            BrowserView::Metrics(result) => {
                let query = search_query(&self.search_input.read(cx).value());
                metrics::content(
                    self.metrics_kind,
                    &query,
                    self.table_sort(ResourceKind::Metrics),
                    result,
                    &self.metrics_history,
                    cx,
                )
            }
            BrowserView::Applications(grouping) => {
                let query = search_query(&self.search_input.read(cx).value());
                applications::render(grouping, &query, cx)
            }
            BrowserView::Overview(overview) => cluster_overview::render(overview, cx),
            BrowserView::Ready(resources) => {
                let query = search_query(&self.search_input.read(cx).value());
                resources.render(
                    &query,
                    namespace,
                    self.table_sort(self.kind),
                    self.pod.as_ref(),
                    deployment_name,
                    service,
                    cx,
                )
            }
            BrowserView::Helm(view) => {
                let query = search_query(&self.search_input.read(cx).value());
                view.render(
                    &query,
                    self.table_sort(ResourceKind::Helm),
                    self.resource_revision,
                    cx,
                )
            }
            BrowserView::Secrets(view) => {
                let query = search_query(&self.search_input.read(cx).value());
                view.render(&query, self.table_sort(ResourceKind::Secrets), cx)
            }
            BrowserView::Nodes(view) => {
                let query = search_query(&self.search_input.read(cx).value());
                view.render(
                    &query,
                    self.table_sort(ResourceKind::Nodes),
                    &self.node_actions,
                    &self.node_requests,
                    cx,
                )
            }
            BrowserView::ResourceError(error) => {
                let mut detail = error.to_string();
                if self.kind == ResourceKind::Namespaces
                    && matches!(error, ResourceListError::Forbidden { .. })
                {
                    detail.push_str(
                        " Enter a namespace above to browse its pods, deployments, services, or events.",
                    );
                }
                if self.kind == ResourceKind::Events
                    && self.event_scope == EventScope::AllNamespaces
                    && matches!(
                        error,
                        ResourceListError::Forbidden { .. }
                            | ResourceListError::SnapshotTooLarge("events")
                    )
                {
                    detail.push_str(" Choose Active namespace to request a namespaced list.");
                }
                Alert::error("browser-error", detail)
                    .title(match error {
                        ResourceListError::Unauthorized => "Authentication failed",
                        ResourceListError::Forbidden { .. } => "Permission denied",
                        ResourceListError::NotFound { .. } => "Resource unavailable",
                        ResourceListError::SnapshotTooLarge("events") => {
                            "Event list incomplete or too large"
                        }
                        ResourceListError::Connection | ResourceListError::Timeout(_) => {
                            "Connection failed"
                        }
                        _ => load_error,
                    })
                    .into_any_element()
            }
            BrowserView::WatchError(detail) => Alert::error("browser-error", detail.clone())
                .title(load_error)
                .into_any_element(),
            BrowserView::Problem(title, detail) => Alert::error("browser-error", *detail)
                .title(*title)
                .into_any_element(),
        };

        let pod_inspector = self
            .pod
            .as_ref()
            .filter(|_| {
                closing_node.is_none()
                    && closing_requests.is_none()
                    && self.kind == ResourceKind::Pods
            })
            .map(|pod| PodPanel::inspect_logs_button(pod.clone(), self.pod_delete_locked(cx)));
        let show_pod_inspector = pod_inspector.is_some();
        let side_by_side = show_pod_inspector && window.viewport_size().width >= px(1100.);
        let results = div()
            .flex()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .gap_3()
            .when(!side_by_side, |region| region.flex_col())
            .child(if matches!(self.view, BrowserView::Generic) {
                div().flex_1().min_h_0().child(content).into_any_element()
            } else {
                div()
                    .when(details.is_none() || side_by_side, |list| list.flex_1())
                    .when(details.is_some() && !side_by_side, |list| {
                        list.h(relative(if show_pod_inspector { 0.32 } else { 0.22 }))
                    })
                    .min_w_0()
                    .min_h_0()
                    .relative()
                    .overflow_hidden()
                    .child(
                        div()
                            .id(("resources", self.kind as usize))
                            .size_full()
                            .overflow_scroll()
                            .track_scroll(&self.list_scroll)
                            .when(
                                matches!(
                                    self.view,
                                    BrowserView::Ready(_)
                                        | BrowserView::CredentialsRequired
                                        | BrowserView::Metrics(Ok(_))
                                        | BrowserView::Nodes(NodeView::Rows(_))
                                        | BrowserView::Secrets(SecretView::Rows(_))
                                        | BrowserView::Helm(HelmView::Rows(_))
                                        | BrowserView::Applications(_)
                                        | BrowserView::Overview(_)
                                ),
                                |list| {
                                    list.role(Role::Region)
                                        .aria_label(format!("{} results", self.kind.label()))
                                        .track_focus(&self.list_focus)
                                        .border_1()
                                        .border_color(transparent_black())
                                        .focus(|style| style.border_color(theme.ring))
                                        .on_key_down(cx.listener(Self::scroll_list))
                                },
                            )
                            .child(content),
                    )
                    .child(Scrollbar::new(&self.list_scroll))
                    .into_any_element()
            })
            .when_some(details, |view, (name, panel, close_label)| {
                let tokens = crate::ui::SurfaceTokens::from_app(cx);
                let max_inspector = (window.viewport_size().width - self.sidebar_width - px(260.))
                    .max(MIN_INSPECTOR_WIDTH);
                let inspector_w = self
                    .inspector_width
                    .clamp(MIN_INSPECTOR_WIDTH, max_inspector);
                view.when(side_by_side, |split| {
                    split.child(
                        resize_handle("inspector-resize-handle", Axis::Horizontal)
                            .on_drag(InspectorResizeDrag, |drag, _, _, cx| {
                                cx.new(|_| drag.clone())
                            }),
                    )
                })
                .child(
                    div()
                        .min_w_0()
                        .min_h_0()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .when(side_by_side, |panel| {
                            panel.w(inspector_w).flex_shrink_0().pl_3()
                        })
                        .when(!side_by_side, |panel| {
                            panel
                                .flex_1()
                                .border_t_1()
                                .border_color(tokens.hairline)
                                .pt_2()
                        })
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .flex_shrink_0()
                                .px_3()
                                .py_2()
                                .rounded_lg()
                                .bg(tokens.pane)
                                .border_1()
                                .border_color(tokens.hairline)
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_semibold()
                                                .text_color(tokens.muted)
                                                .child(if closing_node.is_some() {
                                                    "NODE MAINTENANCE"
                                                } else if closing_requests.is_some() {
                                                    "NODE REQUESTS"
                                                } else if closing_pod {
                                                    "POD"
                                                } else if closing_service {
                                                    "SERVICE"
                                                } else if closing_workload {
                                                    "WORKLOAD"
                                                } else {
                                                    "DEPLOYMENT"
                                                }),
                                        )
                                        .child(
                                            div()
                                                .truncate()
                                                .font_family("monospace")
                                                .font_semibold()
                                                .text_color(tokens.text)
                                                .child(name),
                                        )
                                        .when(selected_pod_missing, |title| {
                                            title.child(
                                                div()
                                                    .text_xs()
                                                    .text_color(tokens.warning)
                                                    .child("Missing from latest pod snapshot"),
                                            )
                                        }),
                                )
                                .when_some(pod_inspector, |header, custom| header.child(custom))
                                .child(
                                    Button::new(if closing_node.is_some() {
                                        "close-node-actions"
                                    } else if closing_requests.is_some() {
                                        "close-node-requests"
                                    } else if closing_pod {
                                        "close-pod"
                                    } else if closing_service {
                                        "close-service"
                                    } else if closing_workload {
                                        "close-application-workload"
                                    } else {
                                        "close-deployment"
                                    })
                                    .when(show_pod_inspector, |button| {
                                        button
                                            .icon(IconName::Close)
                                            .accessibility_label(close_label)
                                            .tooltip(close_label)
                                    })
                                    .when(!show_pod_inspector, |button| button.label(close_label))
                                    .disabled(
                                        (closing_node.is_some() && self.node_actions.locked())
                                            || (closing_pod && self.pod_delete_locked(cx)),
                                    )
                                    .on_click(cx.listener(
                                        move |this, _, window, cx| {
                                            if let Some(revision) = closing_node {
                                                if this.node_actions.revision() != revision
                                                    || this.node_actions.locked()
                                                {
                                                    return;
                                                }
                                                this.node_actions.clear();
                                            } else if let Some(revision) = closing_requests {
                                                if this.node_requests.revision() != revision {
                                                    return;
                                                }
                                                this.node_requests.clear();
                                            } else if closing_pod {
                                                this.clear_pod(cx);
                                            } else if closing_service {
                                                this.clear_service(cx);
                                            } else if closing_workload {
                                                this.clear_generic(cx);
                                            } else {
                                                this.clear_deployment(cx);
                                            }
                                            this.list_focus.focus(window, cx);
                                            cx.notify();
                                        },
                                    )),
                                ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_h_0()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .child(panel),
                        ),
                )
            });

        let item_count = match &self.view {
            BrowserView::Ready(Resources::Pods(watch)) => watch.snapshot().map(|s| s.len()),
            BrowserView::Ready(Resources::Deployments(items)) => Some(items.len()),
            BrowserView::Ready(Resources::Services(items)) => Some(items.len()),
            BrowserView::Ready(Resources::Namespaces(items)) => Some(items.len()),
            BrowserView::Ready(Resources::Events(_, items)) => Some(items.len()),
            BrowserView::Nodes(NodeView::Rows(rows)) => Some(rows.len()),
            BrowserView::Secrets(SecretView::Rows(rows)) => Some(rows.len()),
            BrowserView::Metrics(Ok(rows)) => Some(rows.len()),
            _ => None,
        };
        let tokens = crate::ui::SurfaceTokens::from_app(cx);
        let top_bar = self.top_tab_bar(scope_locked, cx).into_any_element();
        let dock_open = self.dock.open;

        let filter_bar = div()
            .flex_shrink_0()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_2()
            .pb_2()
            .border_b_1()
            .border_color(tokens.hairline)
            .child(
                div()
                    .flex_1()
                    .min_w(px(260.))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(self.namespace_controls(no_context, scope_locked, cx))
                    .when(
                        !matches!(self.kind, ResourceKind::Generic | ResourceKind::Overview),
                        |bar| {
                            bar.child(
                                div().flex_1().min_w(px(160.)).max_w(px(320.)).child(
                                    Input::new(&self.search_input)
                                        .aria_label(format!("Search {} by name", self.kind.label()))
                                        .disabled(no_context),
                                ),
                            )
                        },
                    )
                    .when_some(item_count, |bar, count| {
                        bar.child(
                            div()
                                .text_xs()
                                .text_color(tokens.muted)
                                .child(if count == 1 {
                                    "1 item".to_owned()
                                } else {
                                    format!("{count} items")
                                }),
                        )
                    })
                    .when(item_count.is_none(), |bar| {
                        bar.child(
                            div()
                                .text_xs()
                                .text_color(tokens.muted)
                                .truncate()
                                .child(scope_label),
                        )
                    }),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .when_some(watch, |bar, watch| {
                        let watch_color = if watch.stopped() {
                            theme.danger
                        } else if watch.label().eq_ignore_ascii_case("Live") {
                            theme.success
                        } else if watch.message().is_some() {
                            theme.warning
                        } else {
                            theme.muted_foreground
                        };
                        bar.child(
                            div()
                                .id("pod-watch-status")
                                .role(Role::Status)
                                .child(status_pill(watch.label(), watch_color))
                                .when_some(watch.message(), |status, message| {
                                    status
                                        .aria_label(format!("{}. {message}", watch.label()))
                                        .tooltip(move |window, cx| {
                                            Tooltip::new(message.clone()).build(window, cx)
                                        })
                                }),
                        )
                    })
                    .when_some(self.resource_watch_status.as_ref(), |bar, status| {
                        let color = match status {
                            ResourceWatchStatus::Live => theme.success,
                            ResourceWatchStatus::PollingFallback(_)
                            | ResourceWatchStatus::Reconnecting(_) => theme.warning,
                            ResourceWatchStatus::Failed(_) => theme.danger,
                            ResourceWatchStatus::Loading => theme.muted_foreground,
                        };
                        let label = status.label();
                        let message = status.message().map(str::to_owned);
                        bar.child(
                            div()
                                .id("resource-watch-status")
                                .role(Role::Status)
                                .child(status_pill(label, color))
                                .when_some(message, |pill, message| {
                                    pill.aria_label(format!("{label}. {message}")).tooltip(
                                        move |window, cx| {
                                            Tooltip::new(message.clone()).build(window, cx)
                                        },
                                    )
                                }),
                        )
                    })
                    .when(
                        !self.kind.uses_generic_browser()
                            && !matches!(
                                self.kind,
                                ResourceKind::Overview | ResourceKind::Secrets | ResourceKind::Helm
                            ),
                        |bar| bar.child(self.csv_export_button(cx)),
                    )
                    .child(
                        Button::new("refresh-resources")
                            .ghost()
                            .icon(IconName::RotateCw)
                            .tooltip(if watch.is_some() || self.resource_watch_status.is_some() {
                                "Restart watch"
                            } else if self.kind.uses_generic_browser() {
                                "Refresh discovery"
                            } else {
                                "Refresh"
                            })
                            .accessibility_label("Refresh resources")
                            .disabled(no_context || scope_locked || self.node_actions.applying())
                            .on_click(cx.listener(|this, _, window, cx| {
                                let label = this.kind.label();
                                this.refresh(cx);
                                crate::ui::toast_info(
                                    format!("Refreshing {label}"),
                                    "Requested a fresh snapshot from the active context.",
                                    window,
                                    cx,
                                );
                            })),
                    ),
            );

        let main_body = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .gap_2()
            .px_3()
            .py_2()
            .child(filter_bar)
            .when_some(self.config_update_prompt(cx), |view, notice| {
                view.child(notice)
            })
            .when_some(self.preferences.notice(), |view, notice| view.child(notice))
            .when_some(self.config_error, |view, message| {
                view.child(
                    Alert::warning("kubeconfig-change-error", message)
                        .title("Could not load kubeconfig"),
                )
            })
            .when(self.invalid_namespace, |view| {
                view.child(
                    Alert::warning("invalid-namespace", NAMESPACE_ERROR).title("Invalid namespace"),
                )
            })
            .when(self.kind == ResourceKind::Events, |view| {
                view.child(
                    div()
                        .id("event-scope-control")
                        .role(Role::Group)
                        .aria_label("Events scope")
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .children(
                            [EventScope::ActiveNamespace, EventScope::AllNamespaces].map(|scope| {
                                Button::new(("events-scope", scope as usize))
                                    .label(scope.label())
                                    .selected(self.event_scope == scope)
                                    .disabled(no_context || scope_locked)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.set_event_scope(scope, cx)
                                    }))
                            }),
                        ),
                )
            })
            .when(
                !matches!(self.kind, ResourceKind::Overview | ResourceKind::Helm),
                |view| view.when_some(self.csv_export.notice(), |view, notice| view.child(notice)),
            )
            .when_some(self.events_refresh.notice(), |view, notice| {
                view.child(notice)
            })
            .when(self.kind == ResourceKind::Metrics && !no_context, |view| {
                view.child(metrics::selector(self.metrics_kind, namespace, cx))
                    .when_some(self.metrics_history.render(cx), |view, history| {
                        view.child(history)
                    })
            })
            .child(results);

        let dock_view = self.render_dock(window, cx);
        let workspace = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(top_bar)
            .child(main_body)
            .when(dock_open, |col| {
                col.child(
                    resize_handle("dock-resize-handle", Axis::Vertical)
                        .on_drag(DockResizeDrag, |drag, _, _, cx| cx.new(|_| drag.clone())),
                )
            })
            .child(dock_view);

        div()
            .key_context(BROWSER_CONTEXT)
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &OpenCommandPalette, window, cx| {
                this.open_command_palette(window, cx);
            }))
            .on_drag_move::<SidebarResizeDrag>(cx.listener(
                |this, event: &DragMoveEvent<SidebarResizeDrag>, _, cx| {
                    this.sidebar_width = event
                        .event
                        .position
                        .x
                        .clamp(MIN_SIDEBAR_WIDTH, MAX_SIDEBAR_WIDTH);
                    cx.notify();
                },
            ))
            .on_drag_move::<InspectorResizeDrag>(cx.listener(
                |this, event: &DragMoveEvent<InspectorResizeDrag>, window, cx| {
                    let viewport_w = window.viewport_size().width;
                    let max_w =
                        (viewport_w - this.sidebar_width - px(260.)).max(MIN_INSPECTOR_WIDTH);
                    this.inspector_width =
                        (viewport_w - event.event.position.x).clamp(MIN_INSPECTOR_WIDTH, max_w);
                    cx.notify();
                },
            ))
            .on_drag_move::<DockResizeDrag>(cx.listener(
                |this, event: &DragMoveEvent<DockResizeDrag>, window, cx| {
                    this.dock
                        .resize_from_pointer(event.event.position.y, window.viewport_size().height);
                    cx.notify();
                },
            ))
            .size_full()
            .flex()
            .flex_col()
            .bg(tokens.canvas)
            .text_color(tokens.text)
            .text_sm()
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(self.navigation(no_context, scope_locked, window, cx))
                    .child(
                        resize_handle("sidebar-resize-handle", Axis::Horizontal)
                            .on_drag(SidebarResizeDrag, |drag, _, _, cx| cx.new(|_| drag.clone())),
                    )
                    .child(workspace),
            )
            .child(
                div()
                    .px_3()
                    .py_1()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .border_t_1()
                    .border_color(tokens.hairline)
                    .bg(tokens.sidebar)
                    .text_color(tokens.muted)
                    .text_xs()
                    .child(div().min_w_0().truncate().child(self.config_source(cx)))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .flex_shrink_0()
                            .child(crate::ui::keycap("Ctrl+Shift+P", cx))
                            .child("Commands"),
                    ),
            )
    }
}

fn scroll_table<T: 'static>(
    scroll: &ScrollHandle,
    focus: &FocusHandle,
    event: &KeyDownEvent,
    window: &mut Window,
    cx: &mut Context<T>,
) {
    if !focus.is_focused(window) || event.keystroke.modifiers != Modifiers::default() {
        return;
    }
    let max = scroll.max_offset();
    let page = scroll.bounds().size.height;
    let mut offset = scroll.offset();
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
    scroll.set_offset(point(
        offset.x.clamp(-max.x, px(0.)),
        offset.y.clamp(-max.y, px(0.)),
    ));
    cx.stop_propagation();
    cx.notify();
}

fn current_search_change(active: EntityId, source: EntityId, event: &InputEvent) -> bool {
    active == source && matches!(event, InputEvent::Change)
}

fn group_custom_resources(
    resources: Vec<DiscoveredResource>,
) -> Vec<(String, Vec<DiscoveredResource>)> {
    const BUILTIN_GROUPS: &[&str] = &[
        "",
        "apps",
        "autoscaling",
        "batch",
        "policy",
        "networking.k8s.io",
        "rbac.authorization.k8s.io",
        "storage.k8s.io",
        "discovery.k8s.io",
        "admissionregistration.k8s.io",
        "coordination.k8s.io",
        "node.k8s.io",
        "scheduling.k8s.io",
        "certificates.k8s.io",
        "flowcontrol.apiserver.k8s.io",
        "apiextensions.k8s.io",
        "apiregistration.k8s.io",
        "authentication.k8s.io",
        "authorization.k8s.io",
        "events.k8s.io",
        "metrics.k8s.io",
        "resource.k8s.io",
    ];
    let mut grouped: BTreeMap<String, Vec<DiscoveredResource>> = BTreeMap::new();
    for res in resources {
        if !lente_kube::generic_resources::is_browsable(&res) {
            continue;
        }
        if BUILTIN_GROUPS.contains(&res.api.group.as_str()) {
            continue;
        }
        grouped.entry(res.api.group.clone()).or_default().push(res);
    }
    for items in grouped.values_mut() {
        items.sort_unstable_by(|a, b| {
            (&a.api.kind, &a.api.version).cmp(&(&b.api.kind, &b.api.version))
        });
        items.dedup_by(|a, b| a.api.kind == b.api.kind && a.api.plural == b.api.plural);
    }
    grouped.into_iter().collect()
}

fn build_namespace_options(
    available: &[String],
    active_override: Option<&str>,
    effective: Option<&str>,
) -> Vec<String> {
    let mut names: Vec<String> = available.to_vec();
    for extra in [active_override, effective].into_iter().flatten() {
        if !extra.is_empty() && !names.iter().any(|existing| existing == extra) {
            names.push(extra.to_owned());
        }
    }
    names.sort();
    names.dedup();
    let mut out = Vec::with_capacity(names.len() + 1);
    out.push(ALL_NAMESPACES_OPTION.to_owned());
    out.extend(names);
    out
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

enum WatchSource {
    Session(KubeSession),
    Config(Box<lente_kube::resource_watch::WatchConfig>),
}

fn is_cached_watch_kind(kind: ResourceKind) -> bool {
    matches!(
        kind,
        ResourceKind::Deployments
            | ResourceKind::Services
            | ResourceKind::Namespaces
            | ResourceKind::Nodes
            | ResourceKind::Secrets
            | ResourceKind::Helm
    )
}

async fn list_session(kind: ResourceKind, session: KubeSession) -> BrowserView {
    match kind {
        ResourceKind::Overview => session
            .load_overview()
            .await
            .map_or_else(BrowserView::ResourceError, BrowserView::Overview),
        ResourceKind::Applications => {
            applications::from_result(session.list_application_groups().await)
        }
        k if k.uses_generic_browser() => BrowserView::Generic,
        _ => unreachable!("watched resources use WatchCache or dedicated refresh"),
    }
}

fn config_problem(error: KubeconfigInputError) -> BrowserView {
    match error {
        KubeconfigInputError::CredentialCommandRequiresApproval { .. } => {
            BrowserView::CredentialsRequired
        }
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
    use super::{
        ConfigLoadError, ContextWorkspaces, EventScope, KubeconfigInputError, LoadedKubeconfig,
        ResourceKind, Resources, WorkspaceChoice, build_namespace_options, current_search_change,
        namespace_override, run_on_tokio,
    };
    use std::fs;
    use tokio::{runtime::Handle, sync::oneshot};

    #[test]
    fn explicit_source_stages_only_files_with_contexts_and_keeps_exec_blocked() {
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("team config");
        fs::write(
            &path,
            r#"
apiVersion: v1
kind: Config
current-context: team
clusters:
  - name: cluster
    cluster:
      server: https://example.invalid
contexts:
  - name: team
    context:
      cluster: cluster
      user: fixture
users:
  - name: fixture
    user:
      exec:
        command: fixture-helper
        apiVersion: client.authentication.k8s.io/v1
        interactiveMode: Never
"#,
        )
        .unwrap();
        let Ok((mut loaded, contexts)) = LoadedKubeconfig::load(Some(path.clone())) else {
            panic!("valid fixture kubeconfig should load");
        };
        assert_eq!(loaded.path.as_ref(), Some(&path));
        assert_eq!(contexts, ["team"]);
        assert!(matches!(
            loaded.config.select(None, None),
            Err(KubeconfigInputError::CredentialCommandRequiresApproval { .. })
        ));

        loaded.hotbar.pin("team");
        let other = fixture.path().join("other config");
        fs::copy(&path, &other).unwrap();
        let Ok((replacement, names)) = LoadedKubeconfig::load(Some(other)) else {
            panic!("replacement fixture kubeconfig should load");
        };
        assert_eq!(names, ["team"]);
        assert!(loaded.hotbar.contains("team"));
        assert!(!replacement.hotbar.contains("team"));

        let invalid = fixture.path().join("invalid");
        fs::write(&invalid, "contexts: [").unwrap();
        assert!(matches!(
            LoadedKubeconfig::load(Some(invalid)),
            Err(ConfigLoadError::Unreadable)
        ));
        let empty = fixture.path().join("empty");
        fs::write(
            &empty,
            "apiVersion: v1\nkind: Config\ncontexts:\n- name: unusable\n  context: null\n",
        )
        .unwrap();
        assert!(matches!(
            LoadedKubeconfig::load(Some(empty)),
            Err(ConfigLoadError::NoContexts)
        ));
    }

    #[test]
    fn reloading_keeps_only_a_surviving_active_workspace() {
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("reload.yaml");
        let write_config = |current: &str, names: &[&str]| {
            let mut config = format!(
                "apiVersion: v1\nkind: Config\ncurrent-context: {current}\nclusters:\n- name: fixture\n  cluster: {{server: 'https://fixture.invalid'}}\ncontexts:\n"
            );
            for name in names {
                config.push_str(&format!(
                    "- name: {name}\n  context: {{cluster: fixture, namespace: from-kubeconfig}}\n"
                ));
            }
            fs::write(&path, config).unwrap();
        };
        let previous = || {
            Some((
                "team",
                WorkspaceChoice {
                    kind: ResourceKind::Deployments,
                    namespace_override: Some("override".into()),
                    search_text: "  API-worker  ".into(),
                },
            ))
        };
        write_config("team", &["team", "other"]);
        let (active, _) = LoadedKubeconfig::load(Some(path.clone())).ok().unwrap();
        fs::write(&path, "contexts: [").unwrap();
        assert!(matches!(
            LoadedKubeconfig::load(active.path.clone()),
            Err(ConfigLoadError::Unreadable)
        ));
        assert_eq!(active.config.current_context(), Some("team"));
        assert_eq!(
            active
                .config
                .select(Some("team"), None)
                .unwrap()
                .default_namespace,
            "from-kubeconfig"
        );

        write_config("other", &["other", "team"]);
        let (loaded, names) = LoadedKubeconfig::load(active.path.clone()).ok().unwrap();
        let (selected, choice) = loaded.workspace_after_load(&names, previous());
        assert_eq!(names[selected.unwrap()], "team");
        assert!(choice.kind == ResourceKind::Deployments);
        assert_eq!(choice.namespace_override.as_deref(), Some("override"));
        assert_eq!(choice.search_text, "  API-worker  ");
        let (selected, _) = loaded.workspace_after_load(&names, None);
        assert_eq!(names[selected.unwrap()], "other");

        for default_context in ["other", "missing"] {
            write_config(default_context, &["other"]);
            let (loaded, names) = LoadedKubeconfig::load(active.path.clone()).ok().unwrap();
            let (selected, choice) = loaded.workspace_after_load(&names, previous());
            assert_eq!(
                selected.map(|index| names[index].as_str()),
                (default_context == "other").then_some("other")
            );
            assert!(choice.kind == ResourceKind::Overview);
            assert!(choice.namespace_override.is_none());
            assert!(choice.search_text.is_empty());
        }
    }

    #[test]
    fn restores_independent_context_choices_until_the_source_changes() {
        let mut workspaces = ContextWorkspaces::default();
        let initial = workspaces.switch(None, Some("primary"));
        assert!(initial.kind == ResourceKind::Overview);
        assert!(initial.namespace_override.is_none());
        assert!(initial.search_text.is_empty());

        let deployments = WorkspaceChoice {
            kind: ResourceKind::Deployments,
            namespace_override: Some("workloads".into()),
            search_text: "  API-worker  ".into(),
        };
        let initial = workspaces.switch(Some(("primary".into(), deployments)), Some("secondary"));
        assert!(initial.kind == ResourceKind::Overview);
        assert!(initial.namespace_override.is_none());
        assert!(initial.search_text.is_empty());

        let events = WorkspaceChoice {
            kind: ResourceKind::Events,
            namespace_override: Some("operations".into()),
            search_text: "rollout".into(),
        };
        let restored = workspaces.switch(Some(("secondary".into(), events)), Some("primary"));
        assert!(restored.kind == ResourceKind::Deployments);
        assert_eq!(restored.namespace_override.as_deref(), Some("workloads"));
        assert_eq!(restored.search_text, "  API-worker  ");

        let using_default = WorkspaceChoice {
            namespace_override: None,
            search_text: "".into(),
            ..restored
        };
        let restored =
            workspaces.switch(Some(("primary".into(), using_default)), Some("secondary"));
        assert!(restored.kind == ResourceKind::Events);
        assert_eq!(restored.namespace_override.as_deref(), Some("operations"));
        assert_eq!(restored.search_text, "rollout");

        let restored = workspaces.switch(Some(("secondary".into(), restored)), Some("primary"));
        assert!(restored.kind == ResourceKind::Deployments);
        assert!(restored.namespace_override.is_none());
        assert!(restored.search_text.is_empty());

        workspaces = ContextWorkspaces::default();
        for context in ["primary", "secondary"] {
            let fresh = workspaces.switch(None, Some(context));
            assert!(fresh.kind == ResourceKind::Overview);
            assert!(fresh.namespace_override.is_none());
            assert!(fresh.search_text.is_empty());
        }
    }

    #[test]
    fn ignores_search_events_from_the_departing_input() {
        use gpui_kit::{EntityId, component::input::InputEvent};

        let departed = EntityId::from(1);
        let current = EntityId::from(2);
        assert!(!current_search_change(
            current,
            departed,
            &InputEvent::Change
        ));
        assert!(!current_search_change(current, current, &InputEvent::Blur));
        assert!(current_search_change(current, current, &InputEvent::Change));
    }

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

    #[test]
    fn namespace_picker_options_sort_dedup_and_keep_active_when_list_empty() {
        let available = vec![
            "kube-system".to_owned(),
            "default".to_owned(),
            "default".to_owned(),
        ];
        assert_eq!(
            build_namespace_options(&available, Some("staging"), Some("default")),
            ["All namespaces", "default", "kube-system", "staging"]
        );
        assert_eq!(
            build_namespace_options(&[], None, Some("team-a")),
            ["All namespaces", "team-a"]
        );
    }

    #[tokio::test]
    async fn replacing_the_events_scope_cancels_the_departing_request() {
        let default_scope = EventScope::default();
        assert!(matches!(default_scope, EventScope::ActiveNamespace));
        let (started, wait_for_start) = oneshot::channel();
        let (mut work_held, released) = oneshot::channel::<()>();
        let old = run_on_tokio(&Handle::current(), async move {
            let _ = started.send(());
            let _ = released.await;
            Resources::Events(default_scope, Vec::new())
        });
        wait_for_start.await.unwrap();
        drop(old);
        tokio::time::timeout(std::time::Duration::from_secs(1), work_held.closed())
            .await
            .expect("old request should be canceled");
        let new = run_on_tokio(&Handle::current(), async {
            Resources::Events(EventScope::AllNamespaces, Vec::new())
        });
        assert!(matches!(
            new.await.unwrap(),
            Resources::Events(EventScope::AllNamespaces, _)
        ));
    }
}
