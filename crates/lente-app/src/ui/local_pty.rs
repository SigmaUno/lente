//! Real local PTY sessions backed by `alacritty_terminal::tty` and
//! `alacritty_terminal::event_loop::EventLoop`.
//!
//! Powers the Workbench Dock's **Terminal** tab (interactive local user shell)
//! and **AI** tab (local PTY executing an AI CLI such as `codex`, `agy`,
//! `claude`, `gemini`, `opencode`, or `aider`).

use std::{
    borrow::Cow,
    collections::HashMap,
    env, fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

use alacritty_terminal::{
    event::{Event as TermEvent, EventListener, WindowSize},
    event_loop::{EventLoop, EventLoopSender, Msg},
    sync::FairMutex,
    term::{Config as TermConfig, Term, TermMode},
    tty::{self, Options as PtyOptions, Shell},
    vte::ansi::Rgb,
};
use tokio::sync::mpsc;

use crate::ui::terminal::{
    GridDimensions, TerminalPalette, TerminalRow, extract_term_plain_text, hsla_to_rgb,
    snapshot_term_rows,
};

const MAX_SCROLLBACK: usize = 3_000;
const CELL_WIDTH_PX: u16 = 8;
const CELL_HEIGHT_PX: u16 = 18;
const AI_CONFIG_MAX_BYTES: u64 = 512;

/// Well-known AI CLI commands offered as quick-switch presets in the AI dock tab.
pub(crate) const AI_CLI_PRESETS: &[(&str, &str)] = &[
    ("codex", "Codex"),
    ("agy", "AGY"),
    ("claude", "Claude"),
    ("gemini", "Gemini"),
    ("opencode", "OpenCode"),
    ("aider", "Aider"),
];

const AUTO_DETECT_ORDER: &[&str] = &["agy", "claude", "codex", "gemini", "opencode", "aider"];

/// Events emitted by a live local PTY session back to the GPUI view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LocalPtyEvent {
    Wakeup,
    Title(String),
    Exited(Option<i32>),
}

/// Configuration for spawning a local PTY session.
pub(crate) struct LocalPtyConfig {
    /// `None` launches the user's default interactive shell (`$SHELL`).
    /// `Some(cmd)` launches a shell that immediately `exec`s `cmd`.
    pub(crate) command: Option<String>,
    pub(crate) working_directory: Option<PathBuf>,
    pub(crate) env: HashMap<String, String>,
    pub(crate) cols: u16,
    pub(crate) rows: u16,
    pub(crate) palette: TerminalPalette,
}

#[derive(Clone)]
struct LocalPtyListener {
    ui_tx: mpsc::UnboundedSender<LocalPtyEvent>,
    pty_sender: Arc<OnceLock<EventLoopSender>>,
    window_size: Arc<Mutex<WindowSize>>,
    fg_rgb: Rgb,
    bg_rgb: Rgb,
    ansi_rgb: [Rgb; 16],
    wakeup_pending: Arc<AtomicBool>,
}

impl LocalPtyListener {
    fn color_for_index(&self, index: usize) -> Rgb {
        match index {
            0..=15 => self.ansi_rgb[index],
            256 => self.fg_rgb,
            257 => self.bg_rgb,
            258 => self.fg_rgb,
            _ => self.fg_rgb,
        }
    }
}

impl EventListener for LocalPtyListener {
    fn send_event(&self, event: TermEvent) {
        match event {
            TermEvent::Wakeup => {
                if !self.wakeup_pending.swap(true, Ordering::AcqRel) {
                    let _ = self.ui_tx.send(LocalPtyEvent::Wakeup);
                }
            }
            TermEvent::Title(title) => {
                let _ = self.ui_tx.send(LocalPtyEvent::Title(title));
            }
            TermEvent::PtyWrite(text) => {
                if let Some(sender) = self.pty_sender.get() {
                    let _ = sender.send(Msg::Input(Cow::Owned(text.into_bytes())));
                }
            }
            TermEvent::ColorRequest(index, formatter) => {
                if let Some(sender) = self.pty_sender.get() {
                    let response = formatter(self.color_for_index(index));
                    let _ = sender.send(Msg::Input(Cow::Owned(response.into_bytes())));
                }
            }
            TermEvent::TextAreaSizeRequest(formatter) => {
                if let Some(sender) = self.pty_sender.get()
                    && let Ok(size) = self.window_size.lock()
                {
                    let response = formatter(*size);
                    let _ = sender.send(Msg::Input(Cow::Owned(response.into_bytes())));
                }
            }
            TermEvent::ChildExit(code) => {
                let _ = self.ui_tx.send(LocalPtyEvent::Exited(Some(code)));
            }
            TermEvent::Exit => {
                let _ = self.ui_tx.send(LocalPtyEvent::Exited(None));
            }
            _ => {}
        }
    }
}

