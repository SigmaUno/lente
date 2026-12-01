use std::{fmt::Write as _, net::SocketAddr};

use gpui_kit::component::{
    Disableable, IconName,
    alert::Alert,
    button::{Button, ButtonVariants},
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    scroll::Scrollbar,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::{
    ollama::{
        OllamaEndpoint, OllamaError, PodAdvice, PodEvidenceSnapshot, explain_pod,
        validate_model_name,
    },
    pod_details::{POD_EVIDENCE_CONDITION_LIMIT, POD_EVIDENCE_EVENT_LIMIT},
};
use tokio::sync::watch;

use super::{Details, PodPanel};
use crate::browser::run_on_tokio;

pub(super) struct Review {
    snapshot: PodEvidenceSnapshot,
    preview: Entity<TextareaState>,
    endpoint: Entity<InputState>,
    model: Entity<InputState>,
    _subscriptions: [Subscription; 2],
}

#[derive(Default)]
pub(super) struct Generation {
    revision: u64,
    request: Option<Task<()>>,
    state: GenerationState,
}

#[derive(Default)]
enum GenerationState {
    #[default]
    Idle,
    Running(usize),
    Cancelled,
    Failed(OllamaError),
    Ready {
        markdown: String,
        scroll: ScrollHandle,
        showing_advice: bool,
    },
}

impl Generation {
    pub(super) fn reset(&mut self) {
        self.invalidate(GenerationState::Idle);
    }

    fn invalidate(&mut self, state: GenerationState) {
        self.revision = self.revision.wrapping_add(1);
        self.request = None;
        self.state = state;
    }

    fn running(&self) -> bool {
        matches!(self.state, GenerationState::Running(_))
    }

    fn accepts(&self, revision: u64) -> bool {
        self.revision == revision && self.running()
    }

    fn input_changed(&mut self) {
        let state = if self.running() {
            GenerationState::Cancelled
        } else {
            GenerationState::Idle
        };
        self.invalidate(state);
    }
}

impl Review {
    pub(super) fn new(
        snapshot: PodEvidenceSnapshot,
        window: &mut Window,
        cx: &mut Context<PodPanel>,
    ) -> Self {
        let preview = cx
            .new(|cx| TextareaState::new(window, cx).default_value(snapshot.as_json().to_owned()));
        let endpoint = cx.new(|cx| {
            let mut state = InputState::new(window, cx).placeholder("127.0.0.1:11434");
            state.set_value("127.0.0.1:11434", window, cx);
            state
        });
        let model = cx.new(|cx| InputState::new(window, cx).placeholder("Installed model name"));
        let subscriptions = [&endpoint, &model].map(|input| {
            cx.subscribe(input, |this, source, event, cx| {
                if matches!(event, InputEvent::Change)
                    && matches!(&this.evidence.review, Some(Ok(review))
                        if review.endpoint.entity_id() == source.entity_id() || review.model.entity_id() == source.entity_id())
                {
                    this.evidence.generation.input_changed();
                    cx.notify();
                }
            })
        });
        Self {
            snapshot,
            preview,
            endpoint,
            model,
            _subscriptions: subscriptions,
        }
    }

    pub(super) fn replace_snapshot(
        &mut self,
        snapshot: PodEvidenceSnapshot,
        window: &mut Window,
        cx: &mut Context<PodPanel>,
    ) {
        self.preview.update(cx, |state, cx| {
            state.set_value(snapshot.as_json().to_owned(), window, cx)
        });
        self.snapshot = snapshot;
    }

    pub(super) fn render(&self, generation: &Generation, cx: &Context<PodPanel>) -> AnyElement {
        let endpoint = parse_endpoint(self.endpoint.read(cx).value().as_str());
        let model = self.model.read(cx).value();
        let model_error = validate_model_name(model.trim())
            .err()
            .filter(|_| !model.trim().is_empty());
        let showing_advice = matches!(
            &generation.state,
            GenerationState::Ready {
                showing_advice: true,
                ..
            }
        );
        let advice_copy = match &generation.state {
            GenerationState::Ready {
                markdown,
                showing_advice: true,
                ..
            } => Some(markdown.clone()),
            _ => None,
        };
        let running = generation.running();
        let tokens = crate::ui::SurfaceTokens::from_app(cx);
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div().flex().flex_wrap().gap_2()
                    .child(div().min_w(px(165.)).flex_1().child(Input::new(&self.endpoint).aria_label("Numeric loopback Ollama address and port")))
                    .child(div().min_w(px(165.)).flex_1().child(Input::new(&self.model).aria_label("Installed local Ollama model name")))
            )
            .child(
                div()
                    .text_xs()
                    .text_color(tokens.muted)
                    .child(endpoint.as_ref().map_or_else(|error| error.to_string(), |endpoint| format!("Destination · {}", endpoint.chat_url())))
                    .child("Inference locality depends on the Ollama daemon’s settings. Use a daemon with cloud features disabled.")
                    .when_some(model_error.as_ref(), |view, error| view.child(error.to_string())),
            )
            .child(
                div().flex().flex_wrap().items_center().gap_2()
                    .child(
                        Button::new("generate-pod-explanation")
                            .label("Generate explanation")
                            .disabled(running || endpoint.is_err() || model.trim().is_empty() || model_error.is_some())
                            .on_click(cx.listener(|this, _, window, cx| this.generate_explanation(window, cx))),
                    )
                    .when(running, |row| row.child(
                        Button::new("cancel-pod-explanation")
                            .label("Cancel generation")
                            .on_click(cx.listener(|this, _, _, cx| {
                                if this.evidence.generation.running() {
                                    this.evidence.generation.invalidate(GenerationState::Cancelled);
                                    cx.notify();
                                }
                            }))
                    ))
                    .when(matches!(&generation.state, GenerationState::Ready { .. }), |row| row.child(
                        Button::new("toggle-pod-explanation")
                            .ghost()
                            .label(if showing_advice { "Show submitted evidence" } else { "Show explanation" })
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let GenerationState::Ready { showing_advice, .. } = &mut this.evidence.generation.state {
                                    *showing_advice = !*showing_advice;
                                    cx.notify();
                                }
                            }))
                    ))
                    .when_some(advice_copy, |row, markdown| row.child(
                        Button::new("copy-pod-explanation")
                            .ghost()
                            .icon(IconName::Copy)
                            .label("Copy advice")
                            .on_click(move |_, window, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(markdown.clone()));
                                crate::ui::toast_success(
                                    "Explanation copied",
                                    "Copied AI diagnosis to clipboard.",
                                    window,
                                    cx,
                                );
                            })
                    ))
            )
            .when_some(generation.status(), |view, status| view.child(status))
            .child(
                div()
                    .text_xs()
                    .text_color(tokens.muted)
                    .child(if showing_advice {
                        "Model advice for review · rendered as native Markdown.".to_owned()
                    } else {
                        format!("Evidence JSON · Up to {POD_EVIDENCE_CONDITION_LIMIT} conditions and {POD_EVIDENCE_EVENT_LIMIT} events. Review retained log excerpts before generating.")
                    }),
            )
            .child(match &generation.state {
                GenerationState::Ready {
                    markdown,
                    scroll,
                    showing_advice: true,
                } => div()
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .rounded_lg()
                    .bg(tokens.pane)
                    .border_1()
                    .border_color(tokens.hairline)
                    .overflow_hidden()
                    .child(
                        div()
                            .id("pod-explanation-markdown")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(scroll)
                            .p_4()
                            .child(crate::ui::markdown::render_markdown(markdown, cx)),
                    )
                    .child(Scrollbar::new(scroll))
                    .into_any_element(),
                _ => div()
                    .flex_1()
                    .min_h_0()
                    .child(
                        Textarea::new(&self.preview)
                            .h(relative(1.))
                            .readonly(true)
                            .font_family("monospace")
                            .aria_label("Exact submitted evidence, read only"),
                    )
                    .into_any_element(),
            })
            .into_any_element()
    }
}

