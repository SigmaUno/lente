use std::{fmt, sync::Arc};

use http::header::{ACCEPT, CONTENT_TYPE};
use k8s_openapi::{ByteString, api::core::v1::ConfigMap, serde::Deserialize};
use kube::{
    Client, Config,
    api::{GetParams, Request, Resource},
};
use serde_json::{Map, Value, json};
use thiserror::Error;

use crate::resources::{
    ResourceListError, client, dns_label, manifest_yaml, request_json, request_json_with_status,
    validate_namespace,
};

const MAX_YAML_BYTES: usize = 4 * 1024 * 1024;
const EDITABLE_FIELDS: [&str; 2] = ["data", "binaryData"];

#[derive(Clone)]
pub struct ConfigMapEditor {
    client: Arc<Client>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigMapTarget {
    pub namespace: String,
    pub name: String,
    pub uid: String,
    pub resource_version: String,
}

pub struct ConfigMapRead {
    client: Arc<Client>,
    target: ConfigMapTarget,
    manifest: Value,
    yaml: String,
}

impl ConfigMapRead {
    pub fn target(&self) -> &ConfigMapTarget {
        &self.target
    }

    pub fn yaml(&self) -> &str {
        &self.yaml
    }
}

impl fmt::Debug for ConfigMapRead {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConfigMapRead")
            .field("target", &self.target)
            .finish_non_exhaustive()
    }
}

pub struct ConfigMapReview {
    client: Arc<Client>,
    target: ConfigMapTarget,
    before_yaml: String,
    after_yaml: String,
    patch: Vec<u8>,
    expected: Value,
}

impl ConfigMapReview {
    pub fn target(&self) -> &ConfigMapTarget {
        &self.target
    }

    pub fn before_yaml(&self) -> &str {
        &self.before_yaml
    }

    pub fn after_yaml(&self) -> &str {
        &self.after_yaml
    }
}

impl fmt::Debug for ConfigMapReview {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConfigMapReview")
            .field("target", &self.target)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Error)]
pub enum ConfigMapEditError {
    #[error("Select a ConfigMap with a valid name and UID.")]
    InvalidTarget,
    #[error(
        "The edit belongs to another client scope. Read the ConfigMap again in the current scope."
    )]
    ScopeMismatch,
    #[error("Enter one valid ConfigMap YAML document.")]
    InvalidYaml,
    #[error(
        "The YAML must retain the selected ConfigMap's kind, API version, name, namespace, UID, and resource version."
    )]
    InvalidIdentity,
    #[error("Only ConfigMap data and binaryData can be edited.")]
    ProtectedFields,
    #[error(
        "Use string values in data and base64 strings in binaryData. Use null to remove a key or map."
    )]
    InvalidData,
    #[error("The ConfigMap manifest or patch exceeds the editor's size limit.")]
    TooLarge,
    #[error("The edit does not change any ConfigMap data.")]
    Unchanged,
    #[error(
        "Permission denied. The selected credentials need permission to {0} ConfigMaps in this namespace."
    )]
    Forbidden(&'static str),
    #[error("The selected ConfigMap was not found. Refresh the resource list.")]
    NotFound,
    #[error("The ConfigMap changed or was replaced. Read it again and review a new edit.")]
    Conflict,
    #[error(
        "The Kubernetes API rejected the patch. The ConfigMap may have changed. Refresh it before trying again."
    )]
    Rejected,
    #[error("The Kubernetes API returned an invalid ConfigMap response.")]
    InvalidResponse,
    #[error(
        "The server preview differed from the proposed edit. Refresh the ConfigMap before trying again."
    )]
    PreviewChanged,
    #[error(
        "The reviewed ConfigMap edit could not be confirmed. Refresh it before taking further action."
    )]
    ApplyUnconfirmed,
    #[error(transparent)]
    Request(#[from] ResourceListError),
}

impl ConfigMapEditor {
    /// Create on Tokio from the current context and namespace config.
    pub fn new(config: Config) -> Result<Self, ConfigMapEditError> {
        Self::from_client(client(config)?)
    }

