use k8s_openapi::serde::{Deserialize, de::DeserializeOwned};
use kube::{Client, Config};
use serde_json::Value;

use crate::{
    discovery::{DiscoveredResource, Scope},
    generic_resources::{GenericObjectSummary, GenericResourceError, get_manifest},
    resources::{client, dns_subdomain, valid_resource_uid},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmissionPolicySummary {
    pub object: GenericObjectSummary,
    pub api_version: String,
    pub details: AdmissionPolicyDetails,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmissionPolicyDetails {
    Policy(PolicySummary),
    Binding(BindingSummary),
    MutatingPolicy(MutatingPolicySummary),
    MutatingBinding(MutatingBindingSummary),
}

impl AdmissionPolicyDetails {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Policy(_) => "ValidatingAdmissionPolicy",
            Self::Binding(_) => "ValidatingAdmissionPolicyBinding",
            Self::MutatingPolicy(_) => "MutatingAdmissionPolicy",
            Self::MutatingBinding(_) => "MutatingAdmissionPolicyBinding",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicySummary {
    pub match_rules: MatchRuleCounts,
    pub validation_count: Option<usize>,
    pub match_condition_count: Option<usize>,
    pub audit_annotation_count: Option<usize>,
    pub variable_count: Option<usize>,
    pub failure_policy: Option<FailurePolicy>,
    pub status: Option<PolicyStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindingSummary {
    pub policy_name: Option<String>,
    pub validation_actions: Option<Vec<ValidationAction>>,
    pub match_rules: MatchRuleCounts,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MutatingPolicySummary {
    pub match_rules: MatchRuleCounts,
    pub mutation_count: Option<usize>,
    pub match_condition_count: Option<usize>,
    pub variable_count: Option<usize>,
    pub failure_policy: Option<FailurePolicy>,
    pub reinvocation_policy: Option<ReinvocationPolicy>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MutatingBindingSummary {
    pub policy_name: Option<String>,
    pub match_rules: MatchRuleCounts,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchRuleCounts {
    pub included: Option<usize>,
    pub excluded: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(crate = "k8s_openapi::serde")]
pub enum FailurePolicy {
    Fail,
    Ignore,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(crate = "k8s_openapi::serde")]
pub enum ReinvocationPolicy {
    Never,
    IfNeeded,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(crate = "k8s_openapi::serde")]
pub enum ValidationAction {
    Deny,
    Warn,
    Audit,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyStatus {
    pub observed_generation: Option<i64>,
    pub condition_count: Option<usize>,
    pub type_checking: Option<TypeCheckingSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeCheckingSummary {
    pub warning_count: Option<usize>,
}

pub async fn describe_admission_policy(
    config: Config,
    resource: &DiscoveredResource,
    selected: &GenericObjectSummary,
) -> Result<AdmissionPolicySummary, GenericResourceError> {
    describe(&client(config)?, resource, selected).await
}

pub(crate) async fn describe(
    client: &Client,
    resource: &DiscoveredResource,
    selected: &GenericObjectSummary,
) -> Result<AdmissionPolicySummary, GenericResourceError> {
    let api = &resource.api;
    if !supports_admission_summary(resource) {
        return Err(GenericResourceError::InvalidDescriptor);
    }
    if !selected.uid.as_deref().is_some_and(valid_resource_uid) {
        return Err(GenericResourceError::InvalidSelection);
    }
    let manifest = get_manifest(client, resource, selected).await?;
    let spec = object_or_null(&manifest["spec"])?;
    let details = match api.kind.as_str() {
        "ValidatingAdmissionPolicy" => AdmissionPolicyDetails::Policy(PolicySummary {
            match_rules: match_rules(&spec["matchConstraints"])?,
            validation_count: count(&spec["validations"])?,
            match_condition_count: count(&spec["matchConditions"])?,
            audit_annotation_count: count(&spec["auditAnnotations"])?,
            variable_count: count(&spec["variables"])?,
            failure_policy: optional(&spec["failurePolicy"])?,
            status: policy_status(&manifest["status"])?,
        }),
        "ValidatingAdmissionPolicyBinding" => AdmissionPolicyDetails::Binding(BindingSummary {
            policy_name: binding_policy_name(spec)?,
            validation_actions: optional(&spec["validationActions"])?,
            match_rules: match_rules(&spec["matchResources"])?,
        }),
        "MutatingAdmissionPolicy" => {
            AdmissionPolicyDetails::MutatingPolicy(MutatingPolicySummary {
                match_rules: match_rules(&spec["matchConstraints"])?,
                mutation_count: count(&spec["mutations"])?,
                match_condition_count: count(&spec["matchConditions"])?,
                variable_count: count(&spec["variables"])?,
                failure_policy: optional(&spec["failurePolicy"])?,
                reinvocation_policy: optional(&spec["reinvocationPolicy"])?,
            })
        }
        "MutatingAdmissionPolicyBinding" => {
            AdmissionPolicyDetails::MutatingBinding(MutatingBindingSummary {
                policy_name: binding_policy_name(spec)?,
                match_rules: match_rules(&spec["matchResources"])?,
            })
        }
        _ => return Err(GenericResourceError::InvalidDescriptor),
    };
    Ok(AdmissionPolicySummary {
        object: selected.clone(),
        api_version: api.api_version.clone(),
        details,
    })
}

pub fn supports_admission_summary(resource: &DiscoveredResource) -> bool {
    let api = &resource.api;
    resource.scope == Scope::Cluster
        && api.group == "admissionregistration.k8s.io"
        && api.api_version.split_once('/') == Some((api.group.as_str(), api.version.as_str()))
        && matches!(
            (api.kind.as_str(), api.plural.as_str()),
            ("ValidatingAdmissionPolicy", "validatingadmissionpolicies")
                | (
                    "ValidatingAdmissionPolicyBinding",
                    "validatingadmissionpolicybindings"
                )
                | ("MutatingAdmissionPolicy", "mutatingadmissionpolicies")
                | (
                    "MutatingAdmissionPolicyBinding",
                    "mutatingadmissionpolicybindings"
                )
        )
}

fn binding_policy_name(spec: &Value) -> Result<Option<String>, GenericResourceError> {
    let name: Option<String> = optional(&spec["policyName"])?;
    if name.as_deref().is_some_and(|name| !dns_subdomain(name)) {
        return Err(GenericResourceError::InvalidResponse);
    }
    Ok(name)
}

fn policy_status(value: &Value) -> Result<Option<PolicyStatus>, GenericResourceError> {
    if object_or_null(value)?.is_null() {
        return Ok(None);
    }
    let checking = object_or_null(&value["typeChecking"])?;
    let type_checking = if checking.is_null() {
        None
    } else {
        Some(TypeCheckingSummary {
            warning_count: count(&checking["expressionWarnings"])?,
        })
    };
    Ok(Some(PolicyStatus {
        observed_generation: optional(&value["observedGeneration"])?,
        condition_count: count(&value["conditions"])?,
        type_checking,
    }))
}

fn match_rules(value: &Value) -> Result<MatchRuleCounts, GenericResourceError> {
    let value = object_or_null(value)?;
    Ok(MatchRuleCounts {
        included: count(&value["resourceRules"])?,
        excluded: count(&value["excludeResourceRules"])?,
    })
}

fn object_or_null(value: &Value) -> Result<&Value, GenericResourceError> {
    match value {
        Value::Null | Value::Object(_) => Ok(value),
        _ => Err(GenericResourceError::InvalidResponse),
    }
}

fn count(value: &Value) -> Result<Option<usize>, GenericResourceError> {
    match value {
        Value::Null => Ok(None),
        Value::Array(items) => Ok(Some(items.len())),
        _ => Err(GenericResourceError::InvalidResponse),
    }
}

fn optional<T: DeserializeOwned>(value: &Value) -> Result<Option<T>, GenericResourceError> {
    Option::deserialize(value).map_err(|_| GenericResourceError::InvalidResponse)
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use http::{Method, Request, Response, StatusCode};
    use kube::{
        client::Body,
        discovery::{ApiResource, verbs},
    };
    use serde_json::json;
    use tower::service_fn;

    use super::*;

    const POLICY: &str =
        "/apis/admissionregistration.k8s.io/v1/validatingadmissionpolicies/example";
    const BINDING: &str =
        "/apis/admissionregistration.k8s.io/v1beta1/validatingadmissionpolicybindings/example";
    const MUTATING_POLICY: &str =
        "/apis/admissionregistration.k8s.io/v1beta1/mutatingadmissionpolicies/example";
    const MUTATING_BINDING: &str =
        "/apis/admissionregistration.k8s.io/v1alpha1/mutatingadmissionpolicybindings/example";

    fn fixture(path: &'static str, mut response: Option<(StatusCode, Value)>) -> Client {
        Client::new(
            service_fn(move |request: Request<Body>| {
                assert_eq!(request.method(), Method::GET);
                assert_eq!(request.uri().path(), path);
                assert_eq!(request.uri().query(), None);
                let (status, body) = response.take().expect("unexpected GET");
                async move {
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(status)
                            .body(Body::from(body.to_string().into_bytes()))
                            .unwrap(),
                    )
                }
            }),
            "team",
        )
    }

    fn descriptor(kind: &str, plural: &str, version: &str) -> DiscoveredResource {
        DiscoveredResource {
            api: ApiResource {
                group: "admissionregistration.k8s.io".into(),
                version: version.into(),
                api_version: format!("admissionregistration.k8s.io/{version}"),
                kind: kind.into(),
                plural: plural.into(),
            },
            read_verbs: vec![verbs::GET],
            scope: Scope::Cluster,
        }
    }

    fn policy() -> DiscoveredResource {
        descriptor(
            "ValidatingAdmissionPolicy",
            "validatingadmissionpolicies",
            "v1",
        )
    }

    fn selected() -> GenericObjectSummary {
        GenericObjectSummary {
            name: "example".into(),
            namespace: None,
            uid: Some("selected-uid".into()),
        }
    }

    fn manifest(resource: &DiscoveredResource) -> Value {
        json!({
            "apiVersion": resource.api.api_version,
            "kind": resource.api.kind,
            "metadata": {"name": "example", "uid": "selected-uid"}
        })
    }

    #[tokio::test]
    async fn reads_policy_counts_and_type_check_status_without_expressions_or_diagnostics() {
        let resource = policy();
        let mut object = manifest(&resource);
        object["spec"] = json!({
            "matchConstraints": {"resourceRules": [{"resources": ["pods"]}], "excludeResourceRules": []},
            "failurePolicy": "Ignore",
            "validations": [{"expression": "private-expression", "message": "private-diagnostic"}],
            "matchConditions": [{"name": "where", "expression": "private-expression"}],
            "auditAnnotations": [{"key": "audit", "valueExpression": "private-expression"}],
            "variables": [],
            "paramKind": {"apiVersion": "v1", "kind": "Secret"}
        });
        object["status"] = json!({
            "observedGeneration": 4,
            "conditions": [{"type": "Custom", "status": "True", "message": "private-diagnostic"}],
            "typeChecking": {"expressionWarnings": [{"fieldRef": "spec.validations[0].expression", "warning": "private-diagnostic"}]}
        });
        let client = fixture(POLICY, Some((StatusCode::OK, object)));
        let summary = describe(&client, &resource, &selected()).await.unwrap();
        assert_eq!(summary.object, selected());
        assert_eq!(summary.api_version, resource.api.api_version);
        assert!(!format!("{summary:?}").contains("private-"));
        assert_eq!(
            summary.details,
            AdmissionPolicyDetails::Policy(PolicySummary {
                match_rules: MatchRuleCounts {
                    included: Some(1),
                    excluded: Some(0)
                },
                validation_count: Some(1),
                match_condition_count: Some(1),
                audit_annotation_count: Some(1),
                variable_count: Some(0),
                failure_policy: Some(FailurePolicy::Ignore),
                status: Some(PolicyStatus {
                    observed_generation: Some(4),
                    condition_count: Some(1),
                    type_checking: Some(TypeCheckingSummary {
                        warning_count: Some(1)
                    }),
                }),
            })
        );
    }

    #[tokio::test]
    async fn distinguishes_missing_status_from_missing_and_empty_type_check_results() {
        let resource = policy();
        for (status, expected) in [
            (Value::Null, None),
            (
                json!({}),
                Some(PolicyStatus {
                    observed_generation: None,
                    condition_count: None,
                    type_checking: None,
                }),
            ),
            (
                json!({"conditions": [], "typeChecking": {"expressionWarnings": []}}),
                Some(PolicyStatus {
                    observed_generation: None,
                    condition_count: Some(0),
                    type_checking: Some(TypeCheckingSummary {
                        warning_count: Some(0),
                    }),
                }),
            ),
        ] {
            let mut object = manifest(&resource);
            if !status.is_null() {
                object["status"] = status;
            }
            let client = fixture(POLICY, Some((StatusCode::OK, object)));
            let summary = describe(&client, &resource, &selected()).await.unwrap();
            let AdmissionPolicyDetails::Policy(policy) = summary.details else {
                panic!("expected policy summary");
            };
            assert_eq!(policy.failure_policy, None);
            assert_eq!(policy.status, expected);
        }
    }

    #[tokio::test]
    async fn reads_binding_target_and_typed_actions_without_fetching_references() {
        let resource = descriptor(
            "ValidatingAdmissionPolicyBinding",
            "validatingadmissionpolicybindings",
            "v1beta1",
        );
        let mut object = manifest(&resource);
        object["spec"] = json!({
            "policyName": "restrict.example",
            "validationActions": ["Audit", "Warn", "private-unknown-action"],
            "matchResources": {"resourceRules": []},
            "paramRef": {
                "name": "private-param",
                "namespace": "private-namespace",
                "parameterNotFoundAction": "Deny"
            }
        });
        let client = fixture(BINDING, Some((StatusCode::OK, object)));
        let summary = describe(&client, &resource, &selected()).await.unwrap();
        assert_eq!(summary.api_version, "admissionregistration.k8s.io/v1beta1");
        assert!(!format!("{summary:?}").contains("private-"));
        assert_eq!(
            summary.details,
            AdmissionPolicyDetails::Binding(BindingSummary {
                policy_name: Some("restrict.example".into()),
                validation_actions: Some(vec![
                    ValidationAction::Audit,
                    ValidationAction::Warn,
                    ValidationAction::Unknown
                ]),
                match_rules: MatchRuleCounts {
                    included: Some(0),
                    excluded: None
                },
            })
        );
    }

    #[tokio::test]
    async fn reads_mutation_counts_and_typed_reinvocation_without_payloads() {
        let resource = descriptor(
            "MutatingAdmissionPolicy",
            "mutatingadmissionpolicies",
            "v1beta1",
        );
        let mut object = manifest(&resource);
        object["spec"] = json!({
            "matchConstraints": {"resourceRules": [{"resources": ["pods"]}]},
            "matchConditions": [],
            "failurePolicy": "Fail",
            "reinvocationPolicy": "IfNeeded",
            "mutations": [
                {"patchType": "ApplyConfiguration", "applyConfiguration": {"expression": "private-expression"}},
                {"patchType": "JSONPatch", "jsonPatch": {"expression": "private-patch"}}
            ],
            "paramKind": {"apiVersion": "v1", "kind": "Secret"}
        });
        object["status"] = json!({"conditions": [{"message": "private-diagnostic"}]});
        let client = fixture(MUTATING_POLICY, Some((StatusCode::OK, object.clone())));
        let summary = describe(&client, &resource, &selected()).await.unwrap();
        assert_eq!(summary.object, selected());
        assert_eq!(summary.api_version, "admissionregistration.k8s.io/v1beta1");
        assert!(!format!("{summary:?}").contains("private-"));
        assert_eq!(
            summary.details,
            AdmissionPolicyDetails::MutatingPolicy(MutatingPolicySummary {
                match_rules: MatchRuleCounts {
                    included: Some(1),
                    excluded: None
                },
                mutation_count: Some(2),
                match_condition_count: Some(0),
                variable_count: None,
                failure_policy: Some(FailurePolicy::Fail),
                reinvocation_policy: Some(ReinvocationPolicy::IfNeeded),
            })
        );

        object["apiVersion"] = json!("admissionregistration.k8s.io/v1");
        let client = fixture(MUTATING_POLICY, Some((StatusCode::OK, object)));
        assert!(matches!(
            describe(&client, &resource, &selected()).await,
            Err(GenericResourceError::InvalidResponse)
        ));
    }

    #[tokio::test]
    async fn reads_only_the_mutating_binding_target_and_match_counts() {
        let resource = descriptor(
            "MutatingAdmissionPolicyBinding",
            "mutatingadmissionpolicybindings",
            "v1alpha1",
        );
        let mut object = manifest(&resource);
        object["spec"] = json!({
            "policyName": "defaults.example",
            "matchResources": {"excludeResourceRules": []},
            "paramRef": {"name": "private-param", "namespace": "private-namespace"}
        });
        let client = fixture(MUTATING_BINDING, Some((StatusCode::OK, object)));
        let summary = describe(&client, &resource, &selected()).await.unwrap();
        assert!(!format!("{summary:?}").contains("private-"));
        assert_eq!(
            summary.details,
            AdmissionPolicyDetails::MutatingBinding(MutatingBindingSummary {
                policy_name: Some("defaults.example".into()),
                match_rules: MatchRuleCounts {
                    included: None,
                    excluded: Some(0)
                },
            })
        );
    }

    #[tokio::test]
    async fn rejects_wrong_scope_and_mismatched_or_malformed_objects() {
        let mut resource = policy();
        resource.scope = Scope::Namespaced;
        assert!(matches!(
            describe(&fixture(POLICY, None), &resource, &selected()).await,
            Err(GenericResourceError::InvalidDescriptor)
        ));
        resource.scope = Scope::Cluster;
        for invalid in [
            GenericObjectSummary {
                namespace: Some("team".into()),
                ..selected()
            },
            GenericObjectSummary {
                uid: None,
                ..selected()
            },
        ] {
            assert!(matches!(
                describe(&fixture(POLICY, None), &resource, &invalid).await,
                Err(GenericResourceError::InvalidSelection)
            ));
        }
        let mut stale = manifest(&resource);
        stale["metadata"]["uid"] = json!("replaced");
        let mut scoped = manifest(&resource);
        scoped["metadata"]["namespace"] = json!("team");
        let mut other_version = manifest(&resource);
        other_version["apiVersion"] = json!("admissionregistration.k8s.io/v1beta1");
        let mut malformed = manifest(&resource);
        malformed["status"] = json!({"typeChecking": {"expressionWarnings": "private-diagnostic"}});
        for invalid in [stale, scoped, other_version, malformed] {
            let client = fixture(POLICY, Some((StatusCode::OK, invalid)));
            assert!(matches!(
                describe(&client, &resource, &selected()).await,
                Err(GenericResourceError::InvalidResponse)
            ));
        }
    }
}
