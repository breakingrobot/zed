use std::{
    collections::{HashMap, HashSet},
    fmt::Display,
    path::{Path, PathBuf},
    sync::Arc,
};

use fs::{Fs, RemoveOptions, RenameOptions};
use futures::{StreamExt as _, TryFutureExt, stream::BoxStream};
use gpui::{AsyncWindowContext, Entity};
use project::{Project, Worktree};
use rpc::proto;
use serde::Deserialize;
use settings::{
    DevContainerConnection, find_value_range_in_json_text, infer_json_indent_size,
    replace_value_in_json_text,
};
use util::ResultExt as _;
use util::rel_path::RelPath;
use walkdir::WalkDir;
use worktree::Snapshot;

use crate::{
    ContainerAttachTarget, ContainerEngine, DevContainerBuildMode, DevContainerContext,
    DevContainerFeature, DevContainerHost, DevContainerTemplate, FeatureOptionValues,
    devcontainer_json::DevContainer,
    devcontainer_manifest::{read_devcontainer_configuration, spawn_dev_container},
    devcontainer_templates_repository,
    docker::{DevContainerSummary, Docker, DockerClient, RunningContainer},
    get_latest_oci_manifest, get_oci_token, ghcr_registry,
    oci::download_oci_tarball,
};

/// Represents a discovered devcontainer configuration
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevContainerConfig {
    /// Display name for the configuration (subfolder name or "default")
    pub name: String,
    /// Relative path to the devcontainer.json file from the project root
    pub config_path: PathBuf,
}

impl DevContainerConfig {
    pub fn default_config() -> Self {
        Self {
            name: "default".to_string(),
            config_path: PathBuf::from(".devcontainer/devcontainer.json"),
        }
    }

    pub fn root_config() -> Self {
        Self {
            name: "root".to_string(),
            config_path: PathBuf::from(".devcontainer.json"),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DevContainerUp {
    pub(crate) container_id: String,
    pub(crate) remote_user: String,
    pub(crate) remote_workspace_folder: String,
    #[serde(default)]
    pub(crate) extension_ids: Vec<String>,
    #[serde(default)]
    pub(crate) remote_env: HashMap<String, String>,
    #[serde(default)]
    pub(crate) started_at: Option<String>,
    /// When the container was created, which tells whether the commands that
    /// follow its creation have run in it.
    #[serde(default)]
    pub(crate) created_at: Option<String>,
}

#[derive(Debug)]
pub struct DevContainerApply {
    pub project_files: Vec<Arc<RelPath>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DevContainerError {
    CommandFailed(String),
    /// The container engine refused a command. Carries what it printed.
    EngineFailed(String),
    /// The program of the container engine could not be run. Carries its
    /// name or path.
    EngineNotAvailable(String),
    ContainerNotValid(String),
    DevContainerTemplateApplyFailed(String),
    DevContainerScriptsFailed,
    DevContainerNotFound,
    DevContainerParseFailed,
    DevContainerValidationFailed(String),
    FilesystemError,
    ResourceFetchFailed,
    NotInValidProject,
    /// Multiple existing containers match this project's identifying labels
    /// (`devcontainer.local_folder` + `devcontainer.config_file`). The spec
    /// expects those labels to be unique per project, so Zed can't choose
    /// which one to connect to. The user must remove the duplicate(s).
    MultipleMatchingContainers(Vec<String>),
    /// The remote host that the project lives on failed to start the dev
    /// container. Carries the host's own description of the failure.
    RemoteHostFailed(String),
}

impl Display for DevContainerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            match self {
                DevContainerError::EngineNotAvailable(engine) => format!(
                    "The container engine `{engine}` was not found. Install it, or choose \
                     another one with the `dev_container_engine` setting."
                ),
                DevContainerError::ContainerNotValid(id) => format!(
                    "The image {id} did not have the expected configuration for a dev container"
                ),
                DevContainerError::DevContainerScriptsFailed =>
                    "A lifecycle command of the dev container failed. The log has its output."
                        .to_string(),
                DevContainerError::DevContainerTemplateApplyFailed(_) => {
                    "DevContainer template apply failed".to_string()
                }
                DevContainerError::DevContainerNotFound =>
                    "No valid dev container definition found in project".to_string(),
                DevContainerError::DevContainerParseFailed =>
                    "Failed to parse file .devcontainer/devcontainer.json".to_string(),
                DevContainerError::NotInValidProject => "Not within a valid project".to_string(),
                DevContainerError::CommandFailed(program) =>
                    format!("Running {program} failed. The log has its output."),
                DevContainerError::FilesystemError =>
                    "Failed to read or write the files of the dev container on this machine"
                        .to_string(),
                DevContainerError::ResourceFetchFailed =>
                    "Failed to fetch resources from template or feature repository".to_string(),
                DevContainerError::DevContainerValidationFailed(failure) => failure.to_string(),
                DevContainerError::EngineFailed(message) => message.to_string(),
                DevContainerError::MultipleMatchingContainers(ids) => format!(
                    "Multiple containers match this project's dev container labels ({}). \
                     Zed can't decide which to connect to. Remove the stale one(s) with the \
                     `projects: show dev containers` command, then try again.",
                    ids.join(", ")
                ),
                DevContainerError::RemoteHostFailed(message) => message.clone(),
            }
        )
    }
}

/// Whether the project already has a readable default dev container configuration.
pub async fn has_default_devcontainer_configuration(
    cx: &DevContainerContext,
    environment: HashMap<String, String>,
) -> bool {
    read_default_devcontainer_configuration(cx, environment)
        .await
        .is_ok()
}

pub(crate) async fn read_default_devcontainer_configuration(
    cx: &DevContainerContext,
    environment: HashMap<String, String>,
) -> Result<DevContainer, DevContainerError> {
    let default_config = DevContainerConfig::default_config();

    read_devcontainer_configuration(default_config, cx, environment)
        .await
        .map_err(|e| {
            log::error!("Default configuration not found: {:?}", e);
            DevContainerError::DevContainerNotFound
        })
}

/// Finds all available devcontainer configurations in the project.
///
/// See [`find_configs_in_snapshot`] for the locations that are scanned.
pub fn find_devcontainer_configs(project: &Project, cx: &gpui::App) -> Vec<DevContainerConfig> {
    let worktree = project
        .visible_worktrees(cx)
        .find_map(|tree| tree.read(cx).root_entry()?.is_dir().then_some(tree));

    let Some(worktree) = worktree else {
        log::debug!("find_devcontainer_configs: No worktree found");
        return Vec::new();
    };

    let worktree = worktree.read(cx);
    find_configs_in_snapshot(worktree)
}

/// Scans a worktree snapshot for devcontainer configurations.
///
/// Scans for configurations in these locations:
/// 1. `.devcontainer/devcontainer.json` (the default location)
/// 2. `.devcontainer.json` in the project root
/// 3. `.devcontainer/<subfolder>/devcontainer.json` (named configurations)
///
/// All found configurations are returned so the user can pick between them.
pub fn find_configs_in_snapshot(snapshot: &Snapshot) -> Vec<DevContainerConfig> {
    let mut configs = Vec::new();

    let devcontainer_dir_path = RelPath::from_unix_str(".devcontainer").expect("valid path");

    if let Some(devcontainer_entry) = snapshot.entry_for_path(devcontainer_dir_path) {
        if devcontainer_entry.is_dir() {
            log::debug!("find_configs_in_snapshot: Scanning .devcontainer directory");
            let devcontainer_json_path =
                RelPath::from_unix_str(".devcontainer/devcontainer.json").expect("valid path");
            for entry in snapshot.child_entries(devcontainer_dir_path) {
                log::debug!(
                    "find_configs_in_snapshot: Found entry: {:?}, is_file: {}, is_dir: {}",
                    entry.path.as_unix_str(),
                    entry.is_file(),
                    entry.is_dir()
                );

                if entry.is_file() && entry.path.as_ref() == devcontainer_json_path {
                    log::debug!("find_configs_in_snapshot: Found default devcontainer.json");
                    configs.push(DevContainerConfig::default_config());
                } else if entry.is_dir() {
                    let subfolder_name = entry
                        .path
                        .file_name()
                        .map(|n| n.to_string())
                        .unwrap_or_default();

                    let config_json_path =
                        format!("{}/devcontainer.json", entry.path.as_unix_str());
                    if let Ok(rel_config_path) = RelPath::from_unix_str(&config_json_path) {
                        if snapshot.entry_for_path(rel_config_path).is_some() {
                            log::debug!(
                                "find_configs_in_snapshot: Found config in subfolder: {}",
                                subfolder_name
                            );
                            configs.push(DevContainerConfig {
                                name: subfolder_name,
                                config_path: PathBuf::from(&config_json_path),
                            });
                        } else {
                            log::debug!(
                                "find_configs_in_snapshot: Subfolder {} has no devcontainer.json",
                                subfolder_name
                            );
                        }
                    }
                }
            }
        }
    }

    // Always include `.devcontainer.json` so the user can pick it from the UI
    // even when `.devcontainer/devcontainer.json` also exists.
    let root_config_path = RelPath::from_unix_str(".devcontainer.json").expect("valid path");
    if snapshot
        .entry_for_path(root_config_path)
        .is_some_and(|entry| entry.is_file())
    {
        log::debug!("find_configs_in_snapshot: Found .devcontainer.json in project root");
        configs.push(DevContainerConfig::root_config());
    }

    log::info!(
        "find_configs_in_snapshot: Found {} configurations",
        configs.len()
    );

    sort_configs(&mut configs);
    configs
}

fn sort_configs(configs: &mut [DevContainerConfig]) {
    configs.sort_by(|a, b| {
        let a_is_primary = a.name == "default" || a.name == "root";
        let b_is_primary = b.name == "default" || b.name == "root";
        match (a_is_primary, b_is_primary) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            _ => a.name.cmp(&b.name),
        }
    });
}

