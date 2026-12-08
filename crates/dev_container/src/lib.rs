use std::any::Any;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use fs::Fs;
use futures::future::BoxFuture;
use gpui::{App, AppContext, BackgroundExecutor, WeakEntity};
use http_client::HttpClient;
use project::{Project, ProjectEnvironment};
use remote::{DockerConnectionOptions, DockerHost};
use rpc::AnyProtoClient;
use serde::Deserialize;
use settings::{DevContainerGpuAvailability, RegisterSetting, Settings};
use util::shell::Shell;

mod attached_container;
mod command_json;
pub use command_json::{CreationLog, LateEvent, creation_log_path};
mod devcontainer_api;
mod devcontainer_json;
mod devcontainer_manifest;
mod docker;
mod features;
mod oci;

use crate::oci::get_deserializable_oci_blob;
use crate::oci::get_latest_oci_manifest;
use crate::oci::get_oci_token;

pub use attached_container::{
    AttachedContainer, AttachedContainerConfigurationKind, AttachedForwardPort,
    ContainerAttachTarget, attached_container, attached_container_configuration_path,
};
pub use devcontainer_api::{
    DevContainerApply, DevContainerConfig, DevContainerError, apply_devcontainer_template,
    attach_to_container, clone_repository_for_volume, configure_features, configured_features,
    container_volumes, dev_containers, explore_volume, find_configs_in_snapshot,
    find_devcontainer_configs, find_repository_configurations,
    has_default_devcontainer_configuration, remove_container, remove_volume, running_containers,
    start_dev_container_with_config, stop_container,
};
pub use docker::{DevContainerSummary, RunningContainer};

/// Converts a string to a safe environment variable name.
///
/// Mirrors the CLI's `getSafeId` in `containerFeatures.ts`:
/// replaces non-alphanumeric/underscore characters with `_`, replaces a
/// leading sequence of digits/underscores with a single `_`, and uppercases.
pub(crate) fn safe_id_lower(input: &str) -> String {
    get_safe_id(input).to_lowercase()
}
pub(crate) fn safe_id_upper(input: &str) -> String {
    get_safe_id(input).to_uppercase()
}
fn get_safe_id(input: &str) -> String {
    let replaced: String = input
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let without_leading = replaced.trim_start_matches(|c: char| c.is_ascii_digit() || c == '_');
    let result = if without_leading.len() < replaced.len() {
        format!("_{}", without_leading)
    } else {
        replaced
    };
    result
}

pub struct DevContainerContext {
    pub project_directory: Arc<Path>,
    pub use_podman: bool,
    /// The name or path of the container engine CLI, when the user chose one.
    pub engine: Option<String>,
    /// The name or path of the Docker Compose program, when the user chose
    /// one over the `compose` command of the engine.
    pub compose: Option<String>,
    /// Whether the git configuration of the user is copied into the
    /// containers that have none.
    pub copy_git_config: bool,
    /// Whether the Wayland socket of the machine of the engine is mounted
    /// into the containers.
    pub mount_wayland_socket: bool,
    /// Whether the Docker of the containers is set up to ask for the logins
    /// of the machine Zed runs on.
    pub docker_credential_helper: bool,
    /// Whether the machine has GPUs to give to the container. The engine is
    /// asked when this is unset.
    pub gpu_available: Option<bool>,
    /// Where the output of the commands that create the container goes.
    pub creation_log: CreationLog,
    pub build_mode: DevContainerBuildMode,
    pub use_buildkit: Option<bool>,
    pub dotfiles: Option<DotfilesSettings>,
    /// The Features to install in every dev container, with their options.
    pub default_features: HashMap<String, serde_json::Value>,
    pub fs: Arc<dyn Fs>,
    pub http_client: Arc<dyn HttpClient>,
    pub environment: WeakEntity<ProjectEnvironment>,
    /// Set when the project lives on another machine, in which case that
    /// machine's container engine builds and runs the dev container.
    pub host: Option<DevContainerHost>,
    pub background_executor: BackgroundExecutor,
    pub lifecycle_credentials: Option<Arc<dyn LifecycleCredentials>>,
    /// The volume the project is cloned into, which is mounted at
    /// `/workspaces` instead of the folder of the project, when the project
    /// directory is only a copy of a repository.
    pub workspace_volume: Option<String>,
}

