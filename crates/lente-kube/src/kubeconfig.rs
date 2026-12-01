use std::{
    borrow::Cow,
    collections::HashSet,
    env,
    ffi::{OsStr, OsString},
    fmt, fs,
    io::{ErrorKind, Read},
    path::{self, Path, PathBuf},
    process::Command,
    sync::Arc,
    task::{self, Poll},
};

use kube::{
    Client, Config,
    client::{AuthError, ClientBuilder},
    config::{AuthInfo, Context, ExecConfig, ExecInteractiveMode, Kubeconfig, KubeconfigError},
};
use thiserror::Error;
use tower::{BoxError, Service, layer::layer_fn, util::MapErrLayer};
use tracing::{
    Dispatch, dispatcher,
    instrument::{WithDispatch, WithSubscriber},
};

const EXEC_INFO_ENV: &str = "KUBERNETES_EXEC_INFO";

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

#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
pub enum ExecTrustError {
    #[error("The selected kubeconfig context is unavailable.")]
    ContextUnavailable,
    #[error("Enter a valid Kubernetes namespace name.")]
    InvalidNamespace,
    #[error("Legacy executable auth providers are unsupported. Use an exec credential helper.")]
    LegacyExecutableProvider,
    #[error("The exec credential helper conflicts with another credential source in this context.")]
    ConflictingCredentials,
    #[error("The exec credential helper requires interactive input. Use a noninteractive context.")]
    InteractiveRequired,
    #[error("The exec credential helper config has no command.")]
    MissingCommand,
    #[error("The exec credential helper could not be found or started. Check its installation.")]
    HelperUnavailable,
    #[error(
        "The exec credential helper path changed or disappeared. Inspect it again before approving."
    )]
    HelperTargetChanged,
    #[error("Could not configure the Kubernetes client for this context.")]
    ClientSetup,
    #[error("The exec credential helper failed. Check its configuration and login state.")]
    HelperFailed,
}

pub struct ExecHelperIdentity {
    pub context: String,
    pub user: String,
    pub namespace: String,
    pub executable: PathBuf,
    /// Scheme, host and optional port. User information, path and query are omitted.
    pub cluster_endpoint: String,
    pub interactive_mode: Option<ExecInteractiveMode>,
    pub provides_cluster_info: bool,
}

pub struct ExecHelperInvocation<'a> {
    pub executable: &'a Path,
    pub args: &'a [String],
    pub environment: Vec<ExecEnvironmentChange>,
}

pub struct ExecEnvironmentChange {
    pub name: OsString,
    pub action: ExecEnvironmentAction,
}

pub enum ExecEnvironmentAction {
    Set(OsString),
    Remove,
    GeneratedExecInfo,
}

pub struct PendingExecApproval {
    identity: ExecHelperIdentity,
    resolved_executable: PathBuf,
    config: Config,
}

impl fmt::Debug for PendingExecApproval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingExecApproval")
            .finish_non_exhaustive()
    }
}

impl PendingExecApproval {
    pub fn identity(&self) -> &ExecHelperIdentity {
        &self.identity
    }

    /// Call only to reveal details in the local UI. Do not log or copy these values into diagnostics.
    /// The program and args are separate argv entries. The environment lists changes applied by
    /// kube-rs over Lente's inherited process environment, whose values may change between launches.
    /// Kube-rs generates KUBERNETES_EXEC_INFO separately and applies removals last.
    pub fn reveal_invocation(&self) -> ExecHelperInvocation<'_> {
        let exec = self
            .config
            .auth_info
            .exec
            .as_ref()
            .expect("approval requires exec");
        let executable = self.identity.executable.as_path();
        let mut command = Command::new(executable);
        command.envs(exec_env_overrides(exec));
        command.env(EXEC_INFO_ENV, "");
        for name in exec.drop_env.iter().flatten() {
            command.env_remove(name);
        }
        let environment = command
            .get_envs()
            .map(|(name, value)| ExecEnvironmentChange {
                name: name.to_owned(),
                action: match value {
                    None => ExecEnvironmentAction::Remove,
                    Some(_) if env_name_matches(name, EXEC_INFO_ENV) => {
                        ExecEnvironmentAction::GeneratedExecInfo
                    }
                    Some(value) => ExecEnvironmentAction::Set(value.to_owned()),
                },
            })
            .collect();
        ExecHelperInvocation {
            executable,
            args: exec.args.as_deref().unwrap_or_default(),
            environment,
        }
    }

    pub fn approve(self) -> ApprovedExecContext {
        ApprovedExecContext(self)
    }
}

