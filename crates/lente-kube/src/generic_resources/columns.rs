//! Resource-aware display columns and human-readable `Age` extraction for
//! dynamically discovered Kubernetes objects.
//!
//! Keeps only tiny bounded strings per row so full object manifests are never
//! retained in table state.

use std::time::{SystemTime, UNIX_EPOCH};

use kube::discovery::ApiResource;
use serde_json::Value;

const MAX_CELL_CHARS: usize = 160;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ObjectDisplayMeta {
    pub cells: Vec<String>,
}

/// Stable lookup key for an object's display metadata within a resource table.
pub fn object_display_key(namespace: Option<&str>, name: &str) -> String {
    match namespace {
        Some(ns) if !ns.is_empty() => format!("{ns}/{name}"),
        _ => name.to_owned(),
    }
}

/// Lens-style extra column headers `(title, width_px)` rendered after `Name`
/// (and `Namespace` for namespaced resources). Always ends with `Age`.
pub fn column_specs(api: &ApiResource) -> &'static [(&'static str, f32)] {
    match (api.group.as_str(), api.kind.as_str()) {
        ("networking.k8s.io", "Ingress") => {
            &[("LoadBalancers", 148.), ("Rules", 280.), ("Age", 68.)]
        }
        ("networking.k8s.io", "IngressClass") => &[("Controller", 260.), ("Age", 68.)],
        ("discovery.k8s.io", "EndpointSlice") => &[
            ("Address Type", 104.),
            ("Endpoints", 240.),
            ("Ports", 144.),
            ("Age", 68.),
        ],
        ("", "Endpoints") => &[("Endpoints", 320.), ("Age", 68.)],
        ("networking.k8s.io", "NetworkPolicy") => {
            &[("Pod Selector", 210.), ("Policy Types", 150.), ("Age", 68.)]
        }
        ("apps", "DaemonSet") => &[
            ("Desired", 72.),
            ("Current", 72.),
            ("Ready", 72.),
            ("Age", 68.),
        ],
        ("apps", "StatefulSet") => &[("Pods", 80.), ("Replicas", 80.), ("Age", 68.)],
        ("apps", "ReplicaSet") => &[
            ("Desired", 72.),
            ("Current", 72.),
            ("Ready", 72.),
            ("Age", 68.),
        ],
        ("", "ReplicationController") => &[("Replicas", 92.), ("Age", 68.)],
        ("batch", "Job") => &[("Completions", 108.), ("Status", 96.), ("Age", 68.)],
        ("batch", "CronJob") => &[
            ("Schedule", 136.),
            ("Suspend", 78.),
            ("Active", 68.),
            ("Age", 68.),
        ],
        ("", "ConfigMap") => &[("Keys", 260.), ("Age", 68.)],
        ("", "ResourceQuota") => &[("Scopes", 180.), ("Age", 68.)],
        ("", "LimitRange") => &[("Types", 180.), ("Age", 68.)],
        ("autoscaling", "HorizontalPodAutoscaler") => {
            &[("Target", 190.), ("Replicas", 110.), ("Age", 68.)]
        }
        ("policy", "PodDisruptionBudget") => &[
            ("Allowed Disruptions", 138.),
            ("Healthy / Desired", 128.),
            ("Age", 68.),
        ],
        ("gateway.networking.k8s.io", "GatewayClass") => {
            &[("Controller", 240.), ("Accepted", 88.), ("Age", 68.)]
        }
        ("gateway.networking.k8s.io", "Gateway") => &[
            ("Class", 126.),
            ("Addresses", 160.),
            ("Programmed", 96.),
            ("Age", 68.),
        ],
        ("gateway.networking.k8s.io", "HTTPRoute" | "GRPCRoute" | "TLSRoute") => {
            &[("Hostnames", 220.), ("Parent Refs", 160.), ("Age", 68.)]
        }
        ("", "PersistentVolumeClaim") => &[
            ("StorageClass", 140.),
            ("Capacity", 88.),
            ("Status", 92.),
            ("Age", 68.),
        ],
        ("", "PersistentVolume") => &[
            ("StorageClass", 132.),
            ("Capacity", 88.),
            ("Reclaim", 88.),
            ("Status", 92.),
            ("Age", 68.),
        ],
        ("storage.k8s.io", "StorageClass") => &[
            ("Provisioner", 230.),
            ("Reclaim Policy", 112.),
            ("Age", 68.),
        ],
        ("", "ServiceAccount") => &[("Secrets", 78.), ("Age", 68.)],
        ("rbac.authorization.k8s.io", "RoleBinding" | "ClusterRoleBinding") => {
            &[("Role", 180.), ("Subjects", 160.), ("Age", 68.)]
        }
        ("apiextensions.k8s.io", "CustomResourceDefinition") => &[
            ("Group", 210.),
            ("Scope", 98.),
            ("Version", 86.),
            ("Age", 68.),
        ],
        _ => &[("Age", 68.)],
    }
}