/// Makes the credentials of this machine, such as its SSH agent, available to
/// the lifecycle commands of a dev container, which run before the project is
/// opened in it.
pub trait LifecycleCredentials: Send + Sync {
    fn forward(
        &self,
        container: DockerConnectionOptions,
    ) -> BoxFuture<'static, anyhow::Result<ForwardedCredentials>>;
}

pub struct ForwardedCredentials {
    /// The environment that points the commands at the credentials.
    pub environment: HashMap<String, String>,
    /// Keeps the credentials available while it is held.
    pub forwarding: Box<dyn Any + Send>,
}

/// Whether dev containers can be started for this project: either it is local,
/// or it lives on a remote machine whose container engine Zed can drive.
pub fn supports_dev_containers(project: &Project, cx: &App) -> bool {
    if project.is_via_collab() {
        return false;
    }
    match project.remote_connection_options(cx) {
        Some(options) => DockerHost::from_connection_options(options).is_some(),
        None => project.is_local(),
    }
}

/// The WSL distribution to reopen the project in before creating its dev
/// container: the one the user chose for the folders of Windows.
pub fn wsl_distro_of_engine(project: &Project, cx: &App) -> Option<String> {
    if !cfg!(target_os = "windows") || !project.is_local() {
        return None;
    }
    DevContainerSettings::get_global(cx).wsl_distro.clone()
}

/// What to do with a dev container that already exists for a project.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DevContainerBuildMode {
    /// Connect to the existing container, building one only if there is none.
    #[default]
    Reuse,
    /// Replace the existing container with a newly built one.
    Rebuild,
    /// Like `Rebuild`, and build the image without the engine's layer cache.
    RebuildWithoutCache,
}

/// The remote machine a project is opened on, together with the client used
/// to ask its remote server to start dev containers.
#[derive(Clone)]
pub struct DevContainerHost {
    pub options: DockerHost,
    pub client: AnyProtoClient,
}

/// Where the copies of the repositories cloned into container volumes are
/// kept on this machine, each in the directory named after its volume.
pub fn cloned_repositories_directory() -> PathBuf {
    paths::data_dir().join("dev_containers").join("volumes")
}

/// The volume that a project directory is the copy of a cloned repository
/// of, if it is one.
pub fn workspace_volume_of(project_directory: &Path) -> Option<String> {
    let relative_path = project_directory
        .strip_prefix(cloned_repositories_directory())
        .ok()?;
    let mut components = relative_path.components();
    let volume = components.next()?.as_os_str().to_str()?.to_string();
    (components.count() == 1).then_some(volume)
}

impl DevContainerContext {
    pub fn from_project(project: &Project, cx: &App) -> Option<Self> {
        let project_directory = project.active_project_directory(cx)?;
        let settings = DevContainerSettings::get_global(cx);
        let use_podman = settings.use_podman;
        let engine = settings.engine.clone();
        let use_buildkit = settings.use_buildkit;
        let compose = settings.compose.clone();
        let copy_git_config = settings.copy_git_config;
        let mount_wayland_socket = settings.mount_wayland_socket;
        let docker_credential_helper = settings.docker_credential_helper;
        let gpu_available = settings.gpu_available;
        let dotfiles = settings.dotfiles.clone();
        let default_features = settings.default_features.clone();
        let http_client = cx.http_client().clone();
        let fs = project.fs().clone();
        let environment = project.environment().downgrade();
        let host = match project.remote_client() {
            Some(remote_client) => {
                let remote_client = remote_client.read(cx);
                // A project that already runs inside a container has no engine to talk to.
                let options =
                    DockerHost::from_connection_options(&remote_client.connection_options())?;
                Some(DevContainerHost {
                    options,
                    client: remote_client.proto_client(),
                })
            }
            None => None,
        };
        let workspace_volume = host
            .is_none()
            .then(|| workspace_volume_of(&project_directory))
            .flatten();
        Some(Self {
            project_directory,
            use_podman,
            engine,
            build_mode: DevContainerBuildMode::default(),
            use_buildkit,
            compose,
            copy_git_config,
            mount_wayland_socket,
            docker_credential_helper,
            gpu_available,
            creation_log: CreationLog::default(),
            dotfiles,
            default_features,
            fs,
            http_client,
            environment,
            host,
            background_executor: cx.background_executor().clone(),
            lifecycle_credentials: None,
            workspace_volume,
        })
    }

    pub fn engine_cli(&self) -> String {
        match &self.engine {
            Some(engine) => engine.clone(),
            None if self.use_podman => "podman".to_string(),
            None => "docker".to_string(),
        }
    }