#[derive(Debug)]
pub struct ApprovedExecContext(PendingExecApproval);

impl ApprovedExecContext {
    pub fn identity(&self) -> &ExecHelperIdentity {
        self.0.identity()
    }

    /// Build on Tokio. Initial construction checks that the inspected path still resolves to
    /// the approved canonical program. Kube-rs uses that program path as argv[0] with the approved
    /// args, including during token refresh. The check covers path resolution at construction only.
    /// Executable contents, interpreters, libraries and programs launched by the helper can change.
    /// Kube-rs inherits Lente's current working directory and environment on each launch.
    /// Cache the client to share token refresh state. For expiring client certificates, check
    /// [`Client::valid_until`] before reusing it and rebuild when needed.
    pub async fn build_client(&self) -> Result<Client, ExecTrustError> {
        self.build_client_with(self.0.config.clone()).await
    }

    pub(crate) async fn build_session_client(&self) -> Result<Client, ExecTrustError> {
        let mut config = self.0.config.clone();
        config.default_retry = false;
        self.build_client_with(config).await
    }

    async fn build_client_with(&self, config: Config) -> Result<Client, ExecTrustError> {
        let resolved_executable = self.0.resolved_executable.clone();
        let approved_executable = self.identity().executable.clone();
        let endpoint = &config.cluster_url;
        let hide_endpoint = endpoint.path() != "/"
            || endpoint.query().is_some()
            || endpoint
                .authority()
                .is_some_and(|authority| authority.as_str().contains('@'));
        tokio::task::spawn_blocking(move || {
            let target = fs::canonicalize(resolved_executable)
                .map_err(|_| ExecTrustError::HelperTargetChanged)?;
            if target != approved_executable {
                return Err(ExecTrustError::HelperTargetChanged);
            }
            let builder = ClientBuilder::try_from(config).map_err(|err| match err {
                kube::Error::Auth(err) => safe_auth_error(&err),
                _ => ExecTrustError::ClientSetup,
            })?;
            let builder = builder.with_layer(&MapErrLayer::new(redact_refresh_error));
            if hide_endpoint {
                // Kube-rs's HTTP trace records the effective URI, including its base path.
                Ok(builder
                    .with_layer(&layer_fn(WithoutEndpointTracing))
                    .build())
            } else {
                Ok(builder.build())
            }
        })
        .await
        .map_err(|_| ExecTrustError::ClientSetup)?
    }
}

struct WithoutEndpointTracing<S>(S);

impl<S: Service<R>, R> Service<R> for WithoutEndpointTracing<S> {
    type Response = S::Response;
    type Error = S::Error;
    type Future = WithDispatch<S::Future>;

    fn poll_ready(&mut self, cx: &mut task::Context<'_>) -> Poll<Result<(), Self::Error>> {
        dispatcher::with_default(&Dispatch::none(), || self.0.poll_ready(cx))
    }

    fn call(&mut self, request: R) -> Self::Future {
        let dispatch = Dispatch::none();
        dispatcher::with_default(&dispatch, || self.0.call(request)).with_subscriber(dispatch)
    }
}

const MAX_MONITORED_FILES: usize = 16;

pub struct TrustedKubeconfig(Kubeconfig, Option<KubeconfigFileSources>);

/// Ordered metadata identities of the available and missing paths at load time.
#[derive(Clone)]
pub struct KubeconfigFileSources(Arc<[KubeconfigFileSource]>);

impl KubeconfigFileSources {
    pub fn is_merged(&self) -> bool {
        self.0.len() > 1
    }

    /// Scan the bounded source list using filesystem metadata only.
    pub fn state(&self) -> KubeconfigFileState {
        let mut state = KubeconfigFileState::Unchanged;
        for file in self.0.iter() {
            match file.state() {
                KubeconfigFileState::Unavailable => return KubeconfigFileState::Unavailable,
                KubeconfigFileState::Changed => state = KubeconfigFileState::Changed,
                KubeconfigFileState::Unchanged => {}
            }
        }
        state
    }
}