    pub(crate) fn from_client(client: Client) -> Result<Self, ConfigMapEditError> {
        validate_namespace(client.default_namespace())?;
        Ok(Self {
            client: Arc::new(client),
        })
    }

    pub async fn read(&self, name: &str, uid: &str) -> Result<ConfigMapRead, ConfigMapEditError> {
        if name.len() > 253 || !name.split('.').all(dns_label) || !valid_token(uid) {
            return Err(ConfigMapEditError::InvalidTarget);
        }
        let namespace = self.client.default_namespace();
        let request = Request::new(ConfigMap::url_path(&(), Some(namespace)))
            .get(name, &GetParams::default())
            .map_err(|_| ConfigMapEditError::InvalidTarget)?;
        let manifest: Value = request_json(&self.client, request, "ConfigMap edit")
            .await
            .map_err(|err| request_error(err, "get"))?;
        let target = identity(&manifest).ok_or(ConfigMapEditError::InvalidResponse)?;
        if target.namespace != namespace || target.name != name {
            return Err(ConfigMapEditError::InvalidResponse);
        }
        if target.uid != uid {
            return Err(ConfigMapEditError::Conflict);
        }
        if EDITABLE_FIELDS.into_iter().any(|field| {
            manifest.get(field).is_some_and(|value| {
                !value.is_null()
                    && !value
                        .as_object()
                        .is_some_and(|values| values.values().all(Value::is_string))
            })
        }) {
            return Err(ConfigMapEditError::InvalidResponse);
        }
        let yaml = manifest_yaml(&manifest).ok_or(ConfigMapEditError::TooLarge)?;
        Ok(ConfigMapRead {
            client: self.client.clone(),
            target,
            manifest,
            yaml,
        })
    }

    pub async fn preview(
        &self,
        read: &ConfigMapRead,
        yaml: &str,
    ) -> Result<ConfigMapReview, ConfigMapEditError> {
        self.check_scope(&read.client)?;
        let edited = parse_yaml(yaml)?;
        let edited_target = identity(&edited).ok_or(ConfigMapEditError::InvalidIdentity)?;
        if !same_object(&edited_target, &read.target) {
            return Err(ConfigMapEditError::InvalidIdentity);
        }
        if edited_target.resource_version != read.target.resource_version {
            return Err(ConfigMapEditError::Conflict);
        }
        let mut expected = read.manifest.clone();
        let patch = prepare_patch(&edited, &mut expected, &read.target)?;
        let after_yaml = manifest_yaml(&expected).ok_or(ConfigMapEditError::TooLarge)?;
        normalize_response(&mut expected);
        let mut preview = self.patch(&read.target, patch.clone(), true).await?;
        if !identity(&preview).is_some_and(|target| same_object(&target, &read.target)) {
            return Err(ConfigMapEditError::InvalidResponse);
        }
        normalize_response(&mut preview);
        if preview != expected {
            return Err(ConfigMapEditError::PreviewChanged);
        }
        Ok(ConfigMapReview {
            client: self.client.clone(),
            target: read.target.clone(),
            before_yaml: read.yaml.clone(),
            after_yaml,
            patch,
            expected,
        })
    }

    pub async fn apply(
        &self,
        review: ConfigMapReview,
    ) -> Result<ConfigMapTarget, ConfigMapEditError> {
        self.check_scope(&review.client)?;
        let mut applied = self
            .patch(&review.target, review.patch, false)
            .await
            .map_err(|err| match err {
                ConfigMapEditError::InvalidResponse
                | ConfigMapEditError::Request(
                    ResourceListError::Connection
                    | ResourceListError::Timeout(_)
                    | ResourceListError::SnapshotTooLarge(_)
                    | ResourceListError::Api {
                        status: 408 | 500..=599,
                        ..
                    },
                ) => ConfigMapEditError::ApplyUnconfirmed,
                err => err,
            })?;
        let target = identity(&applied)
            .filter(|target| same_object(target, &review.target))
            .ok_or(ConfigMapEditError::ApplyUnconfirmed)?;
        normalize_response(&mut applied);
        if applied != review.expected {
            return Err(ConfigMapEditError::ApplyUnconfirmed);
        }
        Ok(target)
    }