    /// The environment used to resolve `localEnv`. For a project on a remote
    /// host this is empty, because the host resolves its own environment.
    pub async fn environment(&self, cx: &mut impl AppContext) -> HashMap<String, String> {
        if self.host.is_some() {
            return HashMap::default();
        }
        let project_environment = match self.environment.update(cx, |environment, cx| {
            environment.local_directory_environment(
                &Shell::System,
                self.project_directory.clone(),
                cx,
            )
        }) {
            Ok(task) => task.await,
            Err(_) => None,
        };
        // `localEnv` is resolved from this map alone. Layer the project environment over
        //  Zed's process environment, so variables stay available when the project
        //  environment is partial or missing.
        std::env::vars_os()
            .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
            .chain(project_environment.into_iter().flatten())
            .collect()
    }
}

/// The container engine the user configured, to work with containers that
/// do not belong to a project.
#[derive(Clone)]
pub struct ContainerEngine {
    pub use_podman: bool,
    /// The name or path of the container engine CLI, when the user chose one.
    pub engine: Option<String>,
    /// Set when the engine runs on the remote machine a project is opened on.
    pub host: Option<DevContainerHost>,
}

impl ContainerEngine {
    /// The engine of the machine the project lives on: this one, or the
    /// machine it is opened on over SSH or in WSL.
    pub fn from_project(project: &Project, cx: &App) -> Self {
        let settings = DevContainerSettings::get_global(cx);
        let host = project.remote_client().and_then(|remote_client| {
            let remote_client = remote_client.read(cx);
            Some(DevContainerHost {
                options: DockerHost::from_connection_options(&remote_client.connection_options())?,
                client: remote_client.proto_client(),
            })
        });
        Self {
            use_podman: settings.use_podman,
            engine: settings.engine.clone(),
            host,
        }
    }

    pub fn cli(&self) -> String {
        match &self.engine {
            Some(engine) => engine.clone(),
            None if self.use_podman => "podman".to_string(),
            None => "docker".to_string(),
        }
    }
}

/// The dotfiles repository to install into the dev containers that are opened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DotfilesSettings {
    pub repository: String,
    pub install_command: Option<String>,
    pub target_path: String,
}

impl DotfilesSettings {
    fn from_content(content: &settings::DevContainerDotfilesContent) -> Option<Self> {
        let repository = content.repository.as_deref()?.trim();
        if repository.is_empty() {
            return None;
        }
        let is_local_path = ["/", "./", "../"]
            .iter()
            .any(|prefix| repository.starts_with(prefix));
        let repository = if repository.contains(':') || is_local_path {
            repository.to_string()
        } else {
            format!("https://github.com/{repository}.git")
        };
        Some(Self {
            repository,
            install_command: content
                .install_command
                .clone()
                .filter(|install_command| !install_command.is_empty()),
            target_path: content
                .target_path
                .clone()
                .filter(|target_path| !target_path.is_empty())
                .unwrap_or_else(|| "~/dotfiles".to_string()),
        })
    }
}

#[derive(RegisterSetting)]
struct DevContainerSettings {
    use_podman: bool,
    engine: Option<String>,
    compose: Option<String>,
    copy_git_config: bool,
    mount_wayland_socket: bool,
    docker_credential_helper: bool,
    gpu_available: Option<bool>,
    wsl_distro: Option<String>,
    use_buildkit: Option<bool>,
    dotfiles: Option<DotfilesSettings>,
    default_features: HashMap<String, serde_json::Value>,
    repository_configuration_paths: Vec<PathBuf>,
}

pub fn use_podman(cx: &App) -> bool {
    DevContainerSettings::get_global(cx).use_podman
}

pub fn repository_configuration_paths(cx: &App) -> Vec<PathBuf> {
    DevContainerSettings::get_global(cx)
        .repository_configuration_paths
        .clone()
}

