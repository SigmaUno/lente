use std::time::Duration;

use gpui_kit::component::{Disableable, alert::Alert, button::Button};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::kubeconfig::KubeconfigFileState;

use super::Browser;

const CHECK_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Default)]
pub(super) struct ConfigUpdate {
    source: Option<EntityId>,
    observed: Option<KubeconfigFileState>,
    merged: bool,
    task: Option<Task<()>>,
}

impl ConfigUpdate {
    fn observe(&mut self, source: EntityId, state: KubeconfigFileState) -> bool {
        if self.source != Some(source) || self.observed == Some(state) {
            return false;
        }
        self.observed = Some(state);
        true
    }

    fn offers_reload(&self) -> bool {
        match self.observed {
            Some(KubeconfigFileState::Changed) => true,
            Some(KubeconfigFileState::Unavailable) => self.merged,
            _ => false,
        }
    }
}

impl Browser {
    pub(super) fn watch_config_source(&mut self, cx: &mut Context<Self>) {
        self.config_update = ConfigUpdate::default();
        let Some(files) = self
            .kubeconfig
            .as_ref()
            .and_then(|loaded| loaded.config.file_sources())
            .cloned()
        else {
            return;
        };
        let source = self.contexts.entity_id();
        let executor = cx.background_executor().clone();
        self.config_update.source = Some(source);
        self.config_update.merged = files.is_merged();
        self.config_update.task = Some(cx.spawn(async move |this, cx| {
            loop {
                executor.timer(CHECK_INTERVAL).await;
                let files = files.clone();
                let state = executor.spawn(async move { files.state() }).await;
                if this
                    .update(cx, |this, cx| {
                        if this.config_update.source != Some(source) {
                            return false;
                        }
                        if this.config_update.observe(source, state) {
                            cx.notify();
                        }
                        true
                    })
                    .ok()
                    != Some(true)
                {
                    break;
                }
            }
        }));
    }

    pub(super) fn config_update_prompt(&self, cx: &Context<Self>) -> Option<AnyElement> {
        if self.config_task.is_some() {
            return None;
        }
        let source = self.config_update.source?;
        let (title, detail) = match self.config_update.observed? {
            KubeconfigFileState::Unchanged => return None,
            KubeconfigFileState::Unavailable if self.config_update.merged => (
                "Kubeconfig member unavailable",
                "Reload to check the remaining sources. The loaded configuration remains active.",
            ),
            KubeconfigFileState::Unavailable => (
                "Kubeconfig source unavailable",
                "The loaded configuration remains active.",
            ),
            KubeconfigFileState::Changed => (
                "Kubeconfig source changed",
                "Reload to use the updated configuration.",
            ),
        };
        Some(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .child(Alert::warning("kubeconfig-source-update", detail).title(title)),
                )
                .when(self.config_update.offers_reload(), |view| {
                    view.child(
                        Button::new("reload-changed-kubeconfig")
                            .label("Reload active kubeconfig")
                            .disabled(!self.can_load_config(cx))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if this.config_update.source == Some(source)
                                    && this.config_update.offers_reload()
                                {
                                    this.reload_config(window, cx);
                                }
                            })),
                    )
                })
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{ConfigUpdate, EntityId, KubeconfigFileState};

    #[test]
    fn superseded_checks_cannot_restore_a_prompt() {
        let old = EntityId::from(1);
        let current = EntityId::from(2);
        let mut update = ConfigUpdate {
            source: Some(old),
            ..ConfigUpdate::default()
        };
        assert!(update.observe(old, KubeconfigFileState::Changed));
        update = ConfigUpdate {
            source: Some(current),
            ..ConfigUpdate::default()
        };
        assert!(!update.observe(old, KubeconfigFileState::Changed));
        assert_eq!(update.observed, None);
        assert!(update.observe(current, KubeconfigFileState::Changed));
        assert!(update.observe(current, KubeconfigFileState::Unavailable));
        assert!(!update.observe(current, KubeconfigFileState::Unavailable));
        assert!(update.observe(current, KubeconfigFileState::Unchanged));
        assert_eq!(update.observed, Some(KubeconfigFileState::Unchanged));
    }
    #[test]
    fn unavailable_merged_member_still_offers_explicit_reload() {
        let source = EntityId::from(1);
        let mut update = ConfigUpdate {
            source: Some(source),
            ..ConfigUpdate::default()
        };
        update.observe(source, KubeconfigFileState::Unavailable);
        assert!(!update.offers_reload());
        update.merged = true;
        assert!(update.offers_reload());
        update.observe(source, KubeconfigFileState::Unchanged);
        assert!(!update.offers_reload());
    }
}