/// Live local PTY session owning an `alacritty_terminal` grid and event loop handle.
pub(crate) struct LocalPtySession {
    term: Arc<FairMutex<Term<LocalPtyListener>>>,
    sender: EventLoopSender,
    window_size: Arc<Mutex<WindowSize>>,
    wakeup_pending: Arc<AtomicBool>,
    cols: u16,
    rows: u16,
}

impl LocalPtySession {
    pub(crate) fn spawn(
        config: LocalPtyConfig,
    ) -> io::Result<(Self, mpsc::UnboundedReceiver<LocalPtyEvent>)> {
        let cols = config.cols.max(20);
        let rows = config.rows.max(4);
        let win_size = WindowSize {
            num_lines: rows,
            num_cols: cols,
            cell_width: CELL_WIDTH_PX,
            cell_height: CELL_HEIGHT_PX,
        };
        let window_size = Arc::new(Mutex::new(win_size));
        let (ui_tx, ui_rx) = mpsc::unbounded_channel();
        let pty_sender = Arc::new(OnceLock::new());
        let wakeup_pending = Arc::new(AtomicBool::new(false));

        let mut ansi_rgb = [Rgb { r: 0, g: 0, b: 0 }; 16];
        for (dst, src) in ansi_rgb.iter_mut().zip(config.palette.ansi.iter()) {
            *dst = hsla_to_rgb(*src);
        }
        let listener = LocalPtyListener {
            ui_tx,
            pty_sender: pty_sender.clone(),
            window_size: window_size.clone(),
            fg_rgb: hsla_to_rgb(config.palette.fg),
            bg_rgb: hsla_to_rgb(config.palette.bg),
            ansi_rgb,
            wakeup_pending: wakeup_pending.clone(),
        };

        let term_config = TermConfig {
            scrolling_history: MAX_SCROLLBACK,
            ..TermConfig::default()
        };
        let dims = GridDimensions::new(cols, rows);
        let term = Arc::new(FairMutex::new(Term::new(
            term_config,
            &dims,
            listener.clone(),
        )));

        let mut env_vars = config.env;
        env_vars
            .entry("TERM".into())
            .or_insert_with(|| "xterm-256color".into());
        env_vars
            .entry("COLORTERM".into())
            .or_insert_with(|| "truecolor".into());

        let shell = config
            .command
            .as_deref()
            .map(str::trim)
            .filter(|cmd| !cmd.is_empty())
            .map(build_exec_shell);

        let pty_options = PtyOptions {
            shell,
            working_directory: config.working_directory,
            drain_on_exit: true,
            env: env_vars,
            #[cfg(target_os = "windows")]
            escape_args: false,
        };

        let pty = tty::new(&pty_options, win_size, 0)?;
        let event_loop = EventLoop::new(term.clone(), listener, pty, true, false)?;
        let sender = event_loop.channel();
        let _ = pty_sender.set(sender.clone());
        let _ = event_loop.spawn();

        Ok((
            Self {
                term,
                sender,
                window_size,
                wakeup_pending,
                cols,
                rows,
            },
            ui_rx,
        ))
    }

    pub(crate) fn clear_wakeup(&self) {
        self.wakeup_pending.store(false, Ordering::Release);
    }

    pub(crate) fn cols(&self) -> u16 {
        self.cols
    }

    pub(crate) fn rows(&self) -> u16 {
        self.rows
    }

    pub(crate) fn write_bytes(&self, bytes: Vec<u8>) {
        if !bytes.is_empty() {
            let _ = self.sender.send(Msg::Input(Cow::Owned(bytes)));
        }
    }

