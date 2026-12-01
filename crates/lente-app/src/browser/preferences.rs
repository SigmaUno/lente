use std::{
    env, fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use gpui_kit::{AnyElement, Context, Task, component::alert::Alert, prelude::*};

use super::{Browser, ResourceKind};

const MAX_BYTES: u64 = 256;

pub(super) struct Preferences {
    pub(super) path: Option<PathBuf>,
    pub(super) pending_startup_view: Option<ResourceKind>,
    task: Option<Task<()>>,
    notice: Option<Result<ResourceKind, ()>>,
}

impl Preferences {
    pub(super) fn new() -> Self {
        Self {
            path: preferences_path(
                env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
                env::var_os("HOME").map(PathBuf::from),
            ),
            pending_startup_view: None,
            task: None,
            notice: None,
        }
    }

    pub(super) fn saving(&self) -> bool {
        self.task.is_some()
    }

    pub(super) fn notice(&self) -> Option<AnyElement> {
        self.notice.map(|result| match result {
            Ok(kind) => Alert::info(
                "startup-view-saved",
                format!("Lente will open to {} next time.", kind.label()),
            )
            .into_any_element(),
            Err(()) => Alert::error(
                "startup-view-save-error",
                "Check that Lente’s config directory is writable.",
            )
            .title("Could not save the startup view")
            .into_any_element(),
        })
    }
}

impl Browser {
    pub(super) fn save_startup_view(&mut self, kind: ResourceKind, cx: &mut Context<Self>) {
        if self.preferences.saving() || self.node_actions.drain_scope_locked() {
            return;
        }
        let Some(path) = self.preferences.path.clone() else {
            self.preferences.notice = Some(Err(()));
            cx.notify();
            return;
        };
        self.preferences.notice = None;
        let write = cx.background_spawn(async move { write_startup_view(&path, kind) });
        self.preferences.task = Some(cx.spawn(async move |this, cx| {
            let result = write.await.map(|()| kind).map_err(|_| ());
            let _ = this.update(cx, |this, cx| {
                this.preferences.task = None;
                this.preferences.notice = Some(result);
                cx.notify();
            });
        }));
        cx.notify();
    }
}

fn preferences_path(config: Option<PathBuf>, home: Option<PathBuf>) -> Option<PathBuf> {
    xdg_config_dir(config, home).map(|dir| dir.join("lente/preferences.toml"))
}

pub(super) fn xdg_config_dir(config: Option<PathBuf>, home: Option<PathBuf>) -> Option<PathBuf> {
    config.filter(|path| path.is_absolute()).or_else(|| {
        home.filter(|path| path.is_absolute())
            .map(|path| path.join(".config"))
    })
}

fn view_id(kind: ResourceKind) -> &'static str {
    if let Some(pinned) = kind.pinned_resource() {
        return pinned.plural;
    }
    match kind {
        ResourceKind::Overview => "overview",
        ResourceKind::Pods => "pods",
        ResourceKind::Deployments => "deployments",
        ResourceKind::Services => "services",
        ResourceKind::Applications => "applications",
        ResourceKind::Namespaces => "namespaces",
        ResourceKind::Nodes => "nodes",
        ResourceKind::Secrets => "secrets",
        ResourceKind::Events => "events",
        ResourceKind::Generic => "api-resources",
        ResourceKind::Metrics => "metrics",
        ResourceKind::Helm => "helm-releases",
        _ => unreachable!("pinned resources return early"),
    }
}

pub(super) fn read_startup_view(path: &Path) -> Option<ResourceKind> {
    let contents = read_preference_text(path, MAX_BYTES)?;
    let table: toml::Table = toml::from_str(&contents).ok()?;
    if table.len() != 1 {
        return None;
    }
    let id = table.get("startup_view")?.as_str()?;
    ResourceKind::ALL
        .into_iter()
        .find(|kind| view_id(*kind) == id)
}

pub(super) fn read_preference_text(path: &Path, max_bytes: u64) -> Option<String> {
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > max_bytes {
        return None;
    }
    let mut contents = String::new();
    fs::File::open(path)
        .ok()?
        .take(max_bytes + 1)
        .read_to_string(&mut contents)
        .ok()?;
    if contents.len() as u64 > max_bytes {
        return None;
    }
    Some(contents)
}

fn write_startup_view(path: &Path, kind: ResourceKind) -> io::Result<()> {
    write_atomic(
        path,
        format!("startup_view = \"{}\"\n", view_id(kind)).as_bytes(),
    )
}

pub(super) fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let directory = path
        .parent()
        .expect("preferences path has a config directory");
    fs::create_dir_all(directory)?;
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_absolute_xdg_config_or_the_home_config_directory() {
        assert_eq!(
            preferences_path(Some("/xdg".into()), Some("/home/fixture".into())),
            Some("/xdg/lente/preferences.toml".into())
        );
        assert_eq!(
            preferences_path(Some("relative".into()), Some("/home/fixture".into())),
            Some("/home/fixture/.config/lente/preferences.toml".into())
        );
        assert!(preferences_path(Some("".into()), None).is_none());
    }

    #[test]
    fn round_trips_stable_view_ids_and_reset_only_writes_pods() {
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("lente/preferences.toml");
        assert!(read_startup_view(&path).is_none());
        for kind in ResourceKind::ALL {
            write_startup_view(&path, kind).unwrap();
            assert!(read_startup_view(&path) == Some(kind));
        }
        write_startup_view(&path, ResourceKind::Generic).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "startup_view = \"api-resources\"\n"
        );
        fs::write(
            &path,
            "startup_view = \"events\"\ncontext = \"fixture-context\"\n",
        )
        .unwrap();
        write_startup_view(&path, ResourceKind::Pods).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "startup_view = \"pods\"\n"
        );
        assert!(read_startup_view(&path) == Some(ResourceKind::Pods));
    }

    #[test]
    fn rejects_malformed_unsupported_and_oversized_values() {
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("preferences.toml");
        for contents in [
            "startup_view = [",
            "startup_view = 1",
            "startup_view = \"future-view\"",
            "startup_view = \"pods\"\nnamespace = \"fixture\"",
            "startup_view = \"pods\"\nstartup_view = \"events\"",
            &format!(
                "startup_view = \"pods\"\n# {}",
                "a".repeat(MAX_BYTES as usize)
            ),
        ] {
            fs::write(&path, contents).unwrap();
            assert!(read_startup_view(&path).is_none());
        }
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(write_startup_view(&path, ResourceKind::Events).is_err());
        assert!(path.is_dir());
        assert_eq!(fs::read_dir(fixture.path()).unwrap().count(), 1);
    }
}
