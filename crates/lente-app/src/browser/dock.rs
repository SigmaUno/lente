//! Resizable and collapsible bottom workbench dock (`Terminal` & `AI` tabs)
//! backed by real local PTY sessions (`alacritty_terminal::tty`).
//!
//! - **Terminal** launches an interactive local shell (`$SHELL`) with the active
//!   cluster context (`KUBECONFIG`, `LENTE_CONTEXT`, `LENTE_NAMESPACE`) injected.
//! - **AI** launches a local PTY that immediately `exec`s the chosen AI CLI
//!   (`codex`, `agy`, `claude`, `gemini`, `opencode`, `aider`, or any custom
//!   command).

use std::collections::HashMap;

use gpui_kit::component::{
    ActiveTheme, Disableable, Icon, IconName, Selectable,
    alert::Alert,
    button::{Button, ButtonVariants},
    input::{Input, InputEvent, InputState},
    scroll::Scrollbar,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::Browser;
use crate::ui::{
    SurfaceTokens,
    local_pty::{
        AI_CLI_PRESETS, LocalPtyConfig, LocalPtyEvent, LocalPtySession, default_ai_command,
        default_shell_label, detect_installed_ai_clis, save_ai_command,
    },
    meta_chip, status_chip,
    terminal::{TerminalPalette, key_down_to_vt_bytes, paste_bytes, render_rows},
    toast_success,
};

pub(super) const DEFAULT_DOCK_HEIGHT: Pixels = px(300.);
pub(super) const MIN_DOCK_HEIGHT: Pixels = px(160.);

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

#[derive(Clone, Debug, PartialEq, Eq)]
enum LocalTerminalPhase {
    Idle,
    Running,
    Exited(Option<i32>),
    Failed(String),
}

impl LocalTerminalPhase {
    fn label(&self) -> String {
        match self {
            Self::Idle => "Ready".into(),
            Self::Running => "Running".into(),
            Self::Exited(Some(0)) => "Exited (0)".into(),
            Self::Exited(Some(code)) => format!("Exited ({code})"),
            Self::Exited(None) => "Exited".into(),
            Self::Failed(_) => "Failed".into(),
        }
    }

    fn running(&self) -> bool {
        matches!(self, Self::Running)
    }
}

struct DockTerminalState {
    session: Option<LocalPtySession>,
    phase: LocalTerminalPhase,
    title: Option<String>,
    focus: FocusHandle,
    scroll: ScrollHandle,
    task: Option<Task<()>>,
    revision: u64,
    running_command: Option<String>,
}

impl DockTerminalState {
    fn new(cx: &mut Context<Browser>) -> Self {
        Self {
            session: None,
            phase: LocalTerminalPhase::Idle,
            title: None,
            focus: cx.focus_handle().tab_stop(true),
            scroll: ScrollHandle::default(),
            task: None,
            revision: 0,
            running_command: None,
        }
    }

    fn cancel(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.task = None;
        if let Some(session) = self.session.take() {
            session.shutdown();
        }
        self.title = None;
        self.phase = LocalTerminalPhase::Idle;
    }
}

pub(super) struct WorkbenchDock {
    pub(super) open: bool,
    pub(super) maximized: bool,
    pub(super) height: Pixels,
    pub(super) tabs: Vec<DockTab>,
    pub(super) active: DockTab,
    local_terminal: DockTerminalState,
    ai_terminal: DockTerminalState,
    ai_command: String,
    ai_command_input: Entity<InputState>,
    detected_ai_clis: Vec<String>,
    _ai_input_sub: Subscription,
}

impl WorkbenchDock {
    pub(super) fn new(window: &mut Window, cx: &mut Context<Browser>) -> Self {
        let detected_ai_clis = detect_installed_ai_clis();
        let ai_command = default_ai_command(&detected_ai_clis);
        let initial_cmd = ai_command.clone();
        let ai_command_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(initial_cmd)
                .placeholder("codex, agy, claude, gemini…")
        });
        let ai_input_sub =
            cx.subscribe_in(&ai_command_input, window, |this, _, event, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    let cmd = this.dock.ai_command_input.read(cx).value().to_string();
                    this.select_ai_cli(cmd, window, cx);
                }
            });
        Self {
            open: false,
            maximized: false,
            height: DEFAULT_DOCK_HEIGHT,
            tabs: vec![DockTab::Terminal, DockTab::Ai],
            active: DockTab::Terminal,
            local_terminal: DockTerminalState::new(cx),
            ai_terminal: DockTerminalState::new(cx),
            ai_command,
            ai_command_input,
            detected_ai_clis,
            _ai_input_sub: ai_input_sub,
        }
    }

    fn terminal_state(&self, tab: DockTab) -> &DockTerminalState {
        match tab {
            DockTab::Terminal => &self.local_terminal,
            DockTab::Ai => &self.ai_terminal,
        }
    }

    fn terminal_state_mut(&mut self, tab: DockTab) -> &mut DockTerminalState {
        match tab {
            DockTab::Terminal => &mut self.local_terminal,
            DockTab::Ai => &mut self.ai_terminal,
        }
    }

    pub(super) fn open_tab(&mut self, tab: DockTab) {
        if !self.tabs.contains(&tab) {
            self.tabs.push(tab);
        }
        self.active = tab;
        self.open = true;
    }

    pub(super) fn close_tab(&mut self, tab: DockTab) {
        self.terminal_state_mut(tab).cancel();
        self.tabs.retain(|existing| *existing != tab);
        if self.tabs.is_empty() {
            self.open = false;
            self.maximized = false;
        } else if self.active == tab {
            self.active = self.tabs[0];
        }
    }

    pub(super) fn add_tab(&mut self) -> DockTab {
        if !self.tabs.contains(&DockTab::Terminal) {
            self.open_tab(DockTab::Terminal);
            DockTab::Terminal
        } else if !self.tabs.contains(&DockTab::Ai) {
            self.open_tab(DockTab::Ai);
            DockTab::Ai
        } else {
            self.open = true;
            self.active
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

fn compute_grid_size(viewport: Size<Pixels>, sidebar_w: Pixels, container_h: Pixels) -> (u16, u16) {
    let usable_w = (f32::from(viewport.width) - f32::from(sidebar_w) - 44.0).max(320.0);
    let usable_h = (f32::from(container_h) - 34.0 - 44.0 - 24.0).max(72.0);
    let cols = (usable_w / 7.4).floor().clamp(40.0, 220.0) as u16;
    let rows = (usable_h / 18.0).floor().clamp(6.0, 80.0) as u16;
    (cols, rows)
}

impl Browser {
    /// Open the bottom dock on the local shell **Terminal** tab, starting the
    /// local `$SHELL` PTY immediately if not already running.
    pub(super) fn open_dock_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dock.open_tab(DockTab::Terminal);
        if matches!(self.dock.local_terminal.phase, LocalTerminalPhase::Idle) {
            self.launch_dock_pty(DockTab::Terminal, None, window, cx);
        } else {
            self.dock.local_terminal.focus.focus(window, cx);
            cx.notify();
        }
    }

    /// Open the bottom dock on the **AI** tab, immediately `exec`ing the
    /// configured AI CLI command (`codex`, `agy`, `claude`, …) in a local PTY
    /// if not already running.
    pub(super) fn open_dock_ai(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dock.open_tab(DockTab::Ai);
        if matches!(self.dock.ai_terminal.phase, LocalTerminalPhase::Idle) {
            let cmd = self.dock.ai_command.clone();
            self.launch_dock_pty(DockTab::Ai, Some(cmd), window, cx);
        } else {
            self.dock.ai_terminal.focus.focus(window, cx);
            cx.notify();
        }
    }

    /// Persist a new AI CLI command (preset or custom) and immediately launch
    /// it in the AI dock terminal.
    pub(super) fn select_ai_cli(
        &mut self,
        command: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let trimmed = command.trim().to_owned();
        if trimmed.is_empty() {
            return;
        }
        self.dock.ai_command = trimmed.clone();
        self.dock.ai_command_input.update(cx, |input, cx| {
            input.set_value(trimmed.clone(), window, cx);
        });
        save_ai_command(&trimmed);
        self.dock.open_tab(DockTab::Ai);
        self.launch_dock_pty(DockTab::Ai, Some(trimmed), window, cx);
    }

    fn dock_container_height(&self, window: &Window) -> Pixels {
        if !self.dock.open {
            px(34.)
        } else if self.dock.maximized {
            (window.viewport_size().height - px(140.)).max(MIN_DOCK_HEIGHT)
        } else {
            self.dock.height.clamp(
                MIN_DOCK_HEIGHT,
                (window.viewport_size().height - px(180.)).max(MIN_DOCK_HEIGHT),
            )
        }
    }

    fn launch_dock_pty(
        &mut self,
        tab: DockTab,
        command: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let container_h = self.dock_container_height(window);
        let (cols, rows) =
            compute_grid_size(window.viewport_size(), self.sidebar_width, container_h);
        let palette = TerminalPalette::from_app(cx);

        let mut env_vars = HashMap::new();
        if let Some(path) = self
            .kubeconfig
            .as_ref()
            .and_then(|loaded| loaded.path.as_ref())
        {
            env_vars.insert("KUBECONFIG".into(), path.to_string_lossy().into_owned());
        }
        if let Some(context) = self.context.as_deref() {
            env_vars.insert("LENTE_CONTEXT".into(), context.to_owned());
        }
        if let Some(namespace) = self.effective_namespace.as_deref() {
            env_vars.insert("LENTE_NAMESPACE".into(), namespace.to_owned());
        }

        let state = self.dock.terminal_state_mut(tab);
        state.cancel();
        let revision = state.revision;
        state.running_command = command.clone();

        let config = LocalPtyConfig {
            command,
            working_directory: std::env::current_dir().ok(),
            env: env_vars,
            cols,
            rows,
            palette,
        };

        match LocalPtySession::spawn(config) {
            Ok((session, mut events)) => {
                state.session = Some(session);
                state.phase = LocalTerminalPhase::Running;
                state.focus.focus(window, cx);
                state.task = Some(cx.spawn(async move |this, cx| {
                    while let Some(event) = events.recv().await {
                        let keep_going = this
                            .update(cx, |this, cx| {
                                let term_state = this.dock.terminal_state_mut(tab);
                                if term_state.revision != revision {
                                    return false;
                                }
                                match event {
                                    LocalPtyEvent::Wakeup => {
                                        if let Some(session) = term_state.session.as_ref() {
                                            session.clear_wakeup();
                                            if !session.alt_screen() {
                                                term_state.scroll.scroll_to_bottom();
                                            }
                                        }
                                        cx.notify();
                                        true
                                    }
                                    LocalPtyEvent::Title(title) => {
                                        term_state.title =
                                            (!title.trim().is_empty()).then_some(title);
                                        cx.notify();
                                        true
                                    }
                                    LocalPtyEvent::Exited(code) => {
                                        term_state.phase = LocalTerminalPhase::Exited(code);
                                        term_state.task = None;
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
            }
            Err(err) => {
                state.phase = LocalTerminalPhase::Failed(err.to_string());
            }
        }
        cx.notify();
    }

    fn handle_dock_terminal_key_down(
        &mut self,
        tab: DockTab,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ks = &event.keystroke;
        // Ctrl+Shift+V pastes into the active local PTY.
        if ks.modifiers.control && ks.modifiers.shift && !ks.modifiers.alt {
            match ks.key.as_str() {
                "v" | "V" => {
                    self.paste_into_dock_terminal(tab, cx);
                    cx.stop_propagation();
                    return;
                }
                "c" | "C" => {
                    self.copy_dock_terminal(tab, window, cx);
                    cx.stop_propagation();
                    return;
                }
                _ => {}
            }
        }

        let state = self.dock.terminal_state(tab);
        if !state.phase.running() {
            return;
        }
        let Some(session) = state.session.as_ref() else {
            return;
        };
        if let Some(bytes) = key_down_to_vt_bytes(event, session.app_cursor_mode()) {
            session.write_bytes(bytes);
            cx.stop_propagation();
        }
    }

    fn paste_into_dock_terminal(&self, tab: DockTab, cx: &mut Context<Self>) {
        let state = self.dock.terminal_state(tab);
        if !state.phase.running() {
            return;
        }
        let Some(session) = state.session.as_ref() else {
            return;
        };
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text())
            && !text.is_empty()
        {
            session.write_bytes(paste_bytes(&text, session.bracketed_paste()));
        }
    }

    fn copy_dock_terminal(&self, tab: DockTab, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.dock.terminal_state(tab).session.as_ref() else {
            return;
        };
        let text = session.extract_plain_text();
        if text.is_empty() {
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        toast_success(
            "Terminal copied",
            "Copied terminal scrollback to clipboard.",
            window,
            cx,
        );
    }

    pub(super) fn render_dock(&mut self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let container_height = self.dock_container_height(window);
        let active = self.dock.active;
        let open = self.dock.open;
        let maximized = self.dock.maximized;

        // Keep the live PTY grid synced with the dock dimensions so TUI apps
        // (codex, claude, agy, vim, k9s) reflow smoothly on dock drag/maximize.
        if open {
            let (cols, rows) =
                compute_grid_size(window.viewport_size(), self.sidebar_width, container_height);
            if let Some(session) = self.dock.terminal_state_mut(active).session.as_mut()
                && (session.cols() != cols || session.rows() != rows)
            {
                session.resize(cols, rows);
            }
        }

        let tokens = SurfaceTokens::from_app(cx);
        let tabs = self.dock.tabs.clone();

        let body = if open {
            let content = self.render_dock_terminal_body(active, window, cx);
            Some(
                div()
                    .flex_1()
                    .min_h_0()
                    .p_2()
                    .bg(tokens.canvas)
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .child(content),
            )
        } else {
            None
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
                                let is_running = self.dock.terminal_state(tab).phase.running();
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
                                                    .child(tab.label())
                                                    .when(is_running, |row| {
                                                        row.child(
                                                            div()
                                                                .size(px(6.))
                                                                .rounded_full()
                                                                .bg(tokens.success),
                                                        )
                                                    }),
                                            )
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                match tab {
                                                    DockTab::Terminal => {
                                                        this.open_dock_terminal(window, cx);
                                                    }
                                                    DockTab::Ai => {
                                                        this.open_dock_ai(window, cx);
                                                    }
                                                }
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
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let tab = this.dock.add_tab();
                                        match tab {
                                            DockTab::Terminal => {
                                                this.open_dock_terminal(window, cx);
                                            }
                                            DockTab::Ai => this.open_dock_ai(window, cx),
                                        }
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
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.dock.toggle_open();
                                        if this.dock.open {
                                            match this.dock.active {
                                                DockTab::Terminal => {
                                                    this.open_dock_terminal(window, cx);
                                                }
                                                DockTab::Ai => this.open_dock_ai(window, cx),
                                            }
                                        } else {
                                            cx.notify();
                                        }
                                    })),
                            ),
                    ),
            )
            .when_some(body, |dock, body| dock.child(body))
            .into_any_element()
    }

    fn render_dock_terminal_body(
        &self,
        tab: DockTab,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let tokens = SurfaceTokens::from_app(cx);
        let palette = TerminalPalette::from_app(cx);
        let state = self.dock.terminal_state(tab);
        let running = state.phase.running();
        let focused = state.focus.is_focused(window);
        let has_session = state.session.is_some();
        let vt_rows = state
            .session
            .as_ref()
            .map(|session| session.snapshot_rows(&palette, focused && running))
            .unwrap_or_default();
        let status_tone = match &state.phase {
            LocalTerminalPhase::Running => tokens.success,
            LocalTerminalPhase::Failed(_) => cx.theme().danger,
            LocalTerminalPhase::Exited(Some(code)) if *code != 0 => tokens.warning,
            _ => tokens.muted,
        };
        let context_badge = match (self.context.as_deref(), self.effective_namespace.as_deref()) {
            (Some(ctx), Some(ns)) => Some(format!("{ctx} / {ns}")),
            (Some(ctx), None) => Some(ctx.to_owned()),
            _ => None,
        };

        let toolbar = match tab {
            DockTab::Terminal => div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .overflow_hidden()
                        .child(status_chip(state.phase.label(), status_tone))
                        .child(meta_chip(default_shell_label(), cx))
                        .when_some(context_badge, |row, badge| row.child(meta_chip(badge, cx)))
                        .when_some(state.title.clone(), |row, title| {
                            row.child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .text_color(tokens.muted)
                                    .child(title),
                            )
                        }),
                )
                .child(self.dock_terminal_actions(tab, running, has_session, cx)),
            DockTab::Ai => {
                let active_cmd = self.dock.ai_command.clone();
                let detected = &self.dock.detected_ai_clis;
                div()
                    .flex_shrink_0()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_1()
                            .child(status_chip(state.phase.label(), status_tone))
                            .children(AI_CLI_PRESETS.iter().enumerate().map(
                                |(idx, (cmd, label))| {
                                    let is_selected = active_cmd == *cmd
                                        || active_cmd
                                            .split_whitespace()
                                            .next()
                                            .is_some_and(|first| first == *cmd);
                                    let installed = detected.iter().any(|item| item == cmd);
                                    let target_cmd = (*cmd).to_owned();
                                    Button::new(("dock-ai-preset", idx))
                                        .ghost()
                                        .h_6()
                                        .px_2()
                                        .selected(is_selected)
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap_1()
                                                .text_xs()
                                                .when(installed, |pill| {
                                                    pill.child(
                                                        div()
                                                            .size(px(5.))
                                                            .rounded_full()
                                                            .bg(tokens.success),
                                                    )
                                                })
                                                .child(*label),
                                        )
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.select_ai_cli(target_cmd.clone(), window, cx);
                                        }))
                                },
                            ))
                            .child(
                                div().w(px(190.)).child(
                                    Input::new(&self.dock.ai_command_input)
                                        .aria_label("AI CLI command to exec"),
                                ),
                            )
                            .child(
                                Button::new("dock-ai-exec")
                                    .ghost()
                                    .h_6()
                                    .label("Exec")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let cmd =
                                            this.dock.ai_command_input.read(cx).value().to_string();
                                        this.select_ai_cli(cmd, window, cx);
                                    })),
                            ),
                    )
                    .child(self.dock_terminal_actions(tab, running, has_session, cx))
            }
        };

        div()
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_1p5()
            .child(toolbar)
            .when_some(
                match &state.phase {
                    LocalTerminalPhase::Failed(err) => Some(err.clone()),
                    _ => None,
                },
                |col, message| {
                    col.child(
                        Alert::error(("dock-pty-error", tab as usize), message)
                            .title("Local terminal error"),
                    )
                },
            )
            .child(
                div()
                    .id(("dock-terminal-surface", tab as usize))
                    .flex_1()
                    .min_h(px(80.))
                    .relative()
                    .rounded_lg()
                    .overflow_hidden()
                    .bg(palette.bg)
                    .border_1()
                    .border_color(if focused && running {
                        tokens.accent
                    } else {
                        tokens.hairline
                    })
                    .track_focus(&state.focus)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            this.dock.terminal_state(tab).focus.focus(window, cx);
                            cx.notify();
                        }),
                    )
                    .on_key_down(cx.listener(move |this, event, window, cx| {
                        this.handle_dock_terminal_key_down(tab, event, window, cx);
                    }))
                    .child(
                        div()
                            .id(("dock-terminal-output", tab as usize))
                            .size_full()
                            .overflow_scroll()
                            .track_scroll(&state.scroll)
                            .px_3()
                            .py_2()
                            .font_family("monospace")
                            .text_xs()
                            .flex()
                            .flex_col()
                            .when(vt_rows.is_empty(), |term| {
                                term.child(div().text_color(tokens.muted).child(match tab {
                                    DockTab::Terminal => "Starting local shell…".to_owned(),
                                    DockTab::Ai => {
                                        format!("Launching `exec {}`…", self.dock.ai_command)
                                    }
                                }))
                            })
                            .children(render_rows(&vt_rows)),
                    )
                    .child(Scrollbar::new(&state.scroll)),
            )
            .into_any_element()
    }

    fn dock_terminal_actions(
        &self,
        tab: DockTab,
        running: bool,
        has_session: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap_1()
            .child(
                Button::new(("dock-pty-restart", tab as usize))
                    .ghost()
                    .h_6()
                    .icon(IconName::RefreshCw)
                    .label(if running { "Restart" } else { "Start" })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let cmd = match tab {
                            DockTab::Terminal => None,
                            DockTab::Ai => Some(this.dock.ai_command.clone()),
                        };
                        this.launch_dock_pty(tab, cmd, window, cx);
                    })),
            )
            .child(
                Button::new(("dock-pty-ctrl-c", tab as usize))
                    .ghost()
                    .h_6()
                    .label("Ctrl+C")
                    .disabled(!running)
                    .on_click(cx.listener(move |this, _, _, _| {
                        if let Some(session) = this.dock.terminal_state(tab).session.as_ref() {
                            session.write_bytes(vec![0x03]);
                        }
                    })),
            )
            .child(
                Button::new(("dock-pty-paste", tab as usize))
                    .ghost()
                    .h_6()
                    .label("Paste")
                    .disabled(!running)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.paste_into_dock_terminal(tab, cx);
                    })),
            )
            .child(
                Button::new(("dock-pty-copy", tab as usize))
                    .ghost()
                    .h_6()
                    .icon(IconName::Copy)
                    .label("Copy")
                    .disabled(!has_session)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.copy_dock_terminal(tab, window, cx);
                    })),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{DockTab, compute_grid_size};
    use gpui_kit::{Size, px};

    #[test]
    fn grid_size_stays_within_sane_pty_bounds() {
        let (cols, rows) = compute_grid_size(
            Size {
                width: px(1280.),
                height: px(800.),
            },
            px(220.),
            px(300.),
        );
        assert!((80..=200).contains(&cols));
        assert!((8..=30).contains(&rows));

        let (min_cols, min_rows) = compute_grid_size(
            Size {
                width: px(400.),
                height: px(400.),
            },
            px(220.),
            px(160.),
        );
        assert!(min_cols >= 40);
        assert!(min_rows >= 6);
    }

    #[test]
    fn dock_tab_labels_are_distinct() {
        assert_eq!(DockTab::Terminal.label(), "Terminal");
        assert_eq!(DockTab::Ai.label(), "AI");
    }
}