    pub(crate) fn resize(&mut self, cols: u16, rows: u16) {
        let cols = cols.max(20);
        let rows = rows.max(4);
        if self.cols == cols && self.rows == rows {
            return;
        }
        self.cols = cols;
        self.rows = rows;
        let win_size = WindowSize {
            num_lines: rows,
            num_cols: cols,
            cell_width: CELL_WIDTH_PX,
            cell_height: CELL_HEIGHT_PX,
        };
        if let Ok(mut guard) = self.window_size.lock() {
            *guard = win_size;
        }
        let dims = GridDimensions::new(cols, rows);
        self.term.lock().resize(dims);
        let _ = self.sender.send(Msg::Resize(win_size));
    }

    pub(crate) fn snapshot_rows(
        &self,
        palette: &TerminalPalette,
        show_cursor: bool,
    ) -> Vec<TerminalRow> {
        let guard = self.term.lock();
        snapshot_term_rows(&*guard, palette, show_cursor)
    }

    pub(crate) fn extract_plain_text(&self) -> String {
        let guard = self.term.lock();
        extract_term_plain_text(&*guard)
    }

    pub(crate) fn app_cursor_mode(&self) -> bool {
        self.term.lock().mode().contains(TermMode::APP_CURSOR)
    }

    pub(crate) fn alt_screen(&self) -> bool {
        self.term.lock().mode().contains(TermMode::ALT_SCREEN)
    }

    pub(crate) fn bracketed_paste(&self) -> bool {
        self.term.lock().mode().contains(TermMode::BRACKETED_PASTE)
    }

    pub(crate) fn shutdown(&self) {
        let _ = self.sender.send(Msg::Shutdown);
    }
}

impl Drop for LocalPtySession {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Build an `alacritty_terminal::tty::Shell` that loads the user's shell
/// environment (so `~/.local/bin`, `~/.cargo/bin`, `nvm`, `mise`, `bun`, API
/// keys, etc. are on `PATH`) and immediately `exec`s `command`.
pub(crate) fn build_exec_shell(command: &str) -> Shell {
    #[cfg(target_os = "windows")]
    {
        let comspec = env::var("COMSPEC")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "cmd.exe".to_owned());
        Shell::new(comspec, vec!["/C".to_owned(), command.trim().to_owned()])
    }
    #[cfg(not(target_os = "windows"))]
    {
        let shell_path = env::var("SHELL")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "/bin/sh".to_owned());
        build_exec_shell_for(&shell_path, command)
    }
}

#[cfg_attr(target_os = "windows", allow(dead_code))]
fn build_exec_shell_for(shell_path: &str, command: &str) -> Shell {
    let shell_name = Path::new(shell_path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("sh");
    let exec_script = format!("exec {}", command.trim());
    let flag = match shell_name {
        "bash" | "zsh" | "fish" => "-lic",
        _ => "-c",
    };
    Shell::new(shell_path.to_owned(), vec![flag.to_owned(), exec_script])
}

/// Return the user's default login shell basename (e.g. `zsh`, `bash`, `fish`).
pub(crate) fn default_shell_label() -> String {
    env::var("SHELL")
        .ok()
        .and_then(|path| {
            Path::new(&path)
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "sh".to_owned())
}

/// Detect which known AI CLI presets are installed in `PATH` or common user bin dirs.
pub(crate) fn detect_installed_ai_clis() -> Vec<String> {
    let mut search_dirs: Vec<PathBuf> = env::var_os("PATH")
        .map(|paths| env::split_paths(&paths).collect())
        .unwrap_or_default();
    if let Some(home) = env::var_os("HOME").map(PathBuf::from) {
        for rel in [
            ".local/bin",
            ".cargo/bin",
            ".bun/bin",
            ".npm-global/bin",
            ".opencode/bin",
        ] {
            let candidate = home.join(rel);
            if !search_dirs.contains(&candidate) {
                search_dirs.push(candidate);
            }
        }
    }
    let mut found = Vec::new();
    for &name in AUTO_DETECT_ORDER {
        if search_dirs.iter().any(|dir| is_executable(&dir.join(name))) {
            found.push(name.to_owned());
        }
    }
    found
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path)
        .map(|meta| meta.is_file() && (meta.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    if path.is_file() {
        return true;
    }
    ["exe", "cmd", "bat"]
        .iter()
        .any(|ext| path.with_extension(ext).is_file())
}

/// Resolve the default AI CLI command: persisted preference → first detected
/// installed preset → `"codex"`.
pub(crate) fn default_ai_command(detected: &[String]) -> String {
    if let Some(saved) = load_ai_command() {
        return saved;
    }
    detected
        .first()
        .cloned()
        .unwrap_or_else(|| "codex".to_owned())
}

fn ai_config_path() -> Option<PathBuf> {
    let base = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|home| home.join(".config"))
        })?;
    Some(base.join("lente/ai_terminal.toml"))
}

