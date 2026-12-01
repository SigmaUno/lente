use std::time::{SystemTime, UNIX_EPOCH};

use gpui_kit::component::{StyledExt, alert::Alert, button::Button};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::{
    kubeconfig::{ExecEnvironmentAction, ExecHelperInvocation, PendingExecApproval},
    session::KubeSession,
};

use super::{Browser, BrowserView, loading, run_on_tokio};

#[derive(Default)]
enum State {
    #[default]
    Idle,
    Inspecting,
    Review {
        pending: Box<PendingExecApproval>,
        revealed: bool,
    },
    Opening,
    Connected(KubeSession),
    Failed(String),
}

#[derive(Default)]
pub(super) struct CredentialApproval {
    revision: u64,
    state: State,
    task: Option<Task<()>>,
}

impl CredentialApproval {
    pub(super) fn clear(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.task = None;
        self.state = State::Idle;
    }

    pub(super) fn session(&self) -> Option<&KubeSession> {
        let State::Connected(session) = &self.state else {
            return None;
        };
        let expired = session.valid_until().is_some_and(|expiry| {
            expiry
                <= SystemTime::now()
                    .try_into()
                    .unwrap_or_else(|_| UNIX_EPOCH.try_into().expect("Unix epoch is representable"))
        });
        (!expired).then_some(session)
    }

    pub(super) fn view(&self, cx: &Context<Browser>) -> AnyElement {
        let revision = self.revision;
        match &self.state {
            State::Inspecting => loading("Inspecting credential helper…"),
            State::Opening => loading("Opening approved session…"),
            State::Review { pending, revealed } => {
                let identity = pending.identity();
                let revealed = *revealed;
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_3()
                    .child(div().font_semibold().child("Approve credential helper"))
                    .child(format!("Executable · {:?}", identity.executable))
                    .child(format!("Cluster endpoint (redacted) · {}", identity.cluster_endpoint))
                    .child(format!("Context · {:?}   Namespace · {}", identity.context, identity.namespace))
                    .child(format!("Kubeconfig user · {:?}", identity.user))
                    .when(identity.provides_cluster_info, |view| {
                        view.child("Kube-rs will pass cluster information to this helper.")
                    })
                    .child("Approval runs this program locally with your permissions and allows it to refresh credentials until you change kubeconfig, context, or namespace.")
                    .child(
                        Button::new("reveal-invocation")
                            .label(if revealed { "Hide arguments and environment" } else { "Reveal arguments and environment" })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if this.credentials.revision == revision
                                    && let State::Review { revealed, .. } = &mut this.credentials.state
                                {
                                    *revealed = !*revealed;
                                    cx.notify();
                                }
                            })),
                    )
                    .when(revealed, |view| view.child(invocation_details(pending.reveal_invocation())))
                    .child(
                        div().flex().gap_2()
                            .child(Button::new("approve-credential-helper").label("Approve and run helper")
                                .on_click(cx.listener(move |this, _, _, cx| this.approve_helper(revision, cx))))
                            .child(Button::new("cancel-credential-review").label("Cancel")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if this.credentials.revision == revision {
                                        this.credentials.clear();
                                        cx.notify();
                                    }
                                }))),
                    )
                    .into_any_element()
            }
            state => {
                let message = match state {
                    State::Failed(error) => error.clone(),
                    State::Connected(_) => "This scope needs a new credential approval.".into(),
                    _ => "Review the helper before letting Lente run it for this scope.".into(),
                };
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        Alert::warning("credential-helper", message)
                            .title("Credential helper requires approval"),
                    )
                    .child(
                        Button::new("inspect-credential-helper")
                            .label("Review credential helper")
                            .on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.inspect_helper(revision, cx)
                                }),
                            ),
                    )
                    .into_any_element()
            }
        }
    }
}

fn invocation_details(invocation: ExecHelperInvocation<'_>) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(div().font_semibold().child("Arguments"))
        .when(invocation.args.is_empty(), |view| {
            view.child("No arguments.")
        })
        .children(invocation.args.iter().enumerate().map(|(index, arg)| {
            div()
                .font_family("monospace")
                .child(format!("{}  {arg:?}", index + 1))
        }))
        .child(div().font_semibold().child("Environment changes"))
        .child("The helper inherits Lente’s environment with these changes applied.")
        .children(invocation.environment.into_iter().map(|change| {
            let name = change.name;
            let text = match change.action {
                ExecEnvironmentAction::Set(value) => format!("Set {name:?} to {value:?}"),
                ExecEnvironmentAction::Remove => format!("Remove {name:?}"),
                ExecEnvironmentAction::GeneratedExecInfo => format!("Generate {name:?} at runtime"),
            };
            div().font_family("monospace").child(text)
        }))
}

