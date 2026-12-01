use std::{cmp::Reverse, collections::BTreeMap};

use gpui_kit::component::{
    ActiveTheme, Selectable, StyledExt,
    alert::Alert,
    button::Button,
    table::{TableCell, TableRow},
};
use gpui_kit::prelude::*;
use gpui_kit::*;
pub(super) use lente_kube::helm_inventory::list_helm_revisions;
use lente_kube::{helm_inventory::HelmReleaseRevision, secret_metadata::SecretMetadataError};

use super::{
    Browser, BrowserView,
    resources::{
        ResourceKind, SortableColumn, mono_cell, name_cell, row_button, sortable_table, status_pill,
    },
    table_sort::{TableSort, sort_helm},
};

pub(super) enum HelmView {
    Empty,
    Denied,
    Unsupported,
    Incomplete,
    Error(SecretMetadataError),
    Rows(HelmRows),
}

pub(super) struct HelmRows {
    releases: BTreeMap<String, Vec<HelmReleaseRevision>>,
    selected: Option<(String, u64)>,
}

impl From<Result<Vec<HelmReleaseRevision>, SecretMetadataError>> for HelmView {
    fn from(result: Result<Vec<HelmReleaseRevision>, SecretMetadataError>) -> Self {
        match result {
            Ok(revisions) if revisions.is_empty() => Self::Empty,
            Ok(revisions) => {
                let mut releases = BTreeMap::<String, Vec<HelmReleaseRevision>>::new();
                for revision in revisions {
                    releases
                        .entry(revision.name.clone())
                        .or_default()
                        .push(revision);
                }
                for revisions in releases.values_mut() {
                    revisions.sort_unstable_by_key(|revision| Reverse(revision.revision));
                }
                Self::Rows(HelmRows {
                    releases,
                    selected: None,
                })
            }
            Err(SecretMetadataError::Forbidden) => Self::Denied,
            Err(SecretMetadataError::UnsupportedRepresentation) => Self::Unsupported,
            Err(SecretMetadataError::IncompleteSnapshot | SecretMetadataError::TooLarge) => {
                Self::Incomplete
            }
            Err(error) => Self::Error(error),
        }
    }
}

impl HelmView {
    pub(super) fn render(
        &self,
        query: &str,
        sort: TableSort,
        snapshot: u64,
        cx: &Context<Browser>,
    ) -> AnyElement {
        match self {
            Self::Empty => Alert::info("helm-empty", "No Helm releases found in this namespace.")
                .into_any_element(),
            Self::Denied => Alert::error(
                "helm-denied",
                "The selected credentials need permission to list Secret metadata in this namespace.",
            )
            .title("Permission denied")
            .into_any_element(),
            Self::Unsupported => Alert::warning(
                "helm-unsupported",
                "The server did not return a metadata-only Secret list.",
            )
            .title("Helm inventory unsupported")
            .into_any_element(),
            Self::Incomplete => Alert::warning(
                "helm-incomplete",
                "The server did not return a complete inventory within the metadata limits.",
            )
            .title("Helm inventory incomplete")
            .into_any_element(),
            Self::Error(error) => Alert::error("helm-error", error.to_string())
                .title("Could not load Helm releases")
                .into_any_element(),
            Self::Rows(rows) => rows.render(query, sort, snapshot, cx),
        }
    }
}

impl HelmRows {
    pub(super) fn select(&mut self, selection: Option<(&str, u64)>) {
        self.selected =
            match selection {
                None => None,
                Some((name, revision)) => {
                    if !self.releases.get(name).is_some_and(|history| {
                        history.iter().any(|entry| entry.revision == revision)
                    }) {
                        return;
                    }
                    Some((name.into(), revision))
                }
            };
    }

    fn render(
        &self,
        query: &str,
        sort: TableSort,
        snapshot: u64,
        cx: &Context<Browser>,
    ) -> AnyElement {
        if let Some((name, revision)) = &self.selected {
            return self.history(name, *revision, snapshot, cx);
        }
        let theme = cx.theme();
        let version_width = px(180.);
        let status_width = px(160.);
        let mut visible: Vec<_> = self
            .releases
            .iter()
            .filter(|(name, _)| name.contains(query))
            .map(|(name, history)| (name, &history[0]))
            .collect();
        sort_helm(&mut visible, sort);
        sortable_table(
            ResourceKind::Helm,
            sort,
            "Helm releases in the selected namespace",
            "No Helm releases found in this namespace.",
            self.releases.is_empty(),
            &[
                SortableColumn::desc("Latest observed revision", version_width),
                SortableColumn::asc("Status", status_width),
            ],
            visible.into_iter().map(|(name, latest)| {
                let status_color = match latest.status {
                    "deployed" => theme.success,
                    "failed" => theme.danger,
                    "superseded" | "uninstalled" => theme.muted_foreground,
                    _ => theme.warning,
                };
                TableRow::new()
                    .child(name_cell(
                        row_button(
                            SharedString::from(format!("helm-release-{name}")),
                            name.clone(),
                            format!(
                                "View {name} history, latest observed revision {}, {}",
                                latest.revision, latest.status,
                            ),
                            false,
                            false,
                        )
                        .on_click(cx.listener({
                            let name = name.clone();
                            let revision = latest.revision;
                            move |this, _, window, cx| {
                                this.select_helm(snapshot, Some((&name, revision)), window, cx);
                            }
                        })),
                    ))
                    .child(mono_cell(version_width, latest.revision.to_string()))
                    .child(
                        TableCell::new()
                            .w(status_width)
                            .flex_shrink_0()
                            .child(status_pill(latest.status, status_color)),
                    )
            }),
            cx,
        )
    }