/// Finds the configurations kept outside of a repository for it, in the
/// subfolder of one of `configuration_paths` named after one of its git
/// remotes, such as `github.com/devcontainers/templates`.
///
/// The configurations of the first remote and folder that have any are
/// returned, with absolute paths.
pub async fn find_repository_configurations(
    fs: &dyn Fs,
    configuration_paths: &[PathBuf],
    remote_urls: &[String],
) -> Vec<DevContainerConfig> {
    for remote_url in remote_urls {
        let Some(repository_folder) = repository_folder(remote_url) else {
            log::debug!("No dev container configuration folder for the remote {remote_url}");
            continue;
        };
        for configuration_path in configuration_paths {
            let folder = configuration_path.join(&repository_folder);
            log::info!("Looking for a dev container configuration of the repository in {folder:?}");
            let configs = find_configs_in_folder(fs, &folder).await;
            if !configs.is_empty() {
                return configs;
            }
        }
    }
    Vec::new()
}

async fn find_configs_in_folder(fs: &dyn Fs, folder: &Path) -> Vec<DevContainerConfig> {
    let mut configs = Vec::new();
    let devcontainer_folder = folder.join(".devcontainer");
    let default_config_path = devcontainer_folder.join("devcontainer.json");
    if fs.is_file(&default_config_path).await {
        configs.push(DevContainerConfig {
            config_path: default_config_path,
            ..DevContainerConfig::default_config()
        });
    }
    if let Ok(mut entries) = fs.read_dir(&devcontainer_folder).await {
        while let Some(entry) = entries.next().await {
            let Ok(entry) = entry else {
                continue;
            };
            let config_path = entry.join("devcontainer.json");
            let Some(name) = entry.file_name() else {
                continue;
            };
            if fs.is_dir(&entry).await && fs.is_file(&config_path).await {
                configs.push(DevContainerConfig {
                    name: name.to_string_lossy().into_owned(),
                    config_path,
                });
            }
        }
    }
    let root_config_path = folder.join(".devcontainer.json");
    if fs.is_file(&root_config_path).await {
        configs.push(DevContainerConfig {
            config_path: root_config_path,
            ..DevContainerConfig::root_config()
        });
    }
    sort_configs(&mut configs);
    configs
}

/// The folder named after a git remote, such as `github.com/owner/repository`
/// for both `git@github.com:owner/repository.git` and
/// `https://github.com/owner/repository`.
fn repository_folder(remote_url: &str) -> Option<PathBuf> {
    let remote_url = remote_url.trim().trim_end_matches('/');
    let remote_url = remote_url.strip_suffix(".git").unwrap_or(remote_url);
    let (host, path) = match remote_url.split_once("://") {
        Some((_, address)) => address.split_once('/')?,
        // The scp-like syntax of ssh remotes: `[user@]host:path`.
        None => remote_url.split_once(':')?,
    };
    let host = host.rsplit_once('@').map_or(host, |(_, host)| host);
    let host = host.split_once(':').map_or(host, |(host, _)| host);
    let segments = std::iter::once(host)
        .chain(path.split('/').filter(|segment| !segment.is_empty()))
        .collect::<Vec<_>>();
    // A remote names a folder below the configuration paths, never one
    // elsewhere on the machine.
    let is_plain_name = |segment: &&str| {
        !segment.is_empty() && *segment != "." && *segment != ".." && !segment.contains(['\\', ':'])
    };
    if segments.len() < 2 || !segments.iter().all(is_plain_name) {
        return None;
    }
    Some(segments.iter().collect())
}