/// Extract bounded display column values matching [`column_specs`] from a raw
/// Kubernetes object JSON payload.
pub fn extract_display_meta(api: &ApiResource, value: &Value) -> ObjectDisplayMeta {
    let age = value
        .pointer("/metadata/creationTimestamp")
        .and_then(Value::as_str)
        .and_then(format_age_from_rfc3339)
        .unwrap_or_else(|| "—".to_owned());

    let mut cells: Vec<String> = match (api.group.as_str(), api.kind.as_str()) {
        ("networking.k8s.io", "Ingress") => vec![ingress_lbs(value), ingress_rules(value), age],
        ("networking.k8s.io", "IngressClass") => vec![str_ptr(value, "/spec/controller"), age],
        ("discovery.k8s.io", "EndpointSlice") => vec![
            str_ptr(value, "/addressType"),
            endpoint_slice_endpoints(value),
            endpoint_slice_ports(value),
            age,
        ],
        ("", "Endpoints") => vec![legacy_endpoints(value), age],
        ("networking.k8s.io", "NetworkPolicy") => {
            vec![pod_selector(value), policy_types(value), age]
        }
        ("apps", "DaemonSet") => vec![
            int_ptr(value, "/status/desiredNumberScheduled"),
            int_ptr(value, "/status/currentNumberScheduled"),
            int_ptr(value, "/status/numberReady"),
            age,
        ],
        ("apps", "StatefulSet") => {
            let ready = value
                .pointer("/status/readyReplicas")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let desired = value
                .pointer("/spec/replicas")
                .and_then(Value::as_i64)
                .unwrap_or(1);
            vec![format!("{ready}/{desired}"), desired.to_string(), age]
        }
        ("apps", "ReplicaSet") => vec![
            int_ptr(value, "/spec/replicas"),
            int_ptr(value, "/status/replicas"),
            int_ptr(value, "/status/readyReplicas"),
            age,
        ],
        ("", "ReplicationController") => {
            let ready = value
                .pointer("/status/readyReplicas")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let desired = value
                .pointer("/spec/replicas")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            vec![format!("{ready}/{desired}"), age]
        }
        ("batch", "Job") => {
            let succeeded = value
                .pointer("/status/succeeded")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let completions = value
                .pointer("/spec/completions")
                .and_then(Value::as_i64)
                .unwrap_or(1);
            let failed = value
                .pointer("/status/failed")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let active = value
                .pointer("/status/active")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let status = if succeeded >= completions && completions > 0 {
                "Complete"
            } else if active > 0 {
                "Running"
            } else if failed > 0 {
                "Failed"
            } else {
                "Pending"
            };
            vec![format!("{succeeded}/{completions}"), status.to_owned(), age]
        }
        ("batch", "CronJob") => {
            let suspend = value
                .pointer("/spec/suspend")
                .and_then(Value::as_bool)
                .map_or("False", |s| if s { "True" } else { "False" });
            let active = value
                .pointer("/status/active")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            vec![
                str_ptr(value, "/spec/schedule"),
                suspend.to_owned(),
                active.to_string(),
                age,
            ]
        }
        ("", "ConfigMap") => vec![configmap_keys(value), age],
        ("", "ResourceQuota") => {
            let scopes = value
                .pointer("/spec/scopes")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "All".to_owned());
            vec![scopes, age]
        }
        ("", "LimitRange") => {
            let types = value
                .pointer("/spec/limits")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|entry| entry.get("type").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "—".to_owned());
            vec![types, age]
        }
        ("autoscaling", "HorizontalPodAutoscaler") => {
            let kind = value
                .pointer("/spec/scaleTargetRef/kind")
                .and_then(Value::as_str)
                .unwrap_or("");
            let name = value
                .pointer("/spec/scaleTargetRef/name")
                .and_then(Value::as_str)
                .unwrap_or("—");
            let target = if kind.is_empty() {
                name.to_owned()
            } else {
                format!("{kind}/{name}")
            };
            let current = value
                .pointer("/status/currentReplicas")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let min = value
                .pointer("/spec/minReplicas")
                .and_then(Value::as_i64)
                .unwrap_or(1);
            let max = value
                .pointer("/spec/maxReplicas")
                .and_then(Value::as_i64)
                .unwrap_or(1);
            vec![target, format!("{current} ({min}..{max})"), age]
        }
        ("policy", "PodDisruptionBudget") => {
            let allowed = int_ptr(value, "/status/disruptionsAllowed");
            let healthy = int_ptr(value, "/status/currentHealthy");
            let desired = int_ptr(value, "/status/desiredHealthy");
            vec![allowed, format!("{healthy} / {desired}"), age]
        }
        ("gateway.networking.k8s.io", "GatewayClass") => vec![
            str_ptr(value, "/spec/controllerName"),
            condition_status(value, "Accepted"),
            age,
        ],
        ("gateway.networking.k8s.io", "Gateway") => vec![
            str_ptr(value, "/spec/gatewayClassName"),
            gateway_addresses(value),
            condition_status(value, "Programmed"),
            age,
        ],
        ("gateway.networking.k8s.io", "HTTPRoute" | "GRPCRoute" | "TLSRoute") => {
            vec![route_hostnames(value), route_parents(value), age]
        }
        ("", "PersistentVolumeClaim") => vec![
            str_ptr(value, "/spec/storageClassName"),
            str_ptr(value, "/status/capacity/storage"),
            str_ptr(value, "/status/phase"),
            age,
        ],
        ("", "PersistentVolume") => vec![
            str_ptr(value, "/spec/storageClassName"),
            str_ptr(value, "/spec/capacity/storage"),
            str_ptr(value, "/spec/persistentVolumeReclaimPolicy"),
            str_ptr(value, "/status/phase"),
            age,
        ],
        ("storage.k8s.io", "StorageClass") => vec![
            str_ptr(value, "/provisioner"),
            str_ptr(value, "/reclaimPolicy"),
            age,
        ],
        ("", "ServiceAccount") => {
            let count = value
                .pointer("/secrets")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            vec![count.to_string(), age]
        }
        ("rbac.authorization.k8s.io", "RoleBinding" | "ClusterRoleBinding") => {
            let role_kind = value
                .pointer("/roleRef/kind")
                .and_then(Value::as_str)
                .unwrap_or("");
            let role_name = value
                .pointer("/roleRef/name")
                .and_then(Value::as_str)
                .unwrap_or("—");
            let role = if role_kind.is_empty() {
                role_name.to_owned()
            } else {
                format!("{role_kind}/{role_name}")
            };
            let subjects = value
                .pointer("/subjects")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|s| s.get("name").and_then(Value::as_str))
                        .take(3)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "—".to_owned());
            vec![role, subjects, age]
        }
        ("apiextensions.k8s.io", "CustomResourceDefinition") => {
            let version = value
                .pointer("/spec/versions")
                .and_then(Value::as_array)
                .and_then(|versions| {
                    versions
                        .iter()
                        .find(|v| v.get("storage").and_then(Value::as_bool) == Some(true))
                        .or_else(|| versions.first())
                })
                .and_then(|v| v.get("name").and_then(Value::as_str))
                .unwrap_or("—")
                .to_owned();
            vec![
                str_ptr(value, "/spec/group"),
                str_ptr(value, "/spec/scope"),
                version,
                age,
            ]
        }
        _ => vec![age],
    };

    for cell in &mut cells {
        truncate_in_place(cell, MAX_CELL_CHARS);
    }
    ObjectDisplayMeta { cells }
}