/// One path read or found absent by the trusted loader.
#[derive(Clone)]
pub struct KubeconfigFileSource {
    path: PathBuf,
    id: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KubeconfigFileState {
    Unchanged,
    Changed,
    Unavailable,
}

impl KubeconfigFileSource {
    /// Check the loaded path using filesystem metadata only.
    pub fn state(&self) -> KubeconfigFileState {
        match fs::metadata(&self.path) {
            Ok(metadata) => match file_source_id(&self.path, &metadata) {
                Some(id) if Some(&id) == self.id.as_ref() => KubeconfigFileState::Unchanged,
                Some(_) => KubeconfigFileState::Changed,
                None => KubeconfigFileState::Unavailable,
            },
            Err(error) if error.kind() == ErrorKind::NotFound && self.id.is_none() => {
                KubeconfigFileState::Unchanged
            }
            Err(_) => KubeconfigFileState::Unavailable,
        }
    }
}

#[cfg(unix)]
fn file_source_id(path: &Path, metadata: &fs::Metadata) -> Option<String> {
    use ring::digest;
    use std::os::unix::fs::MetadataExt;

    if !metadata.is_file() || metadata.ino() == 0 {
        return None;
    }
    let mut hash = digest::Context::new(&digest::SHA256);
    hash.update(b"lente kubeconfig source v1");
    for part in [
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.mtime() as u64,
        metadata.mtime_nsec() as u64,
        metadata.ctime() as u64,
        metadata.ctime_nsec() as u64,
    ] {
        hash.update(&part.to_le_bytes());
    }
    hash.update(path.as_os_str().as_encoded_bytes());
    Some(digest_id(hash.finish()))
}

fn digest_id(digest: ring::digest::Digest) -> String {
    use std::fmt::Write;
    let mut id = String::with_capacity(64);
    for byte in digest.as_ref() {
        write!(id, "{byte:02x}").expect("writing to a String succeeds");
    }
    id
}

#[cfg(not(unix))]
fn file_source_id(_: &Path, _: &fs::Metadata) -> Option<String> {
    None
}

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
        let read_single = |path: &Path| {
            read_file(path).map(|(config, file)| {
                Self(
                    config,
                    file.map(|file| KubeconfigFileSources(Arc::new([file]))),
                )
            })
        };
        if let Some(path) = explicit_path {
            return read_single(path);
        }

        let Some(paths) = kubeconfig.filter(|paths| !paths.is_empty()) else {
            let home = home.ok_or(KubeconfigError::FindPath)?;
            return read_single(&home.join(".kube").join("config"));
        };

