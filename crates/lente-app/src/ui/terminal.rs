//! Real VT100/ANSI terminal emulator backed by `alacritty_terminal`.
//!
//! Used by interactive Pod `exec`/`attach` sessions so colored output, cursor
//! positioning, alternate screens (`top`, `vim`, `less`), progress bars, and
//! direct interactive keyboard input work natively inside GPUI.

use alacritty_terminal::{
    event::VoidListener,
    grid::Dimensions,
    index::{Column, Line},
    term::{
        Config as TermConfig, Term, TermMode,
        cell::{Cell, Flags},
    },
    vte::ansi::{Color as AnsiColor, NamedColor, Processor, Rgb},
};
use gpui_kit::component::{ActiveTheme, StyledExt};
use gpui_kit::prelude::*;
use gpui_kit::*;

const MAX_SCROLLBACK: usize = 2_000;
const MAX_RENDERED_HISTORY: usize = 600;

#[derive(Clone, Copy, Debug)]
pub(crate) struct GridDimensions {
    columns: usize,
    screen_lines: usize,
}

impl GridDimensions {
    pub(crate) fn new(cols: u16, rows: u16) -> Self {
        Self {
            columns: (cols as usize).max(2),
            screen_lines: (rows as usize).max(1),
        }
    }
}

impl Dimensions for GridDimensions {
    fn total_lines(&self) -> usize {
        self.screen_lines
    }

    fn screen_lines(&self) -> usize {
        self.screen_lines
    }

    fn columns(&self) -> usize {
        self.columns
    }
}

/// 16-color ANSI palette + default foreground/background derived from the active
/// Omarchy / `gpui-kit` theme.
#[derive(Clone, Copy)]
pub(crate) struct TerminalPalette {
    pub(crate) fg: Hsla,
    pub(crate) bg: Hsla,
    pub(crate) cursor_bg: Hsla,
    pub(crate) cursor_fg: Hsla,
    pub(crate) ansi: [Hsla; 16],
}

impl TerminalPalette {
    pub(crate) fn from_app(cx: &App) -> Self {
        let theme = cx.theme();
        let dark = theme.mode.is_dark();
        let fg = theme.foreground;
        let bg = theme.background;
        let black = if dark {
            rgb(0x1b2028).into()
        } else {
            rgb(0x24292f).into()
        };
        let white = if dark {
            rgb(0xd0d7de).into()
        } else {
            rgb(0x6e7781).into()
        };
        let bright_black = theme.muted_foreground;
        let bright_white = if dark {
            rgb(0xf6f8fa).into()
        } else {
            rgb(0x1f2328).into()
        };
        let red = theme.danger;
        let green = theme.success;
        let yellow = theme.warning;
        let blue = theme.primary;
        let magenta: Hsla = if dark {
            rgb(0xc678dd).into()
        } else {
            rgb(0x8250df).into()
        };
        let cyan = theme.info;

        let brighten = |c: Hsla| -> Hsla {
            if dark {
                Hsla {
                    l: (c.l + 0.08).min(0.92),
                    ..c
                }
            } else {
                Hsla {
                    l: (c.l - 0.06).max(0.18),
                    ..c
                }
            }
        };

        Self {
            fg,
            bg,
            cursor_bg: theme.primary,
            cursor_fg: theme.primary_foreground,
            ansi: [
                black,
                red,
                green,
                yellow,
                blue,
                magenta,
                cyan,
                white,
                bright_black,
                brighten(red),
                brighten(green),
                brighten(yellow),
                brighten(blue),
                brighten(magenta),
                brighten(cyan),
                bright_white,
            ],
        }
    }

