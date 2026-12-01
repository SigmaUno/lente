# Lente

Lente is a native Kubernetes workbench under development for Omarchy, built with Rust and GPUI. The release target is capability parity with the pinned OpenLens reference.

Run `cargo run --locked -p lente` to open the read-only resource browser. It reads `KUBECONFIG` or `~/.kube/config`. Choose a context, apply a namespace override if needed, and browse Pods, Deployments, Services, Namespaces, and Events. Use **Refresh** to fetch a new snapshot. Select a pod to see its status, related events, YAML, and current or previous container logs. Use **Follow live** to stream current logs. Add `-- --smoke` to open the synthetic log window for desktop testing.

The desktop name is **Lente**, the executable is `lente`, and the planned Wayland app ID is `io.github.sigmauno.Lente`. The desktop entry will use the same ID.

Press **Ctrl+Shift+P** to open the command palette. Use it to switch resource views, refresh, or focus the context, namespace, or search controls.

Use **Choose kubeconfig…** to open a specific file or **Use defaults** to return to the standard kubeconfig sources.

For an exec-based context, use **Review credential helper** to inspect the program and optionally reveal its arguments and environment changes. The helper runs with your permissions after you approve it for the current selection. Switching the kubeconfig, context, or namespace clears that approval.

In **Deployments**, select a workload to see its replica summary, YAML, and owned pods. Open a pod from that panel to troubleshoot it, then use **Back to deployment** to return.

Use **API resources** to browse discovered resource kinds and versions. Select a listed object to view read-only YAML when the API supports it. The generic browser excludes Kubernetes Secrets.

Development starts with the [OpenLens baseline](docs/openlens-baseline.md). Follow the [GitHub roadmap](https://github.com/SigmaUno/lente/issues/1) for implementation progress.

Lente is licensed under [MIT](LICENSE). See [third-party notices](THIRD-PARTY-NOTICES.md) for the reference projects.