impl Settings for DevContainerSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        Self {
            use_podman: content.remote.use_podman.unwrap_or(false),
            engine: content.remote.dev_container_engine.clone(),
            compose: content.remote.dev_container_compose.clone(),
            copy_git_config: content.remote.dev_container_copy_git_config.unwrap_or(true),
            wsl_distro: content
                .remote
                .dev_container_wsl_distro
                .as_deref()
                .map(str::trim)
                .filter(|distro| !distro.is_empty())
                .map(str::to_string),
            mount_wayland_socket: content
                .remote
                .dev_container_mount_wayland_socket
                .unwrap_or(true),
            docker_credential_helper: content
                .remote
                .dev_container_docker_credential_helper
                .unwrap_or(true),
            gpu_available: match content
                .remote
                .dev_container_gpu_availability
                .unwrap_or_default()
            {
                DevContainerGpuAvailability::All => Some(true),
                DevContainerGpuAvailability::Detect => None,
                DevContainerGpuAvailability::None => Some(false),
            },
            use_buildkit: content.remote.dev_container_use_buildkit,
            dotfiles: content
                .remote
                .dev_container_dotfiles
                .as_ref()
                .and_then(DotfilesSettings::from_content),
            default_features: content
                .remote
                .dev_container_default_features
                .clone()
                .unwrap_or_default()
                .into_iter()
                .collect(),
            repository_configuration_paths: content
                .remote
                .dev_container_repository_configuration_paths
                .iter()
                .flatten()
                .map(|path| path.trim())
                .filter(|path| !path.is_empty())
                .map(|path| match path.strip_prefix("~/") {
                    Some(relative_path) => util::paths::home_dir().join(relative_path),
                    None => PathBuf::from(path),
                })
                .collect(),
        }
    }
}

fn ghcr_registry() -> &'static str {
    "ghcr.io"
}

fn devcontainer_templates_repository() -> &'static str {
    "devcontainers/templates"
}

fn devcontainer_features_repository() -> &'static str {
    "devcontainers/features"
}

#[derive(Debug, Deserialize, Clone, PartialEq, Eq, Hash)]
#[serde(rename_all = "camelCase")]
pub struct TemplateOptions {
    #[serde(rename = "type")]
    pub option_type: String,
    pub description: Option<String>,
    pub proposals: Option<Vec<String>>,
    #[serde(rename = "enum")]
    pub enum_values: Option<Vec<String>>,
    // Different repositories surface "default: 'true'" or "default: true",
    // so we need to be flexible in deserializing
    #[serde(default, deserialize_with = "deserialize_string_or_bool")]
    pub default: String,
}

fn deserialize_options_in_order<'de, D>(
    deserializer: D,
) -> Result<Vec<(String, TemplateOptions)>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let options = serde_json::Map::<String, serde_json::Value>::deserialize(deserializer)?;
    options
        .into_iter()
        .map(|(name, option)| {
            let option = serde_json::from_value(option).map_err(serde::de::Error::custom)?;
            Ok((name, option))
        })
        .collect()
}

fn deserialize_string_or_bool<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize;

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StringOrBool {
        String(String),
        Bool(bool),
    }

    match StringOrBool::deserialize(deserializer)? {
        StringOrBool::String(s) => Ok(s),
        StringOrBool::Bool(b) => Ok(b.to_string()),
    }
}

impl TemplateOptions {
    /// Whether the values of the option are only proposed, which leaves any
    /// other value valid, as opposed to the ones of an `enum`.
    pub fn accepts_other_values(&self) -> bool {
        self.option_type == "string" && self.enum_values.is_none()
    }

    pub fn possible_values(&self) -> Vec<String> {
        match self.option_type.as_str() {
            "string" => self
                .enum_values
                .clone()
                .or(self.proposals.clone().or(Some(vec![self.default.clone()])))
                .unwrap_or_default(),
            // If not string, must be boolean
            _ => {
                if self.default == "true" {
                    vec!["true".to_string(), "false".to_string()]
                } else {
                    vec!["false".to_string(), "true".to_string()]
                }
            }
        }
    }
}

#[derive(Debug, Deserialize, Clone, PartialEq, Eq, Hash)]
#[serde(rename_all = "camelCase")]
pub struct DevContainerFeature {
    pub id: String,
    pub version: String,
    pub name: String,
    pub source_repository: Option<String>,
    /// The options of the Feature, in the order it declares them.
    #[serde(default, deserialize_with = "deserialize_options_in_order")]
    pub options: Vec<(String, TemplateOptions)>,
}

/// The values chosen for the options of Features, by the name of the option.
pub type FeatureOptionValues = HashMap<DevContainerFeature, HashMap<String, String>>;

impl DevContainerFeature {
    /// What a configuration gives the Feature for these values of its options.
    pub(crate) fn options_value(
        &self,
        values: Option<&HashMap<String, String>>,
    ) -> serde_json::Value {
        let mut object = serde_json::Map::new();
        for (name, option) in &self.options {
            let Some(value) = values.and_then(|values| values.get(name)) else {
                continue;
            };
            let value = match option.option_type.as_str() {
                "boolean" => serde_json::Value::Bool(value == "true"),
                _ => serde_json::Value::String(value.clone()),
            };
            object.insert(name.clone(), value);
        }
        serde_json::Value::Object(object)
    }