    pub(crate) fn resolve(&self, color: AnsiColor, bold: bool, dim: bool) -> Hsla {
        let resolved = match color {
            AnsiColor::Named(named) => match named {
                NamedColor::Black => self.ansi[0],
                NamedColor::Red => self.ansi[1],
                NamedColor::Green => self.ansi[2],
                NamedColor::Yellow => self.ansi[3],
                NamedColor::Blue => self.ansi[4],
                NamedColor::Magenta => self.ansi[5],
                NamedColor::Cyan => self.ansi[6],
                NamedColor::White => self.ansi[7],
                NamedColor::BrightBlack => self.ansi[8],
                NamedColor::BrightRed => self.ansi[9],
                NamedColor::BrightGreen => self.ansi[10],
                NamedColor::BrightYellow => self.ansi[11],
                NamedColor::BrightBlue => self.ansi[12],
                NamedColor::BrightMagenta => self.ansi[13],
                NamedColor::BrightCyan => self.ansi[14],
                NamedColor::BrightWhite => self.ansi[15],
                NamedColor::Foreground | NamedColor::BrightForeground => self.fg,
                NamedColor::DimForeground => self.fg.opacity(0.65),
                NamedColor::Background => self.bg,
                NamedColor::Cursor => self.cursor_bg,
                NamedColor::DimBlack => self.ansi[0].opacity(0.65),
                NamedColor::DimRed => self.ansi[1].opacity(0.65),
                NamedColor::DimGreen => self.ansi[2].opacity(0.65),
                NamedColor::DimYellow => self.ansi[3].opacity(0.65),
                NamedColor::DimBlue => self.ansi[4].opacity(0.65),
                NamedColor::DimMagenta => self.ansi[5].opacity(0.65),
                NamedColor::DimCyan => self.ansi[6].opacity(0.65),
                NamedColor::DimWhite => self.ansi[7].opacity(0.65),
            },
            AnsiColor::Indexed(idx) => {
                if (idx as usize) < 16 {
                    let effective = if bold && idx < 8 { idx + 8 } else { idx };
                    self.ansi[effective as usize]
                } else {
                    xterm_256_to_hsla(idx)
                }
            }
            AnsiColor::Spec(Rgb { r, g, b }) => rgb_u8_to_hsla(r, g, b),
        };
        if dim {
            resolved.opacity(0.62)
        } else {
            resolved
        }
    }
}

pub(crate) fn hsla_to_rgb(color: Hsla) -> Rgb {
    let rgba = color.to_rgb();
    Rgb {
        r: (rgba.r.clamp(0.0, 1.0) * 255.0).round() as u8,
        g: (rgba.g.clamp(0.0, 1.0) * 255.0).round() as u8,
        b: (rgba.b.clamp(0.0, 1.0) * 255.0).round() as u8,
    }
}

fn rgb_u8_to_hsla(r: u8, g: u8, b: u8) -> Hsla {
    rgb(((r as u32) << 16) | ((g as u32) << 8) | (b as u32)).into()
}

fn xterm_256_to_hsla(idx: u8) -> Hsla {
    match idx {
        16..=231 => {
            let n = idx - 16;
            let r = n / 36;
            let g = (n % 36) / 6;
            let b = n % 6;
            let to_level = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            rgb_u8_to_hsla(to_level(r), to_level(g), to_level(b))
        }
        232..=255 => {
            let gray = 8 + (idx - 232) * 10;
            rgb_u8_to_hsla(gray, gray, gray)
        }
        _ => rgb_u8_to_hsla(200, 200, 200),
    }
}

/// One coalesced styled span within a rendered terminal row.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TerminalSpan {
    pub(crate) text: String,
    pub(crate) fg: Hsla,
    pub(crate) bg: Option<Hsla>,
    pub(crate) bold: bool,
    pub(crate) italic: bool,
    pub(crate) underline: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct TerminalRow {
    pub(crate) spans: Vec<TerminalSpan>,
}

/// Stateful VT100/ANSI terminal emulator wrapping `alacritty_terminal::Term`.
pub(crate) struct TerminalEmulator {
    term: Term<VoidListener>,
    processor: Processor,
    cols: u16,
    rows: u16,
    has_output: bool,
}

impl TerminalEmulator {
    pub(crate) fn new(cols: u16, rows: u16) -> Self {
        let dims = GridDimensions::new(cols, rows);
        let config = TermConfig {
            scrolling_history: MAX_SCROLLBACK,
            ..TermConfig::default()
        };
        Self {
            term: Term::new(config, &dims, VoidListener),
            processor: Processor::new(),
            cols: dims.columns as u16,
            rows: dims.screen_lines as u16,
            has_output: false,
        }
    }

    pub(crate) fn clear(&mut self) {
        *self = Self::new(self.cols, self.rows);
    }

