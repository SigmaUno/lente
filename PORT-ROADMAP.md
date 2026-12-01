# Lente OpenLens port roadmap

Lente is a free, open-source Kubernetes workbench for Omarchy, built in Rust with GPUI. Its first release should let an operator choose a kubeconfig context, find a failing pod, inspect its events and logs, and optionally get a local AI explanation tied to that evidence. The workbench should operate without an account, a model, or a hosted Lente service.

## Source baseline and port strategy

Pin the behavior reference to `yashGoyal40/openlens@2ee91e9`. It is eight commits ahead of `lensapp/lens:master@f1a960f`. The source audit found an npm monorepo with an Electron main/renderer boundary, React and MobX UI, dependency injection via Ogre Tools, Kubernetes client and proxy code, a Monaco editor, xterm and node-pty, Prometheus and metrics integrations, and Electron packaging. The revival adds Gateway API, DRA, admission policies, GitOps, Trivy, OpenCost, metrics-server charts, and newer troubleshooting workflows. The fork's README calls for Node 20 and reports testing on Apple Silicon macOS, while the application manifest declares Node 16. Treat reproduction of the old app as a reference investigation, independent of the Rust build. [Pinned diff](https://github.com/yashGoyal40/openlens/compare/f1a960fd785b62a118acd8b1525d879f39917e21...2ee91e92921953366283bc427dc5db39dd425b8b) · [App manifest](https://github.com/yashGoyal40/openlens/blob/2ee91e92921953366283bc427dc5db39dd425b8b/open-lens/package.json) · [Fork README](https://github.com/yashGoyal40/openlens/blob/2ee91e92921953366283bc427dc5db39dd425b8b/README.md)

Use the fork's public workflows, API behavior, and tests as references. Implement a new Cargo workspace on Lente's main branch with original branding and layout. Recommend MIT for Lente's own code. Retain provenance and required notices for any reused material, track dependency and asset licenses, and review the upstream `docs/` files separately under CC BY-SA 4.0. The starting repository is empty. The roadmap assumes an upstream reference pinned by commit, with any decision to retain the Electron history in Lente tracked in the first ticket. [Upstream license](https://github.com/yashGoyal40/openlens/blob/2ee91e92921953366283bc427dc5db39dd425b8b/LICENSE)

| OpenLens source area | Lente implementation | Target |
| --- | --- | --- |
| Electron main/renderer, React, MobX, routing, catalog, tabs and hotbar | GPUI window and entities, keyboard command palette, virtualized tables, in-process state updates, native preferences | Foundation and alpha |
| Kubernetes client, credential handling, API routing, resource stores and watches | `kube-rs`, `k8s-openapi`, Tokio, context-scoped clients, lazy shared watches, typed snapshots, discovery for generic resources | Alpha and resource coverage |
| Kubernetes views, details, logs and workbench dock | Resource adapters, owner and event relationships, log streams, virtualized log pane and native details | Alpha and operator workflows |
| Monaco, xterm and node-pty | Read-only YAML initially, then a native editor and explicit Kubernetes exec/attach and port-forward sessions | Operator workflows |
| Chart.js, Prometheus and metrics-server | Metrics API and bounded local samples first, optional Prometheus, kubelet volume data with explicit capability checks | Operator workflows and integrations |
| CRDs, Gateway API, DRA, admission, Argo CD, Flux, Trivy and OpenCost | Discovery-driven views and dedicated adapters over public APIs, with features enabled where installed and permitted | Operator workflows and integrations |
| Electron installer, updates and Lens extensions | Arch package first, optional additional platforms and an explicit extension decision | Alpha and parity review |
| Features new to Lente | Live Omarchy theming, contextual AI with an evidence preview, local-model operation, and reproducible release checks | Alpha |

## Architecture and release gates

