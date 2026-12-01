use std::{
    io::{self, Write},
    path::Path,
    sync::Arc,
};

use gpui_kit::component::{Disableable, alert::Alert, button::Button};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::{
    discovery::{ApiResource, DiscoveredResource, Scope},
    generic_resources::GenericObjectSummary,
};

use super::{GenericBrowser, snapshot::ObjectSnapshot, supports_list};
use crate::browser::{csv_export::record, file_export};

#[derive(Default)]
pub(super) struct ObjectExport {
    task: Option<Task<()>>,
    notice: Option<Result<usize, &'static str>>,
}

impl ObjectExport {
    pub(super) fn notice(&self) -> Option<AnyElement> {
        self.notice.map(|result| match result {
            Ok(rows) => Alert::info(
                "generic-csv-saved",
                format!("CSV saved. {rows} objects exported."),
            )
            .into_any_element(),
            Err(error) => Alert::error("generic-csv-error", error)
                .title("Could not export API resource objects")
                .into_any_element(),
        })
    }
}

impl GenericBrowser {
    pub(super) fn object_export_button(&self, cx: &Context<Self>) -> Button {
        let exporting = self.object_export.task.is_some();
        Button::new("export-generic-objects")
            .label(if exporting {
                "Exporting…"
            } else {
                "Export CSV…"
            })
            .accessibility_label("Export visible API resource objects as CSV")
            .disabled(
                exporting
                    || self
                        .objects
                        .rows
                        .as_ref()
                        .is_none_or(|rows| rows.is_empty()),
            )
            .on_click(cx.listener(|this, _, _, cx| this.export_objects_csv(cx)))
    }

    fn export_objects_csv(&mut self, cx: &mut Context<Self>) {
        if self.object_export.task.is_some() {
            return;
        }
        let Some(snapshot) = self.resource.as_ref().and_then(|resource| {
            Snapshot::capture(
                resource,
                self.access.context_name(),
                &self.namespace,
                &self.objects,
            )
        }) else {
            return;
        };
        let saving = file_export::pick_new(cx, "api-resource-objects.csv", move |path| {
            snapshot.save_new(path)?;
            Ok(snapshot.rows.len())
        });
        self.object_export.notice = None;
        self.object_export.task = Some(cx.spawn(async move |this, cx| {
            let notice = saving.await;
            let _ = this.update(cx, |this, cx| {
                this.object_export.task = None;
                this.object_export.notice = notice;
                cx.notify();
            });
        }));
        cx.notify();
    }
}

struct Snapshot {
    api: ApiResource,
    context: String,
    namespace: Option<String>,
    freshness: &'static str,
    rows: Arc<[GenericObjectSummary]>,
}

impl Snapshot {
    fn capture(
        resource: &DiscoveredResource,
        context: &str,
        namespace: &str,
        objects: &ObjectSnapshot,
    ) -> Option<Self> {
        let namespace = (resource.scope == Scope::Namespaced).then_some(namespace);
        let rows = objects.rows.as_ref()?;
        if !supports_list(resource)
            || rows.is_empty()
            || rows.iter().any(|row| row.namespace.as_deref() != namespace)
        {
            return None;
        }
        Some(Self {
            api: resource.api.clone(),
            context: context.into(),
            namespace: namespace.map(str::to_owned),
            freshness: objects.export_freshness(),
            rows: rows.clone(),
        })
    }

    fn write(&self, mut writer: impl Write) -> io::Result<()> {
        record(
            &mut writer,
            [
                "Context",
                "Scope",
                "Namespace",
                "API version",
                "Resource kind",
                "Resource plural",
                "Freshness",
                "Name",
                "UID",
            ],
        )?;
        let scope = if self.namespace.is_some() {
            "Namespace"
        } else {
            "Cluster"
        };
        let captured = [
            self.context.as_str(),
            scope,
            self.namespace.as_deref().unwrap_or_default(),
            self.api.api_version.as_str(),
            self.api.kind.as_str(),
            self.api.plural.as_str(),
            self.freshness,
        ];
        for row in self.rows.iter() {
            record(
                &mut writer,
                captured
                    .into_iter()
                    .chain([row.name.as_str(), row.uid.as_deref().unwrap_or_default()]),
            )?;
        }
        writer.flush()
    }

