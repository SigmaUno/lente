use gpui_kit::component::{Theme as KitTheme, ThemeMode as KitMode};
use gpui_kit::{App, Context, Task, Window};
use std::{
    env, fs,
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};

pub(crate) const REFRESH_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ThemeMode {
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Palette {
    pub(crate) mode: ThemeMode,
    pub(crate) background: u32,
    pub(crate) foreground: u32,
    pub(crate) surface: u32,
    pub(crate) accent: u32,
    pub(crate) selection: u32,
    pub(crate) muted: u32,
}

impl Palette {
    pub(crate) fn fallback(mode: ThemeMode) -> Self {
        match mode {
            ThemeMode::Light => Self {
                mode,
                background: 0xffffff,
                foreground: 0x1f2328,
                surface: 0xf6f8fa,
                accent: 0x0969da,
                selection: 0xddf4ff,
                muted: 0x59636e,
            },
            ThemeMode::Dark => Self {
                mode,
                background: 0x161b22,
                foreground: 0xe6edf3,
                surface: 0x21262d,
                accent: 0x58a6ff,
                selection: 0x21496e,
                muted: 0x8b949e,
            },
        }
    }
}

pub(crate) struct Theme {
    path: Option<PathBuf>,
    palette: Palette,
}

impl Theme {
    pub(crate) fn new(fallback_mode: ThemeMode) -> Self {
        let state = env::var_os("XDG_STATE_HOME").map(PathBuf::from);
        let home = env::var_os("HOME").map(PathBuf::from);
        Self::load(colors_path(state, home), fallback_mode)
    }

    fn load(path: Option<PathBuf>, fallback_mode: ThemeMode) -> Self {
        let mut theme = Self {
            path,
            palette: Palette::fallback(fallback_mode),
        };
        theme.refresh();
        theme
    }

    pub(crate) fn palette(&self) -> Palette {
        self.palette
    }

    pub(crate) fn refresh(&mut self) -> bool {
        let Some(next) = self.path.as_deref().and_then(read_palette) else {
            return false;
        };
        if next == self.palette {
            return false;
        }
        self.palette = next;
        true
    }
}

fn colors_path(state: Option<PathBuf>, home: Option<PathBuf>) -> Option<PathBuf> {
    let state = state.filter(|path| path.is_absolute()).or_else(|| {
        home.filter(|path| path.is_absolute())
            .map(|path| path.join(".local/state"))
    })?;
    Some(state.join("omarchy/current/theme/colors.toml"))
}

fn read_palette(path: &Path) -> Option<Palette> {
    let contents = fs::read_to_string(path).ok()?;
    let colors: toml::Table = toml::from_str(&contents).ok()?;
    let color = |key, alias, fallback| match colors.get(key).or_else(|| colors.get(alias)) {
        Some(value) => {
            let hex = value.as_str()?.strip_prefix('#')?;
            if hex.len() != 6 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return None;
            }
            u32::from_str_radix(hex, 16).ok()
        }
        None => fallback,
    };

    let background = color("background", "bg", None)?;
    let foreground = color("foreground", "fg", None)?;
    let mode = match colors.get("mode").or_else(|| colors.get("theme_type")) {
        Some(value) => match value.as_str()? {
            "light" => ThemeMode::Light,
            "dark" => ThemeMode::Dark,
            _ => return None,
        },
        None => {
            let brightness = (background >> 16) + ((background >> 8) & 0xff) + (background & 0xff);
            if path.with_file_name("light.mode").try_exists().ok()? || brightness > 382 {
                ThemeMode::Light
            } else {
                ThemeMode::Dark
            }
        }
    };
    let fallback = Palette::fallback(mode);

    Some(Palette {
        mode,
        background,
        foreground,
        surface: color("dark_background", "dark_bg", Some(background))?,
        accent: color("accent", "color4", Some(fallback.accent))?,
        selection: color(
            "selection",
            "selection_background",
            Some(fallback.selection),
        )?,
        muted: color("muted", "color8", Some(fallback.muted))?,
    })
}

