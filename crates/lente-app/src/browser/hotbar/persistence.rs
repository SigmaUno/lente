use std::{
    fs, io,
    path::{Path, PathBuf},
};

use gpui_kit::component::{Disableable, alert::Alert, button::Button};
use gpui_kit::prelude::*;
use gpui_kit::*;
use lente_kube::kubeconfig::TrustedKubeconfig;

use super::{Browser, ContextHotbar, MAX_PINS};
use crate::browser::preferences::{read_preference_text, write_atomic};

const MAX_BYTES: u64 = 1024;

pub(in crate::browser) fn pins_path(preferences_path: &Path) -> PathBuf {
    preferences_path.with_file_name("hotbar.toml")
}

pub(in crate::browser) fn restore(
    path: &Path,
    config: &TrustedKubeconfig,
    names: &[String],
) -> ContextHotbar {
    let mut hotbar = ContextHotbar::default();
    if let Some(pins) = read_pins(path, config) {
        for id in pins {
            if let Some(name) = names
                .iter()
                .find(|name| config.context_source_id(name).as_deref() == Some(id.as_str()))
            {
                hotbar.pin(name);
            }
        }
    }
    hotbar
}

fn read_pins(path: &Path, config: &TrustedKubeconfig) -> Option<Vec<String>> {
    let source = config.source_id()?;
    let text = read_preference_text(path, MAX_BYTES)?;
    let table: toml::Table = toml::from_str(&text).ok()?;
    if table.len() != 2 || table.get("source")?.as_str()? != source {
        return None;
    }
    let pins = table.get("pins")?.as_array()?;
    if pins.len() > MAX_PINS {
        return None;
    }
    pins.iter()
        .map(|pin| {
            let id = pin.as_str()?;
            (id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())).then(|| id.to_owned())
        })
        .collect()
}