pub async fn start_dev_container_with_config(
    context: DevContainerContext,
    config: Option<DevContainerConfig>,
    environment: HashMap<String, String>,
) -> Result<(DevContainerConnection, String), DevContainerError> {
    let Some(actual_config) = config.clone() else {
        return Err(DevContainerError::NotInValidProject);
    };

    if let Some(host) = &context.host {
        return start_dev_container_on_host(host, &context, actual_config).await;
    }

    check_for_docker(&context.engine_cli()).await?;

    match spawn_dev_container(
        &context,
        environment.clone(),
        actual_config.clone(),
        context.project_directory.as_ref(),
    )
    .await
    {
        Ok(DevContainerUp {
            container_id,
            remote_workspace_folder,
            remote_user,
            extension_ids,
            remote_env,
            ..
        }) => {
            let project_name =
                match read_devcontainer_configuration(actual_config, &context, environment).await {
                    Ok(DevContainer {
                        name: Some(name), ..
                    }) => name,
                    _ => get_backup_project_name(&remote_workspace_folder, &container_id),
                };

            let connection = DevContainerConnection {
                name: project_name,
                container_id,
                use_podman: context.use_podman,
                engine: context.engine.clone(),
                remote_user,
                extension_ids,
                remote_env: remote_env.into_iter().collect(),
            };

            Ok((connection, remote_workspace_folder))
        }
        Err(error) => {
            // The log is what the user is offered after a failure, and the
            // commands that ran do not always say why the creation stopped.
            context
                .creation_log
                .write(format!("\n{error}\n").as_bytes());
            Err(error)
        }
    }
}

fn remote_host_failed(error: anyhow::Error) -> DevContainerError {
    log::error!("Failed to start dev container on remote host: {error:#}");
    DevContainerError::RemoteHostFailed(format!("{error:#}"))
}

/// Asks the remote server of the machine the project lives on to build and
/// start the dev container with that machine's container engine, while
/// writing the output of the commands it runs to the creation log.
async fn start_dev_container_on_host(
    host: &DevContainerHost,
    context: &DevContainerContext,
    config: DevContainerConfig,
) -> Result<(DevContainerConnection, String), DevContainerError> {
    let project_directory = context.project_directory.to_string_lossy().into_owned();
    // The host carries on with a creation that is no longer waited for, such
    // as a cancelled one, unless it is told to stop.
    let cancel_on_host = util::defer({
        let client = host.client.clone();
        let project_directory = project_directory.clone();
        move || {
            client
                .send(proto::CancelDevContainerCreation {
                    project_id: proto::REMOTE_SERVER_PROJECT_ID,
                    project_directory,
                })
                .log_err();
        }
    });
    let response = receive_dev_container_from_host(host, context, config, project_directory).await;
    cancel_on_host.abort();
    let response = response?;

    let connection = DevContainerConnection {
        name: response.name,
        container_id: response.container_id,
        use_podman: context.use_podman,
        engine: context.engine.clone(),
        remote_user: response.remote_user,
        extension_ids: response.extension_ids,
        remote_env: response.remote_env.into_iter().collect(),
    };
    Ok((connection, response.remote_workspace_folder))
}

async fn receive_dev_container_from_host(
    host: &DevContainerHost,
    context: &DevContainerContext,
    config: DevContainerConfig,
    project_directory: String,
) -> Result<proto::StartDevContainerResponse, DevContainerError> {
    let mut responses = host
        .client
        .request_stream(proto::StartDevContainer {
            project_id: proto::REMOTE_SERVER_PROJECT_ID,
            project_directory,
            config_name: config.name,
            config_path: config.config_path.to_string_lossy().into_owned(),
            use_podman: context.use_podman,
            use_buildkit: context.use_buildkit,
            engine: context.engine.clone(),
            compose: context.compose.clone(),
            copy_git_config: Some(context.copy_git_config),
            mount_wayland_socket: Some(context.mount_wayland_socket),
            docker_credential_helper: Some(context.docker_credential_helper),
            gpu_available: context.gpu_available,
            rebuild: context.build_mode != DevContainerBuildMode::Reuse,
            rebuild_without_cache: context.build_mode == DevContainerBuildMode::RebuildWithoutCache,
            dotfiles: context
                .dotfiles
                .clone()
                .map(|dotfiles| proto::DevContainerDotfiles {
                    repository: dotfiles.repository,
                    install_command: dotfiles.install_command,
                    target_path: dotfiles.target_path,
                }),
            default_features: context
                .default_features
                .iter()
                .map(|(feature, options)| (feature.clone(), options.to_string()))
                .collect(),
        })
        .await
        .map_err(remote_host_failed)?;
    loop {
        let response = responses
            .next()
            .await
            .ok_or_else(|| {
                DevContainerError::RemoteHostFailed(
                    "the remote host did not describe the container".to_string(),
                )
            })?
            .map_err(remote_host_failed)?;
        if response.log_output.is_empty() {
            follow_late_events_of_host(responses, context);
            return Ok(response);
        }
        context.creation_log.write(&response.log_output);
    }
}

/// The host goes on with the commands that follow `waitFor` once it described
/// the container, and sends what they write and which of them fails until
/// they are over.
fn follow_late_events_of_host(
    mut responses: BoxStream<'static, anyhow::Result<proto::StartDevContainerResponse>>,
    context: &DevContainerContext,
) {
    let creation_log = context.creation_log.clone();
    creation_log.defer_commands();
    context
        .background_executor
        .spawn(async move {
            while let Some(response) = responses.next().await {
                match response {
                    Ok(response) => match response.late_failure {
                        Some(failure) => creation_log.notify_of_late_failure(failure),
                        None => creation_log.write(&response.log_output),
                    },
                    Err(error) => {
                        log::error!(
                            "Failed to follow the lifecycle commands of the remote host: {error:#}"
                        );
                        break;
                    }
                }
            }
            creation_log.finish_deferred_commands();
        })
        .detach();
}

/// Attaching to a container builds nothing, so there is no need to ask the
/// engine whether it has BuildKit.
const SKIP_BUILDKIT_PROBE: Option<bool> = Some(true);

