use std::collections::VecDeque;

use gpui_kit::component::{
    ActiveTheme, Disableable, IconName, Selectable,
    alert::Alert,
    button::{Button, ButtonVariants},
    checkbox::Checkbox,
    input::{Input, InputEvent, InputState},
    scroll::Scrollbar,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::pod_session::{
    OutputStream, PodSessionEvent, PodSessionExit, PodSessionHandle, PodSessionRequest,
    PodSessionTarget, SessionMode,
};

use super::{Details, PodPanel, run_on_tokio};
use crate::browser::resources::status_pill;

pub(super) const SESSIONS_TAB: usize = 7;

const MAX_LINES: usize = 2_000;
const MAX_LINE_BYTES: usize = 4_096;
const SIZE_PRESETS: [(u16, u16, &str); 3] =
    [(80, 24, "80×24"), (120, 36, "120×36"), (160, 48, "160×48")];

#[derive(Clone, Copy, PartialEq, Eq)]
enum ModeKind {
    Exec,
    Attach,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SessionPhase {
    Idle,
    Connecting,
    Connected,
    Exited(PodSessionExit),
    Closed,
    Failed(String),
}

impl SessionPhase {
    fn label(&self) -> String {
        match self {
            Self::Idle => "Disconnected".into(),
            Self::Connecting => "Connecting…".into(),
            Self::Connected => "Connected".into(),
            Self::Exited(exit) => match exit.exit_code {
                Some(0) => "Exited (0)".into(),
                Some(code) => format!("Exited ({code})"),
                None => "Exited".into(),
            },
            Self::Closed => "Closed".into(),
            Self::Failed(_) => "Failed".into(),
        }
    }

    fn active(&self) -> bool {
        matches!(self, Self::Connecting | Self::Connected)
    }
}

#[derive(Default)]
struct TerminalBuffer {
    lines: VecDeque<String>,
    current: String,
    ansi: AnsiStripper,
}

impl TerminalBuffer {
    fn clear(&mut self) {
        self.lines.clear();
        self.current.clear();
        self.ansi = AnsiStripper::default();
    }

    fn push(&mut self, stream: OutputStream, text: &str) {
        let cleaned = self.ansi.strip(text);
        if cleaned.is_empty() {
            return;
        }
        let prefix = match stream {
            OutputStream::Stdout => "",
            OutputStream::Stderr => "[stderr] ",
        };
        if self.current.is_empty() && !prefix.is_empty() {
            self.current.push_str(prefix);
        }
        for ch in cleaned.chars() {
            match ch {
                '\n' => {
                    let line = std::mem::take(&mut self.current);
                    self.push_line(line);
                }
                '\r' => {
                    self.current.clear();
                }
                '\x08' => {
                    self.current.pop();
                }
                c if c.is_control() && c != '\t' => {}
                c => {
                    if self.current.len() < MAX_LINE_BYTES {
                        self.current.push(c);
                    }
                }
            }
        }
    }

    fn push_line(&mut self, line: String) {
        if self.lines.len() >= MAX_LINES {
            self.lines.pop_front();
        }
        self.lines.push_back(line);
    }

    fn visible_lines(&self) -> Vec<String> {
        let mut out: Vec<String> = self.lines.iter().cloned().collect();
        if !self.current.is_empty() {
            out.push(self.current.clone());
        }
        out
    }

    fn text(&self) -> String {
        self.visible_lines().join("\n")
    }
}

/// Strips CSI/OSC ANSI escape sequences across chunk boundaries so interactive
/// shell output renders cleanly in plain monospace text.
#[derive(Default)]
struct AnsiStripper {
    state: AnsiState,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum AnsiState {
    #[default]
    Normal,
    Esc,
    Csi,
    Osc,
    OscEsc,
}

impl AnsiStripper {
    fn strip(&mut self, input: &str) -> String {
        let mut out = String::with_capacity(input.len());
        for ch in input.chars() {
            match self.state {
                AnsiState::Normal => {
                    if ch == '\x1b' {
                        self.state = AnsiState::Esc;
                    } else {
                        out.push(ch);
                    }
                }
                AnsiState::Esc => match ch {
                    '[' => self.state = AnsiState::Csi,
                    ']' => self.state = AnsiState::Osc,
                    _ => self.state = AnsiState::Normal,
                },
                AnsiState::Csi => {
                    if ('@'..='~').contains(&ch) {
                        self.state = AnsiState::Normal;
                    }
                }
                AnsiState::Osc => {
                    if ch == '\x07' {
                        self.state = AnsiState::Normal;
                    } else if ch == '\x1b' {
                        self.state = AnsiState::OscEsc;
                    }
                }
                AnsiState::OscEsc => {
                    self.state = AnsiState::Normal;
                }
            }
        }
        out
    }
}

pub(super) struct SessionView {
    mode: ModeKind,
    tty: bool,
    cols: u16,
    rows: u16,
    command_input: Entity<InputState>,
    stdin_input: Entity<InputState>,
    container: Option<String>,
    phase: SessionPhase,
    handle: Option<PodSessionHandle>,
    task: Option<Task<()>>,
    revision: u64,
    buffer: TerminalBuffer,
    scroll: ScrollHandle,
    _subscriptions: [Subscription; 1],
}

impl SessionView {
    pub(super) fn new(window: &mut Window, cx: &mut Context<PodPanel>) -> Self {
        let command_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value("/bin/sh")
                .placeholder("/bin/sh")
        });
        let stdin_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Send command line and press Enter…")
        });
        let sub = cx.subscribe_in(&stdin_input, window, |this, _, event, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.send_session_line(window, cx);
            }
        });
        Self {
            mode: ModeKind::Exec,
            tty: true,
            cols: 120,
            rows: 36,
            command_input,
            stdin_input,
            container: None,
            phase: SessionPhase::Idle,
            handle: None,
            task: None,
            revision: 0,
            buffer: TerminalBuffer::default(),
            scroll: ScrollHandle::default(),
            _subscriptions: [sub],
        }
    }

    pub(super) fn set_default_container(&mut self, container: Option<String>) {
        if self.container.is_none() {
            self.container = container;
        }
    }

    pub(super) fn cancel(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.task = None;
        if let Some(handle) = self.handle.take() {
            handle.close();
        }
        if self.phase.active() {
            self.phase = SessionPhase::Closed;
        }
    }
}

