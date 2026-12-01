use std::sync::Arc;

use gpui_kit::component::{
    ActiveTheme, Disableable, StyledExt,
    alert::Alert,
    button::Button,
    input::{InputEvent, Textarea, TextareaState},
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::configmap_edit::{
    ConfigMapEditError, ConfigMapEditor, ConfigMapRead, ConfigMapReview, ConfigMapTarget,
};
use tokio::runtime::Handle;

use super::{loading, read_access::ReadAccess, run_on_tokio};

struct Loaded {
    editor: ConfigMapEditor,
    read: Arc<ConfigMapRead>,
}

struct Preview {
    review: ConfigMapReview,
    draft: SharedString,
    before: Entity<TextareaState>,
    after: Entity<TextareaState>,
}

enum Phase {
    Loading,
    Draft,
    Previewing,
    Reviewed(Box<Preview>),
    Applying,
    Failed(String),
    Applied(ConfigMapTarget),
    Unconfirmed,
}

impl Phase {
    fn can_edit(&self) -> bool {
        matches!(self, Self::Draft | Self::Previewing | Self::Failed(_))
    }

    fn after_apply(
        result: Result<
            Result<ConfigMapTarget, ConfigMapEditError>,
            tokio::sync::oneshot::error::RecvError,
        >,
    ) -> Self {
        match result {
            Ok(Ok(target)) => Self::Applied(target),
            Ok(Err(ConfigMapEditError::ApplyUnconfirmed)) | Err(_) => Self::Unconfirmed,
            Ok(Err(error)) => Self::Failed(error.to_string()),
        }
    }
}

pub(super) struct ConfigMapPanel {
    access: ReadAccess,
    name: String,
    uid: String,
    runtime: Handle,
    draft: Entity<TextareaState>,
    loaded: Option<Loaded>,
    phase: Phase,
    revision: u64,
    active: bool,
    request: Option<Task<()>>,
    _edits: Subscription,
}

impl ConfigMapPanel {
    pub(super) fn new(
        access: ReadAccess,
        name: String,
        uid: String,
        runtime: Handle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let draft = cx.new(|cx| TextareaState::new(window, cx));
        let edits = cx.subscribe(&draft, |this, _, event, cx| {
            if matches!(event, InputEvent::Change)
                && this.loaded.is_some()
                && (this.phase.can_edit() || matches!(this.phase, Phase::Reviewed(_)))
            {
                this.transition(Phase::Draft);
                cx.notify();
            }
        });
        let mut panel = Self {
            access,
            name,
            uid,
            runtime,
            draft,
            loaded: None,
            phase: Phase::Loading,
            revision: 0,
            active: true,
            request: None,
            _edits: edits,
        };
        panel.reload(window, cx);
        panel
    }

    pub(super) fn cancel(&mut self) {
        self.active = false;
        self.loaded = None;
        self.transition(Phase::Loading);
    }

    fn transition(&mut self, phase: Phase) {
        self.revision = self.revision.wrapping_add(1);
        self.request = None;
        self.phase = phase;
    }

    fn reload(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !self.active || matches!(self.phase, Phase::Applying) {
            return;
        }
        self.loaded = None;
        self.transition(Phase::Loading);
        let revision = self.revision;
        let (access, name, uid) = (self.access.clone(), self.name.clone(), self.uid.clone());
        let response = run_on_tokio(&self.runtime, async move {
            let editor = access.configmap_editor()?;
            let read = editor
                .read(&name, &uid)
                .await
                .map_err(|error| error.to_string())?;
            Ok::<_, String>(Loaded {
                editor,
                read: Arc::new(read),
            })
        });
        self.request = Some(cx.spawn_in(window, async move |this, cx| {
            let result = response.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.revision != revision {
                    return;
                }
                this.phase = match result {
                    Ok(Ok(loaded)) => {
                        this.draft.update(cx, |draft, cx| {
                            draft.set_value(loaded.read.yaml().to_owned(), window, cx)
                        });
                        this.loaded = Some(loaded);
                        Phase::Draft
                    }
                    Ok(Err(error)) => Phase::Failed(error),
                    Err(_) => Phase::Failed("The ConfigMap read ended unexpectedly.".into()),
                };
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn preview(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !self.active || !matches!(self.phase, Phase::Draft | Phase::Failed(_)) {
            return;
        }
        let Some(loaded) = &self.loaded else {
            return;
        };
        let (editor, read) = (loaded.editor.clone(), loaded.read.clone());
        let draft = self.draft.read(cx).value();
        let yaml = draft.clone();
        self.transition(Phase::Previewing);
        let revision = self.revision;
        let response = run_on_tokio(
            &self.runtime,
            async move { editor.preview(&read, &yaml).await },
        );
        self.request = Some(cx.spawn_in(window, async move |this, cx| {
            let result = response.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.revision != revision {
                    return;
                }
                if this.draft.read(cx).value() != draft {
                    this.transition(Phase::Draft);
                    cx.notify();
                    return;
                }
                this.phase = match result {
                    Ok(Ok(review)) => {
                        let before = cx.new(|cx| {
                            TextareaState::new(window, cx)
                                .default_value(review.before_yaml().to_owned())
                        });
                        let after = cx.new(|cx| {
                            TextareaState::new(window, cx)
                                .default_value(review.after_yaml().to_owned())
                        });
                        Phase::Reviewed(Box::new(Preview {
                            review,
                            draft,
                            before,
                            after,
                        }))
                    }
                    Ok(Err(error)) => Phase::Failed(error.to_string()),
                    Err(_) => Phase::Failed("The dry run ended unexpectedly.".into()),
                };
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn apply(&mut self, revision: u64, cx: &mut Context<Self>) {
        if !self.active || self.revision != revision {
            return;
        }
        let Phase::Reviewed(preview) = &self.phase else {
            return;
        };
        if self.draft.read(cx).value() != preview.draft {
            self.transition(Phase::Draft);
            cx.notify();
            return;
        }
        let Some(loaded) = self.loaded.take() else {
            return;
        };
        let Phase::Reviewed(preview) = std::mem::replace(&mut self.phase, Phase::Applying) else {
            return;
        };
        let response = run_on_tokio(&self.runtime, async move {
            loaded.editor.apply(preview.review).await
        });
        self.request = Some(cx.spawn(async move |this, cx| {
            let result = response.await;
            let _ = this.update(cx, |this, cx| {
                if this.revision == revision {
                    this.phase = Phase::after_apply(result);
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }
}

impl Render for ConfigMapPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let editable = self.loaded.is_some() && self.phase.can_edit();
        let revision = self.revision;
        let content = match &self.phase {
            Phase::Loading => loading("Loading ConfigMap for editing…"),
            Phase::Applying => loading("Applying reviewed ConfigMap changes…"),
            Phase::Unconfirmed => Alert::warning("configmap-apply-unconfirmed",
                "Reload the ConfigMap to check its current data before editing again.")
                .title("Apply unconfirmed").into_any_element(),
            Phase::Applied(target) => Alert::info("configmap-applied",
                format!("Resource version {}. Reload the ConfigMap to continue editing.", target.resource_version))
                .title("ConfigMap changes applied").into_any_element(),
            Phase::Failed(error) if !editable => Alert::error("configmap-read-or-apply-error", error.clone())
                .title("ConfigMap edit failed").into_any_element(),
            Phase::Reviewed(preview) => {
                let target = preview.review.target();
                div().size_full().flex().flex_col().gap_2()
                    .child(div().font_semibold().child("Server dry-run review"))
                    .child(format!("Context {:?} · Namespace {} · ConfigMap {}", self.access.context_name(), target.namespace, target.name))
                    .child(format!("UID {} · Resource version {}", target.uid, target.resource_version))
                    .child(div().flex().flex_1().min_h_0().gap_2()
                        .children([("Before", &preview.before), ("After (server dry run)", &preview.after)]
                            .map(|(label, state)| {
                                div().flex().flex_1().min_w_0().min_h_0().flex_col()
                                    .child(label)
                                    .child(div().flex_1().min_h_0().child(Textarea::new(state)
                                        .h(relative(1.)).readonly(true).font_family("monospace").aria_label(label)))
                            })))
                    .into_any_element()
            }
            _ => div().size_full().flex().flex_col().gap_2()
                .when_some(match &self.phase { Phase::Failed(error) => Some(error), _ => None }, |view, error| {
                    view.child(Alert::error("configmap-preview-error", error.clone()).title("Could not preview changes"))
                })
                .when(matches!(self.phase, Phase::Previewing), |view| view.child(loading("Requesting server dry run…")))
                .child(div().text_color(cx.theme().muted_foreground)
                    .child("Edit data and binaryData. Keep the identity fields. Omitted keys and maps stay unchanged. Use null to remove a key or clear an entire map."))
                .child(div().flex_1().min_h_0().child(Textarea::new(&self.draft)
                    .h(relative(1.)).font_family("monospace").aria_label("ConfigMap YAML draft")))
                .into_any_element(),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_2()
            .child(div().flex_1().min_h_0().child(content))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .when(editable, |footer| {
                        footer.child(
                            Button::new("preview-configmap")
                                .label("Preview changes")
                                .disabled(matches!(self.phase, Phase::Previewing))
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.preview(window, cx)),
                                ),
                        )
                    })
                    .when(matches!(self.phase, Phase::Reviewed(_)), |footer| {
                        footer
                            .child(
                                Button::new("apply-configmap")
                                    .label("Apply ConfigMap changes")
                                    .on_click(
                                        cx.listener(move |this, _, _, cx| this.apply(revision, cx)),
                                    ),
                            )
                            .child(
                                Button::new("edit-configmap-draft")
                                    .label("Edit draft")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if this.revision == revision
                                            && matches!(this.phase, Phase::Reviewed(_))
                                        {
                                            this.transition(Phase::Draft);
                                            this.draft
                                                .update(cx, |draft, cx| draft.focus(window, cx));
                                            cx.notify();
                                        }
                                    })),
                            )
                    })
                    .when(
                        !matches!(self.phase, Phase::Loading | Phase::Applying),
                        |footer| {
                            footer.child(
                                Button::new("reload-configmap")
                                    .label("Reload ConfigMap")
                                    .on_click(
                                        cx.listener(|this, _, window, cx| this.reload(window, cx)),
                                    ),
                            )
                        },
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{ConfigMapEditError, Phase};

    #[tokio::test]
    async fn unconfirmed_apply_disables_editing_until_reload() {
        assert!(!Phase::after_apply(Ok(Err(ConfigMapEditError::ApplyUnconfirmed))).can_edit());
        let (send, reply) = tokio::sync::oneshot::channel();
        drop(send);
        assert!(matches!(
            Phase::after_apply(reply.await),
            Phase::Unconfirmed
        ));
    }
}