    pub fn major_version(&self) -> String {
        self.version
            .split('.')
            .next()
            .unwrap_or_default()
            .to_string()
    }
}

#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DevContainerTemplate {
    pub id: String,
    pub name: String,
    pub options: Option<HashMap<String, TemplateOptions>>,
    pub source_repository: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DevContainerFeaturesResponse {
    pub features: Vec<DevContainerFeature>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DevContainerTemplatesResponse {
    pub templates: Vec<DevContainerTemplate>,
}

pub async fn get_ghcr_templates(
    client: Arc<dyn HttpClient>,
) -> Result<DevContainerTemplatesResponse, String> {
    let token = get_oci_token(
        ghcr_registry(),
        devcontainer_templates_repository(),
        &client,
    )
    .await?;
    let manifest = get_latest_oci_manifest(
        &token.token,
        ghcr_registry(),
        devcontainer_templates_repository(),
        &client,
        None,
    )
    .await?;

    let mut template_response: DevContainerTemplatesResponse = get_deserializable_oci_blob(
        &token.token,
        ghcr_registry(),
        devcontainer_templates_repository(),
        &manifest.layers[0].digest,
        &client,
    )
    .await?;

    for template in &mut template_response.templates {
        template.source_repository = Some(format!(
            "{}/{}",
            ghcr_registry(),
            devcontainer_templates_repository()
        ));
    }
    Ok(template_response)
}

pub async fn get_ghcr_features(
    client: Arc<dyn HttpClient>,
) -> Result<DevContainerFeaturesResponse, String> {
    let token = get_oci_token(
        ghcr_registry(),
        devcontainer_templates_repository(),
        &client,
    )
    .await?;

    let manifest = get_latest_oci_manifest(
        &token.token,
        ghcr_registry(),
        devcontainer_features_repository(),
        &client,
        None,
    )
    .await?;

    let mut features_response: DevContainerFeaturesResponse = get_deserializable_oci_blob(
        &token.token,
        ghcr_registry(),
        devcontainer_features_repository(),
        &manifest.layers[0].digest,
        &client,
    )
    .await?;

    for feature in &mut features_response.features {
        feature.source_repository = Some(format!(
            "{}/{}",
            ghcr_registry(),
            devcontainer_features_repository()
        ));
    }
    Ok(features_response)
}

#[cfg(test)]
mod tests {
    use std::{
        path::{Path, PathBuf},
        sync::Arc,
    };

    use anyhow::anyhow;
    use fs::FakeFs;
    use gpui::{TestAppContext, UpdateGlobal as _, WeakEntity};
    use http_client::FakeHttpClient;
    use project::Project;
    use serde_json::json;
    use settings::{Settings as _, SettingsStore};
    use util::path;

    use crate::{
        DevContainerContext, DevContainerSettings, DevContainerTemplatesResponse, DotfilesSettings,
        devcontainer_templates_repository, get_deserializable_oci_blob, ghcr_registry,
    };

    #[gpui::test]
    async fn test_engine_cli_follows_settings(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/project"), json!({ ".devcontainer.json": "{}" }))
            .await;
        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        cx.run_until_parked();

        let engine_cli_for = |settings: &str, cx: &mut TestAppContext| {
            cx.update(|cx| {
                SettingsStore::update_global(cx, |store, cx| {
                    store.set_user_settings(settings, cx).unwrap();
                });
                DevContainerContext::from_project(project.read(cx), cx)
                    .map(|context| context.engine_cli())
            })
        };

        assert_eq!(engine_cli_for("{}", cx).as_deref(), Some("docker"));
        assert_eq!(
            engine_cli_for(r#"{ "use_podman": true }"#, cx).as_deref(),
            Some("podman")
        );
        assert_eq!(
            engine_cli_for(r#"{ "dev_container_engine": "nerdctl" }"#, cx).as_deref(),
            Some("nerdctl")
        );
        assert_eq!(
            engine_cli_for(
                r#"{ "use_podman": true, "dev_container_engine": "/opt/podman/bin/podman" }"#,
                cx
            )
            .as_deref(),
            Some("/opt/podman/bin/podman")
        );
    }

    #[gpui::test]
    fn test_wsl_distribution_of_the_engine_follows_settings(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        let distribution_for = |settings: &str, cx: &mut TestAppContext| {
            cx.update(|cx| {
                SettingsStore::update_global(cx, |store, cx| {
                    store.set_user_settings(settings, cx).unwrap();
                });
                DevContainerSettings::get_global(cx).wsl_distro.clone()
            })
        };

        assert_eq!(distribution_for("{}", cx), None);
        assert_eq!(
            distribution_for(r#"{ "dev_container_wsl_distro": "Ubuntu" }"#, cx).as_deref(),
            Some("Ubuntu")
        );
        assert_eq!(
            distribution_for(r#"{ "dev_container_wsl_distro": "  " }"#, cx),
            None
        );
    }

    #[gpui::test]
    async fn test_compose_program_follows_settings(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/project"), json!({ ".devcontainer.json": "{}" }))
            .await;
        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        cx.run_until_parked();

        let compose_for = |settings: &str, cx: &mut TestAppContext| {
            cx.update(|cx| {
                SettingsStore::update_global(cx, |store, cx| {
                    store.set_user_settings(settings, cx).unwrap();
                });
                DevContainerContext::from_project(project.read(cx), cx)
                    .and_then(|context| context.compose)
            })
        };

        assert_eq!(compose_for("{}", cx), None);
        assert_eq!(
            compose_for(r#"{ "dev_container_compose": "podman-compose" }"#, cx).as_deref(),
            Some("podman-compose")
        );
    }

    #[gpui::test]
    async fn test_copying_the_git_configuration_follows_settings(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/project"), json!({ ".devcontainer.json": "{}" }))
            .await;
        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        cx.run_until_parked();

        let copies_git_config_for = |settings: &str, cx: &mut TestAppContext| {
            cx.update(|cx| {
                SettingsStore::update_global(cx, |store, cx| {
                    store.set_user_settings(settings, cx).unwrap();
                });
                DevContainerContext::from_project(project.read(cx), cx)
                    .map(|context| context.copy_git_config)
            })
        };

        assert_eq!(copies_git_config_for("{}", cx), Some(true));
        assert_eq!(
            copies_git_config_for(r#"{ "dev_container_copy_git_config": false }"#, cx),
            Some(false)
        );
    }

    #[gpui::test]
    async fn test_gpu_availability_follows_settings(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/project"), json!({ ".devcontainer.json": "{}" }))
            .await;
        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        cx.run_until_parked();

        let gpu_available_for = |settings: &str, cx: &mut TestAppContext| {
            cx.update(|cx| {
                SettingsStore::update_global(cx, |store, cx| {
                    store.set_user_settings(settings, cx).unwrap();
                });
                DevContainerContext::from_project(project.read(cx), cx)
                    .map(|context| context.gpu_available)
            })
        };

        assert_eq!(gpu_available_for("{}", cx), Some(None));
        assert_eq!(
            gpu_available_for(r#"{ "dev_container_gpu_availability": "detect" }"#, cx),
            Some(None)
        );
        assert_eq!(
            gpu_available_for(r#"{ "dev_container_gpu_availability": "all" }"#, cx),
            Some(Some(true))
        );
        assert_eq!(
            gpu_available_for(r#"{ "dev_container_gpu_availability": "none" }"#, cx),
            Some(Some(false))
        );
    }

    #[gpui::test]
    async fn test_mounting_the_wayland_socket_follows_settings(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/project"), json!({ ".devcontainer.json": "{}" }))
            .await;
        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        cx.run_until_parked();

        let mounts_wayland_socket_for = |settings: &str, cx: &mut TestAppContext| {
            cx.update(|cx| {
                SettingsStore::update_global(cx, |store, cx| {
                    store.set_user_settings(settings, cx).unwrap();
                });
                DevContainerContext::from_project(project.read(cx), cx)
                    .map(|context| context.mount_wayland_socket)
            })
        };

        assert_eq!(mounts_wayland_socket_for("{}", cx), Some(true));
        assert_eq!(
            mounts_wayland_socket_for(r#"{ "dev_container_mount_wayland_socket": false }"#, cx),
            Some(false)
        );
    }

    #[gpui::test]
    async fn test_installing_the_docker_credential_helper_follows_settings(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/project"), json!({ ".devcontainer.json": "{}" }))
            .await;
        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        cx.run_until_parked();

        let installs_the_helper_for = |settings: &str, cx: &mut TestAppContext| {
            cx.update(|cx| {
                SettingsStore::update_global(cx, |store, cx| {
                    store.set_user_settings(settings, cx).unwrap();
                });
                DevContainerContext::from_project(project.read(cx), cx)
                    .map(|context| context.docker_credential_helper)
            })
        };

        assert_eq!(installs_the_helper_for("{}", cx), Some(true));
        assert_eq!(
            installs_the_helper_for(r#"{ "dev_container_docker_credential_helper": false }"#, cx),
            Some(false)
        );
    }

    #[gpui::test]
    fn test_dotfiles_follow_settings(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        let dotfiles_for = |settings: &str, cx: &mut TestAppContext| {
            cx.update(|cx| {
                SettingsStore::update_global(cx, |store, cx| {
                    store.set_user_settings(settings, cx).unwrap();
                });
                DevContainerSettings::get_global(cx).dotfiles.clone()
            })
        };

        assert_eq!(dotfiles_for("{}", cx), None);
        assert_eq!(
            dotfiles_for(
                r#"{ "dev_container_dotfiles": { "install_command": "install.sh" } }"#,
                cx
            ),
            None
        );
        assert_eq!(
            dotfiles_for(
                r#"{ "dev_container_dotfiles": { "repository": "octocat/dotfiles" } }"#,
                cx
            ),
            Some(DotfilesSettings {
                repository: "https://github.com/octocat/dotfiles.git".to_string(),
                install_command: None,
                target_path: "~/dotfiles".to_string(),
            })
        );
        assert_eq!(
            dotfiles_for(
                r#"{
                    "dev_container_dotfiles": {
                        "repository": "git@example.com:me/dotfiles.git",
                        "install_command": "script/install",
                        "target_path": "~/.files"
                    }
                }"#,
                cx
            ),
            Some(DotfilesSettings {
                repository: "git@example.com:me/dotfiles.git".to_string(),
                install_command: Some("script/install".to_string()),
                target_path: "~/.files".to_string(),
            })
        );
        assert_eq!(
            dotfiles_for(
                r#"{ "dev_container_dotfiles": { "repository": "./dotfiles" } }"#,
                cx
            )
            .map(|dotfiles| dotfiles.repository),
            Some("./dotfiles".to_string())
        );
    }

    #[gpui::test]
    fn test_default_features_follow_settings(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        let default_features_for = |settings: &str, cx: &mut TestAppContext| {
            cx.update(|cx| {
                SettingsStore::update_global(cx, |store, cx| {
                    store.set_user_settings(settings, cx).unwrap();
                });
                DevContainerSettings::get_global(cx)
                    .default_features
                    .clone()
            })
        };

        assert!(default_features_for("{}", cx).is_empty());
        assert_eq!(
            default_features_for(
                r#"{
                    "dev_container_default_features": {
                        "ghcr.io/devcontainers/features/github-cli:1": {},
                        "ghcr.io/devcontainers/features/node:1": { "version": "lts" }
                    }
                }"#,
                cx
            ),
            std::collections::HashMap::from_iter([
                (
                    "ghcr.io/devcontainers/features/github-cli:1".to_string(),
                    serde_json::json!({})
                ),
                (
                    "ghcr.io/devcontainers/features/node:1".to_string(),
                    serde_json::json!({ "version": "lts" })
                ),
            ])
        );
    }

    #[gpui::test]
    fn test_repository_configuration_paths_follow_settings(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        let paths_for = |settings: &str, cx: &mut TestAppContext| {
            cx.update(|cx| {
                SettingsStore::update_global(cx, |store, cx| {
                    store.set_user_settings(settings, cx).unwrap();
                });
                DevContainerSettings::get_global(cx)
                    .repository_configuration_paths
                    .clone()
            })
        };

        assert!(paths_for("{}", cx).is_empty());
        assert_eq!(
            paths_for(
                r#"{
                    "dev_container_repository_configuration_paths": [
                        "/opt/dev-container-configs",
                        "",
                        "~/dev-container-configs"
                    ]
                }"#,
                cx
            ),
            vec![
                PathBuf::from("/opt/dev-container-configs"),
                util::paths::home_dir().join("dev-container-configs"),
            ]
        );
    }

    #[gpui::test]
    async fn test_environment_falls_back_to_process_environment(cx: &mut TestAppContext) {
        let context = DevContainerContext {
            project_directory: Arc::from(Path::new("/project")),
            use_podman: false,
            engine: None,
            build_mode: Default::default(),
            use_buildkit: None,
            compose: None,
            copy_git_config: true,
            mount_wayland_socket: true,
            docker_credential_helper: true,
            gpu_available: None,
            creation_log: Default::default(),
            dotfiles: None,
            default_features: Default::default(),
            fs: FakeFs::new(cx.executor()),
            http_client: FakeHttpClient::with_404_response(),
            environment: WeakEntity::new_invalid(),
            host: None,
            background_executor: cx.executor(),
            lifecycle_credentials: None,
            workspace_volume: None,
        };

        let environment = context.environment(cx).await;

        assert!(!environment.is_empty());
        assert_eq!(environment, std::env::vars().collect());
    }

    #[gpui::test]
    async fn test_a_missing_container_engine_is_named_in_the_failure(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let context = DevContainerContext {
            project_directory: Arc::from(Path::new("/project")),
            use_podman: false,
            engine: Some("no-such-container-engine".to_string()),
            build_mode: Default::default(),
            use_buildkit: None,
            compose: None,
            copy_git_config: true,
            mount_wayland_socket: true,
            docker_credential_helper: true,
            gpu_available: None,
            creation_log: Default::default(),
            dotfiles: None,
            default_features: Default::default(),
            fs: FakeFs::new(cx.executor()),
            http_client: FakeHttpClient::with_404_response(),
            environment: WeakEntity::new_invalid(),
            host: None,
            background_executor: cx.executor(),
            lifecycle_credentials: None,
            workspace_volume: None,
        };

        let failure = crate::start_dev_container_with_config(
            context,
            Some(crate::DevContainerConfig::default_config()),
            Default::default(),
        )
        .await
        .expect_err("an engine that is not installed creates nothing");

        assert_eq!(
            failure.to_string(),
            "The container engine `no-such-container-engine` was not found. Install it, or \
             choose another one with the `dev_container_engine` setting."
        );
    }

    #[gpui::test]
    async fn test_get_devcontainer_templates() {
        let client = FakeHttpClient::create(|request| async move {
            let host = request.uri().host();
            if host.is_none() || host.unwrap() != "ghcr.io" {
                return Err(anyhow!("Unexpected host: {}", host.unwrap_or_default()));
            }
            let path = request.uri().path();
            if path
                != format!(
                    "/v2/{}/blobs/sha256:035e9c9fd9bd61f6d3965fa4bf11f3ddfd2490a8cf324f152c13cc3724d67d09",
                    devcontainer_templates_repository()
                )
            {
                return Err(anyhow!("Unexpected path: {}", path));
            }
            Ok(http_client::Response::builder()
                .status(200)
                .body("{
                    \"sourceInformation\": {
                        \"source\": \"devcontainer-cli\"
                    },
                    \"templates\": [
                        {
                            \"id\": \"alpine\",
                            \"version\": \"3.4.0\",
                            \"name\": \"Alpine\",
                            \"description\": \"Simple Alpine container with Git installed.\",
                            \"documentationURL\": \"https://github.com/devcontainers/templates/tree/main/src/alpine\",
                            \"publisher\": \"Dev Container Spec Maintainers\",
                            \"licenseURL\": \"https://github.com/devcontainers/templates/blob/main/LICENSE\",
                            \"options\": {
                                \"imageVariant\": {
                                    \"type\": \"string\",
                                    \"description\": \"Alpine version:\",
                                    \"proposals\": [
                                        \"3.21\",
                                        \"3.20\",
                                        \"3.19\",
                                        \"3.18\"
                                    ],
                                    \"default\": \"3.20\"
                                }
                            },
                            \"platforms\": [
                                \"Any\"
                            ],
                            \"optionalPaths\": [
                                \".github/dependabot.yml\"
                            ],
                            \"type\": \"image\",
                            \"files\": [
                                \"NOTES.md\",
                                \"README.md\",
                                \"devcontainer-template.json\",
                                \".devcontainer/devcontainer.json\",
                                \".github/dependabot.yml\"
                            ],
                            \"fileCount\": 5,
                            \"featureIds\": []
                        }
                    ]
                }".into())
                .unwrap())
        });
        let response: Result<DevContainerTemplatesResponse, String> = get_deserializable_oci_blob(
            "",
            ghcr_registry(),
            devcontainer_templates_repository(),
            "sha256:035e9c9fd9bd61f6d3965fa4bf11f3ddfd2490a8cf324f152c13cc3724d67d09",
            &client,
        )
        .await;
        assert!(response.is_ok());
        let response = response.unwrap();
        assert_eq!(response.templates.len(), 1);
        assert_eq!(response.templates[0].name, "Alpine");
    }
}
