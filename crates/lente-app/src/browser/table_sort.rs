use std::cmp::Ordering;

use lente_kube::{
    helm_inventory::HelmReleaseRevision,
    node_inventory::{NodeReadyState, NodeSummary},
    pods::PodSummary,
    resource_metrics::ResourceMetric,
    resources::{DeploymentSummary, EventSummary, NamespaceSummary, ServiceSummary},
};

use super::resources::{ResourceKind, event_reason, service_address, service_ports};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SortDirection {
    Ascending,
    Descending,
}

impl SortDirection {
    pub(super) fn flip(self) -> Self {
        match self {
            Self::Ascending => Self::Descending,
            Self::Descending => Self::Ascending,
        }
    }

    pub(super) fn apply(self, ordering: Ordering) -> Ordering {
        match self {
            Self::Ascending => ordering,
            Self::Descending => ordering.reverse(),
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Ascending => "ascending",
            Self::Descending => "descending",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TableSort {
    pub(super) column: usize,
    pub(super) direction: SortDirection,
}

impl TableSort {
    pub(super) const fn new(column: usize, direction: SortDirection) -> Self {
        Self { column, direction }
    }

    pub(super) fn default_for(kind: ResourceKind) -> Self {
        match kind {
            // Events default to newest-first (Time column is index 5).
            ResourceKind::Events => Self::new(5, SortDirection::Descending),
            _ => Self::new(0, SortDirection::Ascending),
        }
    }

    pub(super) fn toggle(self, column: usize, default_direction: SortDirection) -> Self {
        if self.column == column {
            Self::new(column, self.direction.flip())
        } else {
            Self::new(column, default_direction)
        }
    }
}

pub(super) fn sort_pods(items: &mut [&PodSummary], sort: TableSort) {
    items.sort_by(|left, right| {
        let primary = match sort.column {
            1 => left.namespace.cmp(&right.namespace),
            2 => left.status.cmp(&right.status),
            3 => left.restarts.cmp(&right.restarts),
            _ => left.name.cmp(&right.name),
        };
        sort.direction
            .apply(primary)
            .then_with(|| left.name.cmp(&right.name))
    });
}

pub(super) fn sort_deployments(items: &mut [&DeploymentSummary], sort: TableSort) {
    items.sort_by(|left, right| {
        let primary = match sort.column {
            1 => left.namespace.cmp(&right.namespace),
            2 => left.ready_replicas.cmp(&right.ready_replicas),
            3 => left.desired_replicas.cmp(&right.desired_replicas),
            4 => left.creation_timestamp.cmp(&right.creation_timestamp),
            5 => left.conditions.cmp(&right.conditions),
            _ => left.name.cmp(&right.name),
        };
        sort.direction
            .apply(primary)
            .then_with(|| left.name.cmp(&right.name))
    });
}

pub(super) fn sort_services(items: &mut [&ServiceSummary], sort: TableSort) {
    items.sort_by(|left, right| {
        let primary = match sort.column {
            1 => left.namespace.cmp(&right.namespace),
            2 => left.service_type.cmp(&right.service_type),
            3 => service_address(left).cmp(service_address(right)),
            4 => service_ports(&left.ports).cmp(&service_ports(&right.ports)),
            5 => left.external_ips.cmp(&right.external_ips),
            6 => left.selector.cmp(&right.selector),
            7 => left.creation_timestamp.cmp(&right.creation_timestamp),
            8 => left.status.cmp(&right.status),
            _ => left.name.cmp(&right.name),
        };
        sort.direction
            .apply(primary)
            .then_with(|| left.name.cmp(&right.name))
    });
}

pub(super) fn sort_namespaces(items: &mut [&NamespaceSummary], sort: TableSort) {
    items.sort_by(|left, right| {
        let primary = match sort.column {
            1 => left.phase.cmp(&right.phase),
            _ => left.name.cmp(&right.name),
        };
        sort.direction
            .apply(primary)
            .then_with(|| left.name.cmp(&right.name))
    });
}

pub(super) fn sort_events(items: &mut [&EventSummary], sort: TableSort) {
    items.sort_by(|left, right| {
        let primary = match sort.column {
            1 => left.namespace.cmp(&right.namespace),
            2 => event_reason(left).cmp(&event_reason(right)),
            3 => (&left.object_kind, &left.object_name)
                .cmp(&(&right.object_kind, &right.object_name)),
            4 => left.message.cmp(&right.message),
            5 => left.time.cmp(&right.time),
            _ => left.name.cmp(&right.name),
        };
        sort.direction
            .apply(primary)
            .then_with(|| left.name.cmp(&right.name))
            .then_with(|| left.namespace.cmp(&right.namespace))
    });
}

fn ready_rank(state: NodeReadyState) -> u8 {
    match state {
        NodeReadyState::Ready => 0,
        NodeReadyState::NotReady => 1,
        NodeReadyState::Unknown => 2,
    }
}

pub(super) fn sort_nodes(items: &mut [&NodeSummary], sort: TableSort) {
    items.sort_by(|left, right| {
        // Node table columns: 0=Name, 1=Readiness, 2=Scheduling, 3=Actions (non-sortable),
        // 4=Kubelet, 5=OS, 6=Architecture, 7=Region, 8=Zone, 9=Node pool.
        let primary = match sort.column {
            1 => ready_rank(left.ready).cmp(&ready_rank(right.ready)),
            2 => left.schedulable.cmp(&right.schedulable),
            4 => left.kubelet_version.cmp(&right.kubelet_version),
            5 => left.operating_system.cmp(&right.operating_system),
            6 => left.architecture.cmp(&right.architecture),
            7 => left.region.cmp(&right.region),
            8 => left.zone.cmp(&right.zone),
            9 => left.node_pool.cmp(&right.node_pool),
            _ => left.name.cmp(&right.name),
        };
        sort.direction
            .apply(primary)
            .then_with(|| left.name.cmp(&right.name))
    });
}

pub(super) fn sort_metrics(items: &mut [&ResourceMetric], sort: TableSort) {
    items.sort_by(|left, right| {
        let primary = match sort.column {
            1 => left.usage.cpu_nanocores.cmp(&right.usage.cpu_nanocores),
            2 => left.usage.memory_bytes.cmp(&right.usage.memory_bytes),
            3 => left.timestamp.cmp(&right.timestamp),
            4 => left.window.cmp(&right.window),
            _ => left.name.cmp(&right.name),
        };
        sort.direction
            .apply(primary)
            .then_with(|| left.name.cmp(&right.name))
    });
}

pub(super) fn sort_secrets<T>(
    items: &mut [&T],
    sort: TableSort,
    fields: impl Fn(&T) -> (&str, &str, &str),
) {
    items.sort_by(|left, right| {
        let (l_name, l_ns, l_created) = fields(left);
        let (r_name, r_ns, r_created) = fields(right);
        let primary = match sort.column {
            1 => l_ns.cmp(r_ns),
            2 => l_created.cmp(r_created),
            _ => l_name.cmp(r_name),
        };
        sort.direction
            .apply(primary)
            .then_with(|| l_name.cmp(r_name))
    });
}

pub(super) fn sort_helm(items: &mut [(&String, &HelmReleaseRevision)], sort: TableSort) {
    items.sort_by(|(l_name, l_rev), (r_name, r_rev)| {
        let primary = match sort.column {
            1 => l_rev.revision.cmp(&r_rev.revision),
            2 => l_rev.status.cmp(r_rev.status),
            _ => l_name.cmp(r_name),
        };
        sort.direction
            .apply(primary)
            .then_with(|| l_name.cmp(r_name))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggling_flips_active_column_and_uses_default_for_new_column() {
        let initial = TableSort::default_for(ResourceKind::Pods);
        assert_eq!(initial, TableSort::new(0, SortDirection::Ascending));

        let flipped = initial.toggle(0, SortDirection::Ascending);
        assert_eq!(flipped, TableSort::new(0, SortDirection::Descending));

        let restarts = flipped.toggle(2, SortDirection::Descending);
        assert_eq!(restarts, TableSort::new(2, SortDirection::Descending));

        let restarts_asc = restarts.toggle(2, SortDirection::Descending);
        assert_eq!(restarts_asc, TableSort::new(2, SortDirection::Ascending));
    }

    #[test]
    fn sorts_pods_by_restarts_and_tie_breaks_by_name() {
        let pods = [
            PodSummary {
                name: "web-b".into(),
                uid: None,
                namespace: "team".into(),
                status: "Running".into(),
                restarts: 5,
            },
            PodSummary {
                name: "web-a".into(),
                uid: None,
                namespace: "team".into(),
                status: "CrashLoopBackOff".into(),
                restarts: 5,
            },
            PodSummary {
                name: "api".into(),
                uid: None,
                namespace: "team".into(),
                status: "Running".into(),
                restarts: 12,
            },
        ];
        let mut refs: Vec<_> = pods.iter().collect();
        sort_pods(&mut refs, TableSort::new(3, SortDirection::Descending));
        assert_eq!(
            refs.iter().map(|pod| pod.name.as_str()).collect::<Vec<_>>(),
            ["api", "web-a", "web-b"]
        );

        sort_pods(&mut refs, TableSort::new(2, SortDirection::Ascending));
        assert_eq!(
            refs.iter().map(|pod| pod.name.as_str()).collect::<Vec<_>>(),
            ["web-a", "api", "web-b"]
        );
    }

    #[test]
    fn sorts_deployments_numerically_and_events_by_time() {
        let deployments = [
            DeploymentSummary {
                name: "small".into(),
                namespace: "team".into(),
                desired_replicas: 2,
                ready_replicas: 2,
                available_replicas: 2,
                ..Default::default()
            },
            DeploymentSummary {
                name: "large".into(),
                namespace: "team".into(),
                desired_replicas: 10,
                ready_replicas: 8,
                available_replicas: 8,
                ..Default::default()
            },
        ];
        let mut refs: Vec<_> = deployments.iter().collect();
        sort_deployments(&mut refs, TableSort::new(3, SortDirection::Descending));
        assert_eq!(
            refs.iter()
                .map(|item| item.name.as_str())
                .collect::<Vec<_>>(),
            ["large", "small"]
        );

        let events = [
            EventSummary {
                name: "e1".into(),
                namespace: "team".into(),
                reason: "Scheduled".into(),
                event_type: "Normal".into(),
                object_name: "api".into(),
                object_kind: "Pod".into(),
                message: "ok".into(),
                time: "2026-11-30T08:00:00Z".into(),
            },
            EventSummary {
                name: "e2".into(),
                namespace: "team".into(),
                reason: "BackOff".into(),
                event_type: "Warning".into(),
                object_name: "api".into(),
                object_kind: "Pod".into(),
                message: "restarting".into(),
                time: "2026-11-30T09:00:00Z".into(),
            },
        ];
        let mut event_refs: Vec<_> = events.iter().collect();
        sort_events(
            &mut event_refs,
            TableSort::default_for(ResourceKind::Events),
        );
        assert_eq!(
            event_refs
                .iter()
                .map(|event| event.name.as_str())
                .collect::<Vec<_>>(),
            ["e2", "e1"]
        );
    }
}
