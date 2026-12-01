use gpui_kit::component::{Theme as KitTheme, ThemeMode as KitMode};
use gpui_kit::{App, Context, Task, Window};
use std::{
    env, fs,
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};

pub(crate) const REFRESH_INTERVAL: Duration = Duration::from_millis(500);
const DEFAULT_ROUNDING: usize = 8;
const MAX_ROUNDING: usize = 14;
const MAX_HYPR_CONFIG_BYTES: u64 = 64 * 1024;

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
    pub(crate) success: u32,
    pub(crate) warning: u32,
    pub(crate) danger: u32,
    pub(crate) info: u32,
    pub(crate) rounding: usize,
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
                success: 0x1a7f37,
                warning: 0x9a6700,
                danger: 0xcf222e,
                info: 0x0969da,
                rounding: DEFAULT_ROUNDING,
            },
            ThemeMode::Dark => Self {
                mode,
                background: 0x161b22,
                foreground: 0xe6edf3,
                surface: 0x1c222b,
                accent: 0x58a6ff,
                selection: 0x21496e,
                muted: 0x8b949e,
                success: 0x3fb950,
                warning: 0xd29922,
                danger: 0xf85149,
                info: 0x58a6ff,
                rounding: DEFAULT_ROUNDING,
            },
        }
    }
}

pub(crate) struct Theme {
    path: Option<PathBuf>,
    hypr_paths: Vec<PathBuf>,
    palette: Palette,
}

impl Theme {
    pub(crate) fn new(fallback_mode: ThemeMode) -> Self {
        let state = env::var_os("XDG_STATE_HOME").map(PathBuf::from);
        let config = env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
        let home = env::var_os("HOME").map(PathBuf::from);
        let hypr_override = env::var_os("HYPRLAND_ROUNDING_FILE").map(PathBuf::from);
        Self::load_with_hypr(
            colors_path(state, home.clone()),
            hypr_rounding_paths(hypr_override, config, home),
            fallback_mode,
        )
    }

    #[cfg(test)]
    fn load(path: Option<PathBuf>, fallback_mode: ThemeMode) -> Self {
        Self::load_with_hypr(path, Vec::new(), fallback_mode)
    }

    fn load_with_hypr(
        path: Option<PathBuf>,
        hypr_paths: Vec<PathBuf>,
        fallback_mode: ThemeMode,
    ) -> Self {
        let mut theme = Self {
            path,
            hypr_paths,
            palette: Palette::fallback(fallback_mode),
        };
        theme.refresh();
        theme
    }

    pub(crate) fn palette(&self) -> Palette {
        self.palette
    }