fn parse_command_args(raw: &str) -> Result<Vec<String>, &'static str> {
    let args: Vec<String> = raw.split_whitespace().map(str::to_owned).collect();
    if args.is_empty() {
        return Err("Enter a command to run in the container (for example /bin/sh).");
    }
    Ok(args)
}

impl PodPanel {
    fn session_connect(&mut self, cx: &mut Context<Self>) {
        let Some(uid) = self.verified_action_uid().map(str::to_owned) else {
            self.session.phase = SessionPhase::Failed(
                "Pod identity could not be verified. Select the Pod again from the list.".into(),
            );
            cx.notify();
            return;
        };
        let Some(container) = self
            .session
            .container
            .clone()
            .or_else(|| self.available_containers.first().cloned())
        else {
            self.session.phase =
                SessionPhase::Failed("This Pod has no selectable containers.".into());
            cx.notify();
            return;
        };
        self.session.container = Some(container.clone());

        let mode = match self.session.mode {
            ModeKind::Exec => {
                let raw = self.session.command_input.read(cx).value();
                match parse_command_args(raw.as_str()) {
                    Ok(command) => SessionMode::Exec { command },
                    Err(msg) => {
                        self.session.phase = SessionPhase::Failed(msg.into());
                        cx.notify();
                        return;
                    }
                }
            }
            ModeKind::Attach => SessionMode::Attach,
        };

        self.session.cancel();
        self.session.buffer.clear();
        self.session.phase = SessionPhase::Connecting;
        let revision = self.session.revision;
        let request = PodSessionRequest {
            target: PodSessionTarget {
                namespace: self.access.namespace_name().to_owned(),
                pod_name: self.target.name.clone(),
                pod_uid: uid,
                container,
            },
            mode,
            tty: self.session.tty,
            cols: self.session.cols,
            rows: self.session.rows,
        };
        let access = self.access.clone();
        let opened = run_on_tokio(&self.runtime, access.open_pod_session(request));
        self.session.task = Some(cx.spawn(async move |this, cx| {
            let result = match opened.await {
                Ok(Ok(pair)) => pair,
                Ok(Err(error)) => {
                    let _ = this.update(cx, |this, cx| {
                        if this.session.revision == revision {
                            this.session.phase = SessionPhase::Failed(error.to_string());
                            this.session.task = None;
                            cx.notify();
                        }
                    });
                    return;
                }
                Err(_) => {
                    let _ = this.update(cx, |this, cx| {
                        if this.session.revision == revision {
                            this.session.phase =
                                SessionPhase::Failed("The session could not start.".into());
                            this.session.task = None;
                            cx.notify();
                        }
                    });
                    return;
                }
            };

            let (handle, mut events) = result;
            let accepted = this
                .update(cx, |this, cx| {
                    if this.session.revision != revision {
                        return false;
                    }
                    this.session.handle = Some(handle);
                    this.session.phase = SessionPhase::Connected;
                    cx.notify();
                    true
                })
                .unwrap_or(false);
            if !accepted {
                return;
            }

            while let Some(event) = events.recv().await {
                let keep_going = this
                    .update(cx, |this, cx| {
                        if this.session.revision != revision {
                            return false;
                        }
                        match event {
                            PodSessionEvent::Output { stream, text } => {
                                this.session.buffer.push(stream, &text);
                                this.session.scroll.scroll_to_bottom();
                                cx.notify();
                                true
                            }
                            PodSessionEvent::Exited(exit) => {
                                this.session.handle = None;
                                this.session.phase = SessionPhase::Exited(exit);
                                this.session.task = None;
                                cx.notify();
                                false
                            }
                            PodSessionEvent::Closed => {
                                this.session.handle = None;
                                this.session.phase = SessionPhase::Closed;
                                this.session.task = None;
                                cx.notify();
                                false
                            }
                            PodSessionEvent::Error(err) => {
                                this.session.handle = None;
                                this.session.phase = SessionPhase::Failed(err.to_string());
                                this.session.task = None;
                                cx.notify();
                                false
                            }
                        }
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        }));
        cx.notify();
    }

    fn send_session_line(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(handle) = &self.session.handle else {
            return;
        };
        let line = self.session.stdin_input.read(cx).value();
        let mut bytes = line.as_bytes().to_vec();
        bytes.push(b'\n');
        if handle.try_send_input(bytes).is_ok() {
            self.session.stdin_input.update(cx, |input, cx| {
                input.set_value("", window, cx);
            });
            cx.notify();
        }
    }

    fn send_session_control(&mut self, byte: u8, cx: &mut Context<Self>) {
        if let Some(handle) = &self.session.handle {
            let _ = handle.try_send_input(vec![byte]);
            cx.notify();
        }
    }

    fn apply_session_size(&mut self, cols: u16, rows: u16, cx: &mut Context<Self>) {
        self.session.cols = cols;
        self.session.rows = rows;
        if let Some(handle) = &self.session.handle {
            let _ = handle.try_resize(cols, rows);
        }
        cx.notify();
    }

    pub(super) fn session_view(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let active = self.session.phase.active();
        let connected = self.session.phase == SessionPhase::Connected;
        let container_label = self
            .session
            .container
            .as_deref()
            .or_else(|| self.available_containers.first().map(String::as_str))
            .unwrap_or("—");
        let mode_label = match self.session.mode {
            ModeKind::Exec => "Exec",
            ModeKind::Attach => "Attach",
        };
        let phase_color = match &self.session.phase {
            SessionPhase::Connected => theme.success,
            SessionPhase::Connecting => theme.primary,
            SessionPhase::Exited(exit) if exit.exit_code == Some(0) => theme.success,
            SessionPhase::Exited(_) | SessionPhase::Failed(_) => theme.danger,
            SessionPhase::Idle | SessionPhase::Closed => theme.muted_foreground,
        };
        let verified =
            matches!(&self.details, Details::Ready { .. }) && self.verified_action_uid().is_some();
        let lines = self.session.buffer.visible_lines();

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .bg(theme.sidebar)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(
                                div()
                                    .flex()
                                    .text_color(theme.primary)
                                    .child(IconName::SquareTerminal),
                            )
                            .child(format!(
                                "{} · {}/{} · container {} · {} ({}×{})",
                                self.access.context_name(),
                                self.access.namespace_name(),
                                self.target.name,
                                container_label,
                                mode_label,
                                self.session.cols,
                                self.session.rows
                            )),
                    )
                    .child(status_pill(self.session.phase.label(), phase_color)),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .children([(ModeKind::Exec, "Exec"), (ModeKind::Attach, "Attach")].map(
                        |(mode, label)| {
                            Button::new(("session-mode", mode as usize))
                                .label(label)
                                .selected(self.session.mode == mode)
                                .disabled(active)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.session.mode = mode;
                                    cx.notify();
                                }))
                        },
                    ))
                    .children(self.available_containers.iter().enumerate().map(|(i, name)| {
                        let selected = self.session.container.as_deref() == Some(name.as_str());
                        let chosen = name.clone();
                        Button::new(("session-container", i))
                            .ghost()
                            .label(name.clone())
                            .selected(selected)
                            .disabled(active)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.session.container = Some(chosen.clone());
                                cx.notify();
                            }))
                    }))
                    .child(
                        Checkbox::new("session-tty")
                            .label("TTY")
                            .checked(self.session.tty)
                            .disabled(active)
                            .on_change(cx.listener(|this, checked, _, cx| {
                                this.session.tty = *checked;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .when(self.session.mode == ModeKind::Exec, |bar| {
                        bar.child(
                            div().flex_1().min_w(px(160.)).child(
                                Input::new(&self.session.command_input)
                                    .aria_label("Container exec command")
                                    .disabled(active),
                            ),
                        )
                    })
                    .children(SIZE_PRESETS.iter().map(|(cols, rows, label)| {
                        let cols = *cols;
                        let rows = *rows;
                        Button::new(("session-size", usize::from(cols)))
                            .ghost()
                            .label(*label)
                            .selected(self.session.cols == cols && self.session.rows == rows)
                            .disabled(!self.session.tty)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.apply_session_size(cols, rows, cx);
                            }))
                    }))
                    .child(if active {
                        Button::new("session-disconnect")
                            .label("Disconnect")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.session.cancel();
                                cx.notify();
                            }))
                    } else {
                        Button::new("session-connect")
                            .label(if matches!(self.session.phase, SessionPhase::Idle) {
                                "Connect"
                            } else {
                                "Reconnect"
                            })
                            .disabled(!verified || self.available_containers.is_empty())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.session_connect(cx);
                            }))
                    })
                    .child(
                        Button::new("session-copy")
                            .ghost()
                            .icon(IconName::Copy)
                            .label("Copy")
                            .disabled(lines.is_empty())
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    this.session.buffer.text(),
                                ));
                            })),
                    ),
            )
            .when_some(
                match &self.session.phase {
                    SessionPhase::Failed(err) => Some(err.clone()),
                    SessionPhase::Exited(PodSessionExit {
                        message: Some(msg), ..
                    }) => Some(msg.clone()),
                    _ => None,
                },
                |view, message| {
                    view.child(
                        Alert::error("session-error", message).title("Interactive session status"),
                    )
                },
            )
            .child(
                div()
                    .flex_1()
                    .min_h(px(140.))
                    .relative()
                    .rounded_md()
                    .overflow_hidden()
                    .bg(theme.sidebar)
                    .border_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .id("pod-session-output")
                            .size_full()
                            .overflow_scroll()
                            .track_scroll(&self.session.scroll)
                            .p_3()
                            .font_family("monospace")
                            .text_xs()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .when(lines.is_empty(), |term| {
                                term.child(
                                    div()
                                        .text_color(theme.muted_foreground)
                                        .child("Session output appears here. Interactive sessions stay separate from AI evidence and close automatically when you leave this Pod or context."),
                                )
                            })
                            .children(lines.into_iter().map(|line| {
                                div().whitespace_nowrap().child(if line.is_empty() {
                                    " ".to_owned()
                                } else {
                                    line
                                })
                            })),
                    )
                    .child(Scrollbar::new(&self.session.scroll)),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&self.session.stdin_input)
                                .aria_label("Interactive session input")
                                .disabled(!connected),
                        ),
                    )
                    .child(
                        Button::new("session-send")
                            .label("Send")
                            .disabled(!connected)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.send_session_line(window, cx);
                            })),
                    )
                    .child(
                        Button::new("session-ctrl-c")
                            .ghost()
                            .label("Ctrl+C")
                            .disabled(!connected)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.send_session_control(0x03, cx);
                            })),
                    )
                    .child(
                        Button::new("session-ctrl-d")
                            .ghost()
                            .label("Ctrl+D")
                            .disabled(!connected)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.send_session_control(0x04, cx);
                            })),
                    ),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{AnsiStripper, MAX_LINES, OutputStream, TerminalBuffer, parse_command_args};

    #[test]
    fn ansi_stripper_handles_csi_osc_and_split_sequences() {
        let mut stripper = AnsiStripper::default();
        assert_eq!(stripper.strip("\x1b[32mhello\x1b[0m"), "hello");
        assert_eq!(stripper.strip("\x1b]0;title\x07world"), "world");
        let a = stripper.strip("left\x1b[1;");
        let b = stripper.strip("31mright");
        assert_eq!(format!("{a}{b}"), "leftright");
    }

    #[test]
    fn terminal_buffer_bounds_scrollback_and_labels_stderr() {
        let mut buf = TerminalBuffer::default();
        buf.push(OutputStream::Stdout, "line-1\nline-2\n");
        buf.push(OutputStream::Stderr, "warn\n");
        assert_eq!(buf.visible_lines(), ["line-1", "line-2", "[stderr] warn"]);

        for i in 0..(MAX_LINES + 50) {
            buf.push(OutputStream::Stdout, &format!("row-{i}\n"));
        }
        assert_eq!(buf.lines.len(), MAX_LINES);
        assert_eq!(buf.lines.back().map(String::as_str), Some("row-2049"));
    }

    #[test]
    fn command_parser_requires_non_empty_command() {
        assert!(parse_command_args("   ").is_err());
        assert_eq!(
            parse_command_args("/bin/sh -c id").unwrap(),
            ["/bin/sh", "-c", "id"]
        );
    }
}
