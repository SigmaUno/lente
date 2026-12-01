# Local release acceptance

This record tracks the Kubernetes and Omarchy checks called out in the [OpenLens parity audit](openlens-parity-audit.md) against the [pinned baseline](openlens-baseline.md). Record a server version as tested only after the corresponding native and disposable-cluster checks pass on that exact version.

## Evidence recorded on 2026-11-30

| Area | Exact version and evidence | Status |
| --- | --- | --- |
| Source and toolchain | Parent working tree at `b41f0b19f79d722879435872301b15ed2d902faa` with integrated local changes. Rust `1.98.0 (88d9e12ae 2026-08-18)`, Cargo `1.98.0 (797e8a9bc 2026-08-05)`, host `x86_64-unknown-linux-gnu`. | Formatting, Clippy and the locked release build passed. All 112 desktop and 184 backend unit tests passed locally. |
| Local desktop packages | Omarchy `4.5.0`, kernel `7.2.15-4-omarchy`, Hyprland package `0.56.2-4`, Wayland `1.26.0-1`, Mesa and Vulkan Intel `1:26.2.5-1`. Portals `1.22.1-2` (desktop), `1.4.1-2` (Hyprland) and `1.15.3-2` (GTK). | Installed versions read locally. The build used locked GPUI Kit `0.6.6` and GPUI Pre `0.3.6`. Current browser, portal and compositor behavior pending. |
| Historical native smoke | Omarchy `4.5.0`, kernel `7.2.15-4-omarchy`, Hyprland `0.56.2`, Intel Lunar Lake with hardware Vulkan. | Native synthetic window, keyboard, clipboard and GTK picker verified at `1091708` on 2026-11-29. [Wayland evidence](gpui-wayland.md). |
| Kubernetes | Local `kubectl v1.37.1` for `linux/amd64` verified with `--client`. Locked `kube 5.2.0` and `k8s-openapi 0.29.0` with schema feature `v1_33`. | In-process fixtures passed. Server version coverage is pending. The schema feature and local CLI version are build and host metadata. |
| Arch package | Existing x86_64 staging and package recipe. | Clean package build, launch, upgrade and removal still need a recorded run. [Arch instructions](../packaging/arch/README.md). |

The source digest was `75284b65cd297a79b8d27990179c284667240e466fb0c216f45396dd3218dc8e`. The lockfile digest was `c728434c0b31f8cbbd9242868ce0332c25cec56e596da982e665d8734ca61693`. Reproduce the headless record from the repository root with cached dependencies. Save the full test output with each run.

```bash
git rev-parse HEAD
{ printf '%s\0' Cargo.toml Cargo.lock rust-toolchain.toml; find crates -type f -print0; } |
  LC_ALL=C sort -z | xargs -0 sha256sum | sha256sum
sha256sum Cargo.lock
rustc -Vv
cargo -V
uname -mr
pacman -Q hyprland wayland mesa vulkan-intel xdg-desktop-portal xdg-desktop-portal-hyprland xdg-desktop-portal-gtk
KUBECONFIG=/dev/null kubectl version --client=true -o yaml
cargo fmt --all -- --check
set -o pipefail
mkdir -p target
CARGO_TARGET_DIR="$PWD/target/acceptance-build" CARGO_PROFILE_TEST_DEBUG=0 \
  cargo test --offline --locked -p lente-kube --lib -p lente --bin lente |& tee "$PWD/target/release-acceptance-tests.txt"
```

The test command selects desktop state tests and backend unit tests, including fake HTTP transports. The separate [loopback Pod integration test](../crates/lente-kube/tests/pods.rs) was outside this run. The current browser, native picker, local Kubernetes servers and hosted CI were outside the run.