    fn save_new(&self, path: &Path) -> io::Result<()> {
        file_export::save_new(path, |file| self.write(io::BufWriter::new(file)))
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, io::ErrorKind, sync::Arc};

    use lente_kube::{
        discovery::verbs,
        generic_resources::{ObjectWatchError, ObjectWatchState, ObjectWatchStatus},
    };

    use super::{
        ApiResource, DiscoveredResource, GenericObjectSummary, ObjectSnapshot, Scope, Snapshot,
    };

    fn resource(scope: Scope) -> DiscoveredResource {
        DiscoveredResource {
            api: ApiResource {
                group: "example.test".into(),
                version: "v2".into(),
                api_version: "example.test/v2".into(),
                kind: "Widget".into(),
                plural: "widgets".into(),
            },
            scope,
            read_verbs: vec![verbs::LIST, verbs::WATCH, verbs::GET],
        }
    }

    fn row(name: &str, namespace: Option<&str>, uid: Option<&str>) -> GenericObjectSummary {
        GenericObjectSummary {
            name: name.into(),
            namespace: namespace.map(str::to_owned),
            uid: uid.map(str::to_owned),
        }
    }

    #[test]
    fn freezes_stale_namespaced_rows_in_display_order_with_formula_escaping() {
        let mut objects = ObjectSnapshot::default();
        let revision = objects.start_watch();
        assert!(
            objects.receive_watch(
                revision,
                ObjectWatchState {
                    objects: Some(
                        vec![
                            row("second", Some("team"), Some("uid-second")),
                            row("@first", Some("team"), Some("+uid-first")),
                        ]
                        .into()
                    ),
                    status: ObjectWatchStatus::Stale(Arc::new(ObjectWatchError::Disconnected)),
                    ..ObjectWatchState::default()
                }
            )
        );
        let mut descriptor = resource(Scope::Namespaced);
        let snapshot = Snapshot::capture(&descriptor, " =fixture", "team", &objects).unwrap();
        descriptor.api.api_version = "example.test/v3".into();
        objects.clear();
        let mut output = Vec::new();
        snapshot.write(&mut output).unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            concat!(
                "\"Context\",\"Scope\",\"Namespace\",\"API version\",\"Resource kind\",\"Resource plural\",\"Freshness\",\"Name\",\"UID\"\r\n",
                "\"' =fixture\",\"Namespace\",\"team\",\"example.test/v2\",\"Widget\",\"widgets\",\"Stale\",\"second\",\"uid-second\"\r\n",
                "\"' =fixture\",\"Namespace\",\"team\",\"example.test/v2\",\"Widget\",\"widgets\",\"Stale\",\"'@first\",\"'+uid-first\"\r\n",
            )
        );
    }

    #[test]
    fn saves_cluster_metadata_without_overwriting_and_excludes_ineligible_lists() {
        let mut objects = ObjectSnapshot::default();
        let cluster = resource(Scope::Cluster);
        assert!(Snapshot::capture(&cluster, "fixture", "team", &objects).is_none());
        objects.rows = Some(vec![row("global", None, None)].into());
        assert!(
            Snapshot::capture(&resource(Scope::Namespaced), "fixture", "team", &objects).is_none()
        );
        let mut blocked = cluster.clone();
        blocked.api.group.clear();
        blocked.api.plural = "secrets".into();
        assert!(Snapshot::capture(&blocked, "fixture", "team", &objects).is_none());
        blocked = cluster.clone();
        blocked.read_verbs = vec![verbs::GET];
        assert!(Snapshot::capture(&blocked, "fixture", "team", &objects).is_none());

        let snapshot = Snapshot::capture(&cluster, "fixture", "team", &objects).unwrap();
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("objects.csv");
        snapshot.save_new(&path).unwrap();
        let saved = fs::read_to_string(&path).unwrap();
        assert!(saved.ends_with("\"fixture\",\"Cluster\",\"\",\"example.test/v2\",\"Widget\",\"widgets\",\"Snapshot\",\"global\",\"\"\r\n"));
        assert_eq!(
            snapshot.save_new(&path).unwrap_err().kind(),
            ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), saved);
    }
}
