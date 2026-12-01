use std::fmt::Display;

use gpui_kit::component::{
    StyledExt, alert::Alert, button::Button, input::TextareaState, table::TableRow,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::{
    cronjob_details::{CronJobDetails, OwnedJobSummary},
    discovery::{DiscoveredResource, Scope, verbs},
    generic_resources::GenericObjectSummary,
    resources::valid_resource_uid,
    workload_summary::supports_workload_summary,
};

use super::{GenericBrowser, Load, ObjectSummary, SummaryKind, cell, name_cell, table, workloads};

pub(super) struct ReturnToCronJob {
    pub(super) object: GenericObjectSummary,
    details: CronJobDetails,
    yaml: Load<Entity<TextareaState>>,
    scroll: ScrollHandle,
}

impl GenericBrowser {
    fn open_history_job(
        &mut self,
        target: &GenericObjectSummary,
        revision: u64,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.row_revision != revision
            || !self.show_summary
            || self.cronjob_return.is_some()
            || self.namespace != self.access.namespace_name()
        {
            return;
        }
        let (Some(source), Some(resource), Load::Ready(ObjectSummary::CronJob(details))) =
            (&self.selected, &self.job_resource, &self.summary)
        else {
            return;
        };
        if !matches_selection(details, source)
            || !workloads::eligible(resource, target, &self.namespace)
            || !history_contains(details, target)
        {
            return;
        }
        let back = ReturnToCronJob {
            object: source.clone(),
            details: details.clone(),
            yaml: std::mem::replace(&mut self.yaml, Load::Idle),
            scroll: self.summary_scroll.clone(),
        };
        self.clear_selection(cx);
        self.cronjob_return = Some(back);
        self.selected = Some(target.clone());
        self.show_summary = true;
        self.load_yaml(window, cx);
        self.load_summary(SummaryKind::Workload, cx);
        cx.notify();
    }

    pub(super) fn return_to_cronjob(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some(back) = self.cronjob_return.take() else {
            return;
        };
        self.clear_selection(cx);
        self.selected = Some(back.object);
        self.yaml = back.yaml;
        self.summary = Load::Ready(ObjectSummary::CronJob(back.details));
        self.summary_scroll = back.scroll;
        self.show_summary = true;
        if matches!(self.yaml, Load::Idle | Load::Loading) {
            self.load_yaml(window, cx);
        }
        cx.notify();
    }
}

pub(super) fn is_job_resource(resource: &DiscoveredResource) -> bool {
    resource.api.kind == "Job"
        && supports_workload_summary(resource)
        && resource.read_verbs.contains(&verbs::GET)
}

fn job_target(details: &CronJobDetails, job: &OwnedJobSummary) -> GenericObjectSummary {
    GenericObjectSummary {
        name: job.name.clone(),
        namespace: Some(details.namespace.clone()),
        uid: Some(job.uid.clone()),
    }
}

fn history_contains(details: &CronJobDetails, target: &GenericObjectSummary) -> bool {
    target.namespace.as_deref() == Some(details.namespace.as_str())
        && details.jobs.as_ref().is_ok_and(|jobs| {
            jobs.iter().any(|job| {
                job.name == target.name && target.uid.as_deref() == Some(job.uid.as_str())
            })
        })
}

pub(super) fn render(
    details: &CronJobDetails,
    can_open_jobs: bool,
    revision: u64,
    cx: &Context<GenericBrowser>,
) -> AnyElement {
    let jobs = match &details.jobs {
        Ok(jobs) => {
            let columns = [("Created", px(200.)), ("Completed", px(200.))];
            table(
                "Related Jobs, newest first",
                "No related Jobs.",
                jobs.is_empty(),
                &columns,
                jobs.iter().map(|job| {
                    let name = if can_open_jobs {
                        let target = job_target(details, job);
                        name_cell(
                            Button::new(SharedString::from(format!(
                                "cronjob-history-{}",
                                job.name
                            )))
                            .label(job.name.clone())
                            .accessibility_label(format!("Open Job {}", job.name))
                            .w_full()
                            .min_w_0()
                            .justify_start()
                            .on_click(cx.listener(
                                move |this, _, window, cx| {
                                    this.open_history_job(&target, revision, window, cx);
                                },
                            )),
                        )
                    } else {
                        name_cell(job.name.clone())
                    };
                    TableRow::new()
                        .child(name)
                        .child(cell(columns[0].1, time(job.created_at)))
                        .child(cell(columns[1].1, time(job.completed_at)))
                }),
            )
        }
        Err(error) => Alert::warning("cronjob-jobs-error", error.to_string())
            .title("Could not list related Jobs")
            .into_any_element(),
    };
    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap_3()
                .child(format!("Schedule · {}", details.schedule))
                .child(format!(
                    "Time zone · {}",
                    details.time_zone.as_deref().unwrap_or("—")
                ))
                .child(if details.suspended {
                    "Suspended"
                } else {
                    "Not suspended"
                })
                .child(format!(
                    "Last scheduled · {}",
                    time(details.last_schedule_time)
                ))
                .child(format!(
                    "Last successful · {}",
                    time(details.last_successful_time)
                )),
        )
        .child(div().font_semibold().child("Related Jobs"))
        .child(jobs)
        .into_any_element()
}