| Workflow | Representative passing test paths |
| --- | --- |
| Context and cancellation | `restores_independent_context_choices_until_the_source_changes` and `dropping_request_cancels_in_flight_work` in [browser.rs](../crates/lente-app/src/browser.rs). |
| Deployment logs and export | `live_follow_keeps_healthy_sources_and_closes_the_body_when_the_reader_leaves` and `live_follow_rejects_a_replaced_deployment_before_opening_any_stream` in [deployment_logs.rs](../crates/lente-kube/src/deployment_logs.rs). `clearing_scope_rejects_old_results_and_same_name_source_callbacks` in [logs.rs](../crates/lente-app/src/browser/deployment_panel/logs.rs) and `writes_frozen_combined_output_with_identities_and_preserves_existing_files` in [export.rs](../crates/lente-app/src/browser/deployment_panel/logs/export.rs). |
| Reviewed writes | `sends_a_dry_run_then_applies_only_the_reviewed_request` in [deployment_scale.rs](../crates/lente-kube/src/deployment_scale.rs), `previews_then_applies_the_same_timestamp_and_preconditions` in [deployment_restart.rs](../crates/lente-kube/src/deployment_restart.rs), `dry_runs_and_applies_only_the_reviewed_target_and_policy` in [deployment_delete.rs](../crates/lente-kube/src/deployment_delete.rs), and `preserves_omitted_values_and_applies_the_reviewed_patch_once` in [configmap_edit.rs](../crates/lente-kube/src/configmap_edit.rs). |
| Node scheduling and eviction | `cordons_and_uncordons_with_the_original_uid_and_version` in [node_cordon.rs](../crates/lente-kube/src/node_cordon.rs), `preview_distinguishes_budget_denial_throttling_and_rbac` in [pod_eviction.rs](../crates/lente-kube/src/pod_eviction.rs), `stops_with_partial_results_on_denial_conflict_or_uncertainty` in [drain eviction](../crates/lente-kube/src/node_drain/eviction.rs), and `missing_apply_result_keeps_original_plan_visible_and_locked` in [drain actions](../crates/lente-app/src/browser/node_view/actions/drain.rs). |

## Pending native run on disposable Kubernetes

