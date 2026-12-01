use gpui_kit::component::{alert::Alert, table::TableRow};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, Context, div, px};
pub(super) use lente_kube::secret_metadata::list_secret_metadata;
use lente_kube::secret_metadata::{SecretMetadata, SecretMetadataError};

use super::{
    Browser,
    resources::{ResourceKind, SortableColumn, cell, mono_cell, name_cell, sortable_table},
    table_sort::{TableSort, sort_secrets},
};

pub(super) enum SecretView {
    Empty,
    Denied,
    Unsupported,
    Error(SecretMetadataError),
    Rows(Vec<SecretRow>),
}

pub(super) struct SecretRow {
    name: String,
    namespace: String,
    created: String,
}

impl From<Result<Vec<SecretMetadata>, SecretMetadataError>> for SecretView {
    fn from(result: Result<Vec<SecretMetadata>, SecretMetadataError>) -> Self {
        match result {
            Ok(items) if items.is_empty() => Self::Empty,
            Ok(items) => Self::Rows(
                items
                    .into_iter()
                    .map(|item| SecretRow {
                        name: item.name,
                        namespace: item.namespace,
                        created: item
                            .creation_timestamp
                            .map_or_else(|| "—".into(), |time| time.to_string()),
                    })
                    .collect(),
            ),
            Err(SecretMetadataError::Forbidden) => Self::Denied,
            Err(SecretMetadataError::UnsupportedRepresentation) => Self::Unsupported,
            Err(error) => Self::Error(error),
        }
    }
}

impl SecretView {
    pub(super) fn render(&self, query: &str, sort: TableSort, cx: &Context<Browser>) -> AnyElement {
        match self {
            Self::Empty => {
                Alert::info("secret-empty", "No Secrets in this namespace.").into_any_element()
            }
            Self::Denied => Alert::error(
                "secret-denied",
                "The selected credentials need permission to list Secrets in this namespace.",
            )
            .title("Permission denied")
            .into_any_element(),
            Self::Unsupported => Alert::warning(
                "secret-unsupported",
                "The server did not return a metadata-only Secret list.",
            )
            .title("Secret metadata unavailable")
            .into_any_element(),
            Self::Error(error) => Alert::error("secret-list-error", error.to_string())
                .title("Could not load Secret metadata")
                .into_any_element(),
            Self::Rows(items) => {
                let namespace = px(150.);
                let created = px(210.);
                let mut visible: Vec<_> = items
                    .iter()
                    .filter(|item| item.name.contains(query))
                    .collect();
                sort_secrets(&mut visible, sort, |item| {
                    (&item.name, &item.namespace, &item.created)
                });
                sortable_table(
                    ResourceKind::Secrets,
                    sort,
                    "Secret metadata in the selected namespace",
                    "No Secrets in this namespace.",
                    false,
                    &[
                        SortableColumn::asc("Namespace", namespace),
                        SortableColumn::desc("Created (UTC)", created),
                    ],
                    visible.into_iter().map(|item| {
                        TableRow::new()
                            .child(name_cell(div().truncate().child(item.name.clone())))
                            .child(cell(namespace, item.namespace.clone()))
                            .child(mono_cell(created, item.created.clone()))
                    }),
                    cx,
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::ResourceKind;

    #[test]
    fn secret_view_distinguishes_list_states_and_keeps_only_display_columns() {
        let navigation = ResourceKind::ALL[ResourceKind::Secrets as usize];
        assert_eq!(navigation.label(), "Secrets");
        assert_eq!(navigation.loading_label(), "Loading Secret metadata…");
        assert!(matches!(
            SecretView::from(Ok(Vec::new())),
            SecretView::Empty
        ));
        assert!(matches!(
            SecretView::from(Err(SecretMetadataError::Forbidden)),
            SecretView::Denied
        ));
        assert!(matches!(
            SecretView::from(Err(SecretMetadataError::UnsupportedRepresentation)),
            SecretView::Unsupported
        ));
        assert!(matches!(
            SecretView::from(Err(SecretMetadataError::Timeout)),
            SecretView::Error(SecretMetadataError::Timeout)
        ));

        let timestamp = "2026-11-30T12:30:00Z";
        let mut metadata = SecretMetadata {
            name: "sample".into(),
            namespace: "team".into(),
            uid: "uid-fixture".into(),
            creation_timestamp: None,
        };
        let without_timestamp = metadata.clone();
        metadata.creation_timestamp = Some(timestamp.parse().unwrap());
        let SecretView::Rows(rows) = SecretView::from(Ok(vec![metadata, without_timestamp])) else {
            panic!("expected metadata rows");
        };
        assert_eq!(rows.len(), 2);
        let SecretRow {
            name,
            namespace,
            created,
        } = &rows[0];
        assert_eq!(
            (name.as_str(), namespace.as_str(), created.as_str()),
            ("sample", "team", timestamp)
        );
        assert_eq!(rows[1].created, "—");
    }
}
