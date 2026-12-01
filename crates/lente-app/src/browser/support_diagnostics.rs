use std::{io, path::Path};

use gpui_kit::component::{
    Disableable, WindowExt,
    alert::Alert,
    button::Button,
    input::{Textarea, TextareaState},
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::{Browser, ResourceKind, file_export};

impl Browser {
    pub(super) fn open_support_diagnostics(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if window.has_active_dialog(cx) {
            return;
        }
        let text = preview_text(self.kind);
        let preview = cx.new(|cx| SupportPreview::new(text, window, cx));
        window.open_dialog(cx, move |dialog, _, _| {
            dialog
                .title("Support diagnostics")
                .w(px(520.))
                .child(preview.clone())
        });
    }
}

fn preview_text(view: ResourceKind) -> String {
    format!(
        concat!(
            "Lente support diagnostics\n",
            "App version: {}\n",
            "Build target: {} / {}\n",
            "UI mode: GPUI desktop browser\n",
            "Resource view: {}\n",
            "Backend mode: Kubernetes API (kube-rs / Tokio)\n",
        ),
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        view.label()
    )
}

fn save_preview(path: &Path, text: &str) -> io::Result<()> {
    use std::io::Write;
    file_export::save_new(path, |file| file.write_all(text.as_bytes()))
}

struct SupportPreview {
    text: String,
    preview: Entity<TextareaState>,
    saving: Option<Task<()>>,
    notice: Option<Result<(), &'static str>>,
}

impl SupportPreview {
    fn new(text: String, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let preview = cx.new(|cx| TextareaState::new(window, cx).default_value(text.clone()));
        Self {
            text,
            preview,
            saving: None,
            notice: None,
        }
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        if self.saving.is_some() {
            return;
        }
        let text = self.text.clone();
        let result = file_export::pick_new(cx, "lente-support-diagnostics.txt", move |path| {
            save_preview(path, &text)
        });
        self.notice = None;
        self.saving = Some(cx.spawn(async move |this, cx| {
            let notice = result.await;
            let _ = this.update(cx, |this, cx| {
                this.saving = None;
                this.notice = notice;
                cx.notify();
            });
        }));
        cx.notify();
    }
}

impl Render for SupportPreview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let saving = self.saving.is_some();
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child("Review the preview before saving a local copy.")
            .child(
                Textarea::new(&self.preview)
                    .h(px(168.))
                    .readonly(true)
                    .font_family("monospace")
                    .aria_label("Support diagnostics preview, read only"),
            )
            .when_some(self.notice, |view, notice| {
                view.child(match notice {
                    Ok(()) => Alert::info("support-saved", "Support diagnostics saved."),
                    Err(error) => Alert::error("support-save-failed", error)
                        .title("Could not save support diagnostics"),
                })
            })
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("close-support-preview")
                            .label("Close")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("save-support-preview")
                            .label(if saving {
                                "Saving…"
                            } else {
                                "Save preview…"
                            })
                            .disabled(saving)
                            .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;

    use super::{ResourceKind, preview_text, save_preview};

    #[test]
    fn preview_has_only_allowlisted_facts_and_the_saved_copy_matches() {
        let text = preview_text(ResourceKind::Pods);
        assert_eq!(
            text.lines().collect::<Vec<_>>(),
            [
                "Lente support diagnostics",
                concat!("App version: ", env!("CARGO_PKG_VERSION")),
                &format!(
                    "Build target: {} / {}",
                    std::env::consts::OS,
                    std::env::consts::ARCH
                ),
                "UI mode: GPUI desktop browser",
                "Resource view: Pods",
                "Backend mode: Kubernetes API (kube-rs / Tokio)",
            ]
        );
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("diagnostics.txt");
        save_preview(&path, &text).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        let other = preview_text(ResourceKind::Helm);
        assert_ne!(other, text);
        assert_eq!(
            save_preview(&path, &other).unwrap_err().kind(),
            ErrorKind::AlreadyExists
        );
        assert_eq!(std::fs::read_to_string(path).unwrap(), text);
    }
}