fn truncate_in_place(text: &mut String, max_chars: usize) {
    if text.chars().count() <= max_chars {
        return;
    }
    let cutoff = text
        .char_indices()
        .nth(max_chars.saturating_sub(1))
        .map_or(text.len(), |(idx, _)| idx);
    text.truncate(cutoff);
    text.push('…');
}

fn str_ptr(value: &Value, ptr: &str) -> String {
    value
        .pointer(ptr)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("—")
        .to_owned()
}

fn int_ptr(value: &Value, ptr: &str) -> String {
    value
        .pointer(ptr)
        .and_then(Value::as_i64)
        .map_or_else(|| "0".to_owned(), |n| n.to_string())
}

fn ingress_lbs(value: &Value) -> String {
    value
        .pointer("/status/loadBalancer/ingress")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    item.get("ip")
                        .or_else(|| item.get("hostname"))
                        .and_then(Value::as_str)
                })
                .collect::<Vec<_>>()
                .join(", ")
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "—".to_owned())
}

fn ingress_rules(value: &Value) -> String {
    let has_tls = value
        .pointer("/spec/tls")
        .and_then(Value::as_array)
        .is_some_and(|arr| !arr.is_empty());
    let scheme = if has_tls { "https" } else { "http" };
    let Some(rules) = value.pointer("/spec/rules").and_then(Value::as_array) else {
        return "—".to_owned();
    };
    let mut parts = Vec::new();
    for rule in rules.iter().take(2) {
        let host = rule.get("host").and_then(Value::as_str).unwrap_or("*");
        if let Some(paths) = rule.pointer("/http/paths").and_then(Value::as_array) {
            for p in paths.iter().take(2) {
                let path = p.get("path").and_then(Value::as_str).unwrap_or("/");
                let svc = p
                    .pointer("/backend/service/name")
                    .and_then(Value::as_str)
                    .unwrap_or("backend");
                parts.push(format!("{scheme}://{host}{path} → {svc}"));
            }
        } else {
            parts.push(format!("{scheme}://{host}"));
        }
    }
    if parts.is_empty() {
        "—".to_owned()
    } else {
        parts.join(", ")
    }
}

