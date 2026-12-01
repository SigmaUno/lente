# Lente

Lente is a native Kubernetes workbench for Omarchy, built with Rust, GPUI, and `kube-rs`. It runs natively on Wayland without an account, bundled runtime, or hosted service, and tracks capability parity with the [pinned OpenLens baseline](docs/openlens-baseline.md).

## Running Lente

```sh
cargo run --locked -p lente
```

Add `-- --smoke` to open the synthetic 100k-row Wayland benchmark window documented in [docs/gpui-wayland.md](docs/gpui-wayland.md).

The desktop name is **Lente**, the executable is `lente`, and the Wayland app ID and desktop entry ID are `io.github.sigmauno.Lente`.

## Kubeconfig and authentication

- Reads `KUBECONFIG` (preserving merge order) or `~/.kube/config`.
- Use **Choose kubeconfig…** to open a specific file, **Reload active kubeconfig** when changes are detected, or **Use defaults** to return to standard sources.
- For exec-based contexts, use **Review credential helper** to inspect the program and optionally reveal its arguments and environment changes before approving execution for the current selection. Switching kubeconfig, context, or namespace clears approval.
- Pin up to six frequently used contexts in the sidebar hotbar; single-file kubeconfigs can persist pins across launches, and each context remembers its last view, namespace override, and search filter.

## Implemented capabilities

- **Cluster & workload views:** Overview, Nodes (with allocatable vs. declared resource requests), Namespaces, Events (active namespace or all namespaces, live watch + CSV export), Metrics (Metrics API + in-session history), Applications (grouping Deployments, Services, StatefulSets, and DaemonSets by labels), Pods (live watch), Deployments, Services (EndpointSlices), Secrets (metadata-only), Helm releases (revision history), and discovery-driven **API resources** (with live watch, read-only YAML, and curated views for StatefulSets, DaemonSets, ReplicaSets, Jobs, CronJobs, Gateway API, DRA, Admission Policies, Argo CD, Flux, and Trivy reports).
- **Logs & exports:** Current, previous, and multi-container live Pod logs, aggregated Deployment logs (up to 4 sources), and safe formula-escaped CSV and scrollback exports via the native XDG portal file picker.
- **Metrics & integrations:** Pod-level Prometheus history via a selected Service, kubelet PVC volume usage, Trivy workload report links, and OpenCost namespace allocations via Service proxy.
- **Reviewed cluster writes:** Explicit dry-run, diff/target preview, and UID/`resourceVersion` concurrency guards for ConfigMap `data`/`binaryData` editing, Deployment scale/restart/delete, Pod eviction and graceful delete, and Node cordon/uncordon/drain.
- **Local AI troubleshooting (Ollama):** Build a bounded, redacted, user-reviewed evidence snapshot from Pod status, owner, events, and selected log lines, then request an opt-in local Ollama explanation with verified evidence citations.
- **Omarchy integration & navigation:** Live reload from `~/.local/state/omarchy/current/theme/colors.toml`, fallback palettes on other desktops, **Ctrl+Shift+P** command palette, startup view preference, and English/Italian palette labels.

## Local Ollama setup

1. Start a local Ollama server listening on a loopback address (for example `127.0.0.1:11434`) and pull a local model.
2. Open a Pod panel, switch to **AI Evidence**, review and trim the redacted evidence snapshot, enter the loopback endpoint and model name, and run **Explain this pod**.
3. Lente never submits Secrets or kubeconfig credentials and never executes cluster commands from AI responses.

## Packaging

See [packaging/arch/README.md](packaging/arch/README.md) and [packaging/arch/LICENSE-INVENTORY.md](packaging/arch/LICENSE-INVENTORY.md) for local Arch x86_64 packaging instructions and third-party license collection.

## Known limits and roadmap

- Interactive Pod `exec`/`attach` terminals and localhost port forwarding are not yet implemented ([#18](https://github.com/SigmaUno/lente/issues/18)).
- General YAML editing beyond ConfigMaps, Helm/GitOps write actions, and live Kubernetes/Wayland acceptance runs are tracked in [docs/openlens-parity-audit.md](docs/openlens-parity-audit.md), [docs/release-acceptance.md](docs/release-acceptance.md), and the [GitHub roadmap](https://github.com/SigmaUno/lente/issues/1).

## Reporting bugs

Open **Support diagnostics** from the command palette (**Ctrl+Shift+P**) to inspect and save a sanitized summary (excluding kubeconfig credentials, Secrets, prompts, and logs), then file an issue on [GitHub](https://github.com/SigmaUno/lente/issues).

## License

Lente is licensed under [MIT](LICENSE). See [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md) and [packaging/arch/LICENSE-INVENTORY.md](packaging/arch/LICENSE-INVENTORY.md) for references and dependency notices.
