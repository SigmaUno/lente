use std::{sync::Arc, time::Duration};

use gpui_kit::component::{
    ActiveTheme, Disableable, IconName, Selectable, StyledExt,
    alert::Alert,
    button::{Button, ButtonVariants},
    scroll::Scrollbar,
    searchable_list::{SearchableListItem, SearchableVec},
    select::{Select, SelectEvent, SelectState},
    table::TableRow,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::{
    admission_policy::AdmissionPolicySummary,
    argo_application::{ArgoKind, ArgoSummary},
    cronjob_details::CronJobDetails,
    discovery::{DiscoveredResource, DiscoveryCatalog, Scope, verbs},
    dra::DraSummary,
    flux::FluxSummary,
    gateway_api::GatewayApiSummary,
    generic_resources::{
        GenericObjectSummary, ObjectWatchError, ObjectWatchState, column_specs, is_browsable,
        object_display_key,
    },
    trivy_report::TrivyReportSummary,
    workload_summary::WorkloadSummary,
};
use tokio::{
    runtime::Handle,
    sync::{mpsc, watch},
};

mod admission_policy;
mod argo;
mod cronjob;
mod csv;
mod dra;
mod flux;
mod gateway;
mod snapshot;
pub(super) mod trivy;
mod workloads;

use csv::ObjectExport;
use snapshot::{ObjectSnapshot, watch_with_restarts};

use super::{
    configmap_panel::ConfigMapPanel,
    loading,
    read_access::{ListFailure, ReadAccess},
    resources::{cell, name_cell, table},
    run_on_tokio, scroll_table,
};

const LIST_REFRESH_INTERVAL: Duration = Duration::from_secs(60);

enum Load<T> {
    Idle,
    Loading,
    Failed(String),
    Ready(T),
}

impl<T> Load<T> {
    fn complete<U>(
        result: Result<Result<U, String>, tokio::sync::oneshot::error::RecvError>,
        ready: impl FnOnce(U) -> T,
    ) -> Self {
        match result {
            Ok(Ok(value)) => Self::Ready(ready(value)),
            Ok(Err(error)) => Self::Failed(error),
            Err(_) => Self::Failed("The request ended unexpectedly.".into()),
        }
    }
}

#[derive(Clone, Copy)]
enum SummaryKind {
    AdmissionPolicy,
    Argo(ArgoKind),
    CronJob,
    Dra,
    Flux,
    GatewayApi,
    Trivy,
    Workload,
}

impl SummaryKind {
    fn label(self) -> &'static str {
        match self {
            Self::AdmissionPolicy => "Admission summary",
            Self::Argo(kind) => argo::label(kind),
            Self::CronJob => "CronJob details",
            Self::Dra => "DRA summary",
            Self::Flux => "Flux status",
            Self::GatewayApi => "Gateway API summary",
            Self::Trivy => "Trivy report summary",
            Self::Workload => "Workload summary",
        }
    }
}

enum ObjectSummary {
    AdmissionPolicy(AdmissionPolicySummary),
    Argo(ArgoSummary),
    CronJob(CronJobDetails),
    Dra(DraSummary),
    Flux(FluxSummary),
    GatewayApi(GatewayApiSummary),
    Trivy(TrivyReportSummary),
    Workload(WorkloadSummary),
}

#[derive(Clone)]
struct ResourceChoice(DiscoveredResource);

impl SearchableListItem for ResourceChoice {
    type Value = DiscoveredResource;

    fn title(&self) -> SharedString {
        let api = &self.0.api;
        format!("{} · {} · {}", api.kind, api.api_version, api.plural).into()
    }

    fn value(&self) -> &Self::Value {
        &self.0
    }
}

