//! Resizable and collapsible bottom workbench dock (`Terminal` & `AI` tabs)
//! modeled after the modern Lens / Recur split-pane studio layout.

use gpui_kit::component::{
    Disableable, Icon, IconName, StyledExt,
    button::{Button, ButtonVariants},
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::{Browser, ResourceKind};
use crate::ui::{SurfaceTokens, meta_chip};

pub(super) const DEFAULT_DOCK_HEIGHT: Pixels = px(268.);
pub(super) const MIN_DOCK_HEIGHT: Pixels = px(150.);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DockTab {
    Terminal,
    Ai,
}

impl DockTab {
    fn label(self) -> &'static str {
        match self {
            Self::Terminal => "Terminal",
            Self::Ai => "AI",
        }
    }

    fn icon(self) -> IconName {
        match self {
            Self::Terminal => IconName::SquareTerminal,
            Self::Ai => IconName::Bot,
        }
    }
}

#[derive(Clone)]
pub(super) struct DockResizeDrag;

impl Render for DockResizeDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Empty
    }
}

pub(super) struct WorkbenchDock {
    pub(super) open: bool,
    pub(super) maximized: bool,
    pub(super) height: Pixels,
    pub(super) tabs: Vec<DockTab>,
    pub(super) active: DockTab,
}

impl Default for WorkbenchDock {
    fn default() -> Self {
        Self {
            open: true,
            maximized: false,
            height: DEFAULT_DOCK_HEIGHT,
            tabs: vec![DockTab::Terminal, DockTab::Ai],
            active: DockTab::Ai,
        }
    }
}

impl WorkbenchDock {
    pub(super) fn open_tab(&mut self, tab: DockTab) {
        if !self.tabs.contains(&tab) {
            self.tabs.push(tab);
        }
        self.active = tab;
        self.open = true;
    }

    pub(super) fn close_tab(&mut self, tab: DockTab) {
        self.tabs.retain(|existing| *existing != tab);
        if self.tabs.is_empty() {
            self.open = false;
            self.maximized = false;
        } else if self.active == tab {
            self.active = self.tabs[0];
        }
    }

    pub(super) fn add_tab(&mut self) {
        if !self.tabs.contains(&DockTab::Terminal) {
            self.open_tab(DockTab::Terminal);
        } else if !self.tabs.contains(&DockTab::Ai) {
            self.open_tab(DockTab::Ai);
        } else {
            self.open = true;
        }
    }

    pub(super) fn toggle_open(&mut self) {
        if self.open {
            self.open = false;
            self.maximized = false;
        } else {
            if self.tabs.is_empty() {
                self.tabs = vec![DockTab::Terminal, DockTab::Ai];
                self.active = DockTab::Terminal;
            }
            self.open = true;
        }
    }

    pub(super) fn toggle_maximize(&mut self) {
        if !self.open {
            self.open = true;
            self.maximized = true;
        } else {
            self.maximized = !self.maximized;
        }
    }

    pub(super) fn resize_from_pointer(&mut self, pointer_y: Pixels, viewport_h: Pixels) {
        let max_h = (viewport_h - px(180.)).max(MIN_DOCK_HEIGHT);
        self.height = (viewport_h - pointer_y - px(28.)).clamp(MIN_DOCK_HEIGHT, max_h);
        self.maximized = false;
        self.open = true;
    }
}