/// The containers that are running on the machine of the engine.
pub async fn running_containers(
    engine: &ContainerEngine,
) -> Result<Vec<RunningContainer>, DevContainerError> {
    if let Some(host) = &engine.host {
        let response = host
            .client
            .request(proto::ListRunningContainers {
                project_id: proto::REMOTE_SERVER_PROJECT_ID,
                use_podman: engine.use_podman,
                engine: engine.engine.clone(),
            })
            .await
            .map_err(|error| DevContainerError::RemoteHostFailed(format!("{error:#}")))?;
        return Ok(response
            .containers
            .into_iter()
            .map(|container| RunningContainer {
                id: container.id,
                name: container.name,
                image: container.image,
            })
            .collect());
    }

    let cli = engine.cli();
    check_for_docker(&cli).await?;
    Docker::new(&cli, SKIP_BUILDKIT_PROBE)
        .await
        .running_containers()
        .await
}

/// The dev containers of the machine of the engine, running or not.
pub async fn dev_containers(
    engine: &ContainerEngine,
) -> Result<Vec<DevContainerSummary>, DevContainerError> {
    if let Some(host) = &engine.host {
        let response = host
            .client
            .request(proto::ListDevContainers {
                project_id: proto::REMOTE_SERVER_PROJECT_ID,
                use_podman: engine.use_podman,
                engine: engine.engine.clone(),
            })
            .await
            .map_err(|error| DevContainerError::RemoteHostFailed(format!("{error:#}")))?;
        return Ok(response
            .containers
            .into_iter()
            .map(|container| DevContainerSummary {
                id: container.id,
                name: container.name,
                image: container.image,
                running: container.running,
                local_folder: container.local_folder,
                config_file: container.config_file,
            })
            .collect());
    }

    let cli = engine.cli();
    check_for_docker(&cli).await?;
    Docker::new(&cli, SKIP_BUILDKIT_PROBE)
        .await
        .dev_containers()
        .await
}

/// Stops a container of the machine of the engine.
pub async fn stop_container(engine: &ContainerEngine, id: &str) -> Result<(), DevContainerError> {
    if let Some(host) = &engine.host {
        host.client
            .request(proto::StopContainer {
                project_id: proto::REMOTE_SERVER_PROJECT_ID,
                use_podman: engine.use_podman,
                engine: engine.engine.clone(),
                container_id: id.to_string(),
            })
            .await
            .map_err(|error| DevContainerError::RemoteHostFailed(format!("{error:#}")))?;
        return Ok(());
    }

    let cli = engine.cli();
    check_for_docker(&cli).await?;
    Docker::new(&cli, SKIP_BUILDKIT_PROBE)
        .await
        .stop_container(id)
        .await
}

/// Removes a container of the machine of the engine, stopping it first if
/// it runs.
pub async fn remove_container(engine: &ContainerEngine, id: &str) -> Result<(), DevContainerError> {
    if let Some(host) = &engine.host {
        host.client
            .request(proto::RemoveContainer {
                project_id: proto::REMOTE_SERVER_PROJECT_ID,
                use_podman: engine.use_podman,
                engine: engine.engine.clone(),
                container_id: id.to_string(),
            })
            .await
            .map_err(|error| DevContainerError::RemoteHostFailed(format!("{error:#}")))?;
        return Ok(());
    }

    let cli = engine.cli();
    check_for_docker(&cli).await?;
    DockerClient::remove_container(&Docker::new(&cli, SKIP_BUILDKIT_PROBE).await, id).await
}

/// Starts the container of the machine of the engine that mounts the volume
/// at `/workspaces`, to look into the volume.
pub async fn explore_volume(
    engine: &ContainerEngine,
    volume: &str,
) -> Result<RunningContainer, DevContainerError> {
    if let Some(host) = &engine.host {
        let response = host
            .client
            .request(proto::ExploreVolume {
                project_id: proto::REMOTE_SERVER_PROJECT_ID,
                use_podman: engine.use_podman,
                engine: engine.engine.clone(),
                volume: volume.to_string(),
            })
            .await
            .map_err(|error| DevContainerError::RemoteHostFailed(format!("{error:#}")))?;
        let container = response.container.ok_or_else(|| {
            DevContainerError::RemoteHostFailed(
                "the host did not say which container mounts the volume".to_string(),
            )
        })?;
        return Ok(RunningContainer {
            id: container.id,
            name: container.name,
            image: container.image,
        });
    }

    let cli = engine.cli();
    check_for_docker(&cli).await?;
    Docker::new(&cli, SKIP_BUILDKIT_PROBE)
        .await
        .explore_volume(volume)
        .await
}

/// Removes a volume of the machine of the engine, which fails while a
/// container other than the one it was explored in uses it.
pub async fn remove_volume(
    engine: &ContainerEngine,
    volume: &str,
) -> Result<(), DevContainerError> {
    if let Some(host) = &engine.host {
        host.client
            .request(proto::RemoveVolume {
                project_id: proto::REMOTE_SERVER_PROJECT_ID,
                use_podman: engine.use_podman,
                engine: engine.engine.clone(),
                volume: volume.to_string(),
            })
            .await
            .map_err(|error| DevContainerError::RemoteHostFailed(format!("{error:#}")))?;
        return Ok(());
    }

    let cli = engine.cli();
    check_for_docker(&cli).await?;
    Docker::new(&cli, SKIP_BUILDKIT_PROBE)
        .await
        .remove_volume(volume)
        .await
}

/// The named volumes of the machine of the engine.
pub async fn container_volumes(engine: &ContainerEngine) -> Result<Vec<String>, DevContainerError> {
    if let Some(host) = &engine.host {
        let response = host
            .client
            .request(proto::ListContainerVolumes {
                project_id: proto::REMOTE_SERVER_PROJECT_ID,
                use_podman: engine.use_podman,
                engine: engine.engine.clone(),
            })
            .await
            .map_err(|error| DevContainerError::RemoteHostFailed(format!("{error:#}")))?;
        return Ok(response.volumes);
    }

    let cli = engine.cli();
    check_for_docker(&cli).await?;
    Docker::new(&cli, SKIP_BUILDKIT_PROBE)
        .await
        .volume_names()
        .await
}