impl Generation {
    fn status(&self) -> Option<AnyElement> {
        Some(match &self.state {
            GenerationState::Idle | GenerationState::Ready { .. } => return None,
            GenerationState::Running(bytes) => div()
                .id("pod-explanation-progress")
                .role(Role::Status)
                .child(format!("Generating · {bytes} output bytes received"))
                .into_any_element(),
            GenerationState::Cancelled => div()
                .id("pod-explanation-cancelled")
                .role(Role::Status)
                .child("Generation canceled.")
                .into_any_element(),
            GenerationState::Failed(
                error @ (OllamaError::ModelUnavailable | OllamaError::Transport),
            ) => Alert::warning("pod-explanation-unavailable", error.to_string())
                .title("Local Ollama unavailable")
                .into_any_element(),
            GenerationState::Failed(error) => {
                Alert::error("pod-explanation-error", error.to_string())
                    .title("Could not generate explanation")
                    .into_any_element()
            }
        })
    }
}

impl PodPanel {
    fn generate_explanation(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !self.evidence.is_open()
            || self.evidence.generation.running()
            || !matches!(&self.details, Details::Ready { uid, .. } if self.evidence.permits(uid))
        {
            return;
        }
        let Some(Ok(review)) = &self.evidence.review else {
            return;
        };
        let model = review.model.read(cx).value().trim().to_owned();
        let Ok(endpoint) = parse_endpoint(review.endpoint.read(cx).value().as_str()) else {
            return;
        };
        if validate_model_name(&model).is_err() {
            return;
        }
        let snapshot = review.snapshot.clone();
        let (progress, mut updates) = watch::channel(0);
        self.evidence
            .generation
            .invalidate(GenerationState::Running(0));
        let revision = self.evidence.generation.revision;
        let mut response = run_on_tokio(&self.runtime, async move {
            explain_pod(endpoint, &model, &snapshot, progress).await
        });
        self.evidence.generation.request = Some(cx.spawn_in(window, async move |this, cx| {
            let result = loop {
                tokio::select! {
                    biased;
                    result = &mut response => break result,
                    update = updates.changed() => {
                        if update.is_err() {
                            break response.await;
                        }
                        let bytes = *updates.borrow_and_update();
                        if !this.update_in(cx, |this, _, cx| {
                            let generation = &mut this.evidence.generation;
                            if !generation.accepts(revision) { return false; }
                            generation.state = GenerationState::Running(bytes);
                            cx.notify();
                            true
                        }).unwrap_or(false) {
                            return;
                        }
                    }
                }
            };
            let _ = this.update_in(cx, |this, _, cx| {
                let generation = &mut this.evidence.generation;
                if !generation.accepts(revision) {
                    return;
                }
                generation.request = None;
                generation.state = match result.unwrap_or(Err(OllamaError::Transport)) {
                    Ok(advice) => GenerationState::Ready {
                        markdown: advice_markdown(&advice),
                        scroll: ScrollHandle::default(),
                        showing_advice: true,
                    },
                    Err(OllamaError::Cancelled) => GenerationState::Cancelled,
                    Err(error) => GenerationState::Failed(error),
                };
                cx.notify();
            });
        }));
        cx.notify();
    }
}