fn browse_choices(catalog: DiscoveryCatalog) -> (Vec<ResourceChoice>, usize) {
    let mut choices = catalog
        .resources
        .into_iter()
        .filter(is_browsable)
        .map(ResourceChoice)
        .collect::<Vec<_>>();
    choices.sort_unstable_by(|left, right| {
        let (left, right) = (&left.0.api, &right.0.api);
        (&left.kind, &left.group, &left.version, &left.plural).cmp(&(
            &right.kind,
            &right.group,
            &right.version,
            &right.plural,
        ))
    });
    (choices, catalog.stale_versions.len())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PinnedResource {
    pub(super) group: &'static str,
    pub(super) kind: &'static str,
    pub(super) plural: &'static str,
    pub(super) label: &'static str,
}

fn api_version_rank(version: &str) -> (u8, u32, &str) {
    let rest = version.strip_prefix('v').unwrap_or(version);
    let digits_end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    let major: u32 = rest[..digits_end].parse().unwrap_or(0);
    let suffix = &rest[digits_end..];
    let stability = if suffix.is_empty() {
        3
    } else if suffix.starts_with("beta") {
        2
    } else if suffix.starts_with("alpha") {
        1
    } else {
        0
    };
    (stability, major, version)
}

fn find_pinned_resource(
    catalog: &[DiscoveredResource],
    target: PinnedResource,
) -> Option<DiscoveredResource> {
    catalog
        .iter()
        .filter(|res| {
            res.api.group == target.group
                && res.api.kind == target.kind
                && res.api.plural == target.plural
        })
        .max_by(|left, right| {
            api_version_rank(&left.api.version).cmp(&api_version_rank(&right.api.version))
        })
        .cloned()
}

pub(super) struct FilterNamespaceEvent(pub(super) String);

impl EventEmitter<FilterNamespaceEvent> for GenericBrowser {}

pub(super) struct GenericBrowser {
    access: ReadAccess,
    namespace: String,
    all_namespaces: bool,
    application_workload: bool,
    pinned: Option<PinnedResource>,
    search_query: SharedString,
    runtime: Handle,
    chooser: Entity<SelectState<SearchableVec<ResourceChoice>>>,
    catalog: Load<(usize, usize)>,
    catalog_resources: Vec<DiscoveredResource>,
    resource: Option<DiscoveredResource>,
    job_resource: Option<DiscoveredResource>,
    cronjob_return: Option<cronjob::ReturnToCronJob>,
    objects: ObjectSnapshot,
    object_export: ObjectExport,
    selected: Option<GenericObjectSummary>,
    yaml: Load<(String, ScrollHandle)>,
    summary: Load<ObjectSummary>,
    show_summary: bool,
    summary_request: Option<Task<()>>,
    summary_scroll: ScrollHandle,
    summary_focus: FocusHandle,
    editor: Option<Entity<ConfigMapPanel>>,
    scroll: ScrollHandle,
    list_focus: FocusHandle,
    row_revision: u64,
    work: Option<Task<()>>,
    watch_refresh: Option<mpsc::Sender<()>>,
    manifest: Option<Task<()>>,
    _selection: Subscription,
}

impl GenericBrowser {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        access: ReadAccess,
        namespace: String,
        all_namespaces: bool,
        pinned: Option<PinnedResource>,
        runtime: Handle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut browser = Self::empty(access, namespace, all_namespaces, runtime, window, cx);
        browser.pinned = pinned;
        let source = browser.access.clone();
        let response = run_on_tokio(&browser.runtime, source.discover());
        browser.catalog = Load::Loading;
        browser.work = Some(cx.spawn_in(window, async move |this, cx| {
            let result = response.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if !matches!(this.catalog, Load::Loading) {
                    return;
                }
                this.catalog = Load::complete(result, |catalog| {
                    let (options, stale) = browse_choices(catalog);
                    let count = options.len();
                    this.catalog_resources = options.iter().map(|c| c.0.clone()).collect();
                    this.job_resource = options
                        .iter()
                        .map(|choice| &choice.0)
                        .find(|resource| cronjob::is_job_resource(resource))
                        .cloned();
                    this.chooser.update(cx, |chooser, cx| {
                        chooser.set_items(SearchableVec::from(options), window, cx);
                    });
                    (count, stale)
                });
                if matches!(this.catalog, Load::Ready(_)) {
                    if let Some(target) = this.pinned {
                        let matched = find_pinned_resource(&this.catalog_resources, target);
                        this.select_resource(matched, cx);
                    } else if let Some(preselected) = this.resource.take() {
                        this.select_resource(Some(preselected), cx);
                    }
                }
                cx.notify();
            });
        }));
        browser
    }

    pub(super) fn set_pinned(
        &mut self,
        target: Option<PinnedResource>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pinned == target {
            return;
        }
        self.pinned = target;
        self.search_query = SharedString::default();
        if matches!(self.catalog, Load::Ready(_)) {
            match target {
                Some(pinned) => {
                    let matched = find_pinned_resource(&self.catalog_resources, pinned);
                    self.select_resource(matched, cx);
                }
                None => {
                    self.clear_objects(cx);
                    self.resource = None;
                    self.chooser.update(cx, |chooser, cx| {
                        chooser.set_selected_index(None, window, cx)
                    });
                    cx.notify();
                }
            }
        } else {
            cx.notify();
        }
    }

    pub(super) fn set_discovered(&mut self, resource: DiscoveredResource, cx: &mut Context<Self>) {
        self.pinned = None;
        self.search_query = SharedString::default();
        if matches!(self.catalog, Load::Ready(_)) {
            self.select_resource(Some(resource), cx);
        } else {
            self.resource = Some(resource);
            cx.notify();
        }
    }

    pub(super) fn set_search_query(&mut self, query: SharedString, cx: &mut Context<Self>) {
        if self.search_query != query {
            self.search_query = query;
            self.scroll.set_offset(point(px(0.), px(0.)));
            cx.notify();
        }
    }

    pub(super) fn for_application_workload(
        access: ReadAccess,
        runtime: Handle,
        resource: DiscoveredResource,
        object: GenericObjectSummary,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let namespace = access.namespace_name().into();
        let mut browser = Self::empty(access, namespace, false, runtime, window, cx);
        browser.application_workload = true;
        if workloads::eligible(&resource, &object, &browser.namespace) {
            browser.resource = Some(resource);
            browser.selected = Some(object);
            browser.show_summary = true;
            browser.load_yaml(window, cx);
            browser.load_summary(SummaryKind::Workload, cx);
        }
        browser
    }

    pub(super) fn application_workload(
        &self,
    ) -> Option<(&DiscoveredResource, &GenericObjectSummary)> {
        self.application_workload.then_some(())?;
        Some((self.resource.as_ref()?, self.selected.as_ref()?))
    }

    fn empty(
        access: ReadAccess,
        namespace: String,
        all_namespaces: bool,
        runtime: Handle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let chooser = cx.new(|cx| {
            SelectState::new(SearchableVec::from(Vec::new()), None, window, cx).searchable(true)
        });
        let selection = cx.subscribe_in(
            &chooser,
            window,
            |this, _, SelectEvent::Confirm(resource), _, cx| {
                this.select_resource(resource.clone(), cx);
            },
        );
        Self {
            access,
            namespace,
            all_namespaces,
            application_workload: false,
            pinned: None,
            search_query: SharedString::default(),
            runtime,
            chooser,
            catalog: Load::Idle,
            catalog_resources: Vec::new(),
            resource: None,
            job_resource: None,
            cronjob_return: None,
            objects: ObjectSnapshot::default(),
            object_export: ObjectExport::default(),
            selected: None,
            yaml: Load::Idle,
            summary: Load::Idle,
            show_summary: false,
            summary_request: None,
            summary_scroll: ScrollHandle::default(),
            summary_focus: cx.focus_handle().tab_stop(true),
            editor: None,
            scroll: ScrollHandle::default(),
            list_focus: cx.focus_handle().tab_stop(true),
            row_revision: 0,
            work: None,
            watch_refresh: None,
            manifest: None,
            _selection: selection,
        }
    }

    pub(super) fn cancel(&mut self, cx: &mut Context<Self>) {
        self.catalog = Load::Idle;
        self.clear_objects(cx);
    }

    fn clear_objects(&mut self, cx: &mut Context<Self>) {
        self.work = None;
        self.watch_refresh = None;
        self.objects.clear();
        self.object_export = ObjectExport::default();
        self.scroll = ScrollHandle::default();
        self.clear_selection(cx);
    }

    pub(super) fn focus_chooser(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.catalog, Load::Ready((count, _)) if count > 0) {
            self.chooser
                .update(cx, |chooser, cx| chooser.focus(window, cx));
        }
    }

    fn select_resource(&mut self, resource: Option<DiscoveredResource>, cx: &mut Context<Self>) {
        let resource = resource.filter(is_browsable);
        if !matches!(self.catalog, Load::Ready(_)) || self.resource == resource {
            return;
        }
        self.clear_objects(cx);
        self.resource = resource;
        self.refresh_objects(cx);
        cx.notify();
    }

    fn refresh_objects(&mut self, cx: &mut Context<Self>) {
        let Some(resource) = self.resource.clone().filter(supports_list) else {
            return;
        };
        if !matches!(self.catalog, Load::Ready(_)) || self.objects.refreshing {
            return;
        }

        if let Some(restart) = &self.watch_refresh {
            let _ = restart.try_send(());
        } else if supports_watch(&resource) && !self.objects.watch_denied {
            self.start_watch(resource, cx);
        } else {
            self.start_polling(resource, cx);
        }
    }

    fn start_watch(&mut self, resource: DiscoveredResource, cx: &mut Context<Self>) {
        let revision = self.objects.start_watch();
        let (restart, commands) = mpsc::channel(1);
        self.watch_refresh = Some(restart);
        let (updates, mut states) = watch::channel(ObjectWatchState::default());
        let access = self.access.clone();
        let watched = resource.clone();
        let all_namespaces = self.all_namespaces;
        let response = run_on_tokio(
            &self.runtime,
            watch_with_restarts(updates, commands, move |updates| {
                let (access, watched) = (access.clone(), watched.clone());
                async move {
                    access
                        .watch_objects(&watched, all_namespaces, updates)
                        .await
                }
            }),
        );
        self.work = Some(cx.spawn(async move |this, cx| {
            while states.changed().await.is_ok() {
                let update = states.borrow_and_update().clone();
                if this
                    .update(cx, |this, cx| {
                        let applied = this.objects.receive_watch(revision, update);
                        if applied {
                            cx.notify();
                        }
                        applied
                    })
                    .ok()
                    != Some(true)
                {
                    return;
                }
            }
            let error = match response.await {
                Ok(Err(error)) => error,
                _ => Arc::new(ObjectWatchError::Disconnected),
            };
            let _ = this.update(cx, |this, cx| {
                if this.objects.revision != revision {
                    return;
                }
                this.watch_refresh = None;
                if this.objects.finish_watch(revision, error) {
                    this.start_polling(resource, cx);
                } else {
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    fn start_polling(&mut self, resource: DiscoveredResource, cx: &mut Context<Self>) {
        let revision = self.objects.restart();
        let access = self.access.clone();
        let runtime = self.runtime.clone();
        let all_namespaces = self.all_namespaces;
        let executor = cx.background_executor().clone();
        self.work = Some(cx.spawn(async move |this, cx| {
            loop {
                let (access, resource) = (access.clone(), resource.clone());
                let result = run_on_tokio(&runtime, async move {
                    access.list_objects(&resource, all_namespaces).await
                })
                .await
                .unwrap_or_else(|_| {
                    Err(ListFailure {
                        message: "The request ended unexpectedly.".into(),
                        retryable: true,
                    })
                });
                let keep_polling = this
                    .update(cx, |this, cx| {
                        if this.objects.revision != revision {
                            return false;
                        }
                        let keep_polling = this.objects.complete_with_display(revision, result);
                        cx.notify();
                        keep_polling
                    })
                    .unwrap_or(false);
                if !keep_polling {
                    break;
                }
                executor.timer(LIST_REFRESH_INTERVAL).await;
                if this
                    .update(cx, |this, cx| {
                        let start = this.objects.begin_poll(revision);
                        if start {
                            cx.notify();
                        }
                        start
                    })
                    .ok()
                    != Some(true)
                {
                    break;
                }
            }
        }));
        cx.notify();
    }

    fn clear_selection(&mut self, cx: &mut Context<Self>) {
        if let Some(editor) = self.editor.take() {
            editor.update(cx, |editor, _| editor.cancel());
        }
        self.manifest = None;
        self.summary_request = None;
        self.cronjob_return = None;
        self.summary = Load::Idle;
        self.show_summary = false;
        self.summary_scroll = ScrollHandle::default();
        self.row_revision = self.row_revision.wrapping_add(1);
        self.selected = None;
        self.yaml = Load::Idle;
    }

    fn object_resource(&self) -> Option<&DiscoveredResource> {
        if self.cronjob_return.is_some() {
            self.job_resource.as_ref()
        } else {
            self.resource.as_ref()
        }
    }

    fn open_yaml(
        &mut self,
        object: &GenericObjectSummary,
        list_revision: u64,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if list_revision != self.objects.revision
            || !self.objects.contains(object)
            || (self.cronjob_return.is_none()
                && self.selected.as_ref() == Some(object)
                && !matches!(self.yaml, Load::Failed(_)))
        {
            return;
        }
        if !self.resource.as_ref().is_some_and(|resource| {
            is_browsable(resource) && resource.read_verbs.contains(&verbs::GET)
        }) {
            return;
        };
        self.clear_selection(cx);
        self.selected = Some(object.clone());
        self.load_yaml(window, cx);
        cx.notify();
    }

    fn load_yaml(&mut self, window: &Window, cx: &mut Context<Self>) {
        let (Some(resource), Some(object)) =
            (self.object_resource().cloned(), self.selected.clone())
        else {
            return;
        };
        self.yaml = Load::Loading;
        let revision = self.row_revision;
        let access = self.access.clone();
        let response = run_on_tokio(&self.runtime, async move {
            access.get_object_yaml(&resource, &object).await
        });
        self.manifest = Some(cx.spawn_in(window, async move |this, cx| {
            let result = response.await;
            let _ = this.update(cx, |this, cx| {
                if this.row_revision == revision {
                    this.yaml = Load::complete(result, |text| (text, ScrollHandle::default()));
                    cx.notify();
                }
            });
        }));
    }

    fn render_objects(&self, resource: &DiscoveredResource, cx: &Context<Self>) -> AnyElement {
        let Some(objects) = &self.objects.rows else {
            if !supports_list(resource) {
                return Alert::info(
                    "generic-list-unsupported",
                    "This API version does not advertise listing objects.",
                )
                .into_any_element();
            }
            if let Some(error) = &self.objects.error {
                return Alert::error("generic-list-error", error.clone())
                    .title("Could not list objects")
                    .into_any_element();
            }
            return if self.objects.watch_error().is_some() {
                div().into_any_element()
            } else {
                loading("Loading objects…")
            };
        };
        let can_get = resource.read_verbs.contains(&verbs::GET);
        let namespaced = resource.scope == Scope::Namespaced;
        let extra_specs = column_specs(&resource.api);
        let mut columns: Vec<(&str, Pixels)> = Vec::with_capacity(extra_specs.len() + 1);
        if namespaced {
            columns.push(("Namespace", px(164.)));
        }
        for (title, width) in extra_specs {
            columns.push((*title, px(*width)));
        }
        let tokens = crate::ui::SurfaceTokens::from_app(cx);
        let revision = self.objects.revision;
        let selected = self
            .cronjob_return
            .as_ref()
            .map(|back| &back.object)
            .or(self.selected.as_ref());
        let query = self.search_query.trim();
        let filtered: Vec<&GenericObjectSummary> = objects
            .iter()
            .filter(|object| query.is_empty() || object.name.contains(query))
            .collect();
        let rows = filtered.iter().map(|object| {
            let object = *object;
            let name = if can_get {
                let target = object.clone();
                name_cell(
                    Button::new((
                        ElementId::from(SharedString::from(format!(
                            "generic-object-{}",
                            object.name
                        ))),
                        SharedString::from(object.uid.as_deref().unwrap_or_default()),
                    ))
                    .ghost()
                    .label(object.name.clone())
                    .accessibility_label(format!("Open YAML for {}", object.name))
                    .w_full()
                    .min_w_0()
                    .justify_start()
                    .selected(selected == Some(object))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_yaml(&target, revision, window, cx);
                    })),
                )
            } else {
                name_cell(object.name.clone())
            };
            let display_key = object_display_key(object.namespace.as_deref(), &object.name);
            let meta = self.objects.display.get(&display_key);
            let mut row = TableRow::new().child(name);
            if namespaced {
                let ns = object.namespace.clone().unwrap_or_default();
                let click_ns = ns.clone();
                row = row.child(cell(
                    px(164.),
                    Button::new((
                        ElementId::from(SharedString::from(format!(
                            "generic-ns-{}-{}",
                            ns, object.name
                        ))),
                        SharedString::from(object.uid.as_deref().unwrap_or_default()),
                    ))
                    .ghost()
                    .h_6()
                    .px_1()
                    .justify_start()
                    .accessibility_label(format!("Filter to namespace {ns}"))
                    .child(div().truncate().text_color(tokens.accent).child(ns))
                    .on_click(cx.listener(move |_, _, _, cx| {
                        if !click_ns.is_empty() {
                            cx.emit(FilterNamespaceEvent(click_ns.clone()));
                        }
                    })),
                ));
            }
            for (idx, (title, width)) in extra_specs.iter().enumerate() {
                let text = meta
                    .and_then(|m| m.cells.get(idx))
                    .cloned()
                    .unwrap_or_else(|| "—".to_owned());
                let styled = match *title {
                    "Status" | "Accepted" | "Programmed" => {
                        let color = match text.as_str() {
                            "Running" | "Active" | "Bound" | "Complete" | "True" | "Available" => {
                                tokens.success
                            }
                            "Pending" | "Released" | "Unknown" => tokens.warning,
                            "Failed" | "False" | "Lost" | "Terminating" => cx.theme().danger,
                            _ => tokens.muted,
                        };
                        div().truncate().font_medium().text_color(color).child(text)
                    }
                    "Rules" => div()
                        .truncate()
                        .text_xs()
                        .text_color(tokens.accent)
                        .child(text),
                    "LoadBalancers" | "Endpoints" | "Ports" | "Schedule" | "Age" => div()
                        .truncate()
                        .font_family("monospace")
                        .text_xs()
                        .text_color(if *title == "Age" {
                            tokens.muted
                        } else {
                            tokens.text.opacity(0.9)
                        })
                        .child(text),
                    _ => div()
                        .truncate()
                        .text_color(tokens.text.opacity(0.88))
                        .child(text),
                };
                row = row.child(cell(px(*width), styled));
            }
            row
        });
        table(
            "Discovered resource objects",
            if query.is_empty() {
                "No objects in this scope."
            } else {
                "No matching objects."
            },
            filtered.is_empty(),
            &columns,
            rows,
        )
    }

    fn snapshot_status(&self, cx: &Context<Self>) -> impl IntoElement {
        let has_rows = self.objects.rows.is_some();
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .id("generic-snapshot-status")
                            .role(Role::Status)
                            .child(self.objects.label()),
                    )
                    .child(
                        Button::new("refresh-generic-objects")
                            .label(if self.watch_refresh.is_some() {
                                "Restart watch"
                            } else {
                                "Refresh objects"
                            })
                            .disabled(self.objects.refreshing)
                            .on_click(cx.listener(|this, _, _, cx| this.refresh_objects(cx))),
                    )
                    .child(self.object_export_button(cx)),
            )
            .when_some(self.object_export.notice(), |view, notice| {
                view.child(notice)
            })
            .when(self.objects.watch_denied, |view| {
                view.child(Alert::info(
                    "generic-watch-denied",
                    "Watch permission denied. Refreshing with snapshots.",
                ))
            })
            .when_some(self.objects.watch_error(), |view, error| {
                view.child(
                    Alert::warning("generic-watch-error", error.to_string())
                        .title("Resource watch interrupted"),
                )
            })
            .when_some(
                self.objects.error.as_ref().filter(|_| has_rows),
                |view, error| {
                    view.child(
                        Alert::warning("generic-refresh-error", error.clone())
                            .title("Could not refresh objects"),
                    )
                },
            )
    }

    fn open_editor(&mut self, revision: u64, window: &mut Window, cx: &mut Context<Self>) {
        if self.row_revision != revision
            || self.editor.is_some()
            || !matches!(self.yaml, Load::Ready(_))
        {
            return;
        }
        let (Some(resource), Some(object)) = (&self.resource, &self.selected) else {
            return;
        };
        if !self.objects.contains(object) {
            return;
        }
        let Some(uid) = configmap_uid(resource, object, &self.namespace) else {
            return;
        };
        let (name, uid, access, runtime) = (
            object.name.clone(),
            uid.to_owned(),
            self.access.clone(),
            self.runtime.clone(),
        );
        self.editor =
            Some(cx.new(|cx| ConfigMapPanel::new(access, name, uid, runtime, window, cx)));
        cx.notify();
    }

    fn summary_kind(&self, object: &GenericObjectSummary) -> Option<SummaryKind> {
        let resource = self.object_resource()?;
        if self.namespace != self.access.namespace_name() {
            return None;
        }
        if admission_policy::eligible(resource, object) {
            Some(SummaryKind::AdmissionPolicy)
        } else if let Some(kind) = argo::kind(resource, object, &self.namespace) {
            Some(SummaryKind::Argo(kind))
        } else if cronjob::eligible(resource, object, &self.namespace) {
            Some(SummaryKind::CronJob)
        } else if dra::eligible(resource, object, &self.namespace) {
            Some(SummaryKind::Dra)
        } else if flux::eligible(resource, object, &self.namespace) {
            Some(SummaryKind::Flux)
        } else if gateway::eligible(resource, object, &self.namespace) {
            Some(SummaryKind::GatewayApi)
        } else if trivy::eligible(resource, object, &self.namespace) {
            Some(SummaryKind::Trivy)
        } else if workloads::eligible(resource, object, &self.namespace) {
            Some(SummaryKind::Workload)
        } else {
            None
        }
    }

    fn toggle_summary(&mut self, revision: u64, cx: &mut Context<Self>) {
        let Some(object) = &self.selected else {
            return;
        };
        let Some(kind) = self.summary_kind(object) else {
            return;
        };
        if self.row_revision != revision {
            return;
        }
        self.show_summary = !self.show_summary;
        if self.show_summary && matches!(self.summary, Load::Idle | Load::Failed(_)) {
            self.load_summary(kind, cx);
        }
        cx.notify();
    }

    fn load_summary(&mut self, kind: SummaryKind, cx: &mut Context<Self>) {
        let (Some(resource), Some(object)) =
            (self.object_resource().cloned(), self.selected.clone())
        else {
            return;
        };
        self.summary = Load::Loading;
        let revision = self.row_revision;
        let access = self.access.clone();
        let response = run_on_tokio(&self.runtime, async move {
            match kind {
                SummaryKind::AdmissionPolicy => {
                    let details = access.describe_admission_policy(&resource, &object).await?;
                    if !admission_policy::matches_selection(&details, &resource, &object) {
                        return Err(
                            "The admission summary did not match the selected object.".into()
                        );
                    }
                    Ok(ObjectSummary::AdmissionPolicy(details))
                }
                SummaryKind::Argo(_) => access
                    .describe_argo_summary(&resource, &object)
                    .await
                    .map(ObjectSummary::Argo),
                SummaryKind::CronJob => {
                    let details = access.describe_cronjob(&object).await?;
                    if !cronjob::matches_selection(&details, &object) {
                        return Err("The CronJob details did not match the selected object.".into());
                    }
                    Ok(ObjectSummary::CronJob(details))
                }
                SummaryKind::Dra => {
                    let details = access.describe_dra(&resource, &object).await?;
                    if !dra::matches_selection(&details, &resource, &object) {
                        return Err("The DRA summary did not match the selected object.".into());
                    }
                    Ok(ObjectSummary::Dra(details))
                }
                SummaryKind::Flux => flux::load(access, &resource, &object)
                    .await
                    .map(ObjectSummary::Flux),
                SummaryKind::GatewayApi => {
                    let details = access.describe_gateway_api(&resource, &object).await?;
                    if !gateway::matches_selection(&details, &resource, &object) {
                        return Err(
                            "The Gateway API summary did not match the selected object.".into()
                        );
                    }
                    Ok(ObjectSummary::GatewayApi(details))
                }
                SummaryKind::Trivy => access
                    .describe_trivy_report(&resource, &object)
                    .await
                    .map(ObjectSummary::Trivy),
                SummaryKind::Workload => access
                    .describe_workload(&resource, &object)
                    .await
                    .map(ObjectSummary::Workload),
            }
        });
        self.summary_request = Some(cx.spawn(async move |this, cx| {
            let result = response.await;
            let _ = this.update(cx, |this, cx| {
                if this.row_revision == revision {
                    this.summary = Load::complete(result, std::convert::identity);
                    cx.notify();
                }
            });
        }));
    }

    fn render_summary(&self, kind: SummaryKind, cx: &Context<Self>) -> AnyElement {
        let body = match &self.summary {
            Load::Idle | Load::Loading => {
                return loading(match kind {
                    SummaryKind::AdmissionPolicy => "Loading admission summary…",
                    SummaryKind::Argo(kind) => argo::loading_label(kind),
                    SummaryKind::CronJob => "Loading CronJob details…",
                    SummaryKind::Dra => "Loading DRA summary…",
                    SummaryKind::Flux => "Loading Flux status…",
                    SummaryKind::GatewayApi => "Loading Gateway API summary…",
                    SummaryKind::Trivy => "Loading Trivy report summary…",
                    SummaryKind::Workload => "Loading workload summary…",
                });
            }
            Load::Failed(error) => {
                return Alert::error("object-summary-error", error.clone())
                    .title(format!("Could not load {}", kind.label()))
                    .into_any_element();
            }
            Load::Ready(ObjectSummary::AdmissionPolicy(details)) => {
                admission_policy::render(details)
            }
            Load::Ready(ObjectSummary::Argo(details)) => argo::render(details),
            Load::Ready(ObjectSummary::CronJob(details)) => {
                cronjob::render(details, self.job_resource.is_some(), self.row_revision, cx)
            }
            Load::Ready(ObjectSummary::Dra(details)) => dra::render(details),
            Load::Ready(ObjectSummary::Flux(details)) => flux::render(details),
            Load::Ready(ObjectSummary::GatewayApi(details)) => gateway::render(details),
            Load::Ready(ObjectSummary::Trivy(details)) => trivy::render(details),
            Load::Ready(ObjectSummary::Workload(details)) => {
                workloads::render(details, self.row_revision, cx)
            }
        };
        let theme = cx.theme();
        div()
            .relative()
            .size_full()
            .overflow_hidden()
            .child(
                div()
                    .id("object-summary-scroll")
                    .size_full()
                    .overflow_scroll()
                    .track_scroll(&self.summary_scroll)
                    .role(Role::Region)
                    .aria_label(kind.label())
                    .track_focus(&self.summary_focus)
                    .border_1()
                    .border_color(transparent_black())
                    .focus(|style| style.border_color(theme.ring))
                    .on_key_down(cx.listener(|this, event, window, cx| {
                        scroll_table(&this.summary_scroll, &this.summary_focus, event, window, cx);
                    }))
                    .child(body),
            )
            .child(Scrollbar::new(&self.summary_scroll))
            .into_any_element()
    }

    fn object_pane(&self, object: &GenericObjectSummary, cx: &Context<Self>) -> impl IntoElement {
        let revision = self.row_revision;
        let editing = self.editor.is_some();
        let summary_kind = self.summary_kind(object);
        let shown_summary = summary_kind.filter(|_| self.show_summary);
        let eligible = self
            .resource
            .as_ref()
            .is_some_and(|resource| configmap_uid(resource, object, &self.namespace).is_some())
            && self.objects.contains(object)
            && matches!(self.yaml, Load::Ready(_));
        let listed_object = self
            .cronjob_return
            .as_ref()
            .map_or(object, |back| &back.object);
        let missing = self.objects.rows.is_some() && !self.objects.contains(listed_object);
        let body = match (&self.editor, shown_summary, &self.yaml) {
            (Some(editor), _, _) => editor.clone().into_any_element(),
            (None, Some(kind), _) => self.render_summary(kind, cx),
            (None, None, Load::Idle | Load::Loading) => loading("Loading object YAML…"),
            (None, None, Load::Failed(error)) => Alert::error("generic-get-error", error.clone())
                .title("Could not load object YAML")
                .into_any_element(),
            (None, None, Load::Ready((yaml_raw, yaml_scroll))) => {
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
                                Button::new("copy-generic-yaml")
                                    .ghost()
                                    .icon(IconName::Copy)
                                    .label("Copy YAML")
                                    .on_click(move |_, window, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            copy_yaml.clone(),
                                        ));
                                        crate::ui::toast_success(
                                            "YAML copied",
                                            "Copied object manifest to clipboard.",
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
                                "generic-yaml-viewer",
                                yaml_raw,
                                yaml_scroll,
                                cx,
                            ))
                            .child(Scrollbar::new(yaml_scroll)),
                    )
                    .into_any_element()
            }
        };
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_2()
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
                            .child(if editing {
                                format!("{} · Edit ConfigMap", object.name)
                            } else if let Some(kind) = shown_summary {
                                format!("{} · {}", object.name, kind.label())
                            } else {
                                format!("{} · YAML", object.name)
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .when(eligible && !editing, |buttons| {
                                buttons.child(
                                    Button::new("edit-configmap")
                                        .label("Edit ConfigMap")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.open_editor(revision, window, cx);
                                        })),
                                )
                            })
                            .when_some(summary_kind, |buttons, kind| {
                                buttons.child(
                                    Button::new("toggle-object-summary")
                                        .label(if self.show_summary {
                                            "Back to YAML"
                                        } else {
                                            kind.label()
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.toggle_summary(revision, cx);
                                        })),
                                )
                            })
                            .when(!self.application_workload, |buttons| {
                                buttons.child(
                                    Button::new("close-object-yaml")
                                        .label(if editing {
                                            "Back to YAML"
                                        } else if self.cronjob_return.is_some() {
                                            "Back to CronJob"
                                        } else if self.show_summary {
                                            "Close details"
                                        } else {
                                            "Close YAML"
                                        })
                                        .on_click(cx.listener({
                                            let object = object.clone();
                                            move |this, _, window, cx| {
                                                if this.row_revision != revision {
                                                    return;
                                                }
                                                if this.cronjob_return.is_some() {
                                                    this.return_to_cronjob(window, cx);
                                                    return;
                                                }
                                                this.clear_selection(cx);
                                                if editing {
                                                    this.open_yaml(
                                                        &object,
                                                        this.objects.revision,
                                                        window,
                                                        cx,
                                                    );
                                                } else {
                                                    this.list_focus.focus(window, cx);
                                                }
                                                cx.notify();
                                            }
                                        })),
                                )
                            }),
                    ),
            )
            .when(missing, |pane| {
                pane.child(Alert::warning(
                    "generic-selection-missing",
                    "The selected object is absent from the latest list.",
                ))
            })
            .child(div().flex_1().min_h_0().child(body))
    }
}