    fn check_scope(&self, client: &Arc<Client>) -> Result<(), ConfigMapEditError> {
        if !Arc::ptr_eq(&self.client, client) {
            return Err(ConfigMapEditError::ScopeMismatch);
        }
        Ok(())
    }

    async fn patch(
        &self,
        target: &ConfigMapTarget,
        body: Vec<u8>,
        dry_run: bool,
    ) -> Result<Value, ConfigMapEditError> {
        let collection = ConfigMap::url_path(&(), Some(&target.namespace));
        let suffix = if dry_run { "?dryRun=All" } else { "" };
        let request = http::Request::patch(format!("{collection}/{}{suffix}", target.name))
            .header(ACCEPT, "application/json")
            .header(CONTENT_TYPE, "application/json-patch+json")
            .body(body)
            .map_err(|_| ResourceListError::ClientSetup)?;
        let (status, manifest) = request_json_with_status(&self.client, request, "ConfigMap edit")
            .await
            .map_err(|err| request_error(err, "patch"))?;
        if status != http::StatusCode::OK {
            return Err(ConfigMapEditError::InvalidResponse);
        }
        Ok(manifest)
    }
}

fn parse_yaml(yaml: &str) -> Result<Value, ConfigMapEditError> {
    if yaml.len() > MAX_YAML_BYTES {
        return Err(ConfigMapEditError::TooLarge);
    }
    let mut budget = serde_saphyr::budget::Budget::default();
    budget.max_documents = 1;
    budget.max_aliases = 0;
    budget.max_anchors = 0;
    let mut options = serde_saphyr::Options::default();
    options.budget = Some(budget);
    options.merge_keys = serde_saphyr::options::MergeKeyPolicy::Error;
    options.reject_unsupported_tags = true;
    options.reject_tagged_field_names = true;
    options.with_snippet = false;
    serde_saphyr::from_str_with_options(yaml, options).map_err(|_| ConfigMapEditError::InvalidYaml)
}

fn identity(manifest: &Value) -> Option<ConfigMapTarget> {
    if manifest["apiVersion"] != "v1" || manifest["kind"] != "ConfigMap" {
        return None;
    }
    let metadata = &manifest["metadata"];
    let uid = metadata["uid"].as_str().filter(|uid| valid_token(uid))?;
    let resource_version = metadata["resourceVersion"]
        .as_str()
        .filter(|rv| valid_token(rv) && rv.parse::<u64>().ok() != Some(0))?;
    Some(ConfigMapTarget {
        namespace: metadata["namespace"].as_str()?.into(),
        name: metadata["name"].as_str()?.into(),
        uid: uid.into(),
        resource_version: resource_version.into(),
    })
}

fn same_object(left: &ConfigMapTarget, right: &ConfigMapTarget) -> bool {
    left.namespace == right.namespace && left.name == right.name && left.uid == right.uid
}