impl Browser {
    fn inspect_helper(&mut self, revision: u64, cx: &mut Context<Self>) {
        if self.credentials.revision != revision
            || !matches!(self.view, BrowserView::CredentialsRequired)
            || matches!(
                self.credentials.state,
                State::Inspecting | State::Review { .. } | State::Opening
            )
        {
            return;
        }
        let (Some(config), Some(context)) = (self.kubeconfig(), self.context.clone()) else {
            return;
        };
        let namespace = self.namespace_override.clone();
        self.credentials.clear();
        let revision = self.credentials.revision;
        self.credentials.state = State::Inspecting;
        let inspect = cx.background_spawn(async move {
            config.inspect_exec(Some(&context), namespace.as_deref())
        });
        self.credentials.task = Some(cx.spawn(async move |this, cx| {
            let result = inspect.await;
            let _ = this.update(cx, |this, cx| {
                if this.credentials.revision != revision {
                    return;
                }
                this.credentials.task = None;
                this.credentials.state = match result {
                    Ok(Some(pending)) => {
                        this.effective_namespace = Some(pending.identity().namespace.clone());
                        State::Review {
                            pending: Box::new(pending),
                            revealed: false,
                        }
                    }
                    Ok(None) => {
                        State::Failed("The selected context has no supported exec helper.".into())
                    }
                    Err(error) => State::Failed(error.to_string()),
                };
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn approve_helper(&mut self, revision: u64, cx: &mut Context<Self>) {
        if self.credentials.revision != revision
            || !matches!(self.view, BrowserView::CredentialsRequired)
            || !matches!(self.credentials.state, State::Review { .. })
        {
            return;
        }
        let State::Review { pending, .. } =
            std::mem::replace(&mut self.credentials.state, State::Opening)
        else {
            return;
        };
        let response = run_on_tokio(self.runtime.handle(), async move {
            let approved = pending.approve();
            let session = approved
                .open_session()
                .await
                .map_err(|error| error.to_string())?;
            let scope = session.scope();
            if scope.context != approved.identity().context
                || scope.namespace != approved.identity().namespace
            {
                return Err("The credential session did not match the approved scope.".into());
            }
            Ok(session)
        });
        self.credentials.task = Some(cx.spawn(async move |this, cx| {
            let result = response.await;
            let _ = this.update(cx, |this, cx| {
                if this.credentials.revision != revision {
                    return;
                }
                this.credentials.task = None;
                match result {
                    Ok(Ok(session)) => {
                        this.credentials.state = State::Connected(session);
                        this.refresh(cx);
                    }
                    Ok(Err(error)) => this.credentials.state = State::Failed(error),
                    Err(_) => {
                        this.credentials.state =
                            State::Failed("The session request ended unexpectedly.".into())
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::{CredentialApproval, State};

    #[cfg(unix)]
    #[test]
    fn inspection_resolves_the_fixture_and_redacts_the_endpoint_without_executing() {
        use std::{fs, os::unix::fs::PermissionsExt};

        use lente_kube::kubeconfig::{ExecEnvironmentAction, TrustedKubeconfig};

        let dir = tempfile::tempdir().unwrap();
        let helper = dir.path().join("fixture-helper");
        fs::write(&helper, []).unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.path().join("config");
        fs::write(
            &path,
            format!(
                r#"
apiVersion: v1
kind: Config
current-context: team
clusters:
  - name: cluster
    cluster:
      server: https://example.invalid:6443/private-path
contexts:
  - name: team
    context:
      cluster: cluster
      namespace: context-default
      user: fixture
users:
  - name: fixture
    user:
      exec:
        command: {helper:?}
        apiVersion: client.authentication.k8s.io/v1
        interactiveMode: Never
        args: [fixture-argument]
        env:
          - name: FIXTURE_ENV
            value: fixture-value
"#
            ),
        )
        .unwrap();
        let config = TrustedKubeconfig::load(Some(&path)).unwrap();
        let pending = config
            .inspect_exec(Some("team"), Some("override"))
            .unwrap()
            .unwrap();
        let identity = pending.identity();
        assert_eq!(identity.executable, helper.canonicalize().unwrap());
        assert_eq!(identity.cluster_endpoint, "https://example.invalid:6443");
        assert_eq!(identity.namespace, "override");

        let invocation = pending.reveal_invocation();
        assert_eq!(invocation.args, ["fixture-argument"]);
        assert!(invocation.environment.iter().any(|entry| {
            entry.name == "FIXTURE_ENV"
                && matches!(&entry.action, ExecEnvironmentAction::Set(value) if value == "fixture-value")
        }));
    }

    #[test]
    fn clearing_approval_invalidates_an_earlier_scope() {
        let mut approval = CredentialApproval {
            state: State::Opening,
            ..CredentialApproval::default()
        };
        let opening_revision = approval.revision;
        approval.clear();
        assert_ne!(approval.revision, opening_revision);
        assert!(matches!(approval.state, State::Idle));
        assert!(approval.session().is_none());
    }
}