impl Render for GenericBrowser {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.application_workload {
            return self.selected.as_ref().map_or_else(
                || {
                    Alert::error(
                        "application-workload-selection",
                        "The selected workload is unavailable.",
                    )
                    .into_any_element()
                },
                |object| self.object_pane(object, cx).into_any_element(),
            );
        }
        let (count, stale) = match &self.catalog {
            Load::Ready((count, stale)) => (*count, *stale),
            Load::Failed(error) => {
                return Alert::error("discovery-error", error.clone())
                    .title("Could not discover API resources")
                    .into_any_element();
            }
            _ => return loading("Discovering API resources…"),
        };
        let theme = cx.theme();
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_2()
            .min_h_0()
            .when(stale > 0, |view| {
                view.child(Alert::warning(
                    "discovery-stale",
                    format!("Discovery could not confirm {stale} API version(s)."),
                ))
            })
            .when(count == 0, |view| {
                view.child(Alert::info(
                    "empty-discovery",
                    "No browsable resources were discovered.",
                ))
            })
            .when(count > 0 && self.pinned.is_none(), |view| {
                view.child(
                    Select::new(&self.chooser)
                        .w_full()
                        .placeholder("Choose a resource and API version")
                        .accessibility_label("Discovered resource and API version"),
                )
            })
            .when_some(
                self.pinned.filter(|_| self.resource.is_none()),
                |view, target| {
                    let api_hint = if target.group.is_empty() {
                        format!("core v1 ({})", target.plural)
                    } else {
                        format!("{}/{}", target.group, target.plural)
                    };
                    view.child(crate::ui::empty_state(
                        IconName::Inspector,
                        format!("{} not available on this cluster", target.label),
                        format!(
                            "Cluster API discovery did not advertise {} ({}). Install its CRDs or verify RBAC permissions and refresh.",
                            target.kind, api_hint
                        ),
                        cx,
                    ))
                },
            )
            .when_some(self.resource.as_ref(), |view, resource| {
                let scope = match resource.scope {
                    Scope::Cluster => "Cluster scoped".into(),
                    Scope::Namespaced if self.all_namespaces => "All namespaces".into(),
                    Scope::Namespaced => format!("Namespaced · {}", self.namespace),
                };
                let selected = self.selected.is_some();
                view.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(crate::ui::meta_chip(resource.api.api_version.clone(), cx))
                        .child(crate::ui::meta_chip(scope, cx)),
                )
                    .when(supports_list(resource), |view| {
                        view.child(self.snapshot_status(cx))
                    })
                    .when(
                        !resource.read_verbs.contains(&verbs::GET)
                            && resource.read_verbs.contains(&verbs::LIST),
                        |view| {
                            view.child(div().text_color(theme.muted_foreground).child(
                                "This API version does not advertise reading individual objects.",
                            ))
                        },
                    )
                    .child(
                        div()
                            .relative()
                            .min_h_0()
                            .overflow_hidden()
                            .when(selected, |list| {
                                list.h(relative(if self.editor.is_some() { 0.22 } else { 0.36 }))
                            })
                            .when(!selected, |list| list.flex_1())
                            .child(
                                div()
                                    .id("generic-objects")
                                    .size_full()
                                    .overflow_scroll()
                                    .track_scroll(&self.scroll)
                                    .when(
                                        self.objects
                                            .rows
                                            .as_ref()
                                            .is_some_and(|rows| !rows.is_empty()),
                                        |list| {
                                            list.role(Role::Region)
                                                .aria_label("Objects in the selected scope")
                                                .track_focus(&self.list_focus)
                                                .border_1()
                                                .border_color(transparent_black())
                                                .focus(|style| style.border_color(theme.ring))
                                                .on_key_down(cx.listener(
                                                    |this, event, window, cx| {
                                                        scroll_table(
                                                            &this.scroll,
                                                            &this.list_focus,
                                                            event,
                                                            window,
                                                            cx,
                                                        );
                                                    },
                                                ))
                                        },
                                    )
                                    .child(self.render_objects(resource, cx)),
                            )
                            .child(Scrollbar::new(&self.scroll)),
                    )
                    .when_some(self.selected.as_ref(), |view, object| {
                        view.child(self.object_pane(object, cx))
                    })
            })
            .into_any_element()
    }
}