    fn history(
        &self,
        name: &str,
        selected: u64,
        snapshot: u64,
        cx: &Context<Browser>,
    ) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("helm-back-to-releases")
                            .label("Back to Helm releases")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.select_helm(snapshot, None, window, cx);
                            })),
                    )
                    .child(
                        div()
                            .font_semibold()
                            .child(format!("{name} · Revision history")),
                    ),
            )
            .children(self.releases[name].iter().map(|entry| {
                let revision = entry.revision;
                let created = entry.creation_timestamp.map_or_else(
                    || "Creation time unreported".into(),
                    |time| format!("Created · {time}"),
                );
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new(("helm-revision", revision))
                            .label(format!("Revision {revision} · {}", entry.status))
                            .accessibility_label(format!(
                                "Select revision {revision}, {}",
                                entry.status
                            ))
                            .selected(revision == selected)
                            .on_click(cx.listener({
                                let name = name.to_owned();
                                move |this, _, window, cx| {
                                    this.select_helm(snapshot, Some((&name, revision)), window, cx);
                                }
                            })),
                    )
                    .child(created)
            }))
            .into_any_element()
    }
}

impl Browser {
    fn select_helm(
        &mut self,
        snapshot: u64,
        selection: Option<(&str, u64)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.resource_revision != snapshot {
            return;
        }
        let BrowserView::Helm(HelmView::Rows(rows)) = &mut self.view else {
            return;
        };
        let was_history = rows.selected.is_some();
        rows.select(selection);
        if was_history != rows.selected.is_some() {
            self.list_scroll.set_offset(point(px(0.), px(0.)));
            self.list_focus.focus(window, cx);
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::{HelmReleaseRevision, HelmView, SecretMetadataError};
    use crate::browser::ResourceKind;

    #[test]
    fn groups_latest_revisions_and_only_selects_entries_from_the_snapshot() {
        let record = |name: &str, revision, status| HelmReleaseRevision {
            name: name.into(),
            revision,
            status,
            creation_timestamp: None,
        };
        let HelmView::Rows(mut rows) = HelmView::from(Ok(vec![
            record("web", 2, "deployed"),
            record("cron", 4, "failed"),
            record("web", 10, "pending-upgrade"),
        ])) else {
            panic!("expected release history");
        };
        let latest = rows
            .releases
            .values()
            .map(|history| {
                let first = &history[0];
                (first.name.as_str(), first.revision, first.status)
            })
            .collect::<Vec<_>>();
        assert_eq!(
            latest,
            [("cron", 4, "failed"), ("web", 10, "pending-upgrade")]
        );
        rows.select(Some(("web", 10)));
        rows.select(Some(("web", 2)));
        rows.select(Some(("other", 2)));
        rows.select(Some(("web", 4)));
        assert_eq!(rows.selected, Some(("web".into(), 2)));
        rows.select(None);
        assert!(rows.selected.is_none());
    }

    #[test]
    fn distinguishes_empty_denied_unsupported_and_incomplete_lists() {
        assert_eq!(
            ResourceKind::ALL[ResourceKind::Helm as usize].label(),
            "Helm releases"
        );
        assert!(matches!(HelmView::from(Ok(Vec::new())), HelmView::Empty));
        assert!(matches!(
            HelmView::from(Err(SecretMetadataError::Forbidden)),
            HelmView::Denied
        ));
        assert!(matches!(
            HelmView::from(Err(SecretMetadataError::UnsupportedRepresentation)),
            HelmView::Unsupported
        ));
        for error in [
            SecretMetadataError::IncompleteSnapshot,
            SecretMetadataError::TooLarge,
        ] {
            assert!(matches!(HelmView::from(Err(error)), HelmView::Incomplete));
        }
        assert!(matches!(
            HelmView::from(Err(SecretMetadataError::InvalidMetadata)),
            HelmView::Error(SecretMetadataError::InvalidMetadata)
        ));
    }
}