/// How to connect to a running container, and the folder to open in it.
pub async fn attach_to_container(
    engine: &ContainerEngine,
    container: &RunningContainer,
) -> Result<ContainerAttachTarget, DevContainerError> {
    let (remote_user, workspace_folder, container_environment) = if let Some(host) = &engine.host {
        let response = host
            .client
            .request(proto::GetContainerAttachTarget {
                project_id: proto::REMOTE_SERVER_PROJECT_ID,
                use_podman: engine.use_podman,
                engine: engine.engine.clone(),
                container: Some(proto::RunningContainer {
                    id: container.id.clone(),
                    name: container.name.clone(),
                    image: container.image.clone(),
                }),
            })
            .await
            .map_err(|error| DevContainerError::RemoteHostFailed(format!("{error:#}")))?;
        (
            response.remote_user,
            response.workspace_folder,
            response.container_environment.into_iter().collect(),
        )
    } else {
        let target = Docker::new(&engine.cli(), SKIP_BUILDKIT_PROBE)
            .await
            .attach_target(&container.id)
            .await?;
        (
            target.remote_user,
            target.workspace_folder,
            target.container_environment,
        )
    };
    let connection = DevContainerConnection {
        name: container.name.clone(),
        container_id: container.id.clone(),
        use_podman: engine.use_podman,
        engine: engine.engine.clone(),
        remote_user,
        extension_ids: Vec::new(),
        remote_env: Default::default(),
    };
    Ok(ContainerAttachTarget {
        connection,
        workspace_folder,
        container_environment,
    })
}

async fn check_for_docker(engine_cli: &str) -> Result<(), DevContainerError> {
    let mut command = util::command::new_command(engine_cli);
    command.arg("--version");

    match command.output().await {
        Ok(_) => Ok(()),
        Err(e) => {
            log::error!("Unable to run {engine_cli}: {:?}", e);
            Err(DevContainerError::EngineNotAvailable(
                engine_cli.to_string(),
            ))
        }
    }
}