    pub(crate) fn resize(&mut self, cols: u16, rows: u16) {
        let dims = GridDimensions::new(cols, rows);
        self.cols = dims.columns as u16;
        self.rows = dims.screen_lines as u16;
        self.term.resize(dims);
    }

    pub(crate) fn has_output(&self) -> bool {
        self.has_output
    }

    pub(crate) fn app_cursor_mode(&self) -> bool {
        self.term.mode().contains(TermMode::APP_CURSOR)
    }

    pub(crate) fn alt_screen(&self) -> bool {
        self.term.mode().contains(TermMode::ALT_SCREEN)
    }

    /// Feed raw stdout/TTY bytes directly into the VT100 parser.
    pub(crate) fn advance(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.has_output = true;
        self.processor.advance(&mut self.term, bytes);
    }

    /// Feed stderr bytes; when not in TTY mode, tint plain stderr output red so
    /// operators can distinguish stderr from stdout at a glance.
    pub(crate) fn advance_stderr(&mut self, bytes: &[u8], tty: bool) {
        if bytes.is_empty() {
            return;
        }
        self.has_output = true;
        if tty || bytes.contains(&0x1b) {
            self.processor.advance(&mut self.term, bytes);
        } else {
            self.processor.advance(&mut self.term, b"\x1b[31m");
            self.processor.advance(&mut self.term, bytes);
            self.processor.advance(&mut self.term, b"\x1b[0m");
        }
    }

    /// Snapshot visible rows (plus bounded scrollback when not in alt-screen)
    /// into run-length coalesced styled spans for GPUI rendering.
    pub(crate) fn snapshot_rows(
        &self,
        palette: &TerminalPalette,
        show_cursor: bool,
    ) -> Vec<TerminalRow> {
        snapshot_term_rows(&self.term, palette, show_cursor)
    }

    /// Plain text representation of history + active screen for clipboard copy.
    pub(crate) fn extract_plain_text(&self) -> String {
        extract_term_plain_text(&self.term)
    }
}

/// Snapshot visible rows (plus bounded scrollback when not in alt-screen)
/// from any `alacritty_terminal::Term<T>` into run-length coalesced styled spans.
pub(crate) fn snapshot_term_rows<T>(
    term: &Term<T>,
    palette: &TerminalPalette,
    show_cursor: bool,
) -> Vec<TerminalRow> {
    let grid = term.grid();
    let cols = grid.columns();
    let screen_lines = grid.screen_lines();
    let alt_screen = term.mode().contains(TermMode::ALT_SCREEN);
    let cursor_point = grid.cursor.point;
    let cursor_visible = show_cursor && term.mode().contains(TermMode::SHOW_CURSOR);

    let history = if alt_screen {
        0
    } else {
        grid.history_size().min(MAX_RENDERED_HISTORY)
    };

    let start_line = -(history as i32);
    let end_line = screen_lines as i32;

    // Trim trailing empty screen lines below the cursor when not in alt-screen
    // so normal shell sessions stay compact and scroll naturally to the prompt.
    let mut last_non_empty = if alt_screen {
        end_line - 1
    } else {
        cursor_point.line.0
    };
    if !alt_screen {
        for line_idx in (start_line..end_line).rev() {
            if line_idx <= last_non_empty {
                break;
            }
            if !row_is_blank(&grid[Line(line_idx)], cols) {
                last_non_empty = line_idx;
                break;
            }
        }
    }

    let mut rows = Vec::with_capacity((last_non_empty - start_line + 1).max(0) as usize);
    for line_idx in start_line..=last_non_empty {
        let line = Line(line_idx);
        let grid_row = &grid[line];
        let cursor_col = if cursor_visible && cursor_point.line == line {
            Some(cursor_point.column.0)
        } else {
            None
        };
        rows.push(extract_styled_row(grid_row, cols, palette, cursor_col));
    }
    rows
}

