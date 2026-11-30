mod theme;

use gpui_kit::assets::AllAssets;
use gpui_kit::component::{
    ActiveTheme, Root, Theme as KitTheme, ThemeMode as KitMode, button::Button,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use std::{rc::Rc, time::Duration};
use theme::{Palette, REFRESH_INTERVAL, Theme, ThemeMode};

const INITIAL_ROWS: usize = 100_000;
const ROWS_PER_TICK: usize = 100;
const TICK: Duration = Duration::from_millis(100);
const KEY_CONTEXT: &str = "LenteSmoke";

actions!(smoke, [CopyRow, PickFile, Quit]);

struct Smoke {
    focus: FocusHandle,
    scroll: UniformListScrollHandle,
    rows: usize,
    selected: usize,
    picking: bool,
    status: String,
    _theme_refresh: Task<()>,
}

impl Smoke {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle().tab_stop(true);
        focus.focus(window, cx);
        let fallback_mode = match KitMode::from(window.appearance()) {
            KitMode::Light => ThemeMode::Light,
            KitMode::Dark => ThemeMode::Dark,
        };
        let fallback = Palette::fallback(fallback_mode);
        apply_palette(fallback, cx);
        let executor = cx.background_executor().clone();
        let theme_refresh = cx.spawn(async move |this, cx| {
            let mut theme = executor
                .spawn(async move { Theme::new(fallback_mode) })
                .await;
            let mut applied = fallback;
            loop {
                let palette = theme.palette();
                if palette != applied {
                    if this.update(cx, |_, cx| apply_palette(palette, cx)).is_err() {
                        break;
                    }
                    applied = palette;
                }
                executor.timer(REFRESH_INTERVAL).await;
                theme = executor
                    .spawn(async move {
                        theme.refresh();
                        theme
                    })
                    .await;
            }
        });
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            loop {
                executor.timer(TICK).await;
                if this
                    .update(cx, |this, cx| {
                        this.rows += ROWS_PER_TICK;
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();

        Self {
            focus,
            scroll: UniformListScrollHandle::new(),
            rows: INITIAL_ROWS,
            selected: 0,
            picking: false,
            status: "Ready".into(),
            _theme_refresh: theme_refresh,
        }
    }

    fn navigate(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.modifiers != Modifiers::default() {
            return;
        }
        self.selected = match event.keystroke.key.as_str() {
            "up" => self.selected.saturating_sub(1),
            "down" => (self.selected + 1).min(self.rows - 1),
            "home" => 0,
            "end" => self.rows - 1,
            _ => return,
        };
        self.scroll
            .scroll_to_item(self.selected, ScrollStrategy::Nearest);
        cx.stop_propagation();
        cx.notify();
    }

    fn copy(&mut self, _: &CopyRow, _: &mut Window, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(log_line(self.selected)));
        self.status = format!("Copied row {}", self.selected + 1);
        cx.notify();
    }

    fn pick_file(&mut self, _: &PickFile, _: &mut Window, cx: &mut Context<Self>) {
        if self.picking {
            return;
        }
        self.picking = true;
        self.status = "Opening file picker…".into();
        cx.notify();

        let response = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose a file".into()),
        });
        cx.spawn(async move |this, cx| {
            let status = match response.await {
                Ok(Ok(Some(paths))) => paths
                    .first()
                    .map(|path| format!("Selected {}", path.display()))
                    .unwrap_or_else(|| "No file selected".into()),
                Ok(Ok(None)) => "File picker canceled".into(),
                Ok(Err(error)) => format!("File picker failed: {error}"),
                Err(error) => format!("File picker closed: {error}"),
            };
            let _ = this.update(cx, |this, cx| {
                this.picking = false;
                this.status = status;
                cx.notify();
            });
        })
        .detach();
    }
}

fn apply_palette(palette: Palette, cx: &mut App) {
    let theme = KitTheme::global_mut(cx);
    let (mode, config) = match palette.mode {
        ThemeMode::Light => (KitMode::Light, &mut theme.light_theme),
        ThemeMode::Dark => (KitMode::Dark, &mut theme.dark_theme),
    };
    let colors = &mut Rc::make_mut(config).colors;
    let hex = |color: u32| Some(format!("#{color:06x}").into());
    colors.background = hex(palette.background);
    colors.foreground = hex(palette.foreground);
    colors.list = colors.background.clone();
    colors.list_active = hex(palette.selection);
    colors.selection = colors.list_active.clone();
    colors.border = hex(palette.muted);
    colors.input = colors.border.clone();
    colors.ring = hex(palette.accent);
    colors.button = hex(palette.surface);
    colors.button_foreground = colors.foreground.clone();
    colors.button_hover = colors.selection.clone();
    colors.button_active = colors.selection.clone();
    KitTheme::change(mode, None, cx);
    cx.refresh_windows();
}

