use k8s_openapi::jiff::Timestamp;
use kube::{Client, Config};
use serde_json::Value;

use crate::{
    discovery::{DiscoveredResource, Scope},
    generic_resources::{GenericObjectSummary, GenericResourceError, get_manifest},
    resources::{client, valid_resource_uid},
};

const CONDITION_LIMIT: usize = 32;
const SYNC_CODES: &[&str] = &["Synced", "OutOfSync"];
const HEALTH_CODES: &[&str] = &["Healthy", "Progressing", "Degraded", "Suspended", "Missing"];
const CONDITION_TYPES: &[&str] = &[
    "ComparisonError",
    "DeletionError",
    "ExcludedResourceWarning",
    "InvalidSpecError",
    "OrphanedResourceWarning",
    "RepeatedResourceWarning",
    "SharedResourceWarning",
    "SyncError",
    "UnknownError",
];

const APPLICATION_SET_CONDITION_TYPES: &[&str] = &[
    "ErrorOccurred",
    "ParametersGenerated",
    "ResourcesUpToDate",
    "RolloutProgressing",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArgoKind {
    Application,
    ApplicationSet,
    AppProject,
}

impl ArgoKind {
    pub fn from_resource(resource: &DiscoveredResource) -> Option<Self> {
        let api = &resource.api;
        if api.group != "argoproj.io" || resource.scope != Scope::Namespaced {
            return None;
        }
        match (api.kind.as_str(), api.plural.as_str()) {
            ("Application", "applications") => Some(Self::Application),
            ("ApplicationSet", "applicationsets") => Some(Self::ApplicationSet),
            ("AppProject", "appprojects") => Some(Self::AppProject),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArgoSummary {
    Application(ArgoApplicationDetails),
    ApplicationSet(ArgoApplicationSetSummary),
    AppProject(ArgoAppProjectSummary),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgoApplicationSetSummary {
    pub generator_count: Option<usize>,
    pub conditions: Option<ArgoConditions>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgoAppProjectSummary {
    pub source_count: Option<usize>,
    pub destination_count: Option<usize>,
    pub role_count: Option<usize>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ArgoConditions {
    pub items: Vec<ArgoApplicationCondition>,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgoApplicationDetails {
    pub name: String,
    pub namespace: String,
    pub uid: String,
    pub api_version: String,
    pub sync: &'static str,
    pub health: &'static str,
    pub sync_reported: bool,
    pub health_reported: bool,
    pub conditions: Vec<ArgoApplicationCondition>,
    pub conditions_truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgoApplicationCondition {
    pub kind: &'static str,
    pub last_transition_time: Option<Timestamp>,
}

pub async fn describe_argo_application(
    config: Config,
    resource: &DiscoveredResource,
    selected: &GenericObjectSummary,
) -> Result<ArgoApplicationDetails, GenericResourceError> {
    describe(&client(config)?, resource, selected).await
}

pub async fn describe_argo_summary(
    config: Config,
    resource: &DiscoveredResource,
    selected: &GenericObjectSummary,
) -> Result<ArgoSummary, GenericResourceError> {
    describe_summary(&client(config)?, resource, selected).await
}

pub(crate) async fn describe_summary(
    client: &Client,
    resource: &DiscoveredResource,
    selected: &GenericObjectSummary,
) -> Result<ArgoSummary, GenericResourceError> {
    let kind = ArgoKind::from_resource(resource).ok_or(GenericResourceError::InvalidDescriptor)?;
    let (manifest, uid) = read_argo_manifest(client, resource, selected).await?;
    let spec = &manifest["spec"];
    let count = |field: &str| spec[field].as_array().map(Vec::len);
    Ok(match kind {
        ArgoKind::Application => ArgoSummary::Application(application_details(
            &manifest,
            &resource.api.api_version,
            &selected.name,
            client.default_namespace(),
            uid,
        )),
        ArgoKind::ApplicationSet => ArgoSummary::ApplicationSet(ArgoApplicationSetSummary {
            generator_count: count("generators"),
            conditions: summarize_conditions(
                &manifest["status"]["conditions"],
                APPLICATION_SET_CONDITION_TYPES,
            ),
        }),
        ArgoKind::AppProject => ArgoSummary::AppProject(ArgoAppProjectSummary {
            source_count: count("sourceRepos"),
            destination_count: count("destinations"),
            role_count: count("roles"),
        }),
    })
}

pub(crate) async fn describe(
    client: &Client,
    resource: &DiscoveredResource,
    selected: &GenericObjectSummary,
) -> Result<ArgoApplicationDetails, GenericResourceError> {
    if ArgoKind::from_resource(resource) != Some(ArgoKind::Application) {
        return Err(GenericResourceError::InvalidDescriptor);
    }
    let (application, uid) = read_argo_manifest(client, resource, selected).await?;
    Ok(application_details(
        &application,
        &resource.api.api_version,
        &selected.name,
        client.default_namespace(),
        uid,
    ))
}

fn application_details(
    application: &Value,
    api_version: &str,
    name: &str,
    namespace: &str,
    uid: &str,
) -> ArgoApplicationDetails {
    let status = &application["status"];
    let sync = &status["sync"]["status"];
    let health = &status["health"]["status"];
    let conditions =
        summarize_conditions(&status["conditions"], CONDITION_TYPES).unwrap_or_default();

    ArgoApplicationDetails {
        name: name.into(),
        namespace: namespace.into(),
        uid: uid.into(),
        api_version: api_version.into(),
        sync: public_code(sync, SYNC_CODES),
        health: public_code(health, HEALTH_CODES),
        sync_reported: sync.as_str().is_some_and(|code| !code.trim().is_empty()),
        health_reported: health.as_str().is_some_and(|code| !code.trim().is_empty()),
        conditions: conditions.items,
        conditions_truncated: conditions.truncated,
    }
}

async fn read_argo_manifest<'a>(
    client: &Client,
    resource: &DiscoveredResource,
    selected: &'a GenericObjectSummary,
) -> Result<(Value, &'a str), GenericResourceError> {
    let uid = selected
        .uid
        .as_deref()
        .filter(|uid| valid_resource_uid(uid))
        .ok_or(GenericResourceError::InvalidSelection)?;
    Ok((get_manifest(client, resource, selected).await?, uid))
}

fn summarize_conditions(value: &Value, kinds: &[&'static str]) -> Option<ArgoConditions> {
    let conditions = value.as_array()?;
    Some(ArgoConditions {
        items: conditions
            .iter()
            .take(CONDITION_LIMIT)
            .map(|condition| ArgoApplicationCondition {
                kind: public_code(&condition["type"], kinds),
                last_transition_time: condition["lastTransitionTime"]
                    .as_str()
                    .and_then(|time| time.parse().ok()),
            })
            .collect(),
        truncated: conditions.len() > CONDITION_LIMIT,
    })
}

fn public_code(value: &Value, allowed: &[&'static str]) -> &'static str {
    allowed
        .iter()
        .copied()
        .find(|code| value.as_str() == Some(*code))
        .unwrap_or("Unknown")
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, convert::Infallible, future};

    use http::{Method, Request, Response, StatusCode};
    use kube::client::Body;
    use serde_json::json;
    use tower::service_fn;

    use super::*;
    use crate::discovery::{self, ApiResource, verbs};

    const VERSION: &str = "argoproj.io/v1beta2";
    const PATH: &str = "/apis/argoproj.io/v1beta2/namespaces/team/applications/web";

    fn fixture(entries: impl IntoIterator<Item = (&'static str, StatusCode, Value)>) -> Client {
        let mut entries: HashMap<_, _> = entries
            .into_iter()
            .map(|(path, status, value)| (path, (status, value)))
            .collect();
        Client::new(
            service_fn(move |request: Request<Body>| {
                assert_eq!(request.method(), Method::GET);
                assert!(request.uri().query().is_none());
                let (status, value) = entries
                    .remove(request.uri().path())
                    .expect("unexpected request");
                future::ready(Ok::<_, Infallible>(
                    Response::builder()
                        .status(status)
                        .body(Body::from(value.to_string().into_bytes()))
                        .unwrap(),
                ))
            }),
            "team",
        )
    }

    fn descriptor() -> DiscoveredResource {
        DiscoveredResource {
            api: ApiResource {
                group: "argoproj.io".into(),
                version: "v1beta2".into(),
                api_version: VERSION.into(),
                plural: "applications".into(),
                kind: "Application".into(),
            },
            scope: Scope::Namespaced,
            read_verbs: vec![verbs::GET],
        }
    }

    fn selection() -> GenericObjectSummary {
        GenericObjectSummary {
            name: "web".into(),
            namespace: Some("team".into()),
            uid: Some("uid-web".into()),
        }
    }

    fn application() -> Value {
        json!({"apiVersion": VERSION, "kind": "Application",
               "metadata": {"name":"web", "namespace":"team", "uid":"uid-web"}})
    }

    #[tokio::test]
    async fn uses_the_discovered_version_and_only_returns_safe_bounded_status() {
        let groups = json!({
            "apiVersion": "apidiscovery.k8s.io/v2", "kind": "APIGroupDiscoveryList",
            "items": [{"metadata": {"name": "argoproj.io"}, "versions": [
                {"version": "v1alpha1", "freshness": "Stale"},
                {"version": "v1beta2", "freshness": "Current", "resources": [{
                    "resource": "applications", "responseKind": {"kind":"Application"},
                    "scope": "Namespaced", "verbs": ["get", "list", "patch"]
                }]}
            ]}]
        });
        let mut app = application();
        app["spec"] = json!({"source": {"repoURL": "fixture-private-repo", "helm": {"values": "fixture-secret"}}});
        app["metadata"]["annotations"] = json!({"credentials":"fixture-secret"});
        let mut conditions = vec![json!({"type":"fixture-secret"}); CONDITION_LIMIT];
        conditions.insert(
            0,
            json!({
                "type": "ComparisonError", "message": "fixture-private-repo and fixture-secret",
                "lastTransitionTime": "2026-11-30T10:00:00Z"
            }),
        );
        app["status"] = json!({
            "sync": {"status":"OutOfSync", "comparedTo": {"source": {"repoURL":"fixture-private-repo"}}},
            "health": {"status":"Degraded", "message":"fixture-secret"},
            "conditions": conditions,
        });
        let client = fixture([
            (
                "/api",
                StatusCode::OK,
                json!({"kind":"APIVersions","versions":[]}),
            ),
            ("/apis", StatusCode::OK, groups),
            (PATH, StatusCode::OK, app),
        ]);
        let catalog = discovery::discover_with_client(&client).await.unwrap();
        let [resource] = catalog.resources.as_slice() else {
            panic!("expected one current resource");
        };
        let details = describe(&client, resource, &selection()).await.unwrap();
        assert_eq!(details.api_version, VERSION);
        assert_eq!((details.sync, details.health), ("OutOfSync", "Degraded"));
        assert!(details.sync_reported && details.health_reported);
        assert_eq!(details.conditions.len(), CONDITION_LIMIT);
        assert!(details.conditions_truncated);
        assert_eq!(
            details.conditions[0],
            ArgoApplicationCondition {
                kind: "ComparisonError",
                last_transition_time: Some("2026-11-30T10:00:00Z".parse().unwrap()),
            }
        );
        assert_eq!(details.conditions[1].kind, "Unknown");
        let public = format!("{details:?}");
        assert!(!public.contains("fixture-secret") && !public.contains("fixture-private-repo"));
    }

    #[tokio::test]
    async fn requires_exact_selection_and_treats_missing_status_as_unknown() {
        let resource = descriptor();
        let client = fixture([(PATH, StatusCode::OK, application())]);
        let details = describe(&client, &resource, &selection()).await.unwrap();
        assert_eq!((details.sync, details.health), ("Unknown", "Unknown"));
        assert!(!details.sync_reported && !details.health_reported);
        let mut reported = application();
        reported["status"] = json!({"sync":{"status":"Unknown"}});
        let client = fixture([(PATH, StatusCode::OK, reported)]);
        let details = describe(&client, &resource, &selection()).await.unwrap();
        assert_eq!(details.sync, "Unknown");
        assert!(details.sync_reported && !details.health_reported);
        assert!(details.conditions.is_empty() && !details.conditions_truncated);

        let client = fixture([]);
        for selected in [
            GenericObjectSummary {
                uid: None,
                ..selection()
            },
            GenericObjectSummary {
                namespace: Some("other".into()),
                ..selection()
            },
            GenericObjectSummary {
                name: "../web".into(),
                ..selection()
            },
        ] {
            assert!(matches!(
                describe(&client, &resource, &selected).await,
                Err(GenericResourceError::InvalidSelection)
            ));
        }
        let wrong = DiscoveredResource {
            scope: Scope::Cluster,
            ..descriptor()
        };
        assert!(matches!(
            describe(&client, &wrong, &selection()).await,
            Err(GenericResourceError::InvalidDescriptor)
        ));
        let list_only = DiscoveredResource {
            read_verbs: vec![verbs::LIST],
            ..descriptor()
        };
        assert!(matches!(
            describe(&client, &list_only, &selection()).await,
            Err(GenericResourceError::UnsupportedVerb(verbs::GET))
        ));

        for (field, replacement) in [
            ("uid", "replacement"),
            ("name", "other"),
            ("namespace", "other"),
        ] {
            let mut app = application();
            app["metadata"][field] = json!(replacement);
            let client = fixture([(PATH, StatusCode::OK, app)]);
            assert!(matches!(
                describe(&client, &resource, &selection()).await,
                Err(GenericResourceError::InvalidResponse)
            ));
        }

        let client = fixture([(
            PATH,
            StatusCode::FORBIDDEN,
            json!({"message":"fixture-secret"}),
        )]);
        let error = describe(&client, &resource, &selection())
            .await
            .unwrap_err();
        assert!(matches!(error, GenericResourceError::Forbidden(verbs::GET)));
        assert!(!error.to_string().contains("fixture-secret"));
    }
    fn resource(kind: &str, plural: &str) -> DiscoveredResource {
        let mut resource = descriptor();
        resource.api.kind = kind.into();
        resource.api.plural = plural.into();
        resource
    }

    #[tokio::test]
    async fn application_set_counts_generators_and_only_reports_safe_conditions() {
        let resource = resource("ApplicationSet", "applicationsets");
        let path = "/apis/argoproj.io/v1beta2/namespaces/team/applicationsets/web";
        let base = json!({"apiVersion": VERSION, "kind": "ApplicationSet",
            "metadata": {"name":"web", "namespace":"team", "uid":"uid-web"}});
        let client = fixture([(path, StatusCode::OK, base.clone())]);
        assert_eq!(
            describe_summary(&client, &resource, &selection())
                .await
                .unwrap(),
            ArgoSummary::ApplicationSet(ArgoApplicationSetSummary {
                generator_count: None,
                conditions: None,
            }),
        );

        let mut application_set = base;
        application_set["spec"] = json!({"generators":[
            {"git":{"repoURL":"fixture-sensitive","revision":"fixture-sensitive"}},
            {"plugin":{"configMapRef":{"name":"fixture-sensitive"}}}
        ]});
        let mut conditions = vec![json!({"type":"fixture-sensitive"}); CONDITION_LIMIT];
        conditions.insert(
            0,
            json!({
                "type":"ResourcesUpToDate","lastTransitionTime":"2026-11-30T10:00:00Z",
                "message":"fixture-sensitive","reason":"fixture-sensitive"
            }),
        );
        application_set["status"]["conditions"] = json!(conditions);
        let client = fixture([(path, StatusCode::OK, application_set)]);
        let summary = describe_summary(&client, &resource, &selection())
            .await
            .unwrap();
        assert!(!format!("{summary:?}").contains("fixture-sensitive"));
        let ArgoSummary::ApplicationSet(summary) = summary else {
            panic!("expected ApplicationSet summary");
        };
        assert_eq!(summary.generator_count, Some(2));
        let conditions = summary.conditions.unwrap();
        assert!(conditions.truncated);
        assert_eq!(conditions.items.len(), CONDITION_LIMIT);
        assert_eq!(conditions.items[0].kind, "ResourcesUpToDate");
        assert_eq!(
            conditions.items[0].last_transition_time,
            Some("2026-11-30T10:00:00Z".parse().unwrap())
        );
        assert_eq!(conditions.items[1].kind, "Unknown");
    }

    #[tokio::test]
    async fn project_counts_distinguish_empty_and_missing_and_require_exact_identity() {
        let mut resource = resource("AppProject", "appprojects");
        resource.api.version = "v1alpha1".into();
        resource.api.api_version = "argoproj.io/v1alpha1".into();
        let path = "/apis/argoproj.io/v1alpha1/namespaces/team/appprojects/web";
        let project = json!({"apiVersion": resource.api.api_version, "kind": "AppProject",
        "metadata": {"name":"web", "namespace":"team", "uid":"uid-web"},
        "spec": {
            "sourceRepos": ["fixture-sensitive"],
            "destinations": [],
            "clusterResourceWhitelist":[{"kind":"fixture-sensitive"}]
        }});
        let client = fixture([(path, StatusCode::OK, project.clone())]);
        let summary = describe_summary(&client, &resource, &selection())
            .await
            .unwrap();
        assert!(!format!("{summary:?}").contains("fixture-sensitive"));
        assert_eq!(
            summary,
            ArgoSummary::AppProject(ArgoAppProjectSummary {
                source_count: Some(1),
                destination_count: Some(0),
                role_count: None,
            })
        );

        let mut with_role = project.clone();
        with_role["spec"]["roles"] =
            json!([{"name":"fixture-sensitive","policies":["fixture-sensitive"]}]);
        let client = fixture([(path, StatusCode::OK, with_role)]);
        let summary = describe_summary(&client, &resource, &selection())
            .await
            .unwrap();
        assert!(!format!("{summary:?}").contains("fixture-sensitive"));
        assert_eq!(
            summary,
            ArgoSummary::AppProject(ArgoAppProjectSummary {
                source_count: Some(1),
                destination_count: Some(0),
                role_count: Some(1),
            })
        );

        let mut replaced = project;
        replaced["metadata"]["uid"] = json!("replacement");
        let client = fixture([(path, StatusCode::OK, replaced)]);
        assert!(matches!(
            describe_summary(&client, &resource, &selection()).await,
            Err(GenericResourceError::InvalidResponse)
        ));
        let no_uid = GenericObjectSummary {
            uid: None,
            ..selection()
        };
        assert!(matches!(
            describe_summary(&fixture([]), &resource, &no_uid).await,
            Err(GenericResourceError::InvalidSelection)
        ));
        assert!(matches!(
            describe(&fixture([]), &resource, &selection()).await,
            Err(GenericResourceError::InvalidDescriptor)
        ));
    }
}