- **UI and desktop.** Keep GPUI entities and actions in the application layer. Validate the current GPUI and Longbridge GPUI Kit pairing on real Omarchy/Wayland and pin the working revision, features, and Rust toolchain. Use a native window, desktop entry, consistent Wayland app ID, keyboard navigation, and portal-based file dialogs where applicable. [GPUI](https://github.com/zed-industries/zed/tree/main/crates/gpui) · [GPUI Kit](https://github.com/longbridge/gpui-kit)
- **Cluster backend.** Keep GPUI types out of the Kubernetes library. Tokio owns clients, discovery, watches, and streams. Pass commands and immutable, bounded snapshots across the UI boundary. Key requests and caches by kubeconfig context identity, resource kind, scope, and selectors. Cancel or discard stale responses on context switch. Include context, namespace, resource identity, and operation in every request. [kube-rs watcher](https://docs.rs/kube/latest/kube/runtime/watcher/index.html) · [Kubernetes API concepts](https://kubernetes.io/docs/reference/using-api/api-concepts/)
- **Configuration and identity.** Read the normal kubeconfig sources, respect existing cluster authorization, and distinguish kubeconfig exec helpers used for authentication from interactive shell sessions into pods. Persist non-sensitive preferences using XDG paths. Keep the selected context visible and keep AI request assembly outside the cluster client. [Kubeconfig merging](https://kubernetes.io/docs/tasks/access-application-cluster/configure-access-multiple-clusters/) · [Kubeconfig exec schema](https://kubernetes.io/docs/reference/config-api/kubeconfig.v1/)
- **AI.** Start with a local model through Ollama. A user action assembles bounded, reviewable context from the selected workload, events and log lines. Use stable evidence IDs and expose missing evidence or model failures. Put model suggestions in the UI for the operator to assess. Test evidence isolation, redaction, and adversarial text in logs with a deterministic mock provider. [Ollama API](https://docs.ollama.com/api/introduction)
- **Foundation gate.** A pinned Cargo build opens a GPUI window on Omarchy, survives a live theme change, and runs CI on a clean runner.
- **Alpha gate.** An Arch package opens from the launcher. A keyboard-driven walkthrough covers a healthy pod and a crashing pod on a disposable cluster, including events, live and previous logs, and an optional AI explanation. The walkthrough also passes with a namespace-scoped identity and with the model unavailable. Cluster operations in alpha are read-only.
- **Operator workflows gate.** Support discovery and the remaining core resource views, provide useful metrics when available, and test every write or session against restricted identities and failure cases.
- **Parity gate.** Document what shipped and what is intentionally deferred across the pinned fork's feature set. Optional integrations must tolerate absent APIs and RBAC restrictions. Publish the supported Kubernetes and desktop matrix after validating it.

## GitHub issue backlog

Each numbered heading is a proposed GitHub issue. The numbers are roadmap references. The roadmap tracking issue should link the published tickets and their release gates.

### Foundation

#### 01 Pin the OpenLens baseline and establish provenance

Map the pinned fork's workflows, API calls, tests and extension points to Lente. Record the source commit and the initial decision about retaining the old Git history or keeping a reference remote. Prepare Lente licensing, third-party notices, and original app identity. Check whether selected reference workflows can be reproduced in an isolated environment despite the conflicting Node requirements.

**Acceptance**

- The feature matrix covers inherited and revival features, with an implementation stage or explicit parity decision for each.
- Reused snippets, assets, and fixtures have recorded origin and license. The source reference is reproducible by commit.

#### 02 Prove GPUI and GPUI Kit on Omarchy Wayland

Depends on 01. Verify a minimal window with virtualization, keyboard focus and shortcuts, a log-like view, clipboard, and a file picker. Test one GPU configuration on Omarchy and document graphics and system dependencies, dependency pins, and the minimum Rust toolchain.

**Acceptance**

- A clean checkout builds and launches natively on the target Wayland session.
- A large synthetic list remains responsive when scrolled and updated. Record the fixture size, hardware and measurements as a baseline.
- The dependency tree resolves one compatible GPUI implementation and required license notices are identified.

#### 03 Build the Cargo workspace and release checks

Depends on 02. Create an app crate and Kubernetes library, with independent theme and model boundaries. Define dependency direction, error reporting, and cancellation conventions. Commit the lockfile and run formatting, Clippy, tests and a release build in CI. Add license and dependency checks appropriate to the pinned graph.

**Acceptance**

- The non-GPUI backend tests run on a headless runner.
- A clean Linux runner builds the locked desktop artifact and reports actionable failures.

#### 04 Implement the native shell and live Omarchy theme

Depends on 03. Build native navigation, command palette, shortcut help, tabs, detail panels, and status area. Read `~/.local/state/omarchy/current/theme/colors.toml`, with a fallback palette on other desktops. Re-arm the watcher on path or symlink replacement, map light and dark mode, and use effective Hyprland rounding where available. Read Omarchy settings as inputs and keep app preferences in Lente's own XDG paths.

**Acceptance**

- Switching between light and dark Omarchy themes updates the open window without restarting it.
- Missing files and transient malformed colors preserve a usable palette, and keyboard navigation works across all primary panes. [Omarchy theming](https://github.com/omacom/omarchy/blob/quattro/docs/theming.md)

### Read-only alpha

#### 05 Load trusted kubeconfigs and manage context sessions

Depends on 03. Support the default kubeconfig, the `KUBECONFIG` merge order and explicit file selection. Implement context selection, namespace defaults, CA/TLS handling and credential refresh. Make imported exec credential configuration explicit before Lente invokes it, and give useful feedback for unavailable helpers or interactive login requirements.

**Acceptance**

- Fixtures exercise merged configs, conflicting names, relative certificate paths, TLS failures, token expiry and exec helpers.
- Switching contexts keeps the original kubeconfig intact and cancels or isolates previous-session requests.

#### 06 Add resource discovery, bounded watches and scoped caches

Depends on 05. Use Kubernetes discovery and typed built-ins where appropriate. Share watches among subscribers of the same context and scope. Implement initial snapshot, reconnect/backoff, relist, cancellation, stale-state display and namespace-scoped fallback where permitted.

**Acceptance**

- A disposable cluster or test server exercises add/update/delete, expired watch versions, disconnect, and RBAC denial.
- Switching context during a watch or delayed request never displays stale objects from the prior context. Resource and event queues are bounded.

#### 07 Build the resource browser and workload details

Depends on 04 and 06. Ship Pods, Deployments, Services, Namespaces and Events with a context and namespace picker, search, sorting, resource details and read-only YAML. Connect deployments to replica sets and pods; connect events to the corresponding object identity.

**Acceptance**

- The keyboard can navigate from a Deployment to a failing Pod, its status, and related events.
- Restricted namespaces, absent resources, loading and disconnected states are distinguishable. Context and namespace stay visible.

#### 08 Implement streaming pod logs and previous-container logs

Depends on 07. Resolve container choice for multi-container pods, init containers and restarts. Add live follow, previous logs, timestamps, search, pause/scrollback, and clear reconnect or termination state. Bound buffered lines and close streams when the tab or context closes.

**Acceptance**

- A crashing fixture exposes its previous logs and a healthy multi-container fixture supports container switching.
- Sustained output remains navigable and context switching stops prior-context output from entering the active pane.

#### 09 Assemble bounded AI evidence with a preview

Depends on 07 and 08. Build a typed evidence snapshot that uses selected pod status, owner, recent events and user-selected log lines. Exclude secret objects and credentials from collection, apply best-effort redaction to textual data, and show precisely what will be sent. Treat object annotations, events and logs as untrusted input.

**Acceptance**

- Tests cover status, context isolation, bounded size, sensitive patterns, and instruction-like text embedded in logs.
- The user can remove log excerpts from the preview, and requests refer to the selected context and resource identity.

#### 10 Ship local AI explanations with evidence references

Depends on 09. Implement a cancellable streaming Ollama adapter, local endpoint and model selection, and the **Explain this pod** action. Request a diagnosis, evidence references and suggested follow-up checks. Verify evidence IDs against the submitted snapshot before rendering links. Run a deterministic provider in CI and make model unavailability visible.

**Acceptance**

- A fixture produces an explanation with links to the exact event or log excerpts sent.
- Missing model, timeout, cancellation and malformed responses leave the workbench usable.
- AI results display optional advice and do not execute commands or mutate cluster resources.

#### 11 Build a repeatable troubleshooting acceptance suite

Depends on 06 through 10. Create disposable cluster fixtures for a healthy app, a crashing pod, a failing rollout, a multi-container pod, a namespace-scoped role and an unavailable optional API. Use backend integration tests and GPUI interaction tests where supported, plus an Omarchy Wayland smoke run.

**Acceptance**

- A repeatable, credential-free fixture reproduces the alpha walkthrough with AI enabled and disabled.
- The suite verifies visible failures, cancellation, resource scoping and no cluster mutations in the alpha workflow.

#### 12 Package and publish the Omarchy alpha

Depends on 04 and 11. Build an Arch PKGBUILD with a `lente` binary, desktop entry and original icon. Produce checksums and license notices. Document start-up, kubeconfig authentication, local model setup, known limits and a bug-report workflow. Run a clean install, launch, upgrade and uninstall check.

**Acceptance**

- The app launches from the Omarchy launcher under the expected app ID and follows the active palette after an in-session theme change.
- Release artifacts install on a clean target, pass the alpha walkthrough, and include dependency notices and checksums.

### Operator workflows

#### 13 Expand built-in resources and generic custom-resource browsing

Depends on 06 and 07. Add StatefulSets, DaemonSets, ReplicaSets, Jobs, CronJobs, Nodes, ConfigMaps, networking, storage, autoscaling and RBAC views. Provide discovery-driven generic views for unfamiliar custom resources. Add cron schedule/time-zone and job history, and distinguish supported node metadata from missing labels. Design Secret browsing explicitly around metadata and permissions.

**Acceptance**

- Scope, served API version and identity are correct for built-in and dynamically discovered namespaced and cluster-scoped resources.
- Missing APIs and forbidden resources have individual states. Secret payloads are excluded from default browsing and AI context.

#### 14 Add application grouping, workload logs and exports

Depends on 08 and 13. Group related resources by Kubernetes application labels, with owner-based navigation where labels are incomplete. Aggregate workload or multi-container logs with source attribution and bounded buffering. Add safe CSV and log exports through a native file picker.

**Acceptance**

- The app separates identically named resources in different namespaces and attributes each aggregated log line to its source.
- Exports include the intended filtered data and handle CSV quoting and spreadsheet formula prefixes.

#### 15 Add live resource metrics and optional history sources

Depends on 13. Discover the resource Metrics API, parse Kubernetes CPU and memory quantities, and display timestamps, freshness and appropriate denominators. Use bounded in-memory samples for charts. Add optional Prometheus history and capability-gated kubelet storage data for PVC usage. Keep provider semantics clear in chart labels.

**Acceptance**

- Fixtures cover quantity conversion, missing samples, restarts, stale timestamps, optional providers and permission failures.
- The UI distinguishes resource usage from requests, limits and capacity, and shows the source and available history. [Kubernetes metrics pipeline](https://kubernetes.io/docs/tasks/debug/debug-cluster/resource-metrics-pipeline/)

#### 16 Add reviewed resource edits and the mutation framework

Depends on 13. Add a GPUI YAML editor, parse errors, diff preview, and Kubernetes server dry-run where supported. Define how updates handle conflicts and resource identity. Use dedicated flows for scale, restart and delete. Require explicit target review and enforce existing cluster permissions.

**Acceptance**

- Tests cover invalid YAML, forbidden operations, conflicts, disappearing resources and context changes during review.
- The executed request is bound to the reviewed cluster, namespace, object identity and operation. Failed requests report failure accurately.

#### 17 Add interactive pod sessions and port forwarding

Depends on 08 and 13. Evaluate terminal rendering and direct kube-rs streaming for container exec and attach. Implement resize, UTF-8, stream cleanup, exit status and localhost port forwarding. Identify the target in the tab and keep sessions separate from the AI interface.

**Acceptance**

- Test RBAC failure, resize, reconnect behavior, port collision and tab closure on a disposable cluster.
- Closing a session or switching away from its context follows a documented lifecycle and releases the sockets it owns.

#### 18 Add node maintenance and workload actions

Depends on 16 and 17. Add eligible pod eviction and node cordon/uncordon. Investigate drain semantics, PodDisruptionBudgets, system pods, daemonsets and partial failure before implementing a drain workflow with a target-specific preview. Review the privileges and operational need for node shell as part of the parity decision.

**Acceptance**

- The UI reports the exact outcomes of allowed, denied, blocked and partially completed maintenance operations.
- Fixture tests cover PodDisruptionBudget restrictions and protected workloads.

### Integration parity and release maturity

#### 19 Add Gateway API, DRA and admission policy views

Depends on 13. Provide dedicated columns, status and relationships for GatewayClasses, Gateways, supported routes, reference grants and backend TLS policies. Add ResourceClaims, ResourceClaimTemplates, DeviceClasses and ResourceSlices, plus validating and mutating admission policies and bindings.

**Acceptance**

- Views discover served versions, account for feature gates and CRD availability, and surface conditions such as unresolved references where provided by the API.
- Clusters without these APIs still support ordinary resource browsing.

#### 20 Add Helm, Argo CD and Flux workflows

Depends on 13. Start with Helm releases and history, Argo CD applications, application sets and projects, and Flux Kustomizations, HelmReleases and source objects. Model health and dependency relationships using public APIs. Gate operator-initiated Helm, sync or reconcile actions on an explicit action design and the reviewed mutation framework in 16.

**Acceptance**

- Fixtures cover healthy, stalled, missing-source and unauthorized cases, including absent optional CRDs.
- Credentials, chart values, and release data receive deliberate handling before they can enter logs or AI context.

#### 21 Add Trivy report and OpenCost views

Depends on 13 and 15. Read Trivy Operator reports and group findings by workload, report type and severity. Add OpenCost namespace allocations with a user-configured source and time window. Display missing data, stale reports and access failure explicitly.

**Acceptance**

- Fixtures cover missing permissions and integrations, workload-to-report links, and unit and time-window labeling for costs.
- Audit and secret findings use minimal summaries by default and are excluded from AI context by default.

#### 22 Evaluate opt-in model providers and diagnosis quality

Depends on 10 and 11. Compare local models on explain-pod fixtures and document practical compute requirements. Design optional remote providers with user-visible endpoint, per-request data preview, system keyring storage for credentials and explicit permission to submit remote data. Add evaluation for crash loops, failed image pulls, scheduling failures and denied requests.

**Acceptance**

- Diagnostic quality and evidence-link accuracy are measured against known fixtures.
- The local provider remains usable independently. Remote request payloads, error handling and credential storage have dedicated tests.

#### 23 Improve accessibility, localization and support diagnostics

Depends on 04, 07 and 12. Audit keyboard focus, contrast, scaling and screen reader behavior on the target Linux desktop. Add language loading and fallback from Omarchy preferences, localization-ready messages, plural forms and date formatting. Provide user-invoked support diagnostics with a reviewed, sanitized preview.

**Acceptance**

- A keyboard-only workflow passes with both light and dark themes and one longer translated locale. Document GPUI accessibility gaps and workarounds supported by testing.
- The diagnostics export omits kubeconfig credentials, Secrets, model prompts and log contents unless the user explicitly chooses relevant sanitized excerpts.

#### 24 Verify parity, platform support and extension direction

Depends on 12 through 23. Reconcile the shipped app against the pinned fork's behavior matrix, including sidebar and hotbar workflows, keyboard commands, multi-cluster UX, metrics, admin actions, integrations, extensions, and persisted preferences. Publish a tested Kubernetes and Linux support matrix. Evaluate macOS and Windows builds and extension use cases against maintenance cost and demand.

**Acceptance**

- Each baseline feature is documented as shipped, deferred or replaced by a supported workflow, with a follow-up issue for each accepted gap.
- Release documentation covers tested configurations, upgrade behavior, known limits and a contribution workflow. Record the decision on native extension support independently of compatibility with Lens's JavaScript extension runtime.
