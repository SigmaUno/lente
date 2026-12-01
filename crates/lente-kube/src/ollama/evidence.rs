use std::collections::BTreeSet;

use serde_json::{Value, json};

use crate::{
    pod_details::{
        POD_EVIDENCE_CONDITION_LIMIT, POD_EVIDENCE_EVENT_LIMIT, PodEventsEvidence, PodEvidence,
        PodOwnerEvidence,
    },
    resources::{dns_subdomain, valid_resource_uid, validate_namespace},
};

use super::{LOG_EXCERPT_LIMIT, OllamaError, RedactedLogExcerpt};

const SNAPSHOT_LIMIT: usize = 12 * 1024;

#[derive(Clone)]
pub struct PodEvidenceSnapshot {
    pub(super) json: String,
    pub(super) ids: BTreeSet<String>,
}

impl PodEvidenceSnapshot {
    pub fn new(
        namespace: &str,
        pod: &str,
        uid: &str,
        evidence: &PodEvidence,
    ) -> Result<Self, OllamaError> {
        Self::with_log_excerpts(namespace, pod, uid, evidence, &[])
    }

    pub fn with_log_excerpts(
        namespace: &str,
        pod: &str,
        uid: &str,
        evidence: &PodEvidence,
        excerpts: &[RedactedLogExcerpt],
    ) -> Result<Self, OllamaError> {
        if excerpts.len() > LOG_EXCERPT_LIMIT
            || validate_namespace(namespace).is_err()
            || !dns_subdomain(pod)
            || !valid_resource_uid(uid)
            || evidence.status.conditions.len() > POD_EVIDENCE_CONDITION_LIMIT
        {
            return Err(OllamaError::InvalidEvidence);
        }
        let mut ids = BTreeSet::from(["pod-status".into()]);
        let conditions: Vec<_> = evidence.status.conditions.iter().enumerate().map(|(index, item)| {
            let id = format!("condition-{}", index + 1);
            ids.insert(id.clone());
            json!({"id": id, "type": item.kind, "status": item.status, "last_transition": item.last_transition_time})
        }).collect();
        let owner = match &evidence.owner {
            PodOwnerEvidence::Controller { kind, name } if dns_subdomain(name) => {
                ids.insert("pod-owner".into());
                json!({"id":"pod-owner", "kind":kind, "name":name})
            }
            PodOwnerEvidence::Controller { .. } => return Err(OllamaError::InvalidEvidence),
            PodOwnerEvidence::NoController => Value::Null,
            PodOwnerEvidence::Unavailable => json!({"state":"unavailable"}),
        };
        let events = match &evidence.events {
            PodEventsEvidence::Denied => json!({"state":"denied"}),
            PodEventsEvidence::Unavailable => json!({"state":"unavailable"}),
            PodEventsEvidence::Ready { events, truncated } => {
                if events.len() > POD_EVIDENCE_EVENT_LIMIT {
                    return Err(OllamaError::InvalidEvidence);
                }
                let mut entries = Vec::with_capacity(events.len());
                for event in events {
                    let valid_id = event.id.strip_prefix("event-").is_some_and(|id| {
                        id.len() == 16
                            && id
                                .bytes()
                                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                    });
                    if !valid_id || !ids.insert(event.id.clone()) {
                        return Err(OllamaError::InvalidEvidence);
                    }
                    entries.push(json!({
                        "id": event.id, "reason": event.reason, "type": event.kind,
                        "last_observed": event.last_observed,
                        "count": event.count, "count_is_lower_bound": event.count_capped,
                    }));
                }
                json!({"entries":entries, "truncated":truncated})
            }
        };
        let mut value = json!({
            "pod":{"namespace":namespace,"name":pod,"uid":uid},
            "status":{"id":"pod-status","phase":evidence.status.phase,"reason":evidence.status.status_reason},
            "conditions":conditions,
            "conditions_truncated":evidence.status.conditions_truncated,
            "owner":owner,
            "events":events
        });
        if !excerpts.is_empty() {
            let mut entries = Vec::with_capacity(excerpts.len());
            for excerpt in excerpts {
                let (id, entry) = excerpt.entry();
                if !ids.insert(id) {
                    return Err(OllamaError::InvalidEvidence);
                }
                entries.push(entry);
            }
            value["log_excerpts"] = entries.into();
        }
        let json =
            serde_json::to_string_pretty(&value).map_err(|_| OllamaError::InvalidEvidence)?;
        if json.len() > SNAPSHOT_LIMIT {
            return Err(OllamaError::InvalidEvidence);
        }
        Ok(Self { json, ids })
    }

    /// The exact evidence text sent in the chat request.
    pub fn as_json(&self) -> &str {
        &self.json
    }

    /// IDs that can be cited by an explanation of this snapshot.
    pub fn evidence_ids(&self) -> impl Iterator<Item = &str> {
        self.ids.iter().map(String::as_str)
    }
}