fn supports_list(resource: &DiscoveredResource) -> bool {
    is_browsable(resource) && resource.read_verbs.contains(&verbs::LIST)
}

fn supports_watch(resource: &DiscoveredResource) -> bool {
    supports_list(resource) && resource.read_verbs.contains(&verbs::WATCH)
}

fn reported_list<T>(
    rows: Option<&[T]>,
    absent: &'static str,
    empty: &'static str,
    row: impl FnMut(&T) -> Div,
) -> Div {
    let list = div().flex().flex_col().gap_2();
    match rows {
        None => list.child(absent),
        Some([]) => list.child(empty),
        Some(rows) => list.children(rows.iter().map(row)),
    }
}

fn configmap_uid<'a>(
    resource: &DiscoveredResource,
    object: &'a GenericObjectSummary,
    namespace: &str,
) -> Option<&'a str> {
    let api = &resource.api;
    if resource.scope != Scope::Namespaced
        || !api.group.is_empty()
        || api.api_version != "v1"
        || api.version != "v1"
        || api.kind != "ConfigMap"
        || api.plural != "configmaps"
        || !resource.read_verbs.contains(&verbs::GET)
        || object.namespace.as_deref() != Some(namespace)
    {
        return None;
    }
    object.uid.as_deref().filter(|uid| {
        !uid.is_empty() && !uid.chars().any(|ch| ch.is_whitespace() || ch.is_control())
    })
}