        let mut merged = Kubeconfig::default();
        let mut seen = HashSet::new();
        let mut sources = Some(Vec::new());
        for path in env::split_paths(paths) {
            if path.as_os_str().is_empty() || !seen.insert(path.clone()) {
                continue;
            }
            let file = match read_file(&path) {
                Ok((next, file)) => {
                    merged = merged.merge(next)?;
                    file
                }
                Err(KubeconfigInputError::Config(KubeconfigError::ReadConfig(err, path)))
                    if err.kind() == ErrorKind::NotFound =>
                {
                    path.is_absolute()
                        .then_some(KubeconfigFileSource { path, id: None })
                }
                Err(err) => return Err(err),
            };
            match (&mut sources, file) {
                (Some(sources), Some(file)) if seen.len() <= MAX_MONITORED_FILES => {
                    sources.push(file);
                }
                _ => sources = None,
            }
        }
        Ok(Self(
            merged,
            sources
                .filter(|files| files.iter().any(|file| file.id.is_some()))
                .map(|files| KubeconfigFileSources(files.into())),
        ))
    }

    /// Opaque identity for an unchanged single-file source. Derived from its path and
    /// filesystem metadata, without hashing config contents.
    pub fn source_id(&self) -> Option<&str> {
        self.file_source().and_then(|source| source.id.as_deref())
    }

    pub fn file_source(&self) -> Option<&KubeconfigFileSource> {
        match self.file_sources()?.0.as_ref() {
            [file] => Some(file),
            _ => None,
        }
    }

    /// Available for single or merged sources with a complete, bounded metadata baseline.
    pub fn file_sources(&self) -> Option<&KubeconfigFileSources> {
        self.1.as_ref()
    }

    /// Opaque exact-name match scoped to this source. A context label may itself contain
    /// an endpoint, so preferences can use this ID without writing the label.
    pub fn context_source_id(&self, name: &str) -> Option<String> {
        use ring::digest;
        let mut hash = digest::Context::new(&digest::SHA256);
        hash.update(b"lente kubeconfig context v1");
        hash.update(self.source_id()?.as_bytes());
        hash.update(name.as_bytes());
        Some(digest_id(hash.finish()))
    }

    pub fn contexts(&self) -> Vec<String> {
        self.0
            .contexts
            .iter()
            .filter(|entry| entry.context.is_some() && !entry.name.is_empty())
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
        let (context_name, selected) = self.selected_context(context)?;
        if let Some((user, auth)) = self.selected_user(selected)
            && has_credential_command(auth)
        {
            return Err(KubeconfigInputError::CredentialCommandRequiresApproval {
                context: context_name.into(),
                user: user.into(),
            });
        }
        self.config_for(context_name, namespace)
    }

    /// Prepare an approval for the effective context and namespace without running the helper.
    pub fn inspect_exec(
        &self,
        context: Option<&str>,
        namespace: Option<&str>,
    ) -> Result<Option<PendingExecApproval>, ExecTrustError> {
        let (context_name, selected) = self
            .selected_context(context)
            .map_err(|_| ExecTrustError::ContextUnavailable)?;
        let Some((user, auth)) = self.selected_user(selected) else {
            return Ok(None);
        };
        if has_legacy_credential_command(auth) {
            return Err(ExecTrustError::LegacyExecutableProvider);
        }
        let Some(exec) = &auth.exec else {
            return Ok(None);
        };
        if exec.interactive_mode == Some(ExecInteractiveMode::Always) {
            return Err(ExecTrustError::InteractiveRequired);
        }
        if auth.auth_provider.is_some()
            || auth.token.is_some()
            || auth.token_file.is_some()
            || (auth.username.is_some() && auth.password.is_some())
        {
            return Err(ExecTrustError::ConflictingCredentials);
        }
        let resolved_executable = resolve_executable(exec)?;
        let executable = fs::canonicalize(&resolved_executable)
            .map_err(|_| ExecTrustError::HelperUnavailable)?;
        let mut config = self
            .config_for(context_name, namespace)
            .map_err(|_| ExecTrustError::ClientSetup)?;
        let executable_text = executable
            .to_str()
            .ok_or(ExecTrustError::HelperUnavailable)?;
        let configured = config
            .auth_info
            .exec
            .as_mut()
            .ok_or(ExecTrustError::ClientSetup)?;
        configured.command = Some(executable_text.into());
        // Lente has no terminal to lend to a credential helper.
        configured.interactive_mode = Some(ExecInteractiveMode::Never);
        let endpoint = &config.cluster_url;
        let scheme = endpoint.scheme_str().ok_or(ExecTrustError::ClientSetup)?;
        let host = endpoint.host().ok_or(ExecTrustError::ClientSetup)?;
        let cluster_endpoint = match endpoint.port() {
            Some(port) => format!("{scheme}://{host}:{port}"),
            None => format!("{scheme}://{host}"),
        };
        Ok(Some(PendingExecApproval {
            identity: ExecHelperIdentity {
                context: context_name.into(),
                user: user.into(),
                namespace: config.default_namespace.clone(),
                executable,
                cluster_endpoint,
                interactive_mode: exec.interactive_mode.clone(),
                provides_cluster_info: exec.provide_cluster_info,
            },
            resolved_executable,
            config,
        }))
    }

    fn selected_context<'a>(
        &'a self,
        context: Option<&'a str>,
    ) -> Result<(&'a str, &'a Context), KubeconfigError> {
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

        Ok((context_name, selected))
    }

    fn selected_user<'a>(&'a self, context: &'a Context) -> Option<(&'a str, &'a AuthInfo)> {
        let user = context.user.as_deref()?;
        let auth = self
            .0
            .auth_infos
            .iter()
            .find(|entry| entry.name == user)?
            .auth_info
            .as_ref()?;
        Some((user, auth))
    }

    fn config_for(
        &self,
        context_name: &str,
        namespace: Option<&str>,
    ) -> Result<Config, KubeconfigInputError> {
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
    auth.exec.is_some() || has_legacy_credential_command(auth)
}

fn has_legacy_credential_command(auth: &AuthInfo) -> bool {
    auth.auth_provider
        .as_ref()
        .is_some_and(|provider| provider.config.contains_key("cmd-path"))
}

fn resolve_executable(exec: &ExecConfig) -> Result<PathBuf, ExecTrustError> {
    let command = exec
        .command
        .as_deref()
        .filter(|command| !command.trim().is_empty())
        .ok_or(ExecTrustError::MissingCommand)?;
    let search_path = if exec
        .drop_env
        .iter()
        .flatten()
        .any(|name| env_name_matches(OsStr::new(name), "PATH"))
    {
        None
    } else {
        exec_env_overrides(exec)
            .rev()
            .find(|(name, _)| env_name_matches(OsStr::new(name), "PATH"))
            .map(|(_, value)| OsString::from(value))
            .or_else(|| env::var_os("PATH"))
    };
    let cwd = env::current_dir().map_err(|_| ExecTrustError::HelperUnavailable)?;
    which::which_in(command, search_path, cwd).map_err(|_| ExecTrustError::HelperUnavailable)
}

