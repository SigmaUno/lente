# OpenLens behavior baseline

[Lente issue #2](https://github.com/SigmaUno/lente/issues/2) pins the reference to [`yashGoyal40/openlens@2ee91e92921953366283bc427dc5db39dd425b8b`](https://github.com/yashGoyal40/openlens/tree/2ee91e92921953366283bc427dc5db39dd425b8b). Its [diff from the last open-source Lens baseline](https://github.com/yashGoyal40/openlens/compare/f1a960fd785b62a118acd8b1525d879f39917e21...2ee91e92921953366283bc427dc5db39dd425b8b) is eight commits. Lente starts with its own Git history. Keep the Electron history in an independent reference checkout.

```sh
git clone --no-checkout https://github.com/yashGoyal40/openlens.git openlens-reference
git -C openlens-reference checkout --detach 2ee91e92921953366283bc427dc5db39dd425b8b
git -C openlens-reference rev-parse HEAD
```

## Feature map

Source paths below are relative to `packages/core/src/` unless shown as `open-lens/` or `packages/`. Test names identify behavior to reproduce using Lente-owned fixtures. Issue numbers are GitHub issue numbers.

| OpenLens workflow | Pinned source and behavior to check | Lente delivery |
| --- | --- | --- |
| Native window, navigator, workspace tabs, hotbar, keyboard shortcuts, and preferences | `features/cluster/navigator.test.tsx`, `features/view-tabs/view-tabs.test.tsx`, `features/command-pallet/keyboard-shortcuts.test.tsx`, and `open-lens/integration/__tests__/app-preferences.tests.ts`. Check keyboard navigation, tab state, and the active cluster. | [#3](https://github.com/SigmaUno/lente/issues/3) GPUI spike, [#4](https://github.com/SigmaUno/lente/issues/4) workspace, [#5](https://github.com/SigmaUno/lente/issues/5) native shell and live Omarchy theme. Review hotbar and multi-cluster UX in [#25](https://github.com/SigmaUno/lente/issues/25). |
| Kubeconfig import, context switching, credentials, and proxy | `main/__test__/kubeconfig-manager.test.ts`, `main/catalog-sources/__test__/kubeconfig-sync.test.ts`, `main/__test__/kube-auth-proxy.test.ts`. Compare context ingestion and kubeconfig updates. Use context-scoped Kubernetes clients and preserve exec credential handling. | [#6](https://github.com/SigmaUno/lente/issues/6), alpha. |
| Discovery, list/watch, and custom-resource navigation | `common/k8s-api/__tests__/api-manager.test.ts`, `renderer/kube-watch-api/kube-watch-api.ts`, `features/cluster/custom-resources-in-sidebar.test.tsx`. Discover `/api` and `/apis`, then list and watch the resolved resource in the correct scope. | [#7](https://github.com/SigmaUno/lente/issues/7) alpha watches, [#14](https://github.com/SigmaUno/lente/issues/14) generic CRDs and broader built-ins. |
| Pod and workload details, namespaces, services, events, and YAML | `features/cluster/workloads/pods.test.tsx`, `open-lens/integration/__tests__/cluster-pages.tests.ts`, `packages/utility-features/kube-api/src/endpoints/`. Use core `v1` and `apps/v1` resources and follow owner and event references by object identity. | [#8](https://github.com/SigmaUno/lente/issues/8), alpha. |
| Live, previous, and multi-container logs | `packages/utility-features/kube-api/src/endpoints/pod.api.ts` calls the pod `/log` subresource. `renderer/components/dock/logs/__test__/log-store.test.ts` covers previous logs and query options. `container-logs.test.ts` in that directory covers merging and timestamp order. | [#9](https://github.com/SigmaUno/lente/issues/9) alpha pod logs, [#15](https://github.com/SigmaUno/lente/issues/15) aggregate workload logs. |
| Application grouping, workload lists, and CSV | `features/applications/renderer/applications.test.ts`, `features/table-export/renderer/to-csv.test.ts`, and `renderer/components/nodes/node-pool.test.ts`. Group by application labels within namespace and preserve source identity. Check CSV quoting, node labels, cron time zones, and job history. | [#14](https://github.com/SigmaUno/lente/issues/14) resource coverage, [#15](https://github.com/SigmaUno/lente/issues/15) grouping and exports. |
| Cluster overview, CPU and memory history, and PVC usage | `features/cluster/workload-overview.test.tsx`, `renderer/components/nodes/request-node-usage.test.ts`, and `renderer/components/workloads-pods/usage-history/pod-usage-history.test.ts`. The fork reads `metrics.k8s.io/v1beta1`, can use Prometheus, and queries `/api/v1/nodes/{name}/proxy/stats/summary` for volume usage. | [#16](https://github.com/SigmaUno/lente/issues/16), operator workflows. |
| YAML editing, scale, restart, delete, exec, attach, port forward, and node maintenance | `renderer/components/dock/edit-resource/`, `main/routes/port-forward/functionality/port-forward.ts`, and `features/kube-object-actions/renderer/kubectl-commands.test.ts`. Map the UI to Kubernetes patch/delete and the `scale`, `exec`, `attach`, `portforward`, and `eviction` subresources where appropriate. | [#17](https://github.com/SigmaUno/lente/issues/17) reviewed writes, [#18](https://github.com/SigmaUno/lente/issues/18) sessions, [#19](https://github.com/SigmaUno/lente/issues/19) node maintenance and node-shell decision. |
| Gateway API, DRA, and admission policies | `features/gateway-api/gateway-api.test.tsx`, `features/dynamic-resource-allocation/dynamic-resource-allocation.test.tsx`, `features/admission-policies/admission-policies.test.tsx`. Discover served versions under `gateway.networking.k8s.io`, `resource.k8s.io`, and `admissionregistration.k8s.io`. | [#20](https://github.com/SigmaUno/lente/issues/20), integrations. |
| Helm releases, Argo CD, and Flux | `main/routes/helm/`, `features/helm-releases/showing-details-for-helm-release.test.ts`, `features/gitops/argo-cd/argo-cd.test.tsx`, and `features/gitops/flux/flux.test.tsx`. Read release history, discover `argoproj.io` and Flux Toolkit resources, and handle missing APIs and permissions. | [#21](https://github.com/SigmaUno/lente/issues/21), integrations. |
| Trivy and OpenCost | `features/security-center/security-center.test.tsx` covers the `aquasecurity.github.io` reports. `features/cost-monitoring/cost-monitoring.test.tsx` covers namespace allocations obtained from OpenCost’s `/allocation/compute` through the Kubernetes service proxy. | [#22](https://github.com/SigmaUno/lente/issues/22), integrations. |
| Electron packaging and updates | `open-lens/package.json` defines packaging and bundled binaries. `features/application-update/` covers update flows. | [#13](https://github.com/SigmaUno/lente/issues/13) Arch packaging and package-manager upgrades. [#25](https://github.com/SigmaUno/lente/issues/25) reviews other platforms. |
| Lens extensions | `extensions/extension-api.ts` and `extensions/renderer-api/` expose navigation, catalog, theming, and resource APIs. `features/cluster/sidebar-and-tab-navigation-for-extensions.test.tsx` and `features/cluster/legacy-extension-adding-cluster-frame-components.test.tsx` cover renderer contributions. Catalog, details, menus, status bars, preferences, and application lifecycle also expose contribution points. | Defer the Lens JavaScript runtime. [#25](https://github.com/SigmaUno/lente/issues/25) evaluates native extension needs. |
| Local AI and release quality | Lente adds a user-reviewed evidence preview and explanations tied to pod status, events, and selected logs. | [#10](https://github.com/SigmaUno/lente/issues/10) evidence, [#11](https://github.com/SigmaUno/lente/issues/11) local explanations, [#12](https://github.com/SigmaUno/lente/issues/12) acceptance fixtures, [#23](https://github.com/SigmaUno/lente/issues/23) model evaluation, [#24](https://github.com/SigmaUno/lente/issues/24) accessibility and diagnostics. |

## Runtime verification

The offline preflight on Linux x86_64 used host Node `26.12.0` and npm `11.19.1`. With an empty cache, `npm ci --dry-run --offline --ignore-scripts --engine-strict --cache /tmp/lente-openlens-npm-cache --no-audit --no-fund` stopped at `ENOTCACHED` for `@ogre-tools/test-utils`.

The follow-up used a fresh temporary copy of the pinned revision, a temporary home and npm cache, and Node `16.20.2` with npm `9.9.4`. These versions match the `16.x` and `^9.6.7` ranges in the pinned `.github/workflows/test.yml` unit job. The commands below use `$run` for the temporary directory and `$ref` for a local checkout of the pinned revision. The npm registry downloads ran with network approval.

```sh
run=$(mktemp -d /tmp/lente-openlens-runtime.XXXXXXXX)
mkdir -p "$run/source" "$run/runtime-home" "$run/toolchain/node" "$run/toolchain/npm"
git -C "$ref" archive 2ee91e92921953366283bc427dc5db39dd425b8b | tar -xf - -C "$run/source"
curl -fsS --connect-timeout 5 --max-time 20 -o "$run/node.tgz" \
  https://registry.npmjs.org/node-linux-x64/-/node-linux-x64-16.20.2.tgz
curl -fsS --connect-timeout 5 --max-time 20 -o "$run/npm.tgz" \
  https://registry.npmjs.org/npm/-/npm-9.9.4.tgz
tar -xzf "$run/node.tgz" --strip-components=1 -C "$run/toolchain/node"
tar -xzf "$run/npm.tgz" --strip-components=1 -C "$run/toolchain/npm"
ln -s ../../npm/bin/npm-cli.js "$run/toolchain/node/bin/npm"

isolated() {
  env -i PATH="$run/toolchain/node/bin:/usr/bin:/bin" HOME="$run/runtime-home" \
    CI=true npm_config_cache="$run/npm-cache" "$@"
}

cd "$run/source"
isolated node --version
isolated npm --version
isolated env npm_config_fetch_retries=0 npm_config_fetch_timeout=15000 \
  timeout 35s npm ci --ignore-scripts --no-audit --no-fund
```

The sandboxed install exited `1` with `request to https://registry.npmjs.org/@ogre-tools%2ftest-utils failed, reason: getaddrinfo EAI_AGAIN registry.npmjs.org`. The approved retry added 2,649 packages in 27 seconds with lifecycle scripts disabled. A focused Jest run before the workspace build reached all five suite entry points but ran zero tests. Each suite stopped in `src/jest.setup.tsx` with `Cannot find module '@k8slens/tooltip' from 'src/jest.setup.tsx'`.

The root `postinstall` linked the workspaces, and the build exited `0` across 48 projects with concurrency capped at two. The kubectl versions workspace fetched release metadata from `dl.k8s.io` during its prebuild despite npm’s offline setting. The regenerated release table stayed in the temporary copy.

```sh
git clone --local --no-hardlinks "$ref" "$run/source-metadata"
git -C "$run/source-metadata" checkout --detach 2ee91e92921953366283bc427dc5db39dd425b8b
mv "$run/source-metadata/.git" "$run/source/.git"
isolated env npm_config_offline=true npm run postinstall
isolated env npm_config_offline=true NX_DAEMON=false NX_NO_CLOUD=true \
  timeout 240s npm run build -- --ignore open-lens --concurrency 2 > "$run/build.log" 2>&1
```

Once the workspace dependencies were built, all five focused suites passed. A repeat after the full workspace build exited `0` under Node `16.20.2` and npm `9.9.4`. Jest reported **5 suites passed and 47 tests passed** in 5.579 seconds. The command used the core workspace’s Jest configuration and ran the five files serially.

```sh
isolated env npm_config_offline=true timeout 120s npm run test:unit --workspace=@k8slens/core -- \
  --runInBand --runTestsByPath \
  src/main/__test__/kubeconfig-manager.test.ts \
  src/main/catalog-sources/__test__/kubeconfig-sync.test.ts \
  src/main/__test__/kube-auth-proxy.test.ts \
  src/renderer/components/dock/logs/__test__/log-store.test.ts \
  src/renderer/components/dock/logs/__test__/container-logs.test.ts
```

The README’s Node 20 build targets Apple Silicon macOS and was skipped on this Linux x86_64 host. The Electron and Minikube integration job was outside the focused unit run.

Tusk serves as a native Rust and GPUI reference for keyboard navigation, virtualized lists, locked builds, and Arch packaging. Lente uses its own application layout and will establish compatible GPUI dependencies in [#3](https://github.com/SigmaUno/lente/issues/3).