#[cfg(test)]
mod tests {
    use super::{
        DiscoveryCatalog, GenericObjectSummary, PinnedResource, browse_choices, configmap_uid,
        find_pinned_resource, supports_list, supports_watch,
    };
    use gpui_kit::component::searchable_list::SearchableListItem;
    use lente_kube::discovery::{ApiResource, DiscoveredResource, Scope, verbs};

    #[test]
    fn only_selected_core_v1_configmaps_in_the_active_namespace_are_editable() {
        let mut resource = DiscoveredResource {
            api: ApiResource {
                group: String::new(),
                api_version: "v1".into(),
                version: "v1".into(),
                kind: "ConfigMap".into(),
                plural: "configmaps".into(),
            },
            scope: Scope::Namespaced,
            read_verbs: vec![verbs::GET],
        };
        let mut object = GenericObjectSummary {
            name: "settings".into(),
            namespace: Some("team".into()),
            uid: Some("fixture-uid".into()),
        };
        assert_eq!(
            configmap_uid(&resource, &object, "team"),
            Some("fixture-uid")
        );
        assert!(configmap_uid(&resource, &object, "other").is_none());
        resource.api.group = "other.invalid".into();
        assert!(configmap_uid(&resource, &object, "team").is_none());
        resource.api.group.clear();
        resource.scope = Scope::Cluster;
        assert!(configmap_uid(&resource, &object, "team").is_none());
        resource.scope = Scope::Namespaced;
        object.uid = None;
        assert!(configmap_uid(&resource, &object, "team").is_none());
    }