/// Plain text representation of history + active screen from any `Term<T>`.
pub(crate) fn extract_term_plain_text<T>(term: &Term<T>) -> String {
    let grid = term.grid();
    let cols = grid.columns();
    let screen_lines = grid.screen_lines();
    let history = if term.mode().contains(TermMode::ALT_SCREEN) {
        0
    } else {
        grid.history_size()
    };
    let mut lines = Vec::with_capacity(history + screen_lines);
    for line_idx in -(history as i32)..(screen_lines as i32) {
        let row = &grid[Line(line_idx)];
        let mut text = String::new();
        for col in 0..cols {
            let cell = &row[Column(col)];
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            text.push(cell.c);
        }
        lines.push(text.trim_end().to_owned());
    }
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

fn row_is_blank(row: &alacritty_terminal::grid::Row<Cell>, cols: usize) -> bool {
    for col in 0..cols {
        let cell = &row[Column(col)];
        if cell.c != ' ' && cell.c != '\0' {
            return false;
        }
        if cell.bg != AnsiColor::Named(NamedColor::Background) {
            return false;
        }
    }
    true
}

fn extract_styled_row(
    row: &alacritty_terminal::grid::Row<Cell>,
    cols: usize,
    palette: &TerminalPalette,
    cursor_col: Option<usize>,
) -> TerminalRow {
    // Trim trailing default-background spaces beyond the cursor so rows stay lean.
    let mut effective_cols = 0usize;
    for col in (0..cols).rev() {
        let cell = &row[Column(col)];
        let is_cursor = cursor_col == Some(col);
        if is_cursor
            || (cell.c != ' ' && cell.c != '\0')
            || cell.bg != AnsiColor::Named(NamedColor::Background)
            || cell.flags.contains(Flags::INVERSE)
        {
            effective_cols = col + 1;
            break;
        }
    }

    let mut spans: Vec<TerminalSpan> = Vec::new();
    for col in 0..effective_cols {
        let cell = &row[Column(col)];
        if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
            continue;
        }
        let is_cursor = cursor_col == Some(col);
        let bold = cell.flags.contains(Flags::BOLD);
        let italic = cell.flags.contains(Flags::ITALIC);
        let underline = cell.flags.contains(Flags::UNDERLINE);
        let dim = cell.flags.contains(Flags::DIM);
        let inverse = cell.flags.contains(Flags::INVERSE);

        let (fg, bg) = if is_cursor {
            (palette.cursor_fg, Some(palette.cursor_bg))
        } else if inverse {
            let fg_color = palette.resolve(cell.bg, false, false);
            let bg_color = palette.resolve(cell.fg, bold, dim);
            (fg_color, Some(bg_color))
        } else {
            let fg_color = palette.resolve(cell.fg, bold, dim);
            let bg_color = if cell.bg == AnsiColor::Named(NamedColor::Background) {
                None
            } else {
                Some(palette.resolve(cell.bg, false, false))
            };
            (fg_color, bg_color)
        };

        let ch = if cell.c == '\0' { ' ' } else { cell.c };
        if let Some(last) = spans.last_mut()
            && last.fg == fg
            && last.bg == bg
            && last.bold == bold
            && last.italic == italic
            && last.underline == underline
        {
            last.text.push(ch);
        } else {
            spans.push(TerminalSpan {
                text: ch.to_string(),
                fg,
                bg,
                bold,
                italic,
                underline,
            });
        }
    }

    TerminalRow { spans }
}