pub async fn apply_devcontainer_template(
    worktree: Entity<Worktree>,
    template: &DevContainerTemplate,
    template_options: &HashMap<String, String>,
    features_selected: &HashSet<DevContainerFeature>,
    feature_options: &FeatureOptionValues,
    context: &DevContainerContext,
    cx: &mut AsyncWindowContext,
) -> Result<DevContainerApply, DevContainerError> {
    let token = get_oci_token(
        ghcr_registry(),
        devcontainer_templates_repository(),
        &context.http_client,
    )
    .map_err(|e| {
        log::error!("Failed to get OCI auth token: {e}");
        DevContainerError::ResourceFetchFailed
    })
    .await?;
    let manifest = get_latest_oci_manifest(
        &token.token,
        ghcr_registry(),
        devcontainer_templates_repository(),
        &context.http_client,
        Some(&template.id),
    )
    .map_err(|e| {
        log::error!("Failed to fetch template from OCI repository: {e}");
        DevContainerError::ResourceFetchFailed
    })
    .await?;

    let layer = &manifest.layers.get(0).ok_or_else(|| {
        log::error!("Given manifest has no layers to query for blob. Aborting");
        DevContainerError::ResourceFetchFailed
    })?;

    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let extract_dir = std::env::temp_dir()
        .join(&template.id)
        .join(format!("extracted-{timestamp}"));

    context.fs.create_dir(&extract_dir).await.map_err(|e| {
        log::error!("Could not create temporary directory: {e}");
        DevContainerError::FilesystemError
    })?;

    download_oci_tarball(
        &token.token,
        ghcr_registry(),
        devcontainer_templates_repository(),
        &layer.digest,
        "application/vnd.oci.image.manifest.v1+json",
        &extract_dir,
        &context.http_client,
        &context.fs,
        Some(&template.id),
    )
    .map_err(|e| {
        log::error!("Error downloading tarball: {:?}", e);
        DevContainerError::ResourceFetchFailed
    })
    .await?;

    let downloaded_devcontainer_folder = &extract_dir.join(".devcontainer/");
    let mut project_files = Vec::new();
    for entry in WalkDir::new(downloaded_devcontainer_folder) {
        let Ok(entry) = entry else {
            continue;
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let relative_path = entry.path().strip_prefix(&extract_dir).map_err(|e| {
            log::error!("Can't create relative path: {e}");
            DevContainerError::FilesystemError
        })?;
        let rel_path = RelPath::from_unix_str(relative_path)
            .map_err(|e| {
                log::error!("Can't create relative path: {e}");
                DevContainerError::FilesystemError
            })?
            .into_arc();
        let content = context.fs.load(entry.path()).await.map_err(|e| {
            log::error!("Unable to read file: {e}");
            DevContainerError::FilesystemError
        })?;

        let mut content = expand_template_options(content, template_options);
        if let Some("devcontainer.json") = &rel_path.file_name() {
            content =
                insert_features_into_devcontainer_json(&content, features_selected, feature_options)
        }
        worktree
            .update(cx, |worktree, cx| {
                worktree.create_entry(rel_path.clone(), false, Some(content.into_bytes()), cx)
            })
            .await
            .map_err(|e| {
                log::error!("Unable to create entry in worktree: {e}");
                DevContainerError::NotInValidProject
            })?;
        project_files.push(rel_path);
    }

    Ok(DevContainerApply { project_files })
}

fn insert_features_into_devcontainer_json(
    content: &str,
    features: &HashSet<DevContainerFeature>,
    options: &FeatureOptionValues,
) -> String {
    if features.is_empty() {
        return content.to_string();
    }

    let mut features = features
        .iter()
        .map(|feature| (feature_reference(feature), feature))
        .collect::<Vec<_>>();
    features.sort_by(|(reference, _), (other_reference, _)| reference.cmp(other_reference));

    let tab_size = infer_json_indent_size(content);
    let mut result = content.to_string();
    for (reference, feature) in features {
        // A template can come with Features of its own, which a selection
        // adds to: only the ones it already lists are left as they are.
        if find_value_range_in_json_text(&result, &["features", reference.as_str()]).is_some() {
            continue;
        }
        let (range, replacement) = replace_value_in_json_text(
            &result,
            &["features", reference.as_str()],
            tab_size,
            Some(&feature.options_value(options.get(feature))),
            None,
        );
        result.replace_range(range, &replacement);
    }
    result
}

fn feature_reference(feature: &DevContainerFeature) -> String {
    format!(
        "{}/{}:{}",
        feature.source_repository.as_deref().unwrap_or(""),
        feature.id,
        feature.major_version()
    )
}

/// The reference a configuration uses for a Feature of the index, whichever
/// version it asks for.
fn reference_in_configuration(
    configuration: &str,
    feature: &DevContainerFeature,
) -> Option<String> {
    let configuration: serde_json::Value = serde_json_lenient::from_str(configuration).ok()?;
    let name = format!(
        "{}/{}",
        feature.source_repository.as_deref().unwrap_or(""),
        feature.id
    );
    configuration
        .get("features")?
        .as_object()?
        .keys()
        .find(|reference| {
            let without_digest = reference.split('@').next().unwrap_or(reference);
            let without_version = match without_digest.rsplit_once(':') {
                Some((name, version)) if !version.contains('/') => name,
                _ => without_digest,
            };
            without_version.eq_ignore_ascii_case(&name)
        })
        .cloned()
}

/// The Features of the index that a configuration already has.
pub fn configured_features(
    configuration: &str,
    index: &[DevContainerFeature],
) -> HashSet<DevContainerFeature> {
    index
        .iter()
        .filter(|feature| reference_in_configuration(configuration, feature).is_some())
        .cloned()
        .collect()
}

/// Makes the Features of a configuration follow a selection among the ones of
/// the index: the Features it does not list are kept, and so are the options
/// of the ones that stay.
pub fn configure_features(
    configuration: &str,
    index: &[DevContainerFeature],
    selection: &HashSet<DevContainerFeature>,
    options: &FeatureOptionValues,
) -> String {
    let tab_size = infer_json_indent_size(configuration);
    let mut result = configuration.to_string();
    for feature in index {
        let configured = reference_in_configuration(&result, feature);
        let (reference, value) = match (configured, selection.contains(feature)) {
            (None, true) => (
                feature_reference(feature),
                Some(feature.options_value(options.get(feature))),
            ),
            (Some(reference), false) => (reference, None),
            _ => continue,
        };
        let (range, replacement) = replace_value_in_json_text(
            &result,
            &["features", reference.as_str()],
            tab_size,
            value.as_ref(),
            None,
        );
        result.replace_range(range, &replacement);
    }
    result
}

fn expand_template_options(content: String, template_options: &HashMap<String, String>) -> String {
    let mut replaced_content = content;
    for (key, val) in template_options {
        replaced_content = replaced_content.replace(&format!("${{templateOption:{key}}}"), val)
    }
    replaced_content
}

pub(crate) fn get_backup_project_name(remote_workspace_folder: &str, container_id: &str) -> String {
    Path::new(remote_workspace_folder)
        .file_name()
        .and_then(|name| name.to_str())
        .map(|string| string.to_string())
        .unwrap_or_else(|| container_id.to_string())
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{HashMap, HashSet},
        path::PathBuf,
    };

    use crate::devcontainer_api::{
        DevContainerConfig, configure_features, configured_features, find_configs_in_snapshot,
        find_repository_configurations, insert_features_into_devcontainer_json,
    };
    use crate::{DevContainerFeature, DevContainerFeaturesResponse};
    use fs::FakeFs;
    use gpui::TestAppContext;
    use project::Project;
    use serde_json::json;
    use settings::SettingsStore;
    use util::path;

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
    }

    #[test]
    fn test_selected_features_are_added_to_those_of_the_template() {
        let template = r#"// For format details, see https://aka.ms/devcontainer.json.
{
	"name": "Docker in Docker",
	// Or use a Dockerfile or Docker Compose file.
	"image": "mcr.microsoft.com/devcontainers/base:bullseye",

	"features": {
		"ghcr.io/devcontainers/features/docker-in-docker:2": {
			"version": "latest",
			"moby": "true"
		}
	}
}
"#;
        let selected = HashSet::from_iter([DevContainerFeature {
            id: "node".to_string(),
            version: "1.6.3".to_string(),
            name: "Node.js".to_string(),
            source_repository: Some("ghcr.io/devcontainers/features".to_string()),
            options: Vec::new(),
        }]);

        let written =
            insert_features_into_devcontainer_json(template, &selected, &HashMap::default());

        let configuration: serde_json::Value =
            serde_json_lenient::from_str(&written).expect("the result is still JSONC");
        assert_eq!(
            configuration["features"],
            json!({
                "ghcr.io/devcontainers/features/docker-in-docker:2": {
                    "version": "latest",
                    "moby": "true"
                },
                "ghcr.io/devcontainers/features/node:1": {}
            })
        );
        assert!(written.contains("// Or use a Dockerfile or Docker Compose file."));
    }

    #[test]
    fn test_a_selected_feature_is_referenced_by_its_whole_major_version() {
        let selected = HashSet::from_iter([DevContainerFeature {
            id: "node".to_string(),
            version: "12.0.4".to_string(),
            name: "Node.js".to_string(),
            source_repository: Some("ghcr.io/devcontainers/features".to_string()),
            options: Vec::new(),
        }]);

        let written = insert_features_into_devcontainer_json("{}", &selected, &HashMap::default());

        let configuration: serde_json::Value =
            serde_json_lenient::from_str(&written).expect("the result is still JSONC");
        assert_eq!(
            configuration["features"],
            json!({ "ghcr.io/devcontainers/features/node:12": {} })
        );
    }

    fn feature_of_the_index(id: &str, version: &str) -> DevContainerFeature {
        DevContainerFeature {
            id: id.to_string(),
            version: version.to_string(),
            name: id.to_string(),
            source_repository: Some("ghcr.io/devcontainers/features".to_string()),
            options: Vec::new(),
        }
    }

    #[test]
    fn test_configuring_features_follows_the_selection() {
        let configuration = r#"{
  // The image the team agreed on.
  "image": "mcr.microsoft.com/devcontainers/base:bullseye",
  "features": {
    "ghcr.io/devcontainers/features/go": { "version": "1.22" },
    "ghcr.io/devcontainers/features/rust:1.3.0": {},
    "./local-feature": {}
  }
}
"#;
        let index = [
            feature_of_the_index("go", "1.3.2"),
            feature_of_the_index("node", "1.6.3"),
            feature_of_the_index("rust", "1.5.0"),
        ];

        let configured = configured_features(configuration, &index);
        assert_eq!(
            configured,
            HashSet::from_iter([
                feature_of_the_index("go", "1.3.2"),
                feature_of_the_index("rust", "1.5.0"),
            ])
        );

        let selection = HashSet::from_iter([
            feature_of_the_index("go", "1.3.2"),
            feature_of_the_index("node", "1.6.3"),
        ]);
        let written = configure_features(configuration, &index, &selection, &HashMap::default());

        let written_configuration: serde_json::Value =
            serde_json_lenient::from_str(&written).expect("the result is still JSONC");
        assert_eq!(
            written_configuration["features"],
            json!({
                "ghcr.io/devcontainers/features/go": { "version": "1.22" },
                "ghcr.io/devcontainers/features/node:1": {},
                "./local-feature": {}
            })
        );
        assert!(written.contains("// The image the team agreed on."));
    }

    #[test]
    fn test_configuring_features_writes_the_options_chosen_for_the_added_ones() {
        let index: DevContainerFeaturesResponse = serde_json::from_value(json!({
            "features": [
                {
                    "id": "node",
                    "version": "2.1.2",
                    "name": "Node.js (via nvm), yarn and pnpm.",
                    "options": {
                        "version": {
                            "type": "string",
                            "proposals": ["lts", "latest", "none", "22", "20"],
                            "default": "lts",
                            "description": "Select or enter a Node.js version to install"
                        },
                        "nodeGypDependencies": {
                            "type": "boolean",
                            "default": true,
                            "description": "Install dependencies to compile native node modules (node-gyp)?"
                        }
                    }
                },
                { "id": "git", "version": "1.3.4", "name": "Git (from source)" }
            ]
        }))
        .expect("this is the format of the index of ghcr.io/devcontainers/features");
        let index = index
            .features
            .into_iter()
            .map(|mut feature| {
                feature.source_repository = Some("ghcr.io/devcontainers/features".to_string());
                feature
            })
            .collect::<Vec<_>>();
        let [node, git] = index.as_slice() else {
            panic!("the index has two Features");
        };

        let selection = HashSet::from_iter([node.clone(), git.clone()]);
        let options = HashMap::from_iter([(
            node.clone(),
            HashMap::from_iter([
                ("nodeGypDependencies".to_string(), "false".to_string()),
                ("version".to_string(), "22".to_string()),
            ]),
        )]);
        let written = configure_features("{}", &index, &selection, &options);

        assert!(
            written.contains(
                r#""ghcr.io/devcontainers/features/node:2": {
      "version": "22",
      "nodeGypDependencies": false
    }"#
            ),
            "the options are written in the order of the Feature, with their types: {written}"
        );
        assert!(written.contains(r#""ghcr.io/devcontainers/features/git:1": {}"#));
    }

    #[gpui::test]
    async fn test_find_configs_root_devcontainer_json(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".devcontainer.json": "{}"
            }),
        )
        .await;

        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        cx.run_until_parked();

        let configs = project.read_with(cx, |project, cx| {
            let worktree = project
                .visible_worktrees(cx)
                .next()
                .expect("should have a worktree");
            find_configs_in_snapshot(worktree.read(cx))
        });

        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0].name, "root");
        assert_eq!(configs[0].config_path, PathBuf::from(".devcontainer.json"));
    }

    #[gpui::test]
    async fn test_find_configs_default_devcontainer_dir(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".devcontainer": {
                    "devcontainer.json": "{}"
                }
            }),
        )
        .await;

        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        cx.run_until_parked();

        let configs = project.read_with(cx, |project, cx| {
            let worktree = project
                .visible_worktrees(cx)
                .next()
                .expect("should have a worktree");
            find_configs_in_snapshot(worktree.read(cx))
        });

        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0], DevContainerConfig::default_config());
    }

    #[gpui::test]
    async fn test_find_configs_dir_and_root_both_included(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".devcontainer.json": "{}",
                ".devcontainer": {
                    "devcontainer.json": "{}"
                }
            }),
        )
        .await;

        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        cx.run_until_parked();

        let configs = project.read_with(cx, |project, cx| {
            let worktree = project
                .visible_worktrees(cx)
                .next()
                .expect("should have a worktree");
            find_configs_in_snapshot(worktree.read(cx))
        });

        assert_eq!(configs.len(), 2);
        assert_eq!(configs[0], DevContainerConfig::default_config());
        assert_eq!(configs[1], DevContainerConfig::root_config());
    }

    #[gpui::test]
    async fn test_find_configs_subfolder_configs(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".devcontainer": {
                    "rust": {
                        "devcontainer.json": "{}"
                    },
                    "python": {
                        "devcontainer.json": "{}"
                    }
                }
            }),
        )
        .await;

        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        cx.run_until_parked();

        let configs = project.read_with(cx, |project, cx| {
            let worktree = project
                .visible_worktrees(cx)
                .next()
                .expect("should have a worktree");
            find_configs_in_snapshot(worktree.read(cx))
        });

        assert_eq!(configs.len(), 2);
        let names: Vec<&str> = configs.iter().map(|c| c.name.as_str()).collect();
        assert!(names.contains(&"python"));
        assert!(names.contains(&"rust"));
    }

    #[gpui::test]
    async fn test_find_configs_default_and_subfolder(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".devcontainer": {
                    "devcontainer.json": "{}",
                    "gpu": {
                        "devcontainer.json": "{}"
                    }
                }
            }),
        )
        .await;

        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        cx.run_until_parked();

        let configs = project.read_with(cx, |project, cx| {
            let worktree = project
                .visible_worktrees(cx)
                .next()
                .expect("should have a worktree");
            find_configs_in_snapshot(worktree.read(cx))
        });

        assert_eq!(configs.len(), 2);
        assert_eq!(configs[0].name, "default");
        assert_eq!(configs[1].name, "gpu");
    }

    #[gpui::test]
    async fn test_find_configs_no_devcontainer(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                "src": {
                    "main.rs": "fn main() {}"
                }
            }),
        )
        .await;

        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        cx.run_until_parked();

        let configs = project.read_with(cx, |project, cx| {
            let worktree = project
                .visible_worktrees(cx)
                .next()
                .expect("should have a worktree");
            find_configs_in_snapshot(worktree.read(cx))
        });

        assert!(configs.is_empty());
    }

    #[gpui::test]
    async fn test_find_configs_root_json_and_subfolder_configs(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".devcontainer.json": "{}",
                ".devcontainer": {
                    "rust": {
                        "devcontainer.json": "{}"
                    }
                }
            }),
        )
        .await;

        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        cx.run_until_parked();

        let configs = project.read_with(cx, |project, cx| {
            let worktree = project
                .visible_worktrees(cx)
                .next()
                .expect("should have a worktree");
            find_configs_in_snapshot(worktree.read(cx))
        });

        assert_eq!(configs.len(), 2);
        assert_eq!(configs[0].name, "root");
        assert_eq!(configs[0].config_path, PathBuf::from(".devcontainer.json"));
        assert_eq!(configs[1].name, "rust");
        assert_eq!(
            configs[1].config_path,
            PathBuf::from(".devcontainer/rust/devcontainer.json")
        );
    }

    #[gpui::test]
    async fn test_find_configs_empty_devcontainer_dir_falls_back_to_root(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".devcontainer.json": "{}",
                ".devcontainer": {}
            }),
        )
        .await;

        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        cx.run_until_parked();

        let configs = project.read_with(cx, |project, cx| {
            let worktree = project
                .visible_worktrees(cx)
                .next()
                .expect("should have a worktree");
            find_configs_in_snapshot(worktree.read(cx))
        });

        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0], DevContainerConfig::root_config());
    }

    #[gpui::test]
    async fn test_find_repository_configurations_by_git_remote(cx: &mut TestAppContext) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/configs"),
            json!({
                "github.com": {
                    "devcontainers": {
                        "templates": {
                            ".devcontainer": { "devcontainer.json": "{}" }
                        }
                    }
                }
            }),
        )
        .await;
        fs.insert_tree(
            path!("/team-configs"),
            json!({
                "gitlab.example.com": {
                    "team": {
                        "service": {
                            ".devcontainer.json": "{}",
                            ".devcontainer": {
                                "python": { "devcontainer.json": "{}" },
                                "notes": { "README.md": "" }
                            }
                        }
                    }
                }
            }),
        )
        .await;
        let configuration_paths = [
            PathBuf::from(path!("/configs")),
            PathBuf::from(path!("/team-configs")),
        ];
        let configurations_for = async |remote_urls: &[&str]| {
            let remote_urls = remote_urls
                .iter()
                .map(|remote_url| remote_url.to_string())
                .collect::<Vec<_>>();
            find_repository_configurations(fs.as_ref(), &configuration_paths, &remote_urls).await
        };

        let templates_configuration = vec![DevContainerConfig {
            name: "default".to_string(),
            config_path: PathBuf::from(path!(
                "/configs/github.com/devcontainers/templates/.devcontainer/devcontainer.json"
            )),
        }];
        assert_eq!(
            configurations_for(&["git@github.com:devcontainers/templates.git"]).await,
            templates_configuration
        );
        assert_eq!(
            configurations_for(&["https://github.com/devcontainers/templates"]).await,
            templates_configuration
        );
        assert_eq!(
            configurations_for(&[
                "https://github.com/me/fork-without-configuration.git",
                "ssh://git@github.com:22/devcontainers/templates.git/",
            ])
            .await,
            templates_configuration
        );

        assert_eq!(
            configurations_for(&["https://me@gitlab.example.com:8443/team/service.git"]).await,
            vec![
                DevContainerConfig {
                    name: "root".to_string(),
                    config_path: PathBuf::from(path!(
                        "/team-configs/gitlab.example.com/team/service/.devcontainer.json"
                    )),
                },
                DevContainerConfig {
                    name: "python".to_string(),
                    config_path: PathBuf::from(path!(
                        "/team-configs/gitlab.example.com/team/service/.devcontainer/python/devcontainer.json"
                    )),
                },
            ]
        );

        assert!(
            configurations_for(&["git@github.com:me/other.git"])
                .await
                .is_empty()
        );
        assert!(
            configurations_for(&["https://github.com/devcontainers/templates/../../../github.com/devcontainers/templates"])
                .await
                .is_empty()
        );
        assert!(
            configurations_for(&["file:///home/me/repository"])
                .await
                .is_empty()
        );
    }
}