fn parse_endpoint(input: &str) -> Result<OllamaEndpoint, OllamaError> {
    let address = input
        .trim()
        .parse::<SocketAddr>()
        .map_err(|_| OllamaError::InvalidEndpoint)?;
    OllamaEndpoint::new(address)
}

fn advice_markdown(advice: &PodAdvice) -> String {
    let mut md = format!("## Diagnosis\n\n{}", advice.diagnosis.trim());
    if !advice.follow_up_checks.is_empty() {
        md.push_str("\n\n## Suggested checks\n\n");
        for check in &advice.follow_up_checks {
            let _ = writeln!(md, "- {check}");
        }
    }
    md.push_str("\n\n## Evidence cited\n\n");
    if advice.evidence_ids.is_empty() {
        md.push_str("_None._");
    } else {
        let cited = advice
            .evidence_ids
            .iter()
            .map(|id| format!("`{id}`"))
            .collect::<Vec<_>>()
            .join(" · ");
        md.push_str(&cited);
    }
    md
}

#[cfg(test)]
fn advice_text(advice: PodAdvice) -> String {
    let mut text = advice.diagnosis;
    if !advice.follow_up_checks.is_empty() {
        text.push_str("\n\nSuggested checks\n");
        for check in advice.follow_up_checks {
            let _ = writeln!(text, "• {check}");
        }
    }
    text.push_str("\n\nEvidence IDs cited\n");
    if advice.evidence_ids.is_empty() {
        text.push_str("None.");
    } else {
        text.push_str(&advice.evidence_ids.join(", "));
    }
    text
}