fn exec_env_overrides(exec: &ExecConfig) -> impl DoubleEndedIterator<Item = (&str, &str)> {
    exec.env
        .iter()
        .flatten()
        .filter_map(|entry| Some((entry.get("name")?.as_str(), entry.get("value")?.as_str())))
}

fn env_name_matches(name: &OsStr, expected: &str) -> bool {
    name == expected || (cfg!(windows) && name.eq_ignore_ascii_case(OsStr::new(expected)))
}

fn safe_auth_error(error: &AuthError) -> ExecTrustError {
    match error {
        AuthError::MissingCommand => ExecTrustError::MissingCommand,
        AuthError::AuthExecStart(_) => ExecTrustError::HelperUnavailable,
        _ => ExecTrustError::HelperFailed,
    }
}

fn redact_refresh_error(error: BoxError) -> BoxError {
    let auth_error =
        error
            .downcast_ref::<AuthError>()
            .or_else(|| match error.downcast_ref::<kube::Error>() {
                Some(kube::Error::Auth(err)) => Some(err),
                _ => None,
            });
    match auth_error {
        Some(err) => Box::new(safe_auth_error(err)),
        None => error,
    }
}

pub(crate) fn credential_refresh_error(error: &kube::Error) -> Option<ExecTrustError> {
    match error {
        kube::Error::Service(source) => source.downcast_ref::<ExecTrustError>().copied(),
        _ => None,
    }
}