fn prepare_patch(
    edited: &Value,
    expected: &mut Value,
    target: &ConfigMapTarget,
) -> Result<Vec<u8>, ConfigMapEditError> {
    let edited = edited
        .as_object()
        .ok_or(ConfigMapEditError::InvalidIdentity)?;
    let expected = expected
        .as_object_mut()
        .ok_or(ConfigMapEditError::InvalidResponse)?;
    if edited.iter().any(|(field, value)| {
        !EDITABLE_FIELDS.contains(&field.as_str())
            && !expected
                .get(field)
                .is_some_and(|original| unchanged_subset(value, original))
    }) {
        return Err(ConfigMapEditError::ProtectedFields);
    }
    let mut operations = vec![
        json!({"op":"test", "path":"/metadata/uid", "value":target.uid}),
        json!({"op":"test", "path":"/metadata/resourceVersion", "value":target.resource_version}),
    ];
    for field in EDITABLE_FIELDS {
        let Some(edit) = edited.get(field) else {
            continue;
        };
        let existing = expected.get(field).and_then(Value::as_object);
        let mut values = existing.cloned().unwrap_or_default();
        edit_values(&mut values, edit, field == "binaryData")?;
        if existing.map_or(values.is_empty(), |existing| *existing == values) {
            continue;
        }
        let path = format!("/{field}");
        if values.is_empty() {
            expected.remove(field);
            operations.push(json!({"op":"remove", "path":path}));
        } else {
            let value = Value::Object(values);
            operations.push(json!({"op":"add", "path":path, "value":value}));
            expected.insert(field.into(), value);
        }
    }
    if operations.len() == 2 {
        return Err(ConfigMapEditError::Unchanged);
    }
    let patch = serde_json::to_vec(&operations).map_err(|_| ResourceListError::ClientSetup)?;
    if patch.len() > MAX_YAML_BYTES {
        return Err(ConfigMapEditError::TooLarge);
    }
    Ok(patch)
}

fn unchanged_subset(edited: &Value, original: &Value) -> bool {
    match (edited, original) {
        (Value::Object(edited), Value::Object(original)) => edited.iter().all(|(key, value)| {
            original
                .get(key)
                .is_some_and(|original| unchanged_subset(value, original))
        }),
        _ => edited == original,
    }
}

fn edit_values(
    values: &mut Map<String, Value>,
    edited: &Value,
    binary: bool,
) -> Result<(), ConfigMapEditError> {
    match edited {
        Value::Null => values.clear(),
        Value::Object(edits) => {
            for (key, value) in edits {
                match value {
                    Value::Null => {
                        values.remove(key);
                    }
                    Value::String(_) if !binary || ByteString::deserialize(value).is_ok() => {
                        values.insert(key.clone(), value.clone());
                    }
                    _ => return Err(ConfigMapEditError::InvalidData),
                }
            }
        }
        _ => return Err(ConfigMapEditError::InvalidData),
    }
    Ok(())
}

fn normalize_response(manifest: &mut Value) {
    let Some(document) = manifest.as_object_mut() else {
        return;
    };
    if let Some(metadata) = document.get_mut("metadata").and_then(Value::as_object_mut) {
        metadata.remove("resourceVersion");
        metadata.remove("managedFields");
    }
    for field in EDITABLE_FIELDS {
        if document
            .get(field)
            .is_some_and(|value| value.is_null() || value.as_object().is_some_and(Map::is_empty))
        {
            document.remove(field);
        }
    }
}

fn request_error(err: ResourceListError, verb: &'static str) -> ConfigMapEditError {
    match err {
        ResourceListError::Api { status: 403, .. } => ConfigMapEditError::Forbidden(verb),
        ResourceListError::Api { status: 404, .. } => ConfigMapEditError::NotFound,
        ResourceListError::Api { status: 409, .. } => ConfigMapEditError::Conflict,
        ResourceListError::Api {
            status: 400 | 422, ..
        } => ConfigMapEditError::Rejected,
        ResourceListError::InvalidResponse(_) => ConfigMapEditError::InvalidResponse,
        err => err.into(),
    }
}

fn valid_token(token: &str) -> bool {
    !token.is_empty() && !token.chars().any(|c| c.is_whitespace() || c.is_control())
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, convert::Infallible};

    use http::{Method, Response, StatusCode};
    use http_body_util::BodyExt;
    use kube::client::Body;
    use tower::service_fn;

    use super::*;

    const PATH: &str = "/api/v1/namespaces/team/configmaps/settings";
    const EDIT: &str = r#"
apiVersion: v1
kind: ConfigMap
metadata:
  name: settings
  namespace: team
  uid: uid-config
  resourceVersion: "10"
data:
  update: new
  remove: null
binaryData:
  new.bin: Yg==