#[cfg(test)]
mod tests {
    use lente_kube::pod_details::{
        PodConditionEvidence, PodEventEvidence, PodEventsEvidence, PodEvidence, PodOwnerEvidence,
        PodStatusEvidence,
    };

    use super::{
        Generation, GenerationState, OllamaError, PodAdvice, PodEvidenceSnapshot, advice_text,
        parse_endpoint, validate_model_name,
    };

    #[test]
    fn snapshot_and_advice_use_the_same_citable_ids() {
        let evidence = PodEvidence {
            status: PodStatusEvidence {
                phase: Some("Running"),
                status_reason: Some("CrashLoopBackOff"),
                conditions: vec![PodConditionEvidence {
                    kind: "Ready",
                    status: Some("False"),
                    last_transition_time: None,
                }],
                conditions_truncated: false,
            },
            owner: PodOwnerEvidence::Controller {
                kind: "ReplicaSet",
                name: "fixture-rs".into(),
            },
            events: PodEventsEvidence::Ready {
                events: vec![PodEventEvidence {
                    id: "event-0123456789abcdef".into(),
                    reason: "BackOff",
                    kind: Some("Warning"),
                    last_observed: None,
                    count: Some(3),
                    count_capped: false,
                }],
                truncated: false,
            },
        };
        let snapshot = PodEvidenceSnapshot::new("team", "web", "pod-fixture", &evidence).unwrap();
        let preview = snapshot.as_json();
        assert!(preview.contains("\"uid\": \"pod-fixture\""));
        for id in snapshot.evidence_ids() {
            assert!(preview.contains(&format!("\"id\": \"{id}\"")));
        }
        let advice = advice_text(PodAdvice {
            diagnosis: "Repeated restarts.".into(),
            follow_up_checks: vec!["Review the container state.".into()],
            evidence_ids: vec!["condition-1".into(), "event-0123456789abcdef".into()],
        });
        assert!(advice.contains("Evidence IDs cited\ncondition-1, event-0123456789abcdef"));
    }

    #[test]
    fn edits_cancel_the_active_generation_and_new_runs_reject_late_results() {
        let mut generation = Generation::default();
        assert!(!generation.running());
        generation.invalidate(GenerationState::Running(0));
        let first = generation.revision;
        assert!(generation.accepts(first));
        generation.input_changed();
        assert!(matches!(generation.state, GenerationState::Cancelled));
        assert!(!generation.accepts(first));
        generation.invalidate(GenerationState::Running(0));
        let current = generation.revision;
        assert!(!generation.accepts(first));
        assert!(generation.accepts(current));
        generation.reset();
        assert!(!generation.accepts(current));
        assert!(matches!(generation.state, GenerationState::Idle));
    }

    #[test]
    fn destination_matches_the_backend_path_and_rejects_non_loopback_inputs() {
        assert_eq!(
            parse_endpoint("[::1]:11434").unwrap().chat_url(),
            "http://[::1]:11434/api/chat"
        );
        for input in [
            "localhost:11434",
            "http://127.0.0.1:11434",
            "192.0.2.1:11434",
            "127.0.0.1:0",
        ] {
            assert!(matches!(
                parse_endpoint(input),
                Err(OllamaError::InvalidEndpoint)
            ));
        }
        assert!(validate_model_name("qwen2.5:7b").is_ok());
        assert_eq!(
            validate_model_name("foo:cloud"),
            Err(OllamaError::InvalidModel)
        );
    }
}
