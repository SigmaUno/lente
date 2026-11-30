use std::{
    borrow::Cow,
    collections::HashSet,
    env,
    ffi::OsStr,
    fs,
    io::ErrorKind,
    path::{self, Path, PathBuf},
};

use kube::{
    Config,
    config::{AuthInfo, Kubeconfig, KubeconfigError},
};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum KubeconfigInputError {
    #[error(transparent)]
    Config(#[from] KubeconfigError),
    #[error("invalid kubeconfig text encoding in {0:?}")]
    InvalidEncoding(PathBuf),
    #[error("invalid kubeconfig YAML in {0:?}")]
    InvalidYaml(PathBuf),
    #[error("cannot resolve relative file references in kubeconfig {0:?}")]
    RelativeFileReference(PathBuf),
    #[error("credential command for user {user:?} in context {context:?} requires approval")]
    CredentialCommandRequiresApproval { context: String, user: String },
}

pub struct TrustedKubeconfig(Kubeconfig);

impl TrustedKubeconfig {
    pub fn load(explicit_path: Option<&Path>) -> Result<Self, KubeconfigInputError> {
        Self::load_from(
            explicit_path,
            env::var_os("KUBECONFIG").as_deref(),
            env::home_dir().as_deref(),
        )
    }

    fn load_from(
        explicit_path: Option<&Path>,
        kubeconfig: Option<&OsStr>,
        home: Option<&Path>,
    ) -> Result<Self, KubeconfigInputError> {
        if let Some(path) = explicit_path {
            return read_file(path).map(Self);
        }

        let Some(paths) = kubeconfig.filter(|paths| !paths.is_empty()) else {
            let home = home.ok_or(KubeconfigError::FindPath)?;
            return read_file(&home.join(".kube").join("config")).map(Self);
        };

        let mut merged = Kubeconfig::default();
        let mut seen = HashSet::new();
        for path in env::split_paths(paths) {
            if path.as_os_str().is_empty() || !seen.insert(path.clone()) {
                continue;
            }
            match read_file(&path) {
                Ok(next) => merged = merged.merge(next)?,
                Err(KubeconfigInputError::Config(KubeconfigError::ReadConfig(err, _)))
                    if err.kind() == ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
        Ok(Self(merged))
    }

    pub fn contexts(&self) -> Vec<String> {
        self.0
            .contexts
            .iter()
            .map(|entry| entry.name.clone())
            .collect()
    }

    pub fn current_context(&self) -> Option<&str> {
        self.0.current_context.as_deref()
    }

    pub fn select(
        &self,
        context: Option<&str>,
        namespace: Option<&str>,
    ) -> Result<Config, KubeconfigInputError> {
        let context_name = context
            .filter(|name| !name.is_empty())
            .or(self.current_context())
            .ok_or(KubeconfigError::CurrentContextNotSet)?;
        let selected = self
            .0
            .contexts
            .iter()
            .find(|entry| entry.name == context_name)
            .and_then(|entry| entry.context.as_ref())
            .ok_or_else(|| KubeconfigError::LoadContext(context_name.into()))?;

        if let Some(user) = &selected.user
            && self
                .0
                .auth_infos
                .iter()
                .find(|entry| &entry.name == user)
                .and_then(|entry| entry.auth_info.as_ref())
                .is_some_and(has_credential_command)
        {
            return Err(KubeconfigInputError::CredentialCommandRequiresApproval {
                context: context_name.into(),
                user: user.clone(),
            });
        }

        let mut selected_config = self.0.clone();
        selected_config.current_context = Some(context_name.into());
        let mut config = Config::try_from(selected_config)?;
        if let Some(namespace) = namespace.filter(|name| !name.is_empty()) {
            config.default_namespace = namespace.into();
        } else if config.default_namespace.is_empty() {
            config.default_namespace = "default".into();
        }
        Ok(config)
    }
}

pub(crate) fn has_credential_command(auth: &AuthInfo) -> bool {
    auth.exec.is_some()
        || auth
            .auth_provider
            .as_ref()
            .is_some_and(|provider| provider.config.contains_key("cmd-path"))
}

fn read_file(path: &Path) -> Result<Kubeconfig, KubeconfigInputError> {
    let path = path::absolute(path).map_err(|err| KubeconfigError::ReadConfig(err, path.into()))?;
    let bytes = fs::read(&path).map_err(|err| KubeconfigError::ReadConfig(err, path.clone()))?;
    let yaml =
        decode_config(&bytes).ok_or_else(|| KubeconfigInputError::InvalidEncoding(path.clone()))?;
    let mut config = match Kubeconfig::from_yaml(&yaml) {
        Err(KubeconfigError::Parse(_)) => return Err(KubeconfigInputError::InvalidYaml(path)),
        result => result?,
    };
    let certificate_paths = config
        .clusters
        .iter_mut()
        .filter_map(|entry| entry.cluster.as_mut())
        .filter_map(|cluster| cluster.certificate_authority.as_mut());
    for reference in certificate_paths {
        resolve_relative(&path, reference)?;
    }
    for auth in config
        .auth_infos
        .iter_mut()
        .filter_map(|entry| entry.auth_info.as_mut())
    {
        for reference in [
            &mut auth.client_certificate,
            &mut auth.client_key,
            &mut auth.token_file,
        ]
        .into_iter()
        .filter_map(Option::as_mut)
        {
            resolve_relative(&path, reference)?;
        }
        if let Some(command) = auth.exec.as_mut().and_then(|exec| exec.command.as_mut())
            && command.contains(path::is_separator)
        {
            resolve_relative(&path, command)?;
        }
    }
    config.current_context = config.current_context.filter(|name| !name.is_empty());
    Ok(config)
}

fn decode_config(bytes: &[u8]) -> Option<Cow<'_, str>> {
    let (data, read_unit) = match bytes {
        [0xff, 0xfe, data @ ..] => (data, u16::from_le_bytes as fn([u8; 2]) -> u16),
        [0xfe, 0xff, data @ ..] => (data, u16::from_be_bytes as fn([u8; 2]) -> u16),
        _ => {
            return str::from_utf8(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes))
                .ok()
                .map(Cow::Borrowed);
        }
    };
    let (units, []) = data.as_chunks::<2>() else {
        return None;
    };
    char::decode_utf16(units.iter().copied().map(read_unit))
        .collect::<Result<String, _>>()
        .ok()
        .map(Cow::Owned)
}

fn resolve_relative(
    config_path: &Path,
    reference: &mut String,
) -> Result<(), KubeconfigInputError> {
    if Path::new(reference).is_relative() {
        let absolute = config_path.parent().unwrap_or(config_path).join(&reference);
        *reference = absolute
            .into_os_string()
            .into_string()
            .map_err(|_| KubeconfigInputError::RelativeFileReference(config_path.into()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST: &str = r#"
apiVersion: v1
kind: Config
current-context: shared
clusters:
- name: shared
  cluster: {server: "https://first.test", certificate-authority: ca.pem}
contexts:
- name: shared
  context: {cluster: shared, user: shared, namespace: first}
users:
- name: shared
  user: {token: fixture-token}
"#;

    const SECOND: &str = r#"
apiVersion: v1
kind: Config
current-context: second
clusters:
- name: shared
  cluster: {server: "https://shadowed.test"}
- name: second
  cluster: {server: "https://second.test", certificate-authority: ca.pem}
contexts:
- name: shared
  context: {cluster: shared, namespace: shadowed}
- name: second
  context: {cluster: second, namespace: ""}
users:
- name: shared
  user:
    exec: {command: unused-fixture-helper}
"#;

    fn write_config(dir: &Path, yaml: &str, ca: &str) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        let path = dir.join("config");
        fs::write(&path, yaml).unwrap();
        fs::write(
            dir.join("ca.pem"),
            format!("-----BEGIN CERTIFICATE-----\n{ca}\n-----END CERTIFICATE-----\n"),
        )
        .unwrap();
        path
    }

    #[test]
    fn rejects_malformed_utf16_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("truncated.yaml");
        for bytes in [
            &[0xff, 0xfe, b'k', 0, b'i'][..],
            &[0xfe, 0xff, 0, b'k', 0],
            &[0xff, 0xfe, 0, 0xd8],
        ] {
            fs::write(&path, bytes).unwrap();
            assert!(matches!(
                TrustedKubeconfig::load(Some(&path)),
                Err(KubeconfigInputError::InvalidEncoding(file)) if file == path
            ));
        }
    }

    #[test]
    fn reads_utf16_configs_with_relative_ca_and_token_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_config(dir.path(), FIRST, "AQID");
        let yaml = FIRST.replace("token: fixture-token", "tokenFile: token");
        for (bom, write_unit) in [
            ([0xff, 0xfe], u16::to_le_bytes as fn(u16) -> [u8; 2]),
            ([0xfe, 0xff], u16::to_be_bytes),
        ] {
            let bytes: Vec<_> = bom
                .into_iter()
                .chain(yaml.encode_utf16().flat_map(write_unit))
                .collect();
            fs::write(&path, &bytes).unwrap();
            let config = TrustedKubeconfig::load(Some(&path))
                .unwrap()
                .select(None, None)
                .unwrap();
            assert_eq!(config.root_cert, Some(vec![vec![1, 2, 3]]));
            assert_eq!(
                config.auth_info.token_file.as_deref().map(Path::new),
                Some(dir.path().join("token").as_path())
            );
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
    }

    #[test]
    fn merges_in_order_and_resolves_ca_from_each_origin() {
        let dir = tempfile::tempdir().unwrap();
        let first = write_config(&dir.path().join("first"), FIRST, "AQID");
        let second = write_config(&dir.path().join("second"), SECOND, "BAUG");
        let paths = env::join_paths([
            first.as_path(),
            Path::new(""),
            &dir.path().join("missing"),
            second.as_path(),
            first.as_path(),
        ])
        .unwrap();
        let loaded = TrustedKubeconfig::load_from(None, Some(&paths), None).unwrap();
        assert_eq!(loaded.contexts(), ["shared", "second"]);
        assert_eq!(loaded.current_context(), Some("shared"));

        let selected = loaded.select(None, None).unwrap();
        assert_eq!(selected.cluster_url.host(), Some("first.test"));
        assert_eq!(selected.default_namespace, "first");
        assert_eq!(selected.root_cert, Some(vec![vec![1, 2, 3]]));
        assert!(selected.auth_info.token.is_some());
        assert!(selected.auth_info.exec.is_none());

        let selected = loaded.select(Some("second"), None).unwrap();
        assert_eq!(selected.cluster_url.host(), Some("second.test"));
        assert_eq!(selected.default_namespace, "default");
        assert_eq!(selected.root_cert, Some(vec![vec![4, 5, 6]]));
        assert_eq!(
            loaded
                .select(Some("second"), Some("override"))
                .unwrap()
                .default_namespace,
            "override"
        );
        assert_eq!(
            loaded.select(None, None).unwrap().default_namespace,
            "first"
        );

        assert_eq!(fs::read_to_string(first).unwrap(), FIRST);
        assert_eq!(fs::read_to_string(second).unwrap(), SECOND);
    }

    #[test]
    fn chooses_explicit_path_before_environment_or_home() {
        let dir = tempfile::tempdir().unwrap();
        let home = write_config(&dir.path().join(".kube"), FIRST, "AQID");
        let explicit = write_config(&dir.path().join("explicit"), SECOND, "BAUG");
        let malformed = dir.path().join("malformed");
        fs::write(&malformed, "current-context: [private-fixture-token").unwrap();

        let default = TrustedKubeconfig::load_from(None, None, Some(dir.path())).unwrap();
        assert_eq!(
            default.select(None, None).unwrap().default_namespace,
            "first"
        );
        let explicit_only =
            TrustedKubeconfig::load_from(Some(&explicit), Some(home.as_os_str()), Some(dir.path()))
                .unwrap();
        assert_eq!(
            explicit_only.select(None, None).unwrap().cluster_url.host(),
            Some("second.test")
        );
        assert!(matches!(
            explicit_only.select(Some("missing"), None),
            Err(KubeconfigInputError::Config(KubeconfigError::LoadContext(
                _
            )))
        ));
        assert!(matches!(
            TrustedKubeconfig::load_from(Some(&dir.path().join("missing")), None, Some(dir.path())),
            Err(KubeconfigInputError::Config(KubeconfigError::ReadConfig(
                _,
                _
            )))
        ));

        let paths = env::join_paths([home.as_path(), malformed.as_path()]).unwrap();
        assert!(matches!(
            TrustedKubeconfig::load_from(None, Some(&paths), Some(dir.path())),
            Err(KubeconfigInputError::InvalidYaml(path)) if path == malformed
        ));
    }

    #[test]
    fn skips_an_empty_current_context_in_the_merge() {
        let dir = tempfile::tempdir().unwrap();
        let first = write_config(
            &dir.path().join("first"),
            &FIRST.replace("current-context: shared", "current-context: \"\""),
            "AQID",
        );
        let second = write_config(&dir.path().join("second"), SECOND, "BAUG");
        let paths = env::join_paths([first, second]).unwrap();
        let loaded = TrustedKubeconfig::load_from(None, Some(&paths), None).unwrap();
        assert_eq!(
            loaded.select(None, None).unwrap().cluster_url.host(),
            Some("second.test")
        );
    }

    #[test]
    fn blocks_selected_credential_commands_before_reading_cluster_ca() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config");
        for auth in [
            "exec: {command: ./fixture-helper, provideClusterInfo: true, interactiveMode: Always}",
            "auth-provider: {name: gcp, config: {cmd-path: ./fixture-helper}}",
        ] {
            let yaml = FIRST.replace("token: fixture-token", auth);
            fs::write(&path, yaml).unwrap();
            let loaded = TrustedKubeconfig::load(Some(&path)).unwrap();
            assert_eq!(loaded.contexts(), ["shared"]);
            assert!(matches!(
                loaded.select(None, None),
                Err(KubeconfigInputError::CredentialCommandRequiresApproval { context, user })
                    if context == "shared" && user == "shared"
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn fails_when_kube_cannot_represent_a_relative_ca_location() {
        use std::os::unix::ffi::OsStrExt;

        let dir = tempfile::tempdir().unwrap();
        let path = write_config(
            &dir.path().join(OsStr::from_bytes(b"cfg\xff")),
            FIRST,
            "AQID",
        );
        assert!(matches!(
            TrustedKubeconfig::load(Some(&path)),
            Err(KubeconfigInputError::RelativeFileReference(file)) if file == path
        ));
    }
}
