use gpui_kit::component::{Disableable, Selectable, button::Button};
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
        let source = self.contexts.entity_id();
        let locked = self.node_actions.drain_scope_locked();
        div()
            .id("context-hotbar")
            .role(Role::Group)
            .aria_label("Pinned contexts")
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(
                Button::new("pin-current-context")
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
                    .gap_1()
                    .child(
                        Button::new("activate")
                            .flex_1()
                            .min_w_0()
                            .label(name.clone())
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
                            .label("Unpin")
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
                bar.child(format!("{MAX_PINS}-context limit reached"))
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