fn endpoint_slice_endpoints(value: &Value) -> String {
    let ports: Vec<i64> = value
        .pointer("/ports")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|p| p.get("port").and_then(Value::as_i64))
                .collect()
        })
        .unwrap_or_default();
    let Some(endpoints) = value.pointer("/endpoints").and_then(Value::as_array) else {
        return "—".to_owned();
    };
    let mut out = Vec::new();
    for ep in endpoints.iter().take(4) {
        if let Some(addrs) = ep.get("addresses").and_then(Value::as_array) {
            for addr in addrs.iter().filter_map(Value::as_str) {
                if let Some(&port) = ports.first() {
                    out.push(format!("{addr}:{port}"));
                } else {
                    out.push(addr.to_owned());
                }
            }
        }
    }
    if out.is_empty() {
        "—".to_owned()
    } else {
        out.join(", ")
    }
}

fn endpoint_slice_ports(value: &Value) -> String {
    value
        .pointer("/ports")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|p| {
                    let port = p.get("port").and_then(Value::as_i64)?;
                    let proto = p.get("protocol").and_then(Value::as_str).unwrap_or("TCP");
                    Some(format!("{port}/{proto}"))
                })
                .collect::<Vec<_>>()
                .join(", ")
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "—".to_owned())
}

fn legacy_endpoints(value: &Value) -> String {
    let Some(subsets) = value.pointer("/subsets").and_then(Value::as_array) else {
        return "—".to_owned();
    };
    let mut out = Vec::new();
    for subset in subsets.iter().take(2) {
        let port = subset.pointer("/ports/0/port").and_then(Value::as_i64);
        if let Some(addrs) = subset.get("addresses").and_then(Value::as_array) {
            for addr in addrs.iter().take(4) {
                if let Some(ip) = addr.get("ip").and_then(Value::as_str) {
                    if let Some(port) = port {
                        out.push(format!("{ip}:{port}"));
                    } else {
                        out.push(ip.to_owned());
                    }
                }
            }
        }
    }
    if out.is_empty() {
        "—".to_owned()
    } else {
        out.join(", ")
    }
}

fn pod_selector(value: &Value) -> String {
    value
        .pointer("/spec/podSelector/matchLabels")
        .and_then(Value::as_object)
        .map(|labels| {
            labels
                .iter()
                .take(3)
                .map(|(k, v)| format!("{k}={}", v.as_str().unwrap_or("")))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "<all pods>".to_owned())
}

fn policy_types(value: &Value) -> String {
    value
        .pointer("/spec/policyTypes")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Ingress".to_owned())
}

fn configmap_keys(value: &Value) -> String {
    let mut keys: Vec<&str> = Vec::new();
    if let Some(map) = value.get("data").and_then(Value::as_object) {
        keys.extend(map.keys().map(String::as_str));
    }
    if let Some(map) = value.get("binaryData").and_then(Value::as_object) {
        keys.extend(map.keys().map(String::as_str));
    }
    keys.sort_unstable();
    if keys.is_empty() {
        "0 keys".to_owned()
    } else if keys.len() <= 3 {
        keys.join(", ")
    } else {
        format!("{}, +{} more", keys[..3].join(", "), keys.len() - 3)
    }
}

fn condition_status(value: &Value, cond_type: &str) -> String {
    value
        .pointer("/status/conditions")
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .find(|c| c.get("type").and_then(Value::as_str) == Some(cond_type))
                .and_then(|c| c.get("status").and_then(Value::as_str))
        })
        .unwrap_or("—")
        .to_owned()
}

