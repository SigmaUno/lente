use std::{
    env, fs,
    io::Read,
    path::{Path, PathBuf},
};

use super::{ResourceKind, preferences::xdg_config_dir};

const MAX_LANGUAGE_BYTES: u64 = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Locale {
    English,
    Italian,
}

impl Locale {
    pub(super) fn load() -> Self {
        let path = env::var_os("OMARCHY_LANGUAGE_FILE")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| {
                xdg_config_dir(
                    env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
                    env::var_os("HOME").map(PathBuf::from),
                )
                .map(|dir| dir.join("omarchy/language"))
            });
        let omarchy = path.as_deref().and_then(read_omarchy_language);
        select_locale(
            env::var("LC_ALL").ok().as_deref(),
            env::var("LC_MESSAGES").ok().as_deref(),
            omarchy.as_deref(),
            env::var("LANG").ok().as_deref(),
        )
    }

    pub(super) fn text(self, english: &'static str, italian: &'static str) -> &'static str {
        match self {
            Self::English => english,
            Self::Italian => italian,
        }
    }

    pub(super) fn resource_label(self, kind: ResourceKind) -> &'static str {
        if self == Self::English {
            return kind.label();
        }
        match kind {
            ResourceKind::Overview => "Panoramica",
            ResourceKind::Pods => "Pod",
            ResourceKind::Deployments => "Deployment",
            ResourceKind::Services => "Servizi",
            ResourceKind::Applications => "Applicazioni",
            ResourceKind::Namespaces => "Namespace",
            ResourceKind::Nodes => "Nodi",
            ResourceKind::Secrets => "Secret",
            ResourceKind::Events => "Eventi",
            ResourceKind::Generic => "Risorse API",
            ResourceKind::Metrics => "Metriche",
            ResourceKind::Helm => "Release Helm",
            other => other.label(),
        }
    }
}

fn select_locale(
    lc_all: Option<&str>,
    lc_messages: Option<&str>,
    omarchy: Option<&str>,
    lang: Option<&str>,
) -> Locale {
    let tag = [lc_all, lc_messages, omarchy, lang]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|value| !value.is_empty())
        .unwrap_or_default();
    let mut parts = tag.split(['_', '-', '.', '@']);
    if parts
        .next()
        .is_some_and(|code| code.eq_ignore_ascii_case("it"))
        && parts
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_alphanumeric()))
    {
        Locale::Italian
    } else {
        Locale::English
    }
}

fn read_omarchy_language(path: &Path) -> Option<String> {
    if !fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let mut value = String::new();
    fs::File::open(path)
        .ok()?
        .take(MAX_LANGUAGE_BYTES + 1)
        .read_to_string(&mut value)
        .ok()?;
    if value.len() as u64 > MAX_LANGUAGE_BYTES {
        return None;
    }
    let code = value.trim();
    let mut parts = code.split('-');
    let language = parts.next()?;
    if !(2..=3).contains(&language.len())
        || !language.bytes().all(|byte| byte.is_ascii_alphabetic())
        || !parts
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_alphanumeric()))
    {
        return None;
    }
    Some(code.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn honors_message_locale_overrides_then_omarchy_then_lang() {
        use Locale::{English, Italian};

        assert_eq!(
            select_locale(Some("C.UTF-8"), Some("it_IT"), Some("it"), None),
            English
        );
        assert_eq!(
            select_locale(Some(""), Some("it_IT.UTF-8"), Some("en"), None),
            Italian
        );
        assert_eq!(
            select_locale(None, None, Some("it"), Some("en_US.UTF-8")),
            Italian
        );
        assert_eq!(
            select_locale(None, None, Some("en"), Some("it_IT.UTF-8")),
            English
        );
        assert_eq!(
            select_locale(None, None, Some("zh-TW"), Some("it_IT.UTF-8")),
            English
        );
        assert_eq!(select_locale(None, None, None, Some("it-IT")), Italian);
        assert_eq!(select_locale(None, None, None, Some("it-")), English);
        assert_eq!(select_locale(None, None, None, None), English);
    }

    #[test]
    fn reads_the_omarchy_plain_code_file_without_executing_it() {
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("language");
        assert!(read_omarchy_language(&path).is_none());
        fs::write(&path, "it\n").unwrap();
        assert_eq!(read_omarchy_language(&path).as_deref(), Some("it"));
        fs::write(&path, "zh-CN\n").unwrap();
        assert_eq!(read_omarchy_language(&path).as_deref(), Some("zh-CN"));
        for malformed in ["LANG=it", "it\nen", "it-", &"x".repeat(65)] {
            fs::write(&path, malformed).unwrap();
            let omarchy = read_omarchy_language(&path);
            assert!(omarchy.is_none());
            assert_eq!(
                select_locale(None, None, omarchy.as_deref(), Some("it_IT.UTF-8")),
                Locale::Italian
            );
        }
    }
}