pub(crate) fn watch<T: 'static>(window: &Window, cx: &mut Context<T>) -> Task<()> {
    let fallback_mode = match KitMode::from(window.appearance()) {
        KitMode::Light => ThemeMode::Light,
        KitMode::Dark => ThemeMode::Dark,
    };
    let fallback = Palette::fallback(fallback_mode);
    apply_palette(fallback, cx);
    let executor = cx.background_executor().clone();
    cx.spawn(async move |view, cx| {
        let mut theme = executor
            .spawn(async move { Theme::new(fallback_mode) })
            .await;
        let mut applied = fallback;
        loop {
            let palette = theme.palette();
            if palette != applied {
                if view.update(cx, |_, cx| apply_palette(palette, cx)).is_err() {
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
    })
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
    colors.list_head = hex(palette.surface);
    colors.table = colors.background.clone();
    colors.table_head = colors.list_head.clone();
    colors.table_head_foreground = colors.foreground.clone();
    colors.popover = colors.list_head.clone();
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn refresh_follows_replacements_and_keeps_last_valid_palette() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        let home = root.path().join("home");
        let path = colors_path(Some(state.clone()), Some(home.clone())).unwrap();
        assert_eq!(path, state.join("omarchy/current/theme/colors.toml"));
        assert_eq!(
            colors_path(Some("relative".into()), Some(home.clone())).unwrap(),
            home.join(".local/state/omarchy/current/theme/colors.toml")
        );

        let theme_dir = path.parent().unwrap();
        fs::create_dir_all(theme_dir).unwrap();
        let mut theme = Theme::load(Some(path.clone()), ThemeMode::Light);
        assert_eq!(theme.palette(), Palette::fallback(ThemeMode::Light));

        fs::write(
            &path,
            r##"
mode = "dark"
background = "#282828"
foreground = "#d4be98"
accent = "#7daea3"
"##,
        )
        .unwrap();
        assert!(theme.refresh());
        let dark = theme.palette();
        assert_eq!(dark.mode, ThemeMode::Dark);
        assert_eq!(dark.accent, 0x7daea3);
        assert!(!theme.refresh());

        let replacement = path.with_file_name("next.toml");
        fs::write(
            &replacement,
            r##"
background = "#eff1f5"
foreground = "#4c4f69"
accent = "#xyzxyz"
"##,
        )
        .unwrap();
        fs::rename(&replacement, &path).unwrap();
        assert!(!theme.refresh());
        assert_eq!(theme.palette(), dark);

        fs::remove_dir_all(theme_dir).unwrap();
        assert!(!theme.refresh());
        assert_eq!(theme.palette(), dark);

        let next_theme = root.path().join("next-theme");
        fs::create_dir(&next_theme).unwrap();
        symlink(&next_theme, theme_dir).unwrap();
        assert!(!theme.refresh());
        fs::write(
            next_theme.join("colors.toml"),
            r##"
mode = "light"
background = "#eff1f5"
foreground = "#4c4f69"
dark_background = "#e3e4e8"
accent = "#1e66f5"
"##,
        )
        .unwrap();
        assert!(theme.refresh());
        let light = theme.palette();
        assert_eq!(light.mode, ThemeMode::Light);
        assert_eq!(light.surface, 0xe3e4e8);
        fs::write(&replacement, "background =").unwrap();
        fs::rename(&replacement, &path).unwrap();
        assert!(!theme.refresh());
        assert_eq!(theme.palette(), light);

        let legacy = root.path().join("legacy");
        fs::create_dir(&legacy).unwrap();
        fs::write(legacy.join("light.mode"), "").unwrap();
        fs::write(
            legacy.join("colors.toml"),
            r##"
bg = '#282828'
fg = '#d4be98'
color4 = '#7daea3'
"##,
        )
        .unwrap();
        let next_link = theme_dir.with_file_name("next-theme");
        symlink(&legacy, &next_link).unwrap();
        fs::rename(&next_link, theme_dir).unwrap();
        assert!(theme.refresh());
        assert_eq!(theme.palette().mode, ThemeMode::Light);
        assert_eq!(theme.palette().accent, dark.accent);
    }
}