pub(crate) fn load_ai_command() -> Option<String> {
    let path = ai_config_path()?;
    read_ai_command_from(&path)
}

fn read_ai_command_from(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > AI_CONFIG_MAX_BYTES {
        return None;
    }
    let contents = fs::read_to_string(path).ok()?;
    let table: toml::Table = toml::from_str(&contents).ok()?;
    let cmd = table.get("command")?.as_str()?.trim();
    if cmd.is_empty() || cmd.len() > 256 || cmd.contains('\n') || cmd.contains('\r') {
        return None;
    }
    Some(cmd.to_owned())
}

pub(crate) fn save_ai_command(command: &str) {
    let trimmed = command.trim();
    if trimmed.is_empty() || trimmed.len() > 256 || trimmed.contains('\n') || trimmed.contains('\r')
    {
        return;
    }
    if let Some(path) = ai_config_path() {
        let _ = write_ai_command_to(&path, trimmed);
    }
}

fn write_ai_command_to(path: &Path, command: &str) -> io::Result<()> {
    let mut table = toml::Table::new();
    table.insert(
        "command".to_owned(),
        toml::Value::String(command.to_owned()),
    );
    let serialized = toml::to_string(&table).map_err(io::Error::other)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut temp = tempfile::NamedTempFile::new_in(path.parent().expect("config parent"))?;
    io::Write::write_all(&mut temp, serialized.as_bytes())?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|err| err.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{Hsla, rgb};

    fn test_palette() -> TerminalPalette {
        let c: Hsla = rgb(0xe6edf3).into();
        let bg: Hsla = rgb(0x161b22).into();
        TerminalPalette {
            fg: c,
            bg,
            cursor_bg: c,
            cursor_fg: bg,
            ansi: [c; 16],
        }
    }

    #[test]
    fn builds_exec_shell_for_interactive_and_posix_shells() {
        let bash = build_exec_shell_for("/bin/bash", "codex --full-auto");
        assert_eq!(
            bash,
            Shell::new(
                "/bin/bash".into(),
                vec!["-lic".into(), "exec codex --full-auto".into()]
            )
        );
        let zsh = build_exec_shell_for("/usr/bin/zsh", "agy");
        assert_eq!(
            zsh,
            Shell::new(
                "/usr/bin/zsh".into(),
                vec!["-lic".into(), "exec agy".into()]
            )
        );
        let sh = build_exec_shell_for("/bin/sh", "claude");
        assert_eq!(
            sh,
            Shell::new("/bin/sh".into(), vec!["-c".into(), "exec claude".into()])
        );
    }

    #[test]
    fn round_trips_ai_command_preference_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lente/ai_terminal.toml");
        assert!(read_ai_command_from(&path).is_none());
        write_ai_command_to(&path, "claude --model sonnet").unwrap();
        assert_eq!(
            read_ai_command_from(&path).as_deref(),
            Some("claude --model sonnet")
        );
    }

    #[tokio::test]
    async fn spawns_local_pty_and_streams_output_until_exit() {
        let config = LocalPtyConfig {
            command: Some("printf 'lente-pty-ok\\n'".into()),
            working_directory: None,
            env: HashMap::new(),
            cols: 80,
            rows: 24,
            palette: test_palette(),
        };
        let (session, mut rx) = LocalPtySession::spawn(config).expect("spawn local pty");
        let mut exited = None;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(std::time::Duration::from_millis(250), rx.recv()).await {
                Ok(Some(LocalPtyEvent::Wakeup)) => session.clear_wakeup(),
                Ok(Some(LocalPtyEvent::Title(_))) => {}
                Ok(Some(LocalPtyEvent::Exited(code))) => {
                    exited = Some(code);
                    break;
                }
                Ok(None) => break,
                Err(_) => {
                    if session.extract_plain_text().contains("lente-pty-ok") {
                        break;
                    }
                }
            }
        }
        assert!(
            session.extract_plain_text().contains("lente-pty-ok"),
            "expected PTY output, got: {:?}",
            session.extract_plain_text()
        );
        assert!(exited.is_none() || exited == Some(Some(0)));
    }
}