/// Convert a GPUI `KeyDownEvent` into VT100/xterm bytes for interactive stdin.
pub(crate) fn key_down_to_vt_bytes(event: &KeyDownEvent, app_cursor: bool) -> Option<Vec<u8>> {
    let ks = &event.keystroke;
    if ks.modifiers.platform || ks.modifiers.function {
        return None;
    }

    // Reserve Ctrl+Shift+{C,V,P} for terminal copy/paste and command palette.
    if ks.modifiers.control && ks.modifiers.shift && !ks.modifiers.alt {
        let key = ks.key.as_str();
        if matches!(key, "c" | "C" | "v" | "V" | "p" | "P") {
            return None;
        }
    }

    if ks.modifiers.control && !ks.modifiers.alt {
        let key = ks.key.as_str();
        match key {
            "up" => return Some(b"\x1b[1;5A".to_vec()),
            "down" => return Some(b"\x1b[1;5B".to_vec()),
            "right" => return Some(b"\x1b[1;5C".to_vec()),
            "left" => return Some(b"\x1b[1;5D".to_vec()),
            _ => {}
        }
        if key.len() == 1 {
            let byte = key.as_bytes()[0].to_ascii_lowercase();
            if byte.is_ascii_lowercase() {
                return Some(vec![byte - b'a' + 1]);
            }
            return match byte {
                b'[' => Some(vec![0x1b]),
                b'\\' => Some(vec![0x1c]),
                b']' => Some(vec![0x1d]),
                b'^' => Some(vec![0x1e]),
                b'_' => Some(vec![0x1f]),
                b' ' => Some(vec![0x00]),
                _ => None,
            };
        }
    }

    if ks.modifiers.alt && !ks.modifiers.control {
        match ks.key.as_str() {
            "left" => return Some(b"\x1b[1;3D".to_vec()),
            "right" => return Some(b"\x1b[1;3C".to_vec()),
            "backspace" => return Some(b"\x1b\x7f".to_vec()),
            "enter" => return Some(b"\x1b\r".to_vec()),
            _ => {}
        }
    }

    let csi_prefix = if app_cursor { "\x1bO" } else { "\x1b[" };
    let mapped: Option<&[u8]> = match ks.key.as_str() {
        "enter" => Some(if ks.modifiers.shift { b"\x1b\r" } else { b"\r" }),
        "backspace" => Some(b"\x7f"),
        "tab" => Some(if ks.modifiers.shift { b"\x1b[Z" } else { b"\t" }),
        "escape" => Some(b"\x1b"),
        "space" => Some(b" "),
        "up" => return Some(format!("{csi_prefix}A").into_bytes()),
        "down" => return Some(format!("{csi_prefix}B").into_bytes()),
        "right" => return Some(format!("{csi_prefix}C").into_bytes()),
        "left" => return Some(format!("{csi_prefix}D").into_bytes()),
        "home" => Some(b"\x1b[H"),
        "end" => Some(b"\x1b[F"),
        "delete" => Some(b"\x1b[3~"),
        "insert" => Some(b"\x1b[2~"),
        "pageup" => Some(b"\x1b[5~"),
        "pagedown" => Some(b"\x1b[6~"),
        _ => None,
    };
    if let Some(bytes) = mapped {
        return Some(bytes.to_vec());
    }

    if let Some(ch) = ks.key_char.as_deref()
        && !ch.is_empty()
        && !ks.modifiers.control
    {
        let mut out = Vec::with_capacity(ch.len() + 1);
        if ks.modifiers.alt {
            out.push(0x1b);
        }
        out.extend_from_slice(ch.as_bytes());
        return Some(out);
    }

    None
}

/// Encode clipboard text for pasting into a terminal, honoring bracketed paste mode.
pub(crate) fn paste_bytes(text: &str, bracketed: bool) -> Vec<u8> {
    if bracketed {
        let mut out = Vec::with_capacity(text.len() + 12);
        out.extend_from_slice(b"\x1b[200~");
        out.extend_from_slice(text.as_bytes());
        out.extend_from_slice(b"\x1b[201~");
        out
    } else {
        text.as_bytes().to_vec()
    }
}

/// Render a snapshot of `TerminalRow`s into GPUI elements.
pub(crate) fn render_rows(rows: &[TerminalRow]) -> Vec<AnyElement> {
    rows.iter()
        .enumerate()
        .map(|(index, row)| {
            if row.spans.is_empty() {
                div().id(("vt-row", index)).h(px(18.)).into_any_element()
            } else {
                div()
                    .id(("vt-row", index))
                    .h(px(18.))
                    .flex()
                    .items_center()
                    .whitespace_nowrap()
                    .children(row.spans.iter().map(|span| {
                        div()
                            .flex_shrink_0()
                            .text_color(span.fg)
                            .when_some(span.bg, |el, bg| el.bg(bg))
                            .when(span.bold, |el| el.font_bold())
                            .when(span.italic, |el| el.italic())
                            .when(span.underline, |el| el.underline())
                            .child(span.text.clone())
                    }))
                    .into_any_element()
            }
        })
        .collect()
}

/// Helper used by tests to inspect cursor coordinates directly.
#[cfg(test)]
impl TerminalEmulator {
    fn cursor_point(&self) -> alacritty_terminal::index::Point {
        self.term.grid().cursor.point
    }
}