    pub(crate) fn refresh(&mut self) -> bool {
        let rounding = read_hyprland_rounding(&self.hypr_paths).unwrap_or(self.palette.rounding);
        let mut next = self
            .path
            .as_deref()
            .and_then(read_palette)
            .unwrap_or(self.palette);
        next.rounding = rounding;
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

fn hypr_rounding_paths(
    override_path: Option<PathBuf>,
    config: Option<PathBuf>,
    home: Option<PathBuf>,
) -> Vec<PathBuf> {
    if let Some(path) = override_path.filter(|path| path.is_absolute()) {
        return vec![path];
    }
    let Some(config_dir) = config.filter(|path| path.is_absolute()).or_else(|| {
        home.filter(|path| path.is_absolute())
            .map(|path| path.join(".config"))
    }) else {
        return Vec::new();
    };
    vec![
        config_dir.join("hypr/looknfeel.conf"),
        config_dir.join("hypr/hyprland.conf"),
    ]
}

fn read_hyprland_rounding(paths: &[PathBuf]) -> Option<usize> {
    for path in paths {
        let Ok(metadata) = fs::metadata(path) else {
            continue;
        };
        if !metadata.is_file() || metadata.len() > MAX_HYPR_CONFIG_BYTES {
            continue;
        }
        let Ok(contents) = fs::read_to_string(path) else {
            continue;
        };
        if let Some(rounding) = parse_hyprland_rounding(&contents) {
            return Some(rounding);
        }
    }
    None
}

fn parse_hyprland_rounding(contents: &str) -> Option<usize> {
    let mut in_decoration = false;
    let mut depth: usize = 0;
    let mut found = None;
    for raw_line in contents.lines() {
        let line = raw_line.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("decoration")
            && rest.trim_start().starts_with('{')
        {
            in_decoration = true;
            depth = 1;
            continue;
        }
        if in_decoration {
            depth += line.matches('{').count();
            if let Some((key, value)) = line.split_once('=')
                && key.trim() == "rounding"
                && let Ok(parsed) = value.trim().parse::<usize>()
            {
                found = Some(parsed.min(MAX_ROUNDING));
            }
            depth = depth.saturating_sub(line.matches('}').count());
            if depth == 0 {
                in_decoration = false;
            }
        } else if let Some((key, value)) = line.split_once('=')
            && key.trim() == "decoration:rounding"
            && let Ok(parsed) = value.trim().parse::<usize>()
        {
            found = Some(parsed.min(MAX_ROUNDING));
        }
    }
    found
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
    let default_surface = match mode {
        ThemeMode::Dark => blend_rgb(background, foreground, 5),
        ThemeMode::Light => blend_rgb(background, foreground, 4),
    };
    let accent = color("accent", "color4", Some(fallback.accent))?;

    Some(Palette {
        mode,
        background,
        foreground,
        surface: color("dark_background", "dark_bg", Some(default_surface))?,
        accent,
        selection: color(
            "selection",
            "selection_background",
            Some(fallback.selection),
        )?,
        muted: color("muted", "color8", Some(fallback.muted))?,
        success: color("success", "color2", Some(fallback.success))?,
        warning: color("warning", "color3", Some(fallback.warning))?,
        danger: color("danger", "color1", Some(fallback.danger))?,
        info: color("info", "color6", Some(accent))?,
        rounding: DEFAULT_ROUNDING,
    })
}

fn blend_rgb(base: u32, target: u32, percent: u32) -> u32 {
    let pct = percent.min(100);
    let inv = 100 - pct;
    let mix = |shift: u32| {
        let a = (base >> shift) & 0xff;
        let b = (target >> shift) & 0xff;
        ((a * inv + b * pct + 50) / 100).min(0xff)
    };
    (mix(16) << 16) | (mix(8) << 8) | mix(0)
}

fn contrast_foreground(background: u32) -> u32 {
    let r = (background >> 16) & 0xff;
    let g = (background >> 8) & 0xff;
    let b = background & 0xff;
    let luma = (299 * r + 587 * g + 114 * b) / 1000;
    if luma >= 150 { 0x11151c } else { 0xf8fafc }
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
    let config = Rc::make_mut(config);
    config.font_size = Some(13.0);
    config.mono_font_size = Some(12.5);
    config.radius = Some(palette.rounding);
    config.radius_lg = Some(palette.rounding.saturating_add(2).min(16));

    let surface = if palette.surface == palette.background {
        blend_rgb(
            palette.background,
            palette.foreground,
            if palette.mode == ThemeMode::Dark {
                4
            } else {
                3
            },
        )
    } else {
        palette.surface
    };
    let border = blend_rgb(palette.background, palette.muted, 26);
    let row_border = blend_rgb(palette.background, palette.muted, 15);
    let hover = blend_rgb(palette.background, palette.selection, 44);
    let even_row = blend_rgb(palette.background, surface, 48);
    let muted_bg = blend_rgb(palette.background, surface, 88);
    let primary_fg = contrast_foreground(palette.accent);

    let colors = &mut config.colors;
    let hex = |color: u32| Some(format!("#{color:06x}").into());
    colors.background = hex(palette.background);
    colors.foreground = hex(palette.foreground);
    colors.sidebar = hex(surface);
    colors.sidebar_foreground = colors.foreground.clone();
    colors.sidebar_border = hex(border);
    colors.sidebar_accent = hex(hover);
    colors.sidebar_accent_foreground = colors.foreground.clone();
    colors.list = colors.background.clone();
    colors.list_head = hex(surface);
    colors.list_hover = hex(hover);
    colors.list_even = hex(even_row);
    colors.list_active = hex(palette.selection);
    colors.table = colors.background.clone();
    colors.table_head = hex(surface);
    colors.table_head_foreground = hex(palette.muted);
    colors.table_hover = hex(hover);
    colors.table_even = hex(even_row);
    colors.table_row_border = hex(row_border);
    colors.popover = hex(surface);
    colors.selection = colors.list_active.clone();
    colors.border = hex(border);
    colors.input = hex(border);
    colors.ring = hex(palette.accent);
    colors.primary = hex(palette.accent);
    colors.primary_foreground = hex(primary_fg);
    colors.primary_hover = hex(blend_rgb(palette.accent, palette.foreground, 12));
    colors.primary_active = hex(blend_rgb(palette.accent, palette.background, 12));
    colors.secondary = hex(surface);
    colors.secondary_foreground = colors.foreground.clone();
    colors.secondary_hover = hex(hover);
    colors.secondary_active = hex(palette.selection);
    colors.muted = hex(muted_bg);
    colors.muted_foreground = hex(palette.muted);
    colors.accent = hex(hover);
    colors.accent_foreground = colors.foreground.clone();
    colors.button = hex(surface);
    colors.button_foreground = colors.foreground.clone();
    colors.button_hover = hex(hover);
    colors.button_active = colors.selection.clone();
    colors.success = hex(palette.success);
    colors.warning = hex(palette.warning);
    colors.danger = hex(palette.danger);
    colors.info = hex(palette.info);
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
color1 = "#ea6962"
color2 = "#a9b665"
color3 = "#d8a657"
"##,
        )
        .unwrap();
        assert!(theme.refresh());
        let dark = theme.palette();
        assert_eq!(dark.mode, ThemeMode::Dark);
        assert_eq!(dark.accent, 0x7daea3);
        assert_eq!(dark.danger, 0xea6962);
        assert_eq!(dark.success, 0xa9b665);
        assert_eq!(dark.warning, 0xd8a657);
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

    #[test]
    fn parses_effective_hyprland_rounding_and_clamps_extremes() {
        assert_eq!(
            parse_hyprland_rounding(
                r#"
                decoration {
                    rounding = 10 # Omarchy default
                }
                "#,
            ),
            Some(10)
        );
        assert_eq!(
            parse_hyprland_rounding("decoration:rounding = 99"),
            Some(MAX_ROUNDING)
        );
        assert_eq!(parse_hyprland_rounding("# rounding = 12"), None);
        assert_eq!(contrast_foreground(0xffffff), 0x11151c);
        assert_eq!(contrast_foreground(0x0969da), 0xf8fafc);
    }
}