fn log_line(index: usize) -> String {
    // simplify: Synthetic rows are computed by index. Real log ingestion needs a bounded buffer.
    let (level, message) = [
        ("INFO ", "Reconciled deployment"),
        ("DEBUG", "Observed pod update"),
        ("WARN ", "Container restart detected"),
        ("INFO ", "Pod ready"),
    ][index % 4];
    format!(
        "{:>8}  {level}  smoke/pod-{:03}  {message}",
        index + 1,
        index % 128
    )
}

impl Render for Smoke {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let selected = self.selected;
        let theme = cx.theme();
        // Kit treats list highlights as overlays, while Omarchy supplies a solid selection color.
        let selection = Hsla {
            a: 1.,
            ..theme.list_active
        };
        let rows = uniform_list("rows", self.rows, move |range, _, _| {
            range
                .map(|index| {
                    div()
                        .h(px(24.))
                        .px_2()
                        .flex()
                        .items_center()
                        .when(index == selected, |row| row.bg(selection))
                        .child(div().truncate().child(log_line(index)))
                })
                .collect()
        })
        .track_scroll(&self.scroll)
        .size_full()
        .font_family("monospace");

        div()
            .key_context(KEY_CONTEXT)
            .size_full()
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .overflow_hidden()
            .bg(theme.tokens.background)
            .text_color(theme.foreground)
            .text_sm()
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::pick_file))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(Button::new("copy").label("Copy row · Ctrl+C").on_click(
                        |_, window, cx| {
                            window.dispatch_action(Box::new(CopyRow), cx);
                        },
                    ))
                    .child(Button::new("pick").label("Open file · Ctrl+O").on_click(
                        |_, window, cx| {
                            window.dispatch_action(Box::new(PickFile), cx);
                        },
                    ))
                    .child(format!("{} rows", self.rows)),
            )
            .child(
                div()
                    .id("log")
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .border_1()
                    .bg(theme.tokens.list)
                    .border_color(theme.border)
                    .focus(|style| style.border_color(theme.ring))
                    .track_focus(&self.focus)
                    .on_key_down(cx.listener(Self::navigate))
                    .child(rows),
            )
            .child(div().truncate().child(format!(
                "Row {}  ·  ↑/↓ select  ·  Home/End jump  ·  {}",
                selected + 1,
                self.status
            )))
    }
}

fn main() {
    gpui_kit::application().with_assets(AllAssets).run(|cx| {
        gpui_kit::init(cx);
        cx.bind_keys([
            KeyBinding::new("ctrl-c", CopyRow, Some(KEY_CONTEXT)),
            KeyBinding::new("ctrl-o", PickFile, Some(KEY_CONTEXT)),
            KeyBinding::new("ctrl-q", Quit, None),
        ]);
        cx.on_action(|_: &Quit, cx| cx.quit());
        let bounds = Bounds::centered(None, size(px(780.), px(520.)), cx);
        cx.open_window(
            WindowOptions {
                app_id: Some("io.github.sigmauno.Lente".into()),
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("Lente smoke".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            |window, cx| {
                if let Some(gpu) = window.gpu_specs() {
                    eprintln!(
                        "GPU: {} · {} {} · software={}",
                        gpu.device_name, gpu.driver_name, gpu.driver_info, gpu.is_software_emulated
                    );
                }
                let view = cx.new(|cx| Smoke::new(window, cx));
                cx.new(|cx| Root::new(view, window, cx))
            },
        )
        .expect("open Lente smoke window");
    });
}

#[cfg(test)]
mod tests {
    use super::{INITIAL_ROWS, log_line};

    #[test]
    fn synthetic_rows_keep_their_numbers_across_the_first_append() {
        assert_eq!(
            log_line(INITIAL_ROWS - 1),
            "  100000  INFO   smoke/pod-031  Pod ready"
        );
        assert_eq!(
            log_line(INITIAL_ROWS),
            "  100001  INFO   smoke/pod-032  Reconciled deployment"
        );
    }
}