fn gateway_addresses(value: &Value) -> String {
    value
        .pointer("/status/addresses")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|a| a.get("value").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "—".to_owned())
}

fn route_hostnames(value: &Value) -> String {
    value
        .pointer("/spec/hostnames")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .take(3)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "*".to_owned())
}

fn route_parents(value: &Value) -> String {
    value
        .pointer("/spec/parentRefs")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|p| p.get("name").and_then(Value::as_str))
                .take(3)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "—".to_owned())
}

/// Format an RFC 3339 UTC timestamp (`2026-11-12T10:20:30Z`) into a compact
/// Kubernetes age string (`19d`, `2d3h`, `18h`, `14m`, `30s`).
pub fn format_age_from_rfc3339(ts: &str) -> Option<String> {
    let created = parse_rfc3339_utc_secs(ts)?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    Some(format_duration_age(now.saturating_sub(created)))
}

fn format_duration_age(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3_600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h", secs / 3_600)
    } else {
        let days = secs / 86_400;
        let hours = (secs % 86_400) / 3_600;
        if days < 7 && hours > 0 {
            format!("{days}d{hours}h")
        } else {
            format!("{days}d")
        }
    }
}

fn parse_rfc3339_utc_secs(ts: &str) -> Option<u64> {
    // Expected format: YYYY-MM-DDTHH:MM:SS(.frac)?Z
    let (date, time_raw) = ts.split_once('T')?;
    let time_part = time_raw.strip_suffix('Z')?;
    let time = time_part.split('.').next()?;
    let mut d = date.split('-');
    let year: i64 = d.next()?.parse().ok()?;
    let month: u32 = d.next()?.parse().ok()?;
    let day: u32 = d.next()?.parse().ok()?;
    let mut t = time.split(':');
    let hour: u64 = t.next()?.parse().ok()?;
    let min: u64 = t.next()?.parse().ok()?;
    let sec: u64 = t.next()?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 59 {
        return None;
    }
    let days = days_from_civil(year, month as i64, day as i64);
    if days < 0 {
        return None;
    }
    Some((days as u64) * 86_400 + hour * 3_600 + min * 60 + sec)
}

/// Howard Hinnant's civil-to-days algorithm (days since 1970-01-01).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::{column_specs, extract_display_meta, format_duration_age, parse_rfc3339_utc_secs};
    use kube::discovery::ApiResource;
    use serde_json::json;

    #[test]
    fn extracts_ingress_and_endpoint_slice_columns_and_ages() {
        let ingress_api = ApiResource {
            group: "networking.k8s.io".into(),
            version: "v1".into(),
            api_version: "networking.k8s.io/v1".into(),
            kind: "Ingress".into(),
            plural: "ingresses".into(),
        };
        assert_eq!(column_specs(&ingress_api).len(), 3);
        let meta = extract_display_meta(
            &ingress_api,
            &json!({
                "metadata": { "creationTimestamp": "2026-11-12T10:00:00Z" },
                "spec": {
                    "tls": [{ "hosts": ["boralabs.it"] }],
                    "rules": [{
                        "host": "boralabs.it",
                        "http": { "paths": [{ "path": "/api", "backend": { "service": { "name": "golfovivo" } } }] }
                    }]
                },
                "status": { "loadBalancer": { "ingress": [{ "ip": "67.207.73.83" }] } }
            }),
        );
        assert_eq!(meta.cells[0], "67.207.73.83");
        assert_eq!(meta.cells[1], "https://boralabs.it/api → golfovivo");

        assert_eq!(parse_rfc3339_utc_secs("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(format_duration_age(45), "45s");
        assert_eq!(format_duration_age(18 * 3_600), "18h");
        assert_eq!(format_duration_age(2 * 86_400 + 2 * 3_600), "2d2h");
        assert_eq!(format_duration_age(19 * 86_400), "19d");
    }
}