"#;

    enum Operation {
        Get,
        Preview,
        Apply,
    }

    fn fixture(steps: impl IntoIterator<Item = (Operation, StatusCode, Value)>) -> ConfigMapEditor {
        let mut steps = VecDeque::from_iter(steps);
        let client = Client::new(
            service_fn(move |request: http::Request<Body>| {
                let (op, status, response) =
                    steps.pop_front().expect("unexpected ConfigMap request");
                async move {
                    assert_eq!(request.uri().path(), PATH);
                    match op {
                        Operation::Get => {
                            assert_eq!(request.method(), Method::GET);
                            assert_eq!(request.uri().query(), None);
                        }
                        Operation::Preview | Operation::Apply => {
                            assert_eq!(request.method(), Method::PATCH);
                            assert_eq!(
                                request.uri().query(),
                                matches!(op, Operation::Preview).then_some("dryRun=All")
                            );
                            assert_eq!(
                                request.headers()[CONTENT_TYPE],
                                "application/json-patch+json"
                            );
                            let body = request.into_body().collect().await.unwrap().to_bytes();
                            assert_eq!(
                                serde_json::from_slice::<Value>(&body).unwrap(),
                                json!([
                                    {"op":"test", "path":"/metadata/uid", "value":"uid-config"},
                                    {"op":"test", "path":"/metadata/resourceVersion", "value":"10"},
                                    {"op":"add", "path":"/data", "value":{"update":"new","keep":"existing"}},
                                    {"op":"add", "path":"/binaryData", "value":{"new.bin":"Yg==","keep.bin":"YQ=="}}
                                ])
                            );
                        }
                    }
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(status)
                            .body(Body::from(response.to_string().into_bytes()))
                            .unwrap(),
                    )
                }
            }),
            "team",
        );
        ConfigMapEditor::from_client(client).unwrap()
    }

    fn original() -> Value {
        json!({"apiVersion":"v1","kind":"ConfigMap",
            "metadata":{"name":"settings","namespace":"team","uid":"uid-config","resourceVersion":"10",
                "labels":{"app":"web"}},
            "immutable":false,"data":{"update":"old","keep":"existing","remove":"remove me"},
            "binaryData":{"keep.bin":"YQ=="}})
    }

    fn proposed() -> Value {
        let mut manifest = original();
        manifest["data"] = json!({"update":"new","keep":"existing"});
        manifest["binaryData"]["new.bin"] = json!("Yg==");
        manifest
    }

    #[tokio::test]
    async fn preserves_omitted_values_and_applies_the_reviewed_patch_once() {
        let mut previewed = proposed();
        previewed["metadata"]["managedFields"] = json!([{"manager":"api"}]);
        let mut applied = proposed();
        applied["metadata"]["resourceVersion"] = json!("11");
        let editor = fixture([
            (Operation::Get, StatusCode::OK, original()),
            (Operation::Preview, StatusCode::OK, previewed),
            (Operation::Apply, StatusCode::OK, applied),
        ]);
        let read = editor.read("settings", "uid-config").await.unwrap();
        assert_eq!(parse_yaml(read.yaml()).unwrap(), original());
        let other = fixture([]);
        assert!(matches!(
            other.preview(&read, EDIT).await,
            Err(ConfigMapEditError::ScopeMismatch)
        ));
        let review = editor.clone().preview(&read, EDIT).await.unwrap();
        assert_eq!(review.target().resource_version, "10");
        assert_eq!(parse_yaml(review.before_yaml()).unwrap(), original());
        assert_eq!(parse_yaml(review.after_yaml()).unwrap(), proposed());
        assert_eq!(editor.apply(review).await.unwrap().resource_version, "11");
    }

    #[tokio::test]
    async fn rejects_stale_identity_invalid_yaml_and_protected_edits_before_patching() {
        let mut replaced = original();
        replaced["metadata"]["uid"] = json!("new-uid");
        let editor = fixture([
            (Operation::Get, StatusCode::OK, replaced),
            (Operation::Get, StatusCode::OK, original()),
        ]);
        assert!(matches!(
            editor.read("settings", "uid-config").await,
            Err(ConfigMapEditError::Conflict)
        ));
        let read = editor.read("settings", "uid-config").await.unwrap();
        for (old, new) in [
            ("v1", "v2"),
            ("ConfigMap", "Secret"),
            ("settings", "other"),
            ("team", "other"),
            ("uid-config", "other"),
        ] {
            assert!(matches!(
                editor.preview(&read, &EDIT.replace(old, new)).await,
                Err(ConfigMapEditError::InvalidIdentity)
            ));
        }
        assert!(matches!(
            editor
                .preview(&read, &EDIT.replace("\"10\"", "\"9\""))
                .await,
            Err(ConfigMapEditError::Conflict)
        ));
        assert!(matches!(
            editor
                .preview(&read, &EDIT.replace("  resourceVersion: \"10\"\n", ""))
                .await,
            Err(ConfigMapEditError::InvalidIdentity)
        ));
        for yaml in [
            format!("{EDIT}\n---\n{EDIT}"),
            format!("{EDIT}\nkind: ConfigMap"),
            format!("{EDIT}\nprivate: [synthetic-secret"),
        ] {
            let error = editor.preview(&read, &yaml).await.unwrap_err();
            assert!(matches!(error, ConfigMapEditError::InvalidYaml));
            assert!(!format!("{error:?} {error}").contains("synthetic-secret"));
        }
        assert!(matches!(
            editor
                .preview(&read, &format!("{EDIT}\nimmutable: true"))
                .await,
            Err(ConfigMapEditError::ProtectedFields)
        ));
        assert!(matches!(
            editor
                .preview(&read, &EDIT.replace("Yg==", "not-base64"))
                .await,
            Err(ConfigMapEditError::InvalidData)
        ));
        assert!(matches!(
            editor.preview(&read, read.yaml()).await,
            Err(ConfigMapEditError::Unchanged)
        ));
    }

    #[tokio::test]
    async fn rejects_admission_changes_and_reports_uncertain_apply_without_retry() {
        let mut changed = proposed();
        changed["metadata"]["labels"]["unreviewed"] = json!("changed");
        let editor = fixture([
            (Operation::Get, StatusCode::OK, original()),
            (Operation::Preview, StatusCode::OK, changed.clone()),
            (Operation::Preview, StatusCode::OK, proposed()),
            (
                Operation::Apply,
                StatusCode::CONFLICT,
                json!({"message":"synthetic-secret"}),
            ),
            (Operation::Preview, StatusCode::OK, proposed()),
            (Operation::Apply, StatusCode::OK, changed),
            (Operation::Preview, StatusCode::OK, proposed()),
            (Operation::Apply, StatusCode::SERVICE_UNAVAILABLE, json!({})),
            (Operation::Preview, StatusCode::OK, proposed()),
            (Operation::Apply, StatusCode::PARTIAL_CONTENT, proposed()),
        ]);
        let read = editor.read("settings", "uid-config").await.unwrap();
        assert!(matches!(
            editor.preview(&read, EDIT).await,
            Err(ConfigMapEditError::PreviewChanged)
        ));
        let stale = editor.preview(&read, EDIT).await.unwrap();
        assert!(matches!(
            editor.apply(stale).await,
            Err(ConfigMapEditError::Conflict)
        ));
        for _ in 0..3 {
            let review = editor.preview(&read, EDIT).await.unwrap();
            assert!(matches!(
                editor.apply(review).await,
                Err(ConfigMapEditError::ApplyUnconfirmed)
            ));
        }
    }

    #[test]
    fn clears_only_the_explicit_map() {
        let mut current = original();
        let target = identity(&current).unwrap();
        let patch = prepare_patch(&json!({"data":null}), &mut current, &target).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&patch).unwrap()[2],
            json!({"op":"remove","path":"/data"})
        );
        assert_eq!(current["binaryData"], original()["binaryData"]);
        assert_eq!(current["metadata"], original()["metadata"]);
    }
}
