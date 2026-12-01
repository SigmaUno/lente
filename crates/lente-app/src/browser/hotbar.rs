use gpui_kit::component::{
    ActiveTheme, Disableable, IconName, Selectable, StyledExt,
    button::{Button, ButtonVariants},
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::Browser;

pub(super) mod persistence;

const MAX_PINS: usize = 6;

#[derive(Default)]
pub(super) struct ContextHotbar(Vec<String>);

impl ContextHotbar {
    pub(super) fn contains(&self, name: &str) -> bool {
        self.0.iter().any(|pinned| pinned == name)
    }

    fn full(&self) -> bool {
        self.0.len() >= MAX_PINS
    }

    pub(super) fn pin(&mut self, name: &str) {
        if !self.full() && !self.contains(name) {
            self.0.push(name.to_owned());
        }
    }

    fn unpin(&mut self, name: &str) {
        self.0.retain(|pinned| pinned != name);
    }
}

impl Browser {
    pub(super) fn context_hotbar(
        &self,
        hotbar: &ContextHotbar,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let accent = theme.primary;
        let source = self.contexts.entity_id();
        let locked = self.node_actions.drain_scope_locked();
        div()
            .id("context-hotbar")
            .role(Role::Group)
            .aria_label("Pinned contexts")
            .flex()
            .flex_col()
            .gap_1p5()
            .child(
                Button::new("pin-current-context")
                    .w_full()
                    .h_7()
                    .label("Pin current context")
                    .disabled(
                        locked
                            || hotbar.full()
                            || self
                                .context
                                .as_deref()
                                .is_none_or(|name| hotbar.contains(name)),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.contexts.entity_id() == source
                            && !this.node_actions.drain_scope_locked()
                            && let (Some(loaded), Some(name)) =
                                (&mut this.kubeconfig, &this.context)
                        {
                            loaded.hotbar.pin(name);
                            cx.notify();
                        }
                    })),
            )
            .children(hotbar.0.iter().map(|name| {
                let target = name.clone();
                let remove = name.clone();
                let active = self.context.as_ref() == Some(name);
                div()
                    .id(SharedString::from(format!("pinned-context-{name}")))
                    .w_full()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        Button::new("activate")
                            .ghost()
                            .flex_1()
                            .min_w_0()
                            .h_7()
                            .rounded_md()
                            .justify_start()
                            .when(active, |button| {
                                button
                                    .bg(accent.opacity(0.15))
                                    .border_1()
                                    .border_color(accent.opacity(0.28))
                                    .text_color(theme.foreground)
                            })
                            .child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .child(div().size_1p5().flex_shrink_0().rounded_full().bg(
                                        if active {
                                            accent
                                        } else {
                                            theme.muted_foreground.opacity(0.5)
                                        },
                                    ))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .when(active, |text| text.font_medium())
                                            .child(name.clone()),
                                    ),
                            )
                            .tooltip(name.clone())
                            .accessibility_label(if active {
                                format!("{name}, current context")
                            } else {
                                format!("Switch to context {name}")
                            })
                            .selected(active)
                            .disabled(locked)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if this.contexts.entity_id() == source
                                    && this
                                        .kubeconfig
                                        .as_ref()
                                        .is_some_and(|loaded| loaded.hotbar.contains(&target))
                                    && this.switch_context(Some(target.clone()), window, cx)
                                {
                                    this.contexts.update(cx, |picker, cx| {
                                        picker.set_selected_value(&target, window, cx);
                                    });
                                }
                            })),
                    )
                    .child(
                        Button::new("unpin")
                            .ghost()
                            .h_7()
                            .icon(IconName::Close)
                            .tooltip(format!("Unpin {name}"))
                            .accessibility_label(format!("Unpin context {name}"))
                            .disabled(locked)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if this.contexts.entity_id() == source
                                    && !this.node_actions.drain_scope_locked()
                                    && let Some(loaded) = &mut this.kubeconfig
                                {
                                    loaded.hotbar.unpin(&remove);
                                    this.contexts
                                        .update(cx, |picker, cx| picker.focus(window, cx));
                                    cx.notify();
                                }
                            })),
                    )
            }))
            .when(hotbar.full(), |bar| {
                bar.child(
                    div()
                        .px_2()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(format!("{MAX_PINS}-context limit reached")),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::{ContextHotbar, MAX_PINS};

    #[test]
    fn retains_unique_pins_in_order_up_to_the_limit() {
        let mut hotbar = ContextHotbar::default();
        hotbar.pin("prod");
        hotbar.pin("staging");
        hotbar.pin("prod");
        assert_eq!(hotbar.0, ["prod", "staging"]);
        for index in 2..MAX_PINS {
            hotbar.pin(&format!("context-{index}"));
        }
        hotbar.pin("overflow");
        assert!(hotbar.full());
        assert!(!hotbar.contains("overflow"));

        hotbar.unpin("unknown");
        hotbar.unpin("staging");
        hotbar.pin("new");
        assert_eq!(hotbar.0.len(), MAX_PINS);
        assert_eq!(hotbar.0.first().unwrap(), "prod");
        assert_eq!(hotbar.0.last().unwrap(), "new");
        assert!(!hotbar.contains("staging"));
    }
}