impl Browser {
    pub(super) fn render_dock(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let tokens = SurfaceTokens::from_app(cx);
        let dock = &self.dock;
        let active = dock.active;
        let open = dock.open;
        let maximized = dock.maximized;
        let tabs = dock.tabs.clone();
        let no_context = self.context.is_none();
        let scope_locked = self.mutation_scope_locked(cx);

        let body = if open {
            let content = match active {
                DockTab::Terminal => {
                    if let Some(pod) = self.pod.clone() {
                        pod.update(cx, |pod, cx| pod.dock_terminal(window, cx))
                    } else {
                        self.empty_dock_card(
                            IconName::SquareTerminal,
                            "POD TERMINAL · ALACRITTY VT100",
                            "Open an interactive container shell",
                            "Select any Pod from the Workloads → Pods view to launch an interactive VT100 exec/attach session right inside this dock.",
                            "Browse Pods",
                            no_context || scope_locked,
                            cx,
                        )
                    }
                }
                DockTab::Ai => {
                    if let Some(pod) = self.pod.clone() {
                        pod.update(cx, |pod, cx| pod.dock_ai(cx))
                    } else {
                        self.empty_dock_card(
                            IconName::Bot,
                            "LENTE LOCAL AI · FREE & PRIVATE",
                            "Ask local AI about your cluster",
                            "Summarize and diagnose failing Kubernetes Pods using your local Ollama model with bounded, redacted evidence — no cloud account or subscription required.",
                            "Browse Pods",
                            no_context || scope_locked,
                            cx,
                        )
                    }
                }
            };
            Some(
                div()
                    .flex_1()
                    .min_h_0()
                    .p_3()
                    .bg(tokens.canvas)
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .child(content),
            )
        } else {
            None
        };

        let container_height = if !open {
            px(34.)
        } else if maximized {
            (window.viewport_size().height - px(140.)).max(MIN_DOCK_HEIGHT)
        } else {
            dock.height.clamp(
                MIN_DOCK_HEIGHT,
                (window.viewport_size().height - px(180.)).max(MIN_DOCK_HEIGHT),
            )
        };

        div()
            .id("workbench-dock")
            .role(Role::Region)
            .aria_label("Workbench dock")
            .w_full()
            .h(container_height)
            .flex_shrink_0()
            .flex()
            .flex_col()
            .bg(tokens.sidebar)
            .border_t_1()
            .border_color(tokens.hairline)
            .child(
                div()
                    .h(px(34.))
                    .px_2()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .border_b_1()
                    .border_color(if open {
                        tokens.hairline
                    } else {
                        transparent_black()
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .children(tabs.into_iter().map(|tab| {
                                let is_active = open && active == tab;
                                div()
                                    .id(("dock-tab", tab as usize))
                                    .flex()
                                    .items_center()
                                    .h(px(26.))
                                    .pl_2()
                                    .pr_1()
                                    .gap_1()
                                    .rounded_md()
                                    .bg(if is_active {
                                        tokens.pane_elevated
                                    } else {
                                        transparent_black()
                                    })
                                    .border_1()
                                    .border_color(if is_active {
                                        tokens.hairline_strong
                                    } else {
                                        transparent_black()
                                    })
                                    .child(
                                        Button::new(("dock-tab-select", tab as usize))
                                            .ghost()
                                            .h_5()
                                            .px_1()
                                            .child(
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .text_xs()
                                                    .text_color(if is_active {
                                                        tokens.text
                                                    } else {
                                                        tokens.muted
                                                    })
                                                    .child(Icon::new(tab.icon()).text_color(
                                                        if is_active {
                                                            tokens.accent
                                                        } else {
                                                            tokens.muted
                                                        },
                                                    ))
                                                    .child(tab.label()),
                                            )
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.dock.open_tab(tab);
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new(("dock-tab-close", tab as usize))
                                            .ghost()
                                            .h_5()
                                            .w_5()
                                            .icon(IconName::Close)
                                            .accessibility_label(format!(
                                                "Close {} tab",
                                                tab.label()
                                            ))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.dock.close_tab(tab);
                                                cx.notify();
                                            })),
                                    )
                            }))
                            .child(
                                Button::new("dock-add-tab")
                                    .ghost()
                                    .h_6()
                                    .w_6()
                                    .icon(IconName::Plus)
                                    .tooltip("Open Terminal or AI tab")
                                    .accessibility_label("Open Terminal or AI tab")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.dock.add_tab();
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                Button::new("dock-maximize")
                                    .ghost()
                                    .h_6()
                                    .w_6()
                                    .icon(if maximized {
                                        IconName::Minimize
                                    } else {
                                        IconName::Maximize
                                    })
                                    .tooltip(if maximized {
                                        "Restore dock height"
                                    } else {
                                        "Maximize dock"
                                    })
                                    .accessibility_label(if maximized {
                                        "Restore dock height"
                                    } else {
                                        "Maximize dock"
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.dock.toggle_maximize();
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("dock-toggle-open")
                                    .ghost()
                                    .h_6()
                                    .w_6()
                                    .icon(if open {
                                        IconName::ChevronDown
                                    } else {
                                        IconName::ChevronUp
                                    })
                                    .tooltip(if open { "Collapse dock" } else { "Expand dock" })
                                    .accessibility_label(if open {
                                        "Collapse dock"
                                    } else {
                                        "Expand dock"
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.dock.toggle_open();
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .when_some(body, |dock, body| dock.child(body))
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn empty_dock_card(
        &self,
        icon: IconName,
        badge: &'static str,
        title: &'static str,
        description: &'static str,
        cta_label: &'static str,
        disabled: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let tokens = SurfaceTokens::from_app(cx);
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .p_4()
            .child(
                div()
                    .w_full()
                    .max_w(px(460.))
                    .px_6()
                    .py_5()
                    .rounded_lg()
                    .bg(tokens.pane)
                    .border_1()
                    .border_color(tokens.hairline)
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_2p5()
                    .child(meta_chip(badge, cx))
                    .child(
                        div()
                            .text_base()
                            .font_semibold()
                            .text_color(tokens.text)
                            .child(title),
                    )
                    .child(
                        div()
                            .text_center()
                            .text_xs()
                            .line_height(px(18.))
                            .text_color(tokens.muted)
                            .child(description),
                    )
                    .child(
                        div().pt_1().child(
                            Button::new(SharedString::from(format!("dock-cta-{badge}")))
                                .icon(icon)
                                .label(cta_label)
                                .disabled(disabled)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.show_kind(ResourceKind::Pods, window, cx);
                                })),
                        ),
                    ),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{DockTab, WorkbenchDock};

    #[test]
    fn dock_tabs_open_close_and_collapse_cleanly() {
        let mut dock = WorkbenchDock::default();
        assert!(dock.open);
        assert_eq!(dock.tabs, [DockTab::Terminal, DockTab::Ai]);

        dock.close_tab(DockTab::Ai);
        assert!(dock.open);
        assert_eq!(dock.active, DockTab::Terminal);

        dock.close_tab(DockTab::Terminal);
        assert!(!dock.open);
        assert!(dock.tabs.is_empty());

        dock.add_tab();
        assert!(dock.open);
        assert_eq!(dock.active, DockTab::Terminal);
    }
}