Run the following from a logged-in Omarchy Wayland session when the native check is scheduled. Follow the [Wayland record](gpui-wayland.md) for compositor, GPU, scaling and picker evidence. Use a local Docker runtime, kind, kubectl and jq. Choose a kind release and an exact preloaded node image that support the `kubeadm.k8s.io/v1beta4` configuration below. Set `LENTE_LAB_NODE_IMAGE` and `LENTE_LAB_LOG_IMAGE` to preloaded digest references for the kind node and a BusyBox image. Record both digests and exact tool versions. [kind auditing](https://kind.sigs.k8s.io/docs/user/auditing/) · [kubeadm v1beta4 configuration](https://kubernetes.io/docs/reference/config-api/kubeadm-config.v1beta4/)

### Prepare the disposable targets

Keep the shell functions and variables for the remaining steps. The unique cluster names, private kubeconfigs and explicit CLI contexts constrain all preparation, observations and cleanup to this lab.

```bash
set -euo pipefail
umask 077
: "${LENTE_LAB_NODE_IMAGE:?Set the preloaded kind node image digest reference}"
: "${LENTE_LAB_LOG_IMAGE:?Set the preloaded BusyBox image digest reference}"
mkdir -p "$PWD/target"
lab=$(mktemp -d "$PWD/target/lente-acceptance.XXXXXXXX")
run_id=$(date +%s)
primary="lente-check-${run_id}-a"
secondary="lente-check-${run_id}-b"
ns=lente-acceptance
image="lente-acceptance/log:${run_id}"
docker image inspect "$LENTE_LAB_NODE_IMAGE" >/dev/null
docker tag "$LENTE_LAB_LOG_IMAGE" "$image"
kind version
mkdir "$lab/audit"
cat > "$lab/audit/policy.yaml" <<'YAML'
apiVersion: audit.k8s.io/v1
kind: Policy
rules:
- level: Metadata
  resources:
  - group: ""
    resources: ["pods/log", "pods/eviction", "nodes", "configmaps"]
  - group: apps
    resources: ["deployments", "deployments/scale"]
- level: None
YAML
cat > "$lab/kind-a.yaml" <<YAML
kind: Cluster
apiVersion: kind.x-k8s.io/v1alpha4
nodes:
- role: control-plane
  extraMounts:
  - hostPath: "$lab/audit"
    containerPath: /var/log/lente-audit
  kubeadmConfigPatches:
  - |
    apiVersion: kubeadm.k8s.io/v1beta4
    kind: ClusterConfiguration
    apiServer:
      extraArgs:
      - name: audit-policy-file
        value: /var/log/lente-audit/policy.yaml
      - name: audit-log-path
        value: /var/log/lente-audit/events.jsonl
      - name: audit-log-maxsize
        value: "10"
      - name: audit-log-maxbackup
        value: "1"
      extraVolumes:
      - name: lente-audit
        hostPath: /var/log/lente-audit
        mountPath: /var/log/lente-audit
        pathType: Directory
- role: worker
YAML
kind create cluster --name "$primary" --image "$LENTE_LAB_NODE_IMAGE" --config "$lab/kind-a.yaml" --kubeconfig "$lab/a.yaml" --wait 120s
kind create cluster --name "$secondary" --image "$LENTE_LAB_NODE_IMAGE" --kubeconfig "$lab/b.yaml" --wait 120s
a() { kubectl --kubeconfig "$lab/a.yaml" --context "kind-$primary" "$@"; }
b() { kubectl --kubeconfig "$lab/b.yaml" --context "kind-$secondary" "$@"; }
a get --raw /version > "$lab/server-a.json"
b get --raw /version > "$lab/server-b.json"
for cluster in "$primary" "$secondary"; do
  kind load docker-image "$image" --name "$cluster"
done
for client in a b; do
  "$client" create namespace "$ns"
  "$client" create namespace "${ns}-alt"
  "$client" config set-context --current --namespace "$ns"
done

seed() {
  local client=$1 name=$2 marker=$3 replicas=$4
  local node_selector=${5:-'{}'}
  "$client" -n "$ns" apply -f - <<YAML
apiVersion: apps/v1
kind: Deployment
metadata:
  name: $name
spec:
  replicas: $replicas
  selector:
    matchLabels:
      app: $name
  template:
    metadata:
      labels:
        app: $name
    spec:
      nodeSelector: $node_selector
      containers:
      - name: app
        image: $image
        imagePullPolicy: Never
        command: [sh, -c]
        args: ['while true; do echo "$marker \$HOSTNAME"; sleep 1; done']
YAML
  "$client" -n "$ns" rollout status "deployment/$name" --timeout=120s
}
seed a log-sample CLUSTER-A 2
seed b log-sample CLUSTER-B 2
seed a change-target MUTATION-FIXTURE-A 1
seed b change-target MUTATION-FIXTURE-B 1
a -n "$ns" create configmap edit-target --from-literal=keep=original --from-literal=change=before

permitted_pod=$(a -n "$ns" get pods -l app=log-sample -o jsonpath='{.items[0].metadata.name}')
a -n "$ns" create serviceaccount acceptance-reader
a -n "$ns" create role acceptance-read --verb=get,list,watch --resource=pods,deployments.apps,replicasets.apps,configmaps
a -n "$ns" create role acceptance-scale-read --verb=get --resource=deployments.apps/scale
a -n "$ns" create role acceptance-log --verb=get --resource=pods/log --resource-name="$permitted_pod"
for role in acceptance-read acceptance-scale-read acceptance-log; do
  a -n "$ns" create rolebinding "$role" --role="$role" --serviceaccount="$ns:acceptance-reader"
done
KUBECONFIG="$lab/a.yaml:$lab/b.yaml" kubectl config view --raw --flatten > "$lab/desktop.yaml"
kubectl --kubeconfig "$lab/desktop.yaml" config set-credentials acceptance-reader \
  --token="$(a -n "$ns" create token acceptance-reader)"
kubectl --kubeconfig "$lab/desktop.yaml" config set-context acceptance-restricted \
  --cluster="kind-$primary" --user=acceptance-reader --namespace="$ns"
```

From the same source, build `cargo build --offline --locked --release -p lente` and open the regular browser with `env -u DISPLAY XDG_CONFIG_HOME="$lab/config" KUBECONFIG="$lab/desktop.yaml" target/release/lente`. Confirm the window's app ID and `xwayland: false` using the Wayland record. Keep the lab credentials private. Evidence can include redacted identities, stages, status codes and durations.

### Context isolation and workload log teardown

1. **Context isolation.** In A, set the alternate namespace, visit Applications and enter a search filter. In B, visit Deployments in the default namespace and enter a different filter. Switch back and forth via the context picker or hotbar. Verify each context restores its own resource tab, namespace and search. Pin both contexts and choose **Remember pins**. Relaunch with the same `XDG_CONFIG_HOME` and unchanged `desktop.yaml` to check the pins. Clear the remembered pins and relaunch once more to confirm the saved set is gone. Reset A to the default namespace and clear both filters. Both contexts show a Deployment named `log-sample`. For each context use `get deployment log-sample -o json` and `get pods -l app=log-sample -o json` with `a -n "$ns"` or `b -n "$ns"` to record distinct Deployment and Pod UIDs.
2. **Follow and cancel.** On A, select two sources from `log-sample`, start **Follow live** and verify both emit `CLUSTER-A`. Confirm that **Stop following** retains the captured lines. Start again and repeat separately for a source toggle, leaving Logs and switching to B. Verify the old pane receives no more lines, no automatic follow opens on B, and a new explicit follow on B emits only `CLUSTER-B`. Verify the snapshot and combined modes still show their own captured results.
3. **Verify server teardown.** Read the primary control-plane audit evidence with the filter below. For each follow, record the request and completion stages using its audit ID. Expect each canceled request to complete promptly after the UI action and no replacement request until a new explicit follow. Record observed elapsed time. A blank pane alone does not demonstrate server teardown.
4. **RBAC.** Switch to `acceptance-restricted`, select the permitted Pod and the other Pod under the same Deployment, and start follow. The other Pod should report `pods/log` denial while the allowed source continues. Confirm HTTP 403 for the denied request and completion of the allowed request after canceling. Run a snapshot of the same two sources and check the error remains attached to the denied source. Export visible output and verify the selected scope, source labels and error. Try an existing file and confirm its original bytes.

```bash
docker exec "${primary}-control-plane" cat /var/log/lente-audit/events.jsonl |
  jq -r --arg ns "$ns" '
    select(.objectRef.namespace == $ns and .objectRef.subresource == "log"
      and (.requestURI | contains("follow=true")))
    | [.auditID, .stage, .user.username, .objectRef.name, .responseStatus.code, .stageTimestamp] | @tsv'
```

### Reviewed writes on A only

Use the admin context for writes unless a step calls for the restricted context. Before each preview, record target name, namespace, UID, resourceVersion and the relevant data or spec from the CLI. After preview, read the same fields and confirm the requested change is absent. After explicit confirmation, read back the outcome. Keep server audit IDs and status codes for dry runs and writes. Controller status may advance resourceVersion during review, so use fresh stable fixtures for the success cases.

| Check | Procedure and expected result |
| --- | --- |
| Scale and scope | In Deployment **Actions**, preview scaling `change-target` from one to two. Confirm A still reports one and B is unaffected. Switch to B and back before confirming. The old review should be gone. Repeat on A, confirm once and verify two replicas. Create another review, then run `a -n "$ns" scale deployment/change-target --replicas=3` before confirming. Expect a conflict and three replicas. Repeat the preview as `acceptance-restricted` and expect a write permission error with the live count unchanged. |
| Rollout restart | Preview restart on `change-target`. Verify the Pod-template `kubectl.kubernetes.io/restartedAt` value only changes after explicit confirmation. Wait for rollout completion and confirm a new owned Pod UID. |
| ConfigMap | Open `edit-target` from API Resources and review changing only `data.change`. Before applying, patch `data.keep` externally with `a -n "$ns" patch configmap edit-target --type=merge -p '{"data":{"keep":"changed"}}'`. The stale review should conflict and leave `data.change` unchanged. Reopen and apply a fresh review. Verify both fields. |
| Delete | Preview deleting `change-target` with foreground propagation. Verify the original UID remains before confirmation. Confirm once. Record separately when Kubernetes accepts the delete and when a subsequent read confirms the object is gone. B's same-name Deployment should retain its original UID and replica count. |
| Pod eviction | After preparing the worker fixture, preview direct eviction of the ready Pod owned by `z-pdb`. Expect a PDB denial and confirm the same Pod UID remains. |
| Cordon and drain | Prepare the worker fixture below. Verify drain review requires an already-cordoned Node. Preview and then confirm cordon in **Nodes**. Review drain and compare exact eligible and blocked Pods to the CLI. Confirm once. Expect the `a-eligible` Pod to be accepted, the `z-pdb` Pod to remain after PDB denial, and the unmanaged resident to remain blocked. Check audit stages and the Pod list. Preview and confirm uncordon when finished. |

Prepare drain after the log checks and before cordoning. Keep the worker list and PDB status with the run. Confirm that only the two controlled fixture Pods are eligible before applying.

```bash
worker="$primary-worker"
a get node "$worker" -o name
a -n "$ns" delete deployment log-sample --cascade=foreground --wait
a label node "$worker" lente-acceptance-drain=target
seed a a-eligible DRAIN-ELIGIBLE 1 '{lente-acceptance-drain: target}'
seed a z-pdb DRAIN-PROTECTED 1 '{lente-acceptance-drain: target}'
a -n "$ns" run unmanaged --restart=Never --image="$image" --image-pull-policy=Never \
  --overrides="{\"spec\":{\"nodeName\":\"$worker\"}}" --command -- sh -c 'sleep 3600'
a -n "$ns" create poddisruptionbudget protect-one --selector=app=z-pdb --min-available=1
a -n "$ns" wait poddisruptionbudget/protect-one --for=jsonpath='{.status.disruptionsAllowed}'=0 --timeout=60s
a get pods -A --field-selector "spec.nodeName=$worker" -o wide
```

The uncertain-apply path remains fixture evidence until a controlled local transport failure reproduces it. If native execution does report uncertainty, capture the UI state and reconcile the affected UID or spec with a fresh read before trying another change.

### Record and clean up

Record each result with date, source and lock digests, kind and kubectl versions, node image digest, exact server versions, client identity, desktop versions and an evidence path. Use **passed**, **failed** or **not exercised** per step. Repeat for each candidate Kubernetes version before making a support claim. Keep the earlier synthetic-window and current native browser results separate. Clean up only the two clusters created for this run.

```bash
kind delete cluster --name "$primary" --kubeconfig "$lab/a.yaml"
kind delete cluster --name "$secondary" --kubeconfig "$lab/b.yaml"
```
