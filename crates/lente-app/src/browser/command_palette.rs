use gpui_kit::component::{
    ActiveTheme, Disableable, Root, WindowExt,
    button::Button,
    command::{Command, CommandItem, CommandState},
    kbd::Kbd,
};
use gpui_kit::*;

use super::{Browser, Locale, ResourceKind};

pub(super) const BROWSER_CONTEXT: &str = "LenteBrowser";
const PALETTE_CONTEXT: &str = "LenteCommandPalette";
const OPEN_SHORTCUT: &str = "ctrl-shift-p";

actions!(browser, [OpenCommandPalette, CloseCommandPalette]);

pub(crate) fn init_keybindings(cx: &mut App) {
    cx.bind_keys(keybindings());
}

fn keybindings() -> [KeyBinding; 2] {
    [
        KeyBinding::new(OPEN_SHORTCUT, OpenCommandPalette, Some(BROWSER_CONTEXT)),
        KeyBinding::new(
            "escape",
            CloseCommandPalette,
            Some("LenteCommandPalette > (Command || Input)"),
        ),
    ]
}

pub(super) fn palette_button(locale: Locale) -> Button {
    Button::new("open-command-palette")
        .label(locale.text("Commands", "Comandi"))
        .accessibility_label(locale.text(
            "Open command palette, Control Shift P",
            "Apri la tavolozza dei comandi, Ctrl Maiusc P",
        ))
        .child(Kbd::new(
            Keystroke::parse(OPEN_SHORTCUT).expect("valid command palette shortcut"),
        ))
}

#[derive(Clone, Copy)]
enum BrowserCommand {
    Show(ResourceKind),
    Refresh,
    ReloadKubeconfig,
    FocusContext,
    FocusNamespace,
    FocusSearch,
    SupportDiagnostics,
    SaveStartupView,
    ResetStartupView,
}

impl BrowserCommand {
    fn all() -> impl Iterator<Item = Self> {
        ResourceKind::ALL.into_iter().map(Self::Show).chain([
            Self::Refresh,
            Self::ReloadKubeconfig,
            Self::FocusContext,
            Self::FocusNamespace,
            Self::FocusSearch,
            Self::SupportDiagnostics,
            Self::SaveStartupView,
            Self::ResetStartupView,
        ])
    }

    fn label(self, locale: Locale) -> SharedString {
        match self {
            Self::Show(kind) => format!(
                "{} {}",
                locale.text("Show", "Mostra"),
                locale.resource_label(kind),
            )
            .into(),
            Self::Refresh => locale
                .text("Refresh resources", "Aggiorna le risorse")
                .into(),
            Self::ReloadKubeconfig => locale
                .text("Reload active kubeconfig", "Ricarica il kubeconfig attivo")
                .into(),
            Self::FocusContext => locale
                .text("Focus context picker", "Vai alla scelta del contesto")
                .into(),
            Self::FocusNamespace => locale
                .text("Focus namespace override", "Vai al campo del namespace")
                .into(),
            Self::FocusSearch => locale
                .text("Focus resource search", "Vai alla ricerca delle risorse")
                .into(),
            Self::SupportDiagnostics => locale
                .text("Support diagnostics", "Diagnostica per l’assistenza")
                .into(),
            Self::SaveStartupView => locale
                .text(
                    "Make current resource view the startup view",
                    "Usa la vista corrente all’avvio",
                )
                .into(),
            Self::ResetStartupView => locale
                .text(
                    "Reset startup view to Overview",
                    "Ripristina la panoramica come vista iniziale",
                )
                .into(),
        }
    }

    fn enabled(self, browser: &Browser, cx: &App) -> bool {
        match self {
            Self::SupportDiagnostics => true,
            Self::SaveStartupView | Self::ResetStartupView => {
                !browser.preferences.saving()
                    && !browser.node_actions.drain_scope_locked()
                    && (matches!(self, Self::ResetStartupView) || browser.context.is_some())
            }
            Self::ReloadKubeconfig => browser.kubeconfig.is_some() && browser.can_load_config(cx),
            Self::FocusContext => browser.kubeconfig.is_some(),
            Self::FocusSearch if browser.kind == ResourceKind::Overview => false,
            _ => browser.context.is_some(),
        }
    }

    fn run(self, browser: &mut Browser, window: &mut Window, cx: &mut Context<Browser>) {
        if !self.enabled(browser, cx) {
            return;
        }
        match self {
            Self::Show(kind) => browser.show_kind(kind, window, cx),
            Self::SupportDiagnostics => browser.open_support_diagnostics(window, cx),
            Self::SaveStartupView => browser.save_startup_view(browser.kind, cx),
            Self::ResetStartupView => browser.save_startup_view(ResourceKind::Overview, cx),
            Self::Refresh => browser.refresh(cx),
            Self::ReloadKubeconfig => browser.reload_config(window, cx),
            Self::FocusContext => browser
                .contexts
                .update(cx, |picker, cx| picker.focus(window, cx)),
            Self::FocusNamespace => browser
                .namespace_input
                .update(cx, |input, cx| input.focus(window, cx)),
            Self::FocusSearch if browser.kind == ResourceKind::Generic => {
                if let Some(generic) = &browser.generic {
                    generic.update(cx, |generic, cx| generic.focus_chooser(window, cx));
                }
            }
            Self::FocusSearch => browser
                .search_input
                .update(cx, |input, cx| input.focus(window, cx)),
        }
    }
}