/// Clones a repository on the machine of the engine, for a volume of that
/// engine: into the directory Zed keeps there for the volume, in `folder` or
/// else in the folder git names. Returns the directory of the clone, which
/// the dev container of the repository is built from.
pub async fn clone_repository_for_volume(
    host: Option<&DevContainerHost>,
    fs: &dyn Fs,
    url: &str,
    volume: &str,
    folder: Option<&str>,
) -> anyhow::Result<PathBuf> {
    if let Some(host) = host {
        let response = host
            .client
            .request(proto::CloneRepositoryForVolume {
                project_id: proto::REMOTE_SERVER_PROJECT_ID,
                url: url.to_string(),
                volume: volume.to_string(),
                folder: folder.map(str::to_string),
            })
            .await?;
        return Ok(PathBuf::from(response.directory));
    }

    let volume_directory = crate::cloned_repositories_directory().join(volume);
    let volume_existed = fs.is_dir(&volume_directory).await;
    let target_directory = folder.map(|folder| volume_directory.join(folder));
    if let Some(target_directory) = &target_directory
        && fs.is_dir(target_directory).await
    {
        anyhow::bail!(
            "The volume already has a folder named {}",
            target_directory
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
        );
    }
    // Cloning into a folder of a chosen name goes through a folder of its
    // own, since git names the folder of the clone.
    let clone_directory = match folder {
        Some(folder) => volume_directory.join(format!(".{folder}.cloning")),
        None => volume_directory.clone(),
    };
    fs.create_dir(&clone_directory).await?;
    // A named volume can hold the clones of other repositories.
    let directories_before = directories_in(fs, &clone_directory).await?;
    let cloned = async {
        fs.git_clone(&clone_directory, url).await?;
        let cloned_directory = directories_in(fs, &clone_directory)
            .await?
            .into_iter()
            .find(|directory| !directories_before.contains(directory))
            .ok_or_else(|| anyhow::anyhow!("git cloned nothing"))?;
        let Some(target_directory) = &target_directory else {
            return Ok(cloned_directory);
        };
        fs.rename(
            &cloned_directory,
            target_directory,
            RenameOptions::default(),
        )
        .await?;
        anyhow::Ok(target_directory.clone())
    }
    .await;
    if clone_directory != volume_directory
        && let Err(error) = fs
            .remove_dir(
                &clone_directory,
                RemoveOptions {
                    recursive: true,
                    ignore_if_not_exists: true,
                },
            )
            .await
    {
        log::error!("Failed to remove {}: {error:#}", clone_directory.display());
    }
    match cloned {
        Ok(repository_directory) => Ok(repository_directory),
        Err(error) => {
            if !volume_existed
                && let Err(error) = fs
                    .remove_dir(
                        &volume_directory,
                        RemoveOptions {
                            recursive: true,
                            ignore_if_not_exists: true,
                        },
                    )
                    .await
            {
                log::error!("Failed to remove {}: {error:#}", volume_directory.display());
            }
            Err(error.context(format!("cloning {url}")))
        }
    }
}

async fn directories_in(fs: &dyn Fs, directory: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let mut entries = fs.read_dir(directory).await?;
    let mut directories = Vec::new();
    while let Some(entry) = entries.next().await {
        let entry = entry?;
        if fs.is_dir(&entry).await {
            directories.push(entry);
        }
    }
    Ok(directories)
}