fn time(value: Option<impl Display>) -> String {
    value.map_or_else(|| "—".into(), |time| time.to_string())
}

pub(super) fn eligible(
    resource: &DiscoveredResource,
    object: &GenericObjectSummary,
    namespace: &str,
) -> bool {
    let api = &resource.api;
    resource.scope == Scope::Namespaced
        && api.group == "batch"
        && api.version == "v1"
        && api.api_version == "batch/v1"
        && api.kind == "CronJob"
        && api.plural == "cronjobs"
        && resource.read_verbs.contains(&verbs::GET)
        && object.namespace.as_deref() == Some(namespace)
        && object.uid.as_deref().is_some_and(valid_resource_uid)
}

pub(super) fn matches_selection(details: &CronJobDetails, object: &GenericObjectSummary) -> bool {
    details.name == object.name
        && object.namespace.as_deref() == Some(details.namespace.as_str())
        && object.uid.as_deref() == Some(details.uid.as_str())
}

#[cfg(test)]
mod tests {
    use lente_kube::{
        cronjob_details::{CronJobDetails, OwnedJobSummary},
        discovery::{ApiResource, DiscoveredResource, Scope, verbs},
        generic_resources::GenericObjectSummary,
    };

    use super::{eligible, history_contains, is_job_resource, job_target, matches_selection};

    #[test]
    fn exact_cronjob_and_active_namespace_are_required() {
        let resource = DiscoveredResource {
            api: ApiResource {
                group: "batch".into(),
                version: "v1".into(),
                api_version: "batch/v1".into(),
                kind: "CronJob".into(),
                plural: "cronjobs".into(),
            },
            scope: Scope::Namespaced,
            read_verbs: vec![verbs::LIST, verbs::GET],
        };
        let mut object = GenericObjectSummary {
            name: "nightly".into(),
            namespace: Some("team".into()),
            uid: Some("current".into()),
        };
        assert!(eligible(&resource, &object, "team"));
        assert!(!eligible(&resource, &object, "other"));
        let mut rejected = resource.clone();
        rejected.scope = Scope::Cluster;
        assert!(!eligible(&rejected, &object, "team"));
        rejected = resource.clone();
        rejected.api.version = "v1beta1".into();
        assert!(!eligible(&rejected, &object, "team"));
        rejected = resource.clone();
        rejected.read_verbs = vec![verbs::LIST];
        assert!(!eligible(&rejected, &object, "team"));
        object.uid = None;
        assert!(!eligible(&resource, &object, "team"));
        object.uid = Some(" ".into());
        assert!(!eligible(&resource, &object, "team"));
    }

    #[test]
    fn details_from_a_replaced_object_do_not_match() {
        let mut object = GenericObjectSummary {
            name: "nightly".into(),
            namespace: Some("team".into()),
            uid: Some("current".into()),
        };
        let mut details = CronJobDetails {
            name: object.name.clone(),
            namespace: "team".into(),
            uid: "current".into(),
            schedule: "0 3 * * *".into(),
            time_zone: None,
            suspended: false,
            last_schedule_time: None,
            last_successful_time: None,
            jobs: Ok(Vec::new()),
        };
        assert!(matches_selection(&details, &object));
        object.uid = Some("old".into());
        assert!(!matches_selection(&details, &object));

        let job = OwnedJobSummary {
            name: "nightly-1".into(),
            uid: "original-job".into(),
            created_at: None,
            completed_at: None,
            active_pods: 0,
            succeeded_pods: 0,
            failed_pods: 0,
        };
        details.jobs = Ok(vec![job.clone()]);
        let mut target = job_target(&details, &job);
        assert_eq!(target.namespace.as_deref(), Some("team"));
        assert_eq!(target.uid.as_deref(), Some("original-job"));
        assert!(history_contains(&details, &target));
        target.uid = Some("same-name-replacement".into());
        assert!(!history_contains(&details, &target));
        target.uid = Some(job.uid);
        target.namespace = Some("other".into());
        assert!(!history_contains(&details, &target));
    }

    #[test]
    fn history_links_require_a_discovered_batch_v1_job_get() {
        let mut resource = DiscoveredResource {
            api: ApiResource {
                group: "batch".into(),
                version: "v1".into(),
                api_version: "batch/v1".into(),
                kind: "Job".into(),
                plural: "jobs".into(),
            },
            scope: Scope::Namespaced,
            read_verbs: vec![verbs::GET],
        };
        assert!(is_job_resource(&resource));
        resource.read_verbs = vec![verbs::LIST];
        assert!(!is_job_resource(&resource));
        resource.read_verbs = vec![verbs::GET];
        resource.api.api_version = "batch/v1beta1".into();
        resource.api.version = "v1beta1".into();
        assert!(!is_job_resource(&resource));
    }
}