impl Browser {
    pub(super) fn open_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if window.has_active_dialog(cx) {
            return;
        }
        let state = cx.new(|cx| CommandState::new(window, cx));
        let focus = state.clone();
        let browser = cx.weak_entity();
        let locale = self.locale;
        window.open_dialog(cx, move |dialog, _, cx| {
            let items = BrowserCommand::all()
                .map(|command| {
                    let enabled = browser
                        .read_with(cx, |browser, cx| command.enabled(browser, cx))
                        .unwrap_or(false);
                    CommandItem::new()
                        .label(command.label(locale))
                        .keywords([command.label(Locale::English)])
                        .disabled(!enabled)
                })
                .collect::<Vec<_>>();
            let help = div()
                .flex()
                .flex_wrap()
                .gap_3()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(locale.text("↑ / ↓ Select", "↑ / ↓ Seleziona"))
                .child(locale.text("Enter Run", "Invio Esegui"))
                .child(locale.text("Esc Close", "Esc Chiudi"));
            let browser = browser.clone();
            dialog
                .title(locale.text("Command palette", "Tavolozza dei comandi"))
                .footer(help)
                .child(
                    div()
                        .key_context(PALETTE_CONTEXT)
                        .on_action(|_: &CloseCommandPalette, window, cx| window.close_dialog(cx))
                        .child(
                            Command::new(&state)
                                .placeholder(locale.text("Search commands", "Cerca comandi"))
                                .empty(move |_, _, cx| {
                                    div()
                                        .py_6()
                                        .w_full()
                                        .text_center()
                                        .text_sm()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(locale.text(
                                            "No matching commands",
                                            "Nessun comando corrispondente",
                                        ))
                                })
                                .items(items)
                                .on_confirm(move |path, window, cx| {
                                    if let Some(command) = BrowserCommand::all().nth(path.row) {
                                        window.close_dialog(cx);
                                        let _ = browser.update(cx, |browser, cx| {
                                            command.run(browser, window, cx);
                                        });
                                    }
                                }),
                        ),
                )
        });
        focus.update(cx, |state, cx| state.focus(window, cx));
    }
}

#[derive(IntoElement)]
pub(super) struct DialogLayer;

impl RenderOnce for DialogLayer {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        div()
            .absolute()
            .top_0()
            .left_0()
            .children(Root::render_dialog_layer(window, cx))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BROWSER_CONTEXT, BrowserCommand, CloseCommandPalette, Locale, OPEN_SHORTCUT,
        OpenCommandPalette, PALETTE_CONTEXT, ResourceKind, keybindings,
    };
    use gpui_kit::{KeyBinding, KeyContext, Keymap, Keystroke, actions};

    actions!(test_palette, [InputEscape]);

    #[test]
    fn shortcuts_are_scoped_and_escape_overrides_search_input() {
        let mut keymap = Keymap::new(vec![KeyBinding::new("escape", InputEscape, Some("Input"))]);
        keymap.add_bindings(keybindings());
        let parse = |name| KeyContext::parse(name).unwrap();
        let open = [Keystroke::parse(OPEN_SHORTCUT).unwrap()];
        let escape = [Keystroke::parse("escape").unwrap()];
        let browser_input = [parse(BROWSER_CONTEXT), parse("Input")];
        let palette_input = [
            parse(BROWSER_CONTEXT),
            parse(PALETTE_CONTEXT),
            parse("Command"),
            parse("Input"),
        ];
        let (bindings, _) = keymap.bindings_for_input(&open, &browser_input);
        assert!(bindings[0].action().as_any().is::<OpenCommandPalette>());
        assert!(
            keymap
                .bindings_for_input(&open, &[parse("LenteSmoke")])
                .0
                .is_empty()
        );
        let (bindings, _) = keymap.bindings_for_input(&escape, &palette_input);
        assert!(bindings[0].action().as_any().is::<CloseCommandPalette>());
        let (bindings, _) = keymap.bindings_for_input(&escape, &browser_input);
        assert!(bindings[0].action().as_any().is::<InputEscape>());
        assert!(
            BrowserCommand::all().any(|command| command.label(Locale::English) == "Show Events")
        );
        assert!(
            BrowserCommand::all()
                .any(|command| command.label(Locale::English) == "Support diagnostics")
        );
        assert!(
            BrowserCommand::all().any(|command| command.label(Locale::English) == "Show Overview")
        );
        assert!(
            BrowserCommand::all().any(|command| matches!(command, BrowserCommand::SaveStartupView))
        );
        assert!(
            BrowserCommand::all()
                .any(|command| matches!(command, BrowserCommand::ResetStartupView))
        );
    }
    #[test]
    fn translated_labels_keep_the_same_command_order() {
        let commands: Vec<_> = BrowserCommand::all().collect();
        for (command, kind) in commands.iter().zip(ResourceKind::ALL) {
            assert!(matches!(command, BrowserCommand::Show(target) if *target == kind));
        }
        assert!(
            commands
                .iter()
                .any(|command| command.label(Locale::English) == "Reload active kubeconfig")
        );
        assert_eq!(
            BrowserCommand::ReloadKubeconfig.label(Locale::Italian),
            "Ricarica il kubeconfig attivo"
        );
        assert_eq!(
            BrowserCommand::Show(ResourceKind::Events).label(Locale::Italian),
            "Mostra Eventi"
        );
        assert_eq!(
            BrowserCommand::Show(ResourceKind::Generic).label(Locale::Italian),
            "Mostra Risorse API"
        );
        assert_eq!(
            BrowserCommand::SaveStartupView.label(Locale::Italian),
            "Usa la vista corrente all’avvio"
        );
        assert_eq!(
            BrowserCommand::ResetStartupView.label(Locale::English),
            "Reset startup view to Overview"
        );
    }
}