    #[test]
    fn discovery_chooser_exposes_versions_and_excludes_secrets_and_watch_only_resources() {
        let descriptor =
            |group: &str, version: &str, kind: &str, plural: &str, read_verbs| DiscoveredResource {
                api: ApiResource {
                    group: group.into(),
                    version: version.into(),
                    api_version: if group.is_empty() {
                        version.into()
                    } else {
                        format!("{group}/{version}")
                    },
                    kind: kind.into(),
                    plural: plural.into(),
                },
                scope: Scope::Namespaced,
                read_verbs,
            };
        assert!(!supports_list(&descriptor(
            "",
            "v1",
            "Secret",
            "secrets",
            vec![verbs::LIST]
        )));
        let (items, stale) = browse_choices(DiscoveryCatalog {
            resources: vec![
                descriptor(
                    "example.invalid",
                    "v2",
                    "Widget",
                    "widgets",
                    vec![verbs::GET],
                ),
                descriptor("", "v1", "Secret", "secrets", vec![verbs::LIST, verbs::GET]),
                descriptor(
                    "example.invalid",
                    "v1",
                    "Widget",
                    "widgets",
                    vec![verbs::LIST, verbs::GET],
                ),
                descriptor(
                    "example.invalid",
                    "v1",
                    "Watchable",
                    "watchables",
                    vec![verbs::WATCH],
                ),
            ],
            stale_versions: vec![],
        });
        assert_eq!(stale, 0);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].title(), "Widget · example.invalid/v1 · widgets");
        assert_eq!(items[1].title(), "Widget · example.invalid/v2 · widgets");
        let mut watchable = items[0].value().clone();
        assert!(!supports_watch(&watchable));
        watchable.read_verbs.push(verbs::WATCH);
        assert!(supports_watch(&watchable));
        assert!(!supports_watch(&descriptor(
            "",
            "v1",
            "Secret",
            "secrets",
            vec![verbs::LIST, verbs::WATCH]
        )));
        assert!(supports_list(items[0].value()));
        assert!(!supports_list(items[1].value()));

        let gateway_catalog = vec![
            descriptor(
                "gateway.networking.k8s.io",
                "v1beta1",
                "HTTPRoute",
                "httproutes",
                vec![verbs::LIST, verbs::GET],
            ),
            descriptor(
                "gateway.networking.k8s.io",
                "v1",
                "HTTPRoute",
                "httproutes",
                vec![verbs::LIST, verbs::GET],
            ),
        ];
        let matched = find_pinned_resource(
            &gateway_catalog,
            PinnedResource {
                group: "gateway.networking.k8s.io",
                kind: "HTTPRoute",
                plural: "httproutes",
                label: "HTTP Routes",
            },
        )
        .expect("should resolve HTTPRoute");
        assert_eq!(matched.api.version, "v1");
    }
}