fn read_file(
    path: &Path,
) -> Result<(Kubeconfig, Option<KubeconfigFileSource>), KubeconfigInputError> {
    let path = path::absolute(path).map_err(|err| KubeconfigError::ReadConfig(err, path.into()))?;
    let mut file =
        fs::File::open(&path).map_err(|err| KubeconfigError::ReadConfig(err, path.clone()))?;
    let source_id = |file: &fs::File| {
        file.metadata()
            .ok()
            .and_then(|metadata| file_source_id(&path, &metadata))
    };
    let before = source_id(&file);
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|err| KubeconfigError::ReadConfig(err, path.clone()))?;
    let source = before
        .filter(|id| source_id(&file).as_ref() == Some(id))
        .map(|id| KubeconfigFileSource {
            path: path.clone(),
            id: Some(id),
        });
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
    Ok((config, source))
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

    #[cfg(unix)]
    #[test]
    fn checks_single_file_source_metadata_without_reloading() {
        use std::os::unix::fs::symlink;

        let fixture = tempfile::tempdir().unwrap();
        let target = fixture.path().join("original");
        let active = fixture.path().join("active-link");
        fs::write(&target, FIRST).unwrap();
        symlink(&target, &active).unwrap();
        let loaded = TrustedKubeconfig::load(Some(&active)).unwrap();
        let source = loaded.file_source().unwrap();
        assert_eq!(source.state(), KubeconfigFileState::Unchanged);

        let replacement = fixture.path().join("replacement");
        fs::write(&replacement, "not a kubeconfig").unwrap();
        fs::remove_file(&active).unwrap();
        assert_eq!(source.state(), KubeconfigFileState::Unavailable);
        fs::create_dir(&active).unwrap();
        assert_eq!(source.state(), KubeconfigFileState::Unavailable);
        fs::remove_dir(&active).unwrap();
        symlink(&replacement, &active).unwrap();
        assert_eq!(source.state(), KubeconfigFileState::Changed);
        assert_eq!(loaded.current_context(), Some("shared"));

        fs::remove_file(&active).unwrap();
        symlink(&target, &active).unwrap();
        assert_eq!(source.state(), KubeconfigFileState::Unchanged);
        fs::write(&target, "unparsed edit").unwrap();
        assert_eq!(source.state(), KubeconfigFileState::Changed);
        assert_eq!(loaded.current_context(), Some("shared"));
    }

    #[cfg(unix)]
    #[test]
    fn monitors_merged_members_without_changing_loaded_merge_order() {
        let fixture = tempfile::tempdir().unwrap();
        let absent = fixture.path().join("initially-absent");
        let first = fixture.path().join("first");
        let second = fixture.path().join("second");
        fs::write(&first, FIRST).unwrap();
        fs::write(&second, SECOND).unwrap();
        let paths = env::join_paths([&absent, &first, &first, &second]).unwrap();
        let load = || TrustedKubeconfig::load_from(None, Some(&paths), None);

        let initial = load().unwrap();
        let files = initial.file_sources().unwrap();
        assert!(files.is_merged());
        assert_eq!(
            files.0.iter().map(|file| &file.path).collect::<Vec<_>>(),
            [&absent, &first, &second]
        );
        assert!(files.0[0].id.is_none());
        assert!(initial.source_id().is_none());
        assert_eq!(initial.current_context(), Some("shared"));
        assert_eq!(files.state(), KubeconfigFileState::Unchanged);

        fs::write(&absent, "contexts: [").unwrap();
        assert_eq!(files.state(), KubeconfigFileState::Changed);
        assert!(matches!(load(), Err(KubeconfigInputError::InvalidYaml(path)) if path == absent));
        assert_eq!(files.state(), KubeconfigFileState::Changed);
        assert_eq!(initial.current_context(), Some("shared"));

        fs::write(&absent, SECOND).unwrap();
        let reloaded = load().unwrap();
        let files = reloaded.file_sources().unwrap();
        assert_eq!(reloaded.current_context(), Some("second"));
        assert!(reloaded.source_id().is_none());
        assert_eq!(files.state(), KubeconfigFileState::Unchanged);

        let replacement = fixture.path().join("replacement");
        fs::write(&replacement, FIRST).unwrap();
        fs::rename(&replacement, &first).unwrap();
        assert_eq!(files.state(), KubeconfigFileState::Changed);
        fs::remove_file(&first).unwrap();
        assert_eq!(files.state(), KubeconfigFileState::Unavailable);
        let reduced = load().unwrap();
        assert_eq!(reduced.current_context(), Some("second"));
        assert_eq!(
            reduced.file_sources().unwrap().state(),
            KubeconfigFileState::Unchanged
        );
    }

    #[cfg(unix)]
    #[test]
    fn source_count_limit_does_not_limit_trusted_merging() {
        let fixture = tempfile::tempdir().unwrap();
        let names = (0..=MAX_MONITORED_FILES)
            .map(|index| fixture.path().join(format!("file-{index}")))
            .collect::<Vec<_>>();
        fs::write(names.last().unwrap(), FIRST).unwrap();
        let paths = env::join_paths(&names).unwrap();
        let loaded = TrustedKubeconfig::load_from(None, Some(&paths), None).unwrap();
        assert_eq!(loaded.contexts(), ["shared"]);
        assert!(loaded.file_sources().is_none());
        assert!(loaded.source_id().is_none());
        let paths = env::join_paths(&names[1..]).unwrap();
        let loaded = TrustedKubeconfig::load_from(None, Some(&paths), None).unwrap();
        assert_eq!(loaded.file_sources().unwrap().0.len(), MAX_MONITORED_FILES);
    }

    #[cfg(unix)]
    #[test]
    fn identifies_only_the_unchanged_file_actually_loaded() {
        let fixture = tempfile::tempdir().unwrap();
        let home = fixture.path();
        fs::create_dir(home.join(".kube")).unwrap();
        let path = home.join(".kube/config");
        fs::write(&path, FIRST).unwrap();
        let default = TrustedKubeconfig::load_from(None, None, Some(home)).unwrap();
        let explicit = TrustedKubeconfig::load_from(Some(&path), None, None).unwrap();
        let env_single = TrustedKubeconfig::load_from(None, Some(path.as_os_str()), None).unwrap();
        let id = default.source_id().expect("single-file identity");
        assert_eq!(id.len(), 64);
        assert_eq!(explicit.source_id(), Some(id));
        assert_eq!(env_single.source_id(), Some(id));

        let alias = home.join("same-inode-different-path");
        fs::hard_link(&path, &alias).unwrap();
        let current = TrustedKubeconfig::load_from(Some(&path), None, None).unwrap();
        let aliased = TrustedKubeconfig::load_from(Some(&alias), None, None).unwrap();
        assert_ne!(current.source_id(), aliased.source_id());
        let paths = env::join_paths([&path, &alias]).unwrap();
        let merged = TrustedKubeconfig::load_from(None, Some(&paths), None).unwrap();
        assert!(merged.source_id().is_none());

        fs::write(&path, format!("{FIRST}\n# modified")).unwrap();
        let changed = TrustedKubeconfig::load_from(Some(&path), None, None).unwrap();
        assert_ne!(changed.source_id(), current.source_id());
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

    #[test]
    fn rejects_unusable_exec_configuration_before_building_a_client() {
        for (auth, expected) in [
            ("exec: {}", ExecTrustError::MissingCommand),
            (r#"exec: {command: " "}"#, ExecTrustError::MissingCommand),
            (
                "exec: {command: ./nonexistent-fixture-helper}",
                ExecTrustError::HelperUnavailable,
            ),
            (
                "exec: {command: unused, interactiveMode: Always, installHint: private-hint}",
                ExecTrustError::InteractiveRequired,
            ),
            (
                "auth-provider: {name: gcp, config: {cmd-path: unused, cmd-args: private-arg}}",
                ExecTrustError::LegacyExecutableProvider,
            ),
            (
                "token: private-token, exec: {command: unused}",
                ExecTrustError::ConflictingCredentials,
            ),
        ] {
            let config = TrustedKubeconfig(
                Kubeconfig::from_yaml(&FIRST.replace("token: fixture-token", auth)).unwrap(),
                None,
            );
            assert_eq!(config.inspect_exec(None, None).unwrap_err(), expected);
        }
        let static_config = TrustedKubeconfig(Kubeconfig::from_yaml(FIRST).unwrap(), None);
        assert!(static_config.inspect_exec(None, None).unwrap().is_none());
        assert_eq!(
            static_config
                .inspect_exec(Some("unknown"), None)
                .unwrap_err(),
            ExecTrustError::ContextUnavailable
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn approves_only_the_inspected_snapshot_and_keeps_refreshable_auth() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        use kube::{api::ListParams, client::ConfigExt, core::Request};
        use tower::{Layer, ServiceExt, service_fn};

        let dir = tempfile::tempdir().unwrap();
        let helper = dir.path().join("actual-helper");
        let link = dir.path().join("fixture-helper");
        let refresh = dir.path().join("refresh");
        let invoked = dir.path().join("invoked");
        fs::write(
            &helper,
            r#"#!/bin/sh
printf '%s' "$0" > "$2"
if [ -d "$1" ]; then
    printf '%s\n' private-stdout
    printf '%s\n' private-stderr >&2
    exit 1
fi
if [ -f "$1" ]; then
    token=fixture-refreshed
    expires=2099-01-01T00:00:00Z
else
    token=fixture-expired
    expires=2000-01-01T00:00:00Z
fi
printf '{"apiVersion":"client.authentication.k8s.io/v1","kind":"ExecCredential","status":{"token":"%s","expirationTimestamp":"%s"}}\n' "$token" "$expires"
"#,
        )
        .unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
        symlink(&helper, &link).unwrap();
        let helper = fs::canonicalize(helper).unwrap();
        let kubeconfig_path = dir.path().join("config");
        let auth = format!(
            concat!(
                "exec: {{command: fixture-helper, apiVersion: client.authentication.k8s.io/v1, ",
                "interactiveMode: IfAvailable, args: [{}, {}, 'private-arg with spaces'], ",
                "env: [{{name: PATH, value: {}}}, {{name: FIXTURE, value: overridden}}, ",
                "{{name: FIXTURE, value: private-env}}, {{name: FIXTURE}}, ",
                "{{name: KUBERNETES_EXEC_INFO, value: ignored}}, ",
                "{{name: REMOVE_ME, value: removed}}]}}"
            ),
            serde_json::to_string(&refresh).unwrap(),
            serde_json::to_string(&invoked).unwrap(),
            serde_json::to_string(dir.path()).unwrap(),
        );
        let fixture = FIRST
            .replace(
                "https://first.test",
                "fixture://fixture-user:private-url@[::1]:6443/private-route?token=private-query",
            )
            .replace(", certificate-authority: ca.pem", "")
            .replace("token: fixture-token", &auth);
        fs::write(&kubeconfig_path, &fixture).unwrap();
        let mut loaded = TrustedKubeconfig::load(Some(&kubeconfig_path)).unwrap();
        let loaded_exec = loaded.0.auth_infos[0]
            .auth_info
            .as_mut()
            .unwrap()
            .exec
            .as_mut()
            .unwrap();
        loaded_exec.drop_env = Some(vec!["REMOVE_ME".into()]);
        let pending = loaded
            .inspect_exec(Some("shared"), Some("override"))
            .unwrap()
            .unwrap();
        let identity = pending.identity();
        assert_eq!(identity.context, "shared");
        assert_eq!(identity.user, "shared");
        assert_eq!(identity.namespace, "override");
        assert_eq!(identity.executable, helper);
        assert_eq!(identity.cluster_endpoint, "fixture://[::1]:6443");
        assert_eq!(
            identity.interactive_mode,
            Some(ExecInteractiveMode::IfAvailable)
        );
        assert!(!format!("{pending:?}").contains("private"));
        let details = pending.reveal_invocation();
        assert_eq!(details.executable, helper);
        assert_eq!(
            details.args,
            [
                refresh.to_str().unwrap(),
                invoked.to_str().unwrap(),
                "private-arg with spaces"
            ]
        );
        let action = |name: &str| {
            &details
                .environment
                .iter()
                .find(|edit| edit.name == name)
                .unwrap()
                .action
        };
        assert!(
            matches!(action("FIXTURE"), ExecEnvironmentAction::Set(value) if value == "private-env")
        );
        assert!(matches!(action("REMOVE_ME"), ExecEnvironmentAction::Remove));
        assert!(matches!(
            action(EXEC_INFO_ENV),
            ExecEnvironmentAction::GeneratedExecInfo
        ));

        fs::write(
            &kubeconfig_path,
            fixture.replace("fixture-helper", "other-helper"),
        )
        .unwrap();
        let reloaded = TrustedKubeconfig::load(Some(&kubeconfig_path)).unwrap();
        assert_eq!(
            reloaded.inspect_exec(Some("shared"), None).unwrap_err(),
            ExecTrustError::HelperUnavailable
        );
        let approved = pending.approve();
        let invalid_scope = loaded
            .inspect_exec(None, Some("bad/namespace"))
            .unwrap()
            .unwrap()
            .approve();
        assert!(matches!(
            invalid_scope.open_session().await,
            Err(ExecTrustError::InvalidNamespace)
        ));
        assert!(!invoked.exists());
        assert!(!format!("{approved:?}").contains("private"));
        assert!(matches!(
            loaded.select(Some("shared"), Some("override")),
            Err(KubeconfigInputError::CredentialCommandRequiresApproval { .. })
        ));
        let client = approved.build_client().await.unwrap();
        assert_eq!(client.default_namespace(), "override");
        let session = approved.open_session().await.unwrap();
        assert_eq!(session.scope().context, "shared");
        assert_eq!(session.scope().namespace, "override");
        assert_eq!(
            fs::read_to_string(&invoked).unwrap(),
            helper.to_str().unwrap()
        );

        let config = &approved.0.config;
        assert_eq!(
            config.auth_info.exec.as_ref().unwrap().interactive_mode,
            Some(ExecInteractiveMode::Never)
        );
        let layer = config.auth_layer().unwrap().unwrap();
        let service = layer.layer(service_fn(|request: http::Request<_>| async move {
            Ok::<_, BoxError>(http::Response::new(
                request.headers()["authorization"].clone(),
            ))
        }));
        let request = || {
            Request::new("/api/v1/pods")
                .list(&ListParams::default())
                .unwrap()
                .map(kube::client::Body::from)
        };
        fs::create_dir(&refresh).unwrap();
        // The fixture scheme is rejected by the connector even if auth reaches transport.
        let err = client.send(request()).await.unwrap_err();
        assert!(matches!(&err, kube::Error::Service(source)
            if source.downcast_ref::<ExecTrustError>() == Some(&ExecTrustError::HelperFailed)));
        assert!(!format!("{err:?} {err}").contains("private"));
        let err = session.list_pods().await.unwrap_err();
        assert!(matches!(
            err,
            crate::pods::PodListError::CredentialRefresh(ExecTrustError::HelperFailed)
        ));
        assert!(!format!("{err:?} {err}").contains("private"));
        fs::remove_dir(&refresh).unwrap();
        fs::write(&refresh, []).unwrap();
        let response = service.clone().oneshot(request()).await.unwrap();
        assert_eq!(response.body(), "Bearer fixture-refreshed");
        fs::remove_file(&refresh).unwrap();
        let response = service.oneshot(request()).await.unwrap();
        assert_eq!(response.body(), "Bearer fixture-refreshed");

        let replacement = dir.path().join("replaced-helper");
        fs::copy(&helper, &replacement).unwrap();
        fs::remove_file(&link).unwrap();
        symlink(&replacement, &link).unwrap();
        fs::remove_file(&invoked).unwrap();
        assert!(matches!(
            approved.build_client().await,
            Err(ExecTrustError::HelperTargetChanged)
        ));
        assert!(!invoked.exists());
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
