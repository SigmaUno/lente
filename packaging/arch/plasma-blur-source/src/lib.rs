#[cfg(test)]
mod tests {
    use wayland_client::Proxy;
    use wayland_protocols_plasma::blur::client::{
        org_kde_kwin_blur::OrgKdeKwinBlur, org_kde_kwin_blur_manager::OrgKdeKwinBlurManager,
    };

    #[test]
    fn generates_blur_client_bindings() {
        let blur = OrgKdeKwinBlur::interface();
        let manager = OrgKdeKwinBlurManager::interface();
        assert_eq!(blur.name, "org_kde_kwin_blur");
        assert_eq!(manager.name, "org_kde_kwin_blur_manager");
        assert_eq!(blur.version, 1);
        assert_eq!(manager.version, 1);
        assert_eq!(
            blur.requests
                .iter()
                .map(|request| request.name)
                .collect::<Vec<_>>(),
            ["commit", "set_region", "release"]
        );
        assert_eq!(
            manager
                .requests
                .iter()
                .map(|request| request.name)
                .collect::<Vec<_>>(),
            ["create", "unset"]
        );
    }
}