fn save(path: &Path, source: String, pins: Vec<String>) -> io::Result<()> {
    if pins.len() > MAX_PINS {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let table = toml::Table::from_iter([
        ("source".to_owned(), toml::Value::from(source)),
        ("pins".to_owned(), toml::Value::from(pins)),
    ]);
    let text = toml::to_string(&table).map_err(io::Error::other)?;
    if text.len() as u64 > MAX_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    write_atomic(path, text.as_bytes())
}

fn clear(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

#[derive(Default)]
pub(in crate::browser) struct HotbarPreferences {
    pub(in crate::browser) task: Option<Task<()>>,
    notice: Option<Result<&'static str, ()>>,
}

impl Browser {
    pub(in crate::browser) fn hotbar_preference_controls(
        &self,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let source = self.contexts.entity_id();
        let supported = self
            .kubeconfig
            .as_ref()
            .is_some_and(|loaded| loaded.config.source_id().is_some());
        let available = self.preferences.path.is_some();
        let busy = self.hotbar_preferences.task.is_some();
        let disabled = self.node_actions.drain_scope_locked()
            || busy
            || self.config_task.is_some()
            || !available;
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(
                Button::new("remember-context-pins")
                    .label("Remember pins")
                    .tooltip("Replace the remembered pin set for future launches")
                    .disabled(
                        disabled
                            || !supported
                            || self
                                .kubeconfig
                                .as_ref()
                                .is_none_or(|loaded| loaded.hotbar.0.is_empty()),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.contexts.entity_id() == source {
                            this.write_hotbar_preference(false, cx);
                        }
                    })),
            )
            .child(
                Button::new("clear-remembered-context-pins")
                    .label("Forget pins")
                    .tooltip("Remove saved pins from disk")
                    .disabled(disabled)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.contexts.entity_id() == source {
                            this.write_hotbar_preference(true, cx);
                        }
                    })),
            )
            .when(!supported, |bar| {
                bar.child("Remembering pins requires an identifiable single-file kubeconfig.")
            })
            .when_some(self.hotbar_preferences.notice, |bar, notice| {
                bar.child(match notice {
                    Ok(message) => Alert::info("hotbar-preference-saved", message),
                    Err(()) => Alert::error(
                        "hotbar-preference-error",
                        "Could not update remembered pins.",
                    ),
                })
            })
    }

    fn write_hotbar_preference(&mut self, forget: bool, cx: &mut Context<Self>) {
        if self.hotbar_preferences.task.is_some()
            || self.config_task.is_some()
            || self.node_actions.drain_scope_locked()
        {
            return;
        }
        let Some(path) = self.preferences.path.as_deref().map(pins_path) else {
            return;
        };
        let saved = if forget {
            None
        } else {
            let Some(loaded) = &self.kubeconfig else {
                return;
            };
            let Some(source) = loaded.config.source_id() else {
                return;
            };
            if loaded.hotbar.0.is_empty() {
                return;
            }
            let pins = loaded
                .hotbar
                .0
                .iter()
                .filter_map(|name| loaded.config.context_source_id(name))
                .collect();
            Some((source.to_owned(), pins))
        };
        self.hotbar_preferences.notice = None;
        let write = cx.background_spawn(async move {
            match saved {
                Some((source, pins)) => {
                    save(&path, source, pins).map(|()| "Pins remembered for this kubeconfig.")
                }
                None => clear(&path).map(|()| "Remembered pins cleared."),
            }
        });
        self.hotbar_preferences.task = Some(cx.spawn(async move |this, cx| {
            let result = write.await.map_err(|_| ());
            let _ = this.update(cx, |this, cx| {
                this.hotbar_preferences.task = None;
                this.hotbar_preferences.notice = Some(result);
                cx.notify();
            });
        }));
        cx.notify();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;

    use lente_kube::kubeconfig::TrustedKubeconfig;

    use super::{MAX_BYTES, MAX_PINS, clear, pins_path, restore, save};

    const CONFIG: &str = r#"
apiVersion: v1
kind: Config
clusters:
  - name: fixture
    cluster:
      server: https://private-cluster.invalid
contexts:
  - name: https://context-label.invalid
    context:
      cluster: fixture
      user: fixture
      namespace: private-namespace
  - name: second
    context:
      cluster: fixture
      user: fixture
users:
  - name: fixture
    user:
      token: fixture-credential
"#;

    #[test]
    fn restores_exact_matches_in_order_without_storing_config_data() {
        let fixture = tempfile::tempdir().unwrap();
        let file = fixture.path().join("fixture-kubeconfig");
        let preferences = fixture.path().join("preferences.toml");
        let path = pins_path(&preferences);
        fs::write(&file, CONFIG).unwrap();
        fs::write(&preferences, "startup_view = \"events\"\n").unwrap();
        let config = TrustedKubeconfig::load(Some(&file)).unwrap();
        let names = config.contexts();
        let ids = [
            "second",
            "SECOND",
            "https://context-label.invalid",
            "second",
        ]
        .map(|name| config.context_source_id(name).unwrap());
        save(&path, config.source_id().unwrap().into(), ids.into()).unwrap();
        let saved = fs::read_to_string(&path).unwrap();
        for excluded in [
            "private-cluster",
            "context-label",
            "second",
            "private-namespace",
            "fixture-credential",
            "fixture-kubeconfig",
        ] {
            assert!(!saved.contains(excluded));
        }

        let reloaded = TrustedKubeconfig::load(Some(&file)).unwrap();
        assert_eq!(
            restore(&path, &reloaded, &names).0,
            ["second", "https://context-label.invalid"]
        );
        let other_file = fixture.path().join("other-kubeconfig");
        fs::copy(&file, &other_file).unwrap();
        let other = TrustedKubeconfig::load(Some(&other_file)).unwrap();
        assert!(restore(&path, &other, &other.contexts()).0.is_empty());

        fs::rename(other_file, &file).unwrap();
        let replacement = TrustedKubeconfig::load(Some(&file)).unwrap();
        assert!(restore(&path, &replacement, &names).0.is_empty());
        clear(&path).unwrap();
        clear(&path).unwrap();
        assert!(restore(&path, &reloaded, &names).0.is_empty());
        assert_eq!(
            fs::read_to_string(&preferences).unwrap(),
            "startup_view = \"events\"\n"
        );
    }

    #[test]
    fn rejects_malformed_or_unbounded_preferences() {
        let fixture = tempfile::tempdir().unwrap();
        let file = fixture.path().join("kubeconfig");
        fs::write(&file, CONFIG).unwrap();
        let config = TrustedKubeconfig::load(Some(&file)).unwrap();
        let path = fixture.path().join("hotbar.toml");
        let source = config.source_id().unwrap();
        let id = config.context_source_id("second").unwrap();
        let too_many = vec![id.clone(); MAX_PINS + 1];
        assert!(save(&path, source.into(), too_many.clone()).is_err());
        let pins = toml::Value::from(too_many);
        for broken in [
            format!("source = \"{source}\"\npins = [{id}]"),
            format!("source = \"{source}\"\npins = {pins}"),
            format!("source = \"{source}\"\npins = [\"{id}\"]\nextra = true"),
            format!(
                "source = \"{source}\"\npins = [\"{id}\"]\n# {}",
                "a".repeat(MAX_BYTES as usize)
            ),
        ] {
            fs::write(&path, broken).unwrap();
            assert!(restore(&path, &config, &config.contexts()).0.is_empty());
        }
    }
}
