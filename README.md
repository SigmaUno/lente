# Lente

Lente is a native Kubernetes workbench under development for Omarchy, built with Rust and GPUI. The release target is capability parity with the pinned OpenLens reference.

Run `cargo run --locked -p lente` to open the read-only resource browser. It reads `KUBECONFIG` or `~/.kube/config`. Choose a context, apply a namespace override if needed, and browse Pods, Deployments, Services, Namespaces, and Events. Use **Refresh** to fetch a new snapshot. Select a pod to see its status, related events, YAML, and current or previous container logs. Use **Follow live** to stream current logs. Contexts that require credential commands remain unavailable. Add `-- --smoke` to open the synthetic log window for desktop testing.

The desktop name is **Lente**, the executable is `lente`, and the planned Wayland app ID is `io.github.sigmauno.Lente`. The desktop entry will use the same ID.

Development starts with the [OpenLens baseline](docs/openlens-baseline.md). Follow the [GitHub roadmap](https://github.com/SigmaUno/lente/issues/1) for implementation progress.

Lente is licensed under [MIT](LICENSE). See [third-party notices](THIRD-PARTY-NOTICES.md) for the reference projects.