#[cfg(test)]
mod tests {
    use super::{TerminalEmulator, TerminalPalette, key_down_to_vt_bytes};
    use gpui_kit::{Hsla, KeyDownEvent, Keystroke, Modifiers, rgb};

    fn test_palette() -> TerminalPalette {
        let red: Hsla = rgb(0xff5555).into();
        let green: Hsla = rgb(0x50fa7b).into();
        let blue: Hsla = rgb(0x61afef).into();
        TerminalPalette {
            fg: rgb(0xe6edf3).into(),
            bg: rgb(0x161b22).into(),
            cursor_bg: blue,
            cursor_fg: rgb(0x11151c).into(),
            ansi: [
                rgb(0x1b2028).into(),
                red,
                green,
                rgb(0xf1fa8c).into(),
                blue,
                rgb(0xc678dd).into(),
                rgb(0x8be9fd).into(),
                rgb(0xd0d7de).into(),
                rgb(0x6e7781).into(),
                red,
                green,
                rgb(0xf1fa8c).into(),
                blue,
                rgb(0xc678dd).into(),
                rgb(0x8be9fd).into(),
                rgb(0xffffff).into(),
            ],
        }
    }

    #[test]
    fn emulator_parses_ansi_colors_cursor_overwrites_and_alt_screen() {
        let mut emu = TerminalEmulator::new(80, 24);
        emu.advance(b"\x1b[32mREADY\x1b[0m pod\r\n");
        emu.advance(b"progress 10%\rprogress 100%");
        let palette = test_palette();
        let rows = emu.snapshot_rows(&palette, true);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].spans[0].text, "READY");
        assert_eq!(rows[0].spans[0].fg, palette.ansi[2]);
        assert_eq!(rows[0].spans[1].text, " pod");
        assert!(emu.extract_plain_text().contains("progress 100%"));
        assert!(!emu.extract_plain_text().contains("progress 10%"));

        // Enter alt-screen, home cursor, and confirm mode toggles cleanly.
        emu.advance(b"\x1b[?1049h\x1b[HTOP VIEW");
        assert!(emu.alt_screen());
        assert_eq!(emu.cursor_point().column.0, 8);
        assert!(emu.extract_plain_text().starts_with("TOP VIEW"));
        emu.advance(b"\x1b[?1049l");
        assert!(!emu.alt_screen());
    }

    #[test]
    fn emulator_tints_non_tty_stderr_and_handles_resize() {
        let mut emu = TerminalEmulator::new(40, 10);
        emu.advance_stderr(b"permission denied\r\n", false);
        let palette = test_palette();
        let rows = emu.snapshot_rows(&palette, false);
        assert_eq!(rows[0].spans[0].text, "permission denied");
        assert_eq!(rows[0].spans[0].fg, palette.ansi[1]);
        emu.resize(120, 36);
        assert_eq!(emu.cols, 120);
        assert_eq!(emu.rows, 36);
    }

    #[test]
    fn translates_interactive_keystrokes_to_vt_bytes() {
        let ctrl_c = KeyDownEvent {
            keystroke: Keystroke {
                modifiers: Modifiers {
                    control: true,
                    ..Default::default()
                },
                key: "c".into(),
                key_char: None,
            },
            is_held: false,
            prefer_character_input: false,
        };
        assert_eq!(key_down_to_vt_bytes(&ctrl_c, false), Some(vec![0x03]));

        let up = KeyDownEvent {
            keystroke: Keystroke {
                modifiers: Modifiers::default(),
                key: "up".into(),
                key_char: None,
            },
            is_held: false,
            prefer_character_input: false,
        };
        assert_eq!(key_down_to_vt_bytes(&up, false), Some(b"\x1b[A".to_vec()));
        assert_eq!(key_down_to_vt_bytes(&up, true), Some(b"\x1bOA".to_vec()));

        let typed = KeyDownEvent {
            keystroke: Keystroke {
                modifiers: Modifiers::default(),
                key: "a".into(),
                key_char: Some("a".into()),
            },
            is_held: false,
            prefer_character_input: false,
        };
        assert_eq!(key_down_to_vt_bytes(&typed, false), Some(b"a".to_vec()));
    }
}
