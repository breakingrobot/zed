use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use async_trait::async_trait;
use serde::{Deserialize, Deserializer, Serialize, de};
use util::{ResultExt as _, command::Command};

use crate::{
    command_json::{
        CreationLog, describe_command, evaluate_json_command, evaluate_yaml_command,
        run_logged_command,
    },
    devcontainer_api::DevContainerError,
    devcontainer_json::{MountDefinition, UserEnvProbe},
    devcontainer_manifest::command_to_shell_string,
};

#[derive(Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct DockerPs {
    #[serde(alias = "ID")]
    pub(crate) id: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct DockerState {
    pub(crate) running: bool,
    #[serde(default)]
    pub(crate) started_at: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct DockerInspect {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) created: Option<String>,
    pub(crate) config: DockerInspectConfig,
    pub(crate) mounts: Option<Vec<DockerInspectMount>>,
    pub(crate) state: Option<DockerState>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Eq, PartialEq, Default)]
pub(crate) struct DockerConfigLabels {
    #[serde(
        default,
        rename = "devcontainer.metadata",
        deserialize_with = "deserialize_metadata"
    )]
    pub(crate) metadata: Option<Vec<HashMap<String, serde_json_lenient::Value>>>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct DockerInspectConfig {
    #[serde(default, deserialize_with = "deserialize_nullable_labels")]
    pub(crate) labels: DockerConfigLabels,
    #[serde(rename = "User")]
    pub(crate) image_user: Option<String>,
    #[serde(default)]
    pub(crate) env: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_entrypoint")]
    pub(crate) entrypoint: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_nullable_vec")]
    pub(crate) cmd: Vec<String>,
}

impl DockerInspectConfig {
    pub(crate) fn env_as_map(&self) -> Result<HashMap<String, String>, DevContainerError> {
        let mut map = HashMap::new();
        for env_var in &self.env {
            let Some((key, value)) = env_var.split_once('=') else {
                log::warn!("Skipping environment variable without a value: {env_var}");
                continue;
            };
            map.insert(key.to_string(), value.to_string());
        }
        Ok(map)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct DockerInspectMount {
    pub(crate) source: String,
    pub(crate) destination: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, Eq, PartialEq, Default)]
pub(crate) struct DockerComposeServiceBuild {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) context: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) dockerfile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) args: Option<HashMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) additional_contexts: Option<HashMap<String, String>>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Eq, PartialEq, Default)]
pub(crate) struct DockerComposeServicePort {
    #[serde(deserialize_with = "deserialize_string_or_int")]
    pub(crate) target: String,
    #[serde(deserialize_with = "deserialize_string_or_int")]
    pub(crate) published: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) protocol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) host_ip: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) app_protocol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
}

fn deserialize_string_or_int<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize;

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StringOrInt {
        String(String),
        Int(u32),
    }

    match StringOrInt::deserialize(deserializer)? {
        StringOrInt::String(s) => Ok(s),
        StringOrInt::Int(b) => Ok(b.to_string()),
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, Eq, PartialEq, Default)]
pub(crate) struct DockerComposeService {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) image: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) entrypoint: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cap_add: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) security_opt: Option<Vec<String>>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        default,
        deserialize_with = "deserialize_labels"
    )]
    pub(crate) labels: Option<HashMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) build: Option<DockerComposeServiceBuild>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) privileged: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) init: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) deploy: Option<serde_json_lenient::Value>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_compose_volumes"
    )]
    pub(crate) volumes: Vec<MountDefinition>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) env_file: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) ports: Vec<DockerComposeServicePort>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) network_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) command: Option<Vec<String>>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        default,
        deserialize_with = "deserialize_environment"
    )]
    pub(crate) environment: Option<HashMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) user: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Eq, PartialEq, Default)]
pub(crate) struct DockerComposeVolume {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Eq, PartialEq, Default)]
pub(crate) struct DockerComposeConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
    pub(crate) services: HashMap<String, DockerComposeService>,
    #[serde(default, deserialize_with = "deserialize_compose_top_level_volumes")]
    pub(crate) volumes: HashMap<String, DockerComposeVolume>,
}

/// The container engine behind a CLI. Engines mostly share Docker's command
/// line, and this identifies where they do not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EngineKind {
    Docker,
    Podman,
    Wslc,
}

impl EngineKind {
    /// Identifies the engine from the output of `<docker_cli> -v`, which
    /// names the engine even when it is installed under another name, as the
    /// `podman-docker` package does. Falls back to the name of the binary.
    pub(crate) fn detect(docker_cli: &str, version_output: &str) -> Self {
        let binary_name = docker_cli.rsplit(['/', '\\']).next().unwrap_or(docker_cli);
        [version_output, binary_name]
            .into_iter()
            .find_map(|text| {
                let text = text.to_lowercase();
                if text.contains("wslc") {
                    Some(Self::Wslc)
                } else if text.contains("podman") {
                    Some(Self::Podman)
                } else {
                    None
                }
            })
            .unwrap_or(Self::Docker)
    }
}

const STANDALONE_COMPOSE: &str = "docker-compose";

/// Docker without the Compose plugin can still have the Compose that was
/// distributed as a program of its own.
async fn standalone_compose(docker_cli: &str, kind: EngineKind) -> Option<String> {
    if kind != EngineKind::Docker {
        return None;
    }
    let succeeds = async |mut command: Command| {
        command
            .output()
            .await
            .is_ok_and(|output| output.status.success())
    };
    let mut plugin = Command::new(docker_cli);
    plugin.args(["compose", "version"]);
    if succeeds(plugin).await {
        return None;
    }
    let mut standalone = Command::new(STANDALONE_COMPOSE);
    standalone.arg("version");
    succeeds(standalone)
        .await
        .then(|| STANDALONE_COMPOSE.to_string())
}

pub(crate) struct Docker {
    docker_cli: String,
    kind: EngineKind,
    /// The standalone Docker Compose program, when the user chose one or the
    /// engine has no `compose` command of its own.
    standalone_compose: Option<String>,
    has_buildx: bool,
    creation_log: CreationLog,
}

impl DockerInspect {
    pub(crate) fn is_running(&self) -> bool {
        self.state.as_ref().map_or(false, |s| s.running)
    }
}

impl Docker {
    pub(crate) async fn new(docker_cli: &str, use_buildkit: Option<bool>) -> Self {
        let version_output = match Command::new(docker_cli).arg("-v").output().await {
            Ok(output) => String::from_utf8_lossy(&output.stdout).into_owned(),
            Err(error) => {
                log::warn!("Failed to run `{docker_cli} -v` to identify the engine: {error}");
                String::new()
            }
        };
        let kind = EngineKind::detect(docker_cli, &version_output);
        let has_buildx = if kind != EngineKind::Docker {
            false
        } else if let Some(use_buildkit) = use_buildkit {
            // Honor the explicit `dev_container_use_buildkit` setting. Setting it
            // to `false` forces the classic Docker builder for Docker-compatible
            // engines that lack an integrated BuildKit (e.g. Apple Container via
            // a Docker-API bridge), where BuildKit builds cannot resolve
            // locally-built images. The classic builder builds the feature
            // content as an image and references it with an ordinary
            // multi-stage `FROM`.
            use_buildkit
        } else {
            let output = Command::new(docker_cli)
                .args(["buildx", "version"])
                .output()
                .await;
            output.map(|o| o.status.success()).unwrap_or(false)
        };
        if !has_buildx && kind == EngineKind::Docker {
            log::info!(
                "Using the classic Docker builder for dev container builds (BuildKit unavailable or disabled)"
            );
        }
        Self {
            docker_cli: docker_cli.to_string(),
            kind,
            standalone_compose: standalone_compose(docker_cli, kind).await,
            has_buildx,
            creation_log: CreationLog::default(),
        }
    }

    /// Runs Docker Compose through the program the user chose, when there
    /// is one, instead of the `compose` command of the engine.
    /// Writes the output of the long commands to the log of a creation.
    pub(crate) fn with_creation_log(mut self, creation_log: CreationLog) -> Self {
        self.creation_log = creation_log;
        self
    }

    pub(crate) fn with_compose_program(mut self, program: Option<String>) -> Self {
        if program.is_some() {
            self.standalone_compose = program;
        }
        self
    }

    fn is_podman(&self) -> bool {
        self.kind == EngineKind::Podman
    }

    async fn pull_image(&self, image: &String) -> Result<(), DevContainerError> {
        let mut command = Command::new(&self.docker_cli);
        command.args(&["pull", "--", image]);

        // Pulling a large image takes a while, which the log shows the progress of.
        let description = describe_command(&command);
        let output = run_logged_command(&self.creation_log, &mut command, &description, None)
            .await
            .map_err(|e| {
                log::error!("Error pulling image: {e}");
                DevContainerError::ResourceFetchFailed
            })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            log::error!("Non-success result from docker pull: {stderr}");
            return Err(DevContainerError::ResourceFetchFailed);
        }
        Ok(())
    }

    fn create_docker_query_containers(&self, filters: Vec<String>) -> Command {
        let mut command = Command::new(&self.docker_cli);
        command.args(&["ps", "-a"]);

        for filter in filters {
            command.arg("--filter");
            command.arg(filter);
        }
        if self.kind == EngineKind::Wslc {
            command.arg("-q");
        } else {
            command.arg("--format={{ json . }}");
        }
        command
    }

    fn create_docker_list_running_containers(&self) -> Command {
        let mut command = Command::new(&self.docker_cli);
        command.arg("ps");
        if self.kind == EngineKind::Wslc {
            command.arg("-q");
        } else {
            command.arg("--format={{ json . }}");
        }
        command
    }

    pub(crate) async fn attach_target(
        &self,
        container_id: &str,
    ) -> Result<AttachTarget, DevContainerError> {
        let mut command = self.create_docker_inspect(container_id);
        let output = command.output().await.map_err(|error| {
            log::error!("Error running command {command:?}: {error}");
            DevContainerError::CommandFailed(self.docker_cli.clone())
        })?;
        if !output.status.success() {
            log::error!(
                "Inspecting the container to attach to failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            return Err(engine_failure(self.docker_cli.clone(), &output.stderr));
        }
        parse_attach_target(&String::from_utf8_lossy(&output.stdout))
    }

    /// The containers that are running, to offer attaching to one of them.
    pub(crate) async fn running_containers(
        &self,
    ) -> Result<Vec<RunningContainer>, DevContainerError> {
        let mut command = self.create_docker_list_running_containers();
        let output = command.output().await.map_err(|error| {
            log::error!("Error running command {command:?}: {error}");
            DevContainerError::CommandFailed(self.docker_cli.clone())
        })?;
        if !output.status.success() {
            log::error!(
                "Listing the running containers failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            return Err(engine_failure(self.docker_cli.clone(), &output.stderr));
        }
        parse_running_containers(self.kind, &String::from_utf8_lossy(&output.stdout))
    }

    /// The named volumes of the engine, to offer cloning a repository into
    /// one of them.
    pub(crate) async fn volume_names(&self) -> Result<Vec<String>, DevContainerError> {
        let mut command = Command::new(&self.docker_cli);
        command.args(["volume", "ls", "-q"]);
        let output = command.output().await.map_err(|error| {
            log::error!("Error running command {command:?}: {error}");
            DevContainerError::CommandFailed(self.docker_cli.clone())
        })?;
        if !output.status.success() {
            log::error!(
                "Listing the volumes failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            return Err(engine_failure(self.docker_cli.clone(), &output.stderr));
        }
        Ok(parse_volume_names(&String::from_utf8_lossy(&output.stdout)))
    }

    fn create_docker_explore_volume(&self, volume: &str) -> Command {
        let mut command = Command::new(&self.docker_cli);
        command.args(["run", "-d", "--label"]);
        command.arg(format!("{EXPLORED_VOLUME_LABEL}={volume}"));
        command.arg("--mount");
        command.arg(format!("type=volume,source={volume},target=/workspaces"));
        command.args(["--workdir", "/workspaces", EXPLORED_VOLUME_IMAGE]);
        command.args(["sleep", "infinity"]);
        command
    }

    /// The container that mounts the volume to look into it, which is
    /// started, or created when the volume was not explored yet.
    pub(crate) async fn explore_volume(
        &self,
        volume: &str,
    ) -> Result<RunningContainer, DevContainerError> {
        let existing = self
            .find_process_by_filters(vec![format!("label={EXPLORED_VOLUME_LABEL}={volume}")])
            .await?;
        let id = match existing {
            Some(container) => {
                self.start_container(&container.id).await?;
                container.id
            }
            None => self
                .run_listing_command(
                    self.create_docker_explore_volume(volume),
                    "the container to explore a volume",
                )
                .await?
                .trim()
                .to_string(),
        };
        Ok(RunningContainer {
            id,
            name: volume.to_string(),
            image: EXPLORED_VOLUME_IMAGE.to_string(),
        })
    }

    fn create_docker_remove_volume(&self, volume: &str) -> Command {
        let mut command = Command::new(&self.docker_cli);
        command.args(["volume", "rm", volume]);
        command
    }

    /// Removes the volume, along with the container it was explored in,
    /// which would otherwise keep it in use.
    pub(crate) async fn remove_volume(&self, volume: &str) -> Result<(), DevContainerError> {
        let explored_in = self
            .find_process_by_filters(vec![format!("label={EXPLORED_VOLUME_LABEL}={volume}")])
            .await?;
        if let Some(container) = explored_in {
            self.remove_container(&container.id).await?;
        }
        let mut command = self.create_docker_remove_volume(volume);
        let output = command.output().await.map_err(|error| {
            log::error!("Error running command {command:?}: {error}");
            DevContainerError::CommandFailed(self.docker_cli.clone())
        })?;
        if !output.status.success() {
            // The engine says which containers still use the volume.
            return Err(DevContainerError::DevContainerValidationFailed(
                String::from_utf8_lossy(&output.stderr).trim().to_string(),
            ));
        }
        Ok(())
    }

    fn create_docker_list_all_containers(&self) -> Command {
        let mut command = Command::new(&self.docker_cli);
        command.args(["ps", "-a", "-q"]);
        command
    }

    fn create_docker_inspect_containers(&self, ids: &[String]) -> Command {
        let mut command = Command::new(&self.docker_cli);
        if self.kind == EngineKind::Wslc {
            command.args(["inspect", "--format", "json"]);
        } else {
            command.args(["inspect", "--format={{json . }}"]);
        }
        command.args(ids);
        command
    }

    /// The dev containers of the engine, running or not.
    pub(crate) async fn dev_containers(
        &self,
    ) -> Result<Vec<DevContainerSummary>, DevContainerError> {
        let ids = self
            .run_listing_command(self.create_docker_list_all_containers(), "the containers")
            .await?;
        let ids = ids
            .lines()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(String::from)
            .collect::<Vec<_>>();
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let inspected = self
            .run_listing_command(
                self.create_docker_inspect_containers(&ids),
                "the containers",
            )
            .await?;
        parse_dev_containers(&inspected)
    }

    pub(crate) async fn stop_container(&self, id: &str) -> Result<(), DevContainerError> {
        let mut command = Command::new(&self.docker_cli);
        command.args(["stop", id]);
        self.run_listing_command(command, "the container to stop")
            .await
            .map(|_| ())
    }

    async fn run_listing_command(
        &self,
        mut command: Command,
        description: &str,
    ) -> Result<String, DevContainerError> {
        let output = command.output().await.map_err(|error| {
            log::error!("Error running command {command:?}: {error}");
            DevContainerError::CommandFailed(self.docker_cli.clone())
        })?;
        if !output.status.success() {
            log::error!(
                "Running {command:?} for {description} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            return Err(engine_failure(self.docker_cli.clone(), &output.stderr));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    fn create_docker_inspect(&self, id: &str) -> Command {
        let mut command = Command::new(&self.docker_cli);
        if self.kind == EngineKind::Wslc {
            command.args(&["inspect", "--format", "json", id]);
        } else {
            command.args(&["inspect", "--format={{json . }}", id]);
        }
        command
    }

    async fn run_inspect(&self, id: &str) -> Result<Option<DockerInspect>, DevContainerError> {
        let output: Option<InspectOutput> =
            evaluate_json_command(self.create_docker_inspect(id)).await?;
        Ok(output.and_then(InspectOutput::into_inspect))
    }

    fn create_docker_compose_config_command(&self, config_files: &Vec<PathBuf>) -> Command {
        let mut command = compose_command(&self.compose_command());
        for file_path in config_files {
            command.args(&["-f", &file_path.display().to_string()]);
        }
        command.arg("config");
        command
    }
}

/// What the engine printed when it refused a command says more than the name
/// of its program, which is all there is to report when it printed nothing.
fn engine_failure(program: String, stderr: &[u8]) -> DevContainerError {
    let message = String::from_utf8_lossy(stderr);
    let message = message.trim();
    if message.is_empty() {
        DevContainerError::CommandFailed(program)
    } else {
        DevContainerError::EngineFailed(message.to_string())
    }
}

#[async_trait]
impl DockerClient for Docker {
    async fn inspect(&self, id: &String) -> Result<DockerInspect, DevContainerError> {
        // Always try inspect first — avoid pulling unless necessary.
        if let Ok(Some(docker_inspect)) = self.run_inspect(id).await {
            return Ok(docker_inspect);
        }

        // Inspect failed — try pulling and retry.
        self.pull_image(id).await.ok();

        let Some(docker_inspect) = self.run_inspect(id).await? else {
            log::error!("Docker inspect produced no deserializable output");
            return Err(DevContainerError::CommandFailed(self.docker_cli.clone()));
        };
        Ok(docker_inspect)
    }

    async fn get_docker_compose_config(
        &self,
        config_files: &Vec<PathBuf>,
    ) -> Result<Option<DockerComposeConfig>, DevContainerError> {
        let command = self.create_docker_compose_config_command(config_files);
        evaluate_yaml_command(command).await
    }

    async fn docker_compose_build(
        &self,
        config_files: &Vec<PathBuf>,
        project_name: &str,
        services: Option<&Vec<String>>,
        no_cache: bool,
    ) -> Result<(), DevContainerError> {
        let mut command = compose_command(&self.compose_command());
        if !self.is_podman() {
            if self.has_buildx {
                command.env("DOCKER_BUILDKIT", "1");
            } else {
                // Without a usable BuildKit, build through the classic builder so
                // multi-stage `FROM` of locally-built images (the feature content
                // image) resolves from the daemon's image store.
                command.env("DOCKER_BUILDKIT", "0");
                command.env("COMPOSE_DOCKER_CLI_BUILD", "0");
            }
        }
        command.args(&["--project-name", project_name]);
        for docker_compose_file in config_files {
            command.args(&["-f", &docker_compose_file.display().to_string()]);
        }
        command.arg("build");
        if no_cache {
            command.arg("--no-cache");
        }
        if let Some(services) = services {
            command.args(services);
        }

        let description = describe_command(&command);
        let output = run_logged_command(&self.creation_log, &mut command, &description, None)
            .await
            .map_err(|e| {
                log::error!("Error running docker compose up: {e}");
                DevContainerError::CommandFailed(command.get_program().display().to_string())
            })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            log::error!("Non-success status from docker compose up: {}", stderr);
            return Err(DevContainerError::CommandFailed(
                command.get_program().display().to_string(),
            ));
        }

        Ok(())
    }
    async fn run_docker_exec(
        &self,
        container_id: &str,
        remote_folder: &str,
        user: &str,
        env: &HashMap<String, String>,
        inner_command: Command,
        description: Option<&str>,
    ) -> Result<(), DevContainerError> {
        let mut command = Command::new(&self.docker_cli);

        command.args(&["exec", "-w", remote_folder, "-u", user]);

        for (k, v) in env.iter() {
            command.arg("-e");
            let env_declaration = format!("{}={}", k, v);
            command.arg(&env_declaration);
        }

        command.arg(container_id);

        command.arg("sh");

        let inner_program_script = if inner_command.get_args().next().is_none() {
            inner_command.get_program().display().to_string()
        } else {
            command_to_shell_string(&inner_command)
        };
        command.args(&["-c", &inner_program_script]);

        let description = match description {
            Some(description) => description.to_string(),
            None => describe_lifecycle_command(&inner_command),
        };
        let output = run_logged_command(&self.creation_log, &mut command, &description, None)
            .await
            .map_err(|e| {
                log::error!("Error running command {e} in container exec");
                DevContainerError::ContainerNotValid(container_id.to_string())
            })?;
        let std_out = String::from_utf8_lossy(&output.stdout);
        log::debug!("Command output:\n {std_out}");
        if !output.status.success() {
            let std_err = String::from_utf8_lossy(&output.stderr);
            log::error!("Command produced a non-successful output. StdErr: {std_err}");
            return Err(DevContainerError::DevContainerScriptsFailed);
        }

        Ok(())
    }
    async fn copy_directory_into_container(
        &self,
        container_id: &str,
        user: &str,
        local_directory: &Path,
        remote_directory: &str,
    ) -> Result<(), DevContainerError> {
        let failed = |error: String| {
            log::error!("Copying {local_directory:?} into the container failed: {error}");
            DevContainerError::CommandFailed(self.docker_cli.clone())
        };
        let mut prepare = Command::new(&self.docker_cli);
        prepare.args([
            "exec",
            "-u",
            "root",
            container_id,
            "sh",
            "-c",
            r#"mkdir -p "$1" && chown "$2" "$1""#,
            "sh",
            remote_directory,
            user,
        ]);
        let output = prepare
            .output()
            .await
            .map_err(|error| failed(error.to_string()))?;
        if !output.status.success() {
            return Err(failed(String::from_utf8_lossy(&output.stderr).into_owned()));
        }

        let mut extract = Command::new(&self.docker_cli);
        // The contents of a directory that is not empty, such as the one of a
        // volume kept when the container is rebuilt, are the user's.
        extract.args([
            "exec",
            "-i",
            "-u",
            user,
            container_id,
            "sh",
            "-c",
            // The archive would give the folder itself the mode of its root entry.
            r#"if [ -n "$(ls -A "$1")" ]; then cat > /dev/null; else tar -x -C "$1" && chmod 755 "$1"; fi"#,
            "sh",
            remote_directory,
        ]);
        extract
            .stdin(util::command::Stdio::piped())
            .stdout(util::command::Stdio::null())
            .stderr(util::command::Stdio::piped());
        let mut child = extract.spawn().map_err(|error| failed(error.to_string()))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| failed("no input".to_string()))?;
        let mut archive = async_tar::Builder::new(stdin);
        archive.follow_symlinks(false);
        archive
            .append_dir_all(".", local_directory)
            .await
            .map_err(|error| failed(error.to_string()))?;
        archive
            .into_inner()
            .await
            .map_err(|error| failed(error.to_string()))?;
        let output = child
            .output()
            .await
            .map_err(|error| failed(error.to_string()))?;
        if !output.status.success() {
            return Err(failed(String::from_utf8_lossy(&output.stderr).into_owned()));
        }
        Ok(())
    }
    async fn copy_directory_from_container(
        &self,
        container_id: &str,
        remote_directory: &str,
        local_directory: &Path,
    ) -> Result<(), DevContainerError> {
        let failed = |error: String| {
            log::error!("Copying {remote_directory} out of the container failed: {error}");
            DevContainerError::CommandFailed(self.docker_cli.clone())
        };
        // Commands can only run in a container that is running.
        let output = Command::new(&self.docker_cli)
            .args(["start", container_id])
            .output()
            .await
            .map_err(|error| failed(error.to_string()))?;
        if !output.status.success() {
            return Err(failed(String::from_utf8_lossy(&output.stderr).into_owned()));
        }

        let mut archive = Command::new(&self.docker_cli);
        archive.args([
            "exec",
            "-u",
            "root",
            container_id,
            "sh",
            "-c",
            // The files git ignores, such as build outputs, are not needed to
            // build the container and can be large.
            r#"cd "$1" || exit
if git -c safe.directory='*' rev-parse >/dev/null 2>&1; then
    {
        git -c safe.directory='*' rev-parse --git-dir
        git -c safe.directory='*' -c core.quotePath=false ls-files --cached --others --exclude-standard
    } |
        while IFS= read -r file; do { [ -e "$file" ] || [ -L "$file" ]; } && printf '%s\n' "$file"; done |
        tar -c -T -
else
    tar -c .
fi"#,
            "sh",
            remote_directory,
        ]);
        archive
            .stdin(util::command::Stdio::null())
            .stdout(util::command::Stdio::piped())
            .stderr(util::command::Stdio::piped());
        let mut child = archive.spawn().map_err(|error| failed(error.to_string()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| failed("no output".to_string()))?;

        // Files removed in the container are removed here too, and the copy
        // here stays whole if the copy fails.
        let mut staging_name = local_directory
            .file_name()
            .map(|name| name.to_os_string())
            .unwrap_or_default();
        staging_name.push(".copying");
        let staging_directory = local_directory.with_file_name(staging_name);
        if staging_directory.exists() {
            std::fs::remove_dir_all(&staging_directory)
                .map_err(|error| failed(error.to_string()))?;
        }
        std::fs::create_dir_all(&staging_directory).map_err(|error| failed(error.to_string()))?;
        let unpacked = async_tar::Archive::new(stdout)
            .unpack(&staging_directory)
            .await
            .map_err(|error| failed(error.to_string()));
        let output = child
            .output()
            .await
            .map_err(|error| failed(error.to_string()));
        let copied = unpacked.and_then(|()| {
            let output = output?;
            if output.status.success() {
                Ok(())
            } else {
                Err(failed(String::from_utf8_lossy(&output.stderr).into_owned()))
            }
        });
        if let Err(error) = copied {
            std::fs::remove_dir_all(&staging_directory).log_err();
            return Err(error);
        }
        std::fs::remove_dir_all(local_directory).map_err(|error| failed(error.to_string()))?;
        std::fs::rename(&staging_directory, local_directory)
            .map_err(|error| failed(error.to_string()))?;
        Ok(())
    }
    async fn probe_user_environment(
        &self,
        container_id: &str,
        user: &str,
        probe: UserEnvProbe,
    ) -> Result<HashMap<String, String>, DevContainerError> {
        let shell_flags = match probe {
            UserEnvProbe::None => return Ok(HashMap::new()),
            UserEnvProbe::InteractiveShell => "-ic",
            UserEnvProbe::LoginShell => "-lc",
            UserEnvProbe::LoginInteractiveShell => "-lic",
        };
        // Startup files may print anything, so the environment is delimited.
        let script = format!(
            r#"shell=$(getent passwd "$(id -un)" 2>/dev/null | cut -d: -f7)
[ -x "$shell" ] || shell=/bin/sh
export {CONTAINER_PATH_VARIABLE}="$PATH"
exec "$shell" {shell_flags} 'echo {USER_ENVIRONMENT_MARKER}; cat /proc/self/environ; echo {USER_ENVIRONMENT_MARKER}'"#
        );
        let mut command = Command::new(&self.docker_cli);
        command.args(&["exec", "-u", user, container_id, "sh", "-c", &script]);

        let output = command.output().await.map_err(|e| {
            log::error!("Error probing the user environment: {e}");
            DevContainerError::ContainerNotValid(container_id.to_string())
        })?;
        let mut environment = parse_user_environment(&output.stdout);
        // The startup files of the shell may set `PATH` anew, and lose the
        // directories that the image or the configuration added to it.
        let container_path = environment.remove(CONTAINER_PATH_VARIABLE);
        if let Some((path, container_path)) = environment.get_mut("PATH").zip(container_path) {
            *path = merge_paths(path, &container_path, user == "root" || user == "0");
        }
        Ok(environment)
    }
    async fn run_script_in_container(
        &self,
        container_id: &str,
        user: &str,
        script: &str,
    ) -> Result<String, DevContainerError> {
        let mut command = Command::new(&self.docker_cli);
        command.args(&["exec", "-u", user, container_id, "sh", "-c", script]);

        let output = command.output().await.map_err(|e| {
            log::error!("Error running a script in the container: {e}");
            DevContainerError::ContainerNotValid(container_id.to_string())
        })?;
        if !output.status.success() {
            log::error!(
                "A script failed in the container: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            return Err(DevContainerError::ContainerNotValid(
                container_id.to_string(),
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }
    async fn start_container(&self, id: &str) -> Result<(), DevContainerError> {
        let mut command = Command::new(&self.docker_cli);

        command.args(&["start", id]);

        let output = command.output().await.map_err(|e| {
            log::error!("Error running docker start: {e}");
            DevContainerError::CommandFailed(command.get_program().display().to_string())
        })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            log::error!("Non-success status from docker start: {stderr}");
            return Err(engine_failure(
                command.get_program().display().to_string(),
                &output.stderr,
            ));
        }

        Ok(())
    }

    async fn remove_container(&self, id: &str) -> Result<(), DevContainerError> {
        let mut command = Command::new(&self.docker_cli);

        command.args(&["rm", "-f", id]);

        let output = command.output().await.map_err(|e| {
            log::error!("Error removing container: {e}");
            DevContainerError::CommandFailed(command.get_program().display().to_string())
        })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            log::error!("Non-success status from container removal: {stderr}");
            return Err(engine_failure(
                command.get_program().display().to_string(),
                &output.stderr,
            ));
        }

        Ok(())
    }

    async fn find_process_by_filters(
        &self,
        filters: Vec<String>,
    ) -> Result<Option<DockerPs>, DevContainerError> {
        let mut command = self.create_docker_query_containers(filters);
        let output = command.output().await.map_err(|e| {
            log::error!("Error running command {:?}: {e}", command);
            DevContainerError::CommandFailed(command.get_program().display().to_string())
        })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            log::error!("Non-success status from docker ps: {stderr}");
            return Err(engine_failure(
                command.get_program().display().to_string(),
                &output.stderr,
            ));
        }
        let raw = String::from_utf8_lossy(&output.stdout);
        parse_find_process_output(self.kind, &raw).map_err(|e| {
            // Preserve the dedicated multi-match error; log and re-wrap other parse failures.
            if let DevContainerError::MultipleMatchingContainers(_) = &e {
                e
            } else {
                log::error!("Error parsing docker ps output: {e}");
                DevContainerError::CommandFailed(command.get_program().display().to_string())
            }
        })
    }

    fn docker_cli(&self) -> String {
        self.docker_cli.clone()
    }

    fn compose_command(&self) -> Vec<String> {
        match &self.standalone_compose {
            Some(program) => vec![program.clone()],
            None => vec![self.docker_cli.clone(), "compose".to_string()],
        }
    }

    fn supports_compose_buildkit(&self) -> bool {
        self.has_buildx
    }

    fn engine_kind(&self) -> EngineKind {
        self.kind
    }

    async fn supports_gpu(&self) -> bool {
        let mut command = Command::new(&self.docker_cli);
        command.args(["info", "--format", "{{.Runtimes.nvidia}}"]);
        match command.output().await {
            Ok(output) => {
                String::from_utf8_lossy(&output.stdout).contains("nvidia-container-runtime")
            }
            Err(error) => {
                log::warn!("Failed to ask the container engine about GPUs: {error}");
                false
            }
        }
    }

    async fn labels_with_selinux(&self) -> bool {
        if !self.is_podman() {
            return false;
        }
        let mut command = Command::new(&self.docker_cli);
        command.args(["info", "--format", "{{.Host.Security.SELinuxEnabled}}"]);
        match command.output().await {
            Ok(output) => String::from_utf8_lossy(&output.stdout).trim() == "true",
            Err(error) => {
                log::warn!("Failed to ask the container engine about SELinux: {error}");
                false
            }
        }
    }
}

/// Parses output of `docker ps -a --format={{ json . }}`. When a single
/// container matches the label filters, docker emits one JSON object; when
/// multiple match, it emits newline-delimited JSON (one object per line).
///
/// Returns `Ok(None)` for no matches, `Ok(Some(_))` for exactly one match,
/// and `DevContainerError::MultipleMatchingContainers` for ≥2 matches — the
/// spec expects identifying labels to be unique per project, so the caller
/// can't silently pick one.
/// The output of `inspect`: a single object when Zed asks for one with a Go
/// template, and a list of objects otherwise.
#[derive(Deserialize)]
#[serde(untagged)]
enum InspectOutput {
    List(Vec<DockerInspect>),
    Single(DockerInspect),
}

impl InspectOutput {
    fn into_inspect(self) -> Option<DockerInspect> {
        match self {
            Self::List(inspects) => inspects.into_iter().next(),
            Self::Single(inspect) => Some(inspect),
        }
    }
}

/// The user and the folder to open a container with, when it is attached to
/// rather than created from a dev container configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AttachTarget {
    pub(crate) remote_user: String,
    /// None when the container has no folder worth opening, like its root.
    pub(crate) workspace_folder: Option<String>,
    pub(crate) container_environment: HashMap<String, String>,
}

fn parse_attach_target(inspect_output: &str) -> Result<AttachTarget, DevContainerError> {
    let invalid = |reason: String| {
        DevContainerError::CommandFailed(format!(
            "failed to read the container to attach to: {reason}"
        ))
    };
    let inspect: serde_json_lenient::Value =
        serde_json_lenient::from_str(inspect_output).map_err(|error| invalid(error.to_string()))?;
    let container = match &inspect {
        serde_json_lenient::Value::Array(containers) => containers
            .first()
            .ok_or_else(|| invalid("no such container".to_string()))?,
        container => container,
    };
    let config = &container["Config"];
    let text = |value: &serde_json_lenient::Value| {
        value
            .as_str()
            .filter(|text| !text.is_empty())
            .map(String::from)
    };
    let label = |name: &str| text(&config["Labels"][name]);

    // A container created as a dev container is opened like one: as the
    // `remoteUser` of its metadata, in the folder its project is mounted at.
    let metadata_user = label("devcontainer.metadata")
        .and_then(|metadata| {
            serde_json_lenient::from_str::<serde_json_lenient::Value>(&metadata).ok()
        })
        .and_then(|metadata| {
            let entries = match metadata {
                serde_json_lenient::Value::Array(entries) => entries,
                entry => vec![entry],
            };
            entries
                .iter()
                .rev()
                .find_map(|entry| text(&entry["remoteUser"]))
        });
    let image_user = text(&config["User"])
        .and_then(|user| user.split(':').next().map(String::from))
        .filter(|user| !user.is_empty());
    let project_mount = label("devcontainer.local_folder").and_then(|local_folder| {
        container["Mounts"].as_array()?.iter().find_map(|mount| {
            (mount["Source"].as_str() == Some(local_folder.as_str()))
                .then(|| text(&mount["Destination"]))
                .flatten()
        })
    });

    Ok(AttachTarget {
        remote_user: metadata_user
            .or(image_user)
            .unwrap_or_else(|| "root".to_string()),
        workspace_folder: project_mount
            .or_else(|| text(&config["WorkingDir"]).filter(|working_dir| working_dir != "/")),
        container_environment: config["Env"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|variable| variable.as_str()?.split_once('='))
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect(),
    })
}

fn parse_volume_names(output: &str) -> Vec<String> {
    let is_anonymous =
        |name: &str| name.len() == 64 && name.bytes().all(|byte| byte.is_ascii_hexdigit());
    output
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty() && !is_anonymous(name))
        .map(String::from)
        .collect()
}

/// Marks the container created to explore a volume, with the name of the
/// volume.
const EXPLORED_VOLUME_LABEL: &str = "zed.explored_volume";

/// The image of the container a volume is explored in, which has the usual
/// tools of a dev container.
const EXPLORED_VOLUME_IMAGE: &str = "mcr.microsoft.com/devcontainers/base:debian";

/// A running container, as the engine lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunningContainer {
    pub id: String,
    pub name: String,
    pub image: String,
}

/// A container that was created from a dev container configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DevContainerSummary {
    pub id: String,
    pub name: String,
    pub image: String,
    pub running: bool,
    /// The folder of the project the container was created for, on the
    /// machine that runs it.
    pub local_folder: String,
    pub config_file: Option<String>,
}

/// The dev containers among the containers that `inspect` reports, one JSON
/// object per line or all of them in an array.
fn parse_dev_containers(raw: &str) -> Result<Vec<DevContainerSummary>, DevContainerError> {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Inspected {
        id: String,
        #[serde(default)]
        name: String,
        state: Option<InspectedState>,
        config: InspectedConfig,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct InspectedState {
        #[serde(default)]
        running: bool,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct InspectedConfig {
        #[serde(default)]
        image: String,
        #[serde(default)]
        labels: Option<HashMap<String, String>>,
    }

    let raw = raw.trim();
    let inspected: Vec<Inspected> = if raw.starts_with('[') {
        serde_json_lenient::from_str(raw).map_err(|error| {
            log::error!("Unable to read the inspected containers: {error}");
            DevContainerError::CommandFailed("inspect".to_string())
        })?
    } else {
        raw.lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(|line| {
                serde_json_lenient::from_str(line).map_err(|error| {
                    log::error!("Unable to read an inspected container: {error}");
                    DevContainerError::CommandFailed("inspect".to_string())
                })
            })
            .collect::<Result<_, _>>()?
    };
    Ok(inspected
        .into_iter()
        .filter_map(|container| {
            let mut labels = container.config.labels.unwrap_or_default();
            let local_folder = labels.remove("devcontainer.local_folder")?;
            Some(DevContainerSummary {
                id: container.id,
                name: container.name.trim_start_matches('/').to_string(),
                image: container.config.image,
                running: container.state.is_some_and(|state| state.running),
                local_folder,
                config_file: labels.remove("devcontainer.config_file"),
            })
        })
        .collect())
}

fn parse_running_containers(
    kind: EngineKind,
    raw: &str,
) -> Result<Vec<RunningContainer>, DevContainerError> {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Listed {
        #[serde(alias = "ID")]
        id: String,
        #[serde(default)]
        image: String,
        #[serde(default)]
        names: ListedNames,
    }

    // Docker joins the names of a container with commas, Podman lists them.
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum ListedNames {
        Joined(String),
        Listed(Vec<String>),
    }

    impl Default for ListedNames {
        fn default() -> Self {
            Self::Listed(Vec::new())
        }
    }

    if kind == EngineKind::Wslc {
        return Ok(raw
            .lines()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(|id| RunningContainer {
                id: id.to_string(),
                name: id.to_string(),
                image: String::new(),
            })
            .collect());
    }
    serde_json_lenient::Deserializer::from_str(raw)
        .into_iter::<Listed>()
        .map(|listed| {
            let listed = listed.map_err(|error| {
                DevContainerError::CommandFailed(format!(
                    "failed to parse the list of running containers: {error}"
                ))
            })?;
            let name = match listed.names {
                ListedNames::Joined(names) => names.split(',').next().map(String::from),
                ListedNames::Listed(names) => names.into_iter().next(),
            }
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| listed.id.clone());
            Ok(RunningContainer {
                id: listed.id,
                name,
                image: listed.image,
            })
        })
        .collect()
}

/// wslc formats `ps` output only as a table or as JSON whose shape is its
/// own, so Zed asks it for bare container IDs, one per line.
fn parse_find_process_output(
    kind: EngineKind,
    raw: &str,
) -> Result<Option<DockerPs>, DevContainerError> {
    if raw.trim().is_empty() {
        return Ok(None);
    }
    let containers: Vec<DockerPs> = if kind == EngineKind::Wslc {
        raw.lines()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(|id| DockerPs { id: id.to_string() })
            .collect()
    } else {
        serde_json_lenient::Deserializer::from_str(raw)
            .into_iter::<DockerPs>()
            .collect::<Result<_, _>>()
            .map_err(|e| {
                DevContainerError::CommandFailed(format!("failed to parse docker ps output: {e}"))
            })?
    };
    match containers.len() {
        0 => Ok(None),
        1 => Ok(containers.into_iter().next()),
        _ => Err(DevContainerError::MultipleMatchingContainers(
            containers.into_iter().map(|c| c.id).collect(),
        )),
    }
}

#[async_trait]
pub(crate) trait DockerClient: Send + Sync {
    async fn inspect(&self, id: &String) -> Result<DockerInspect, DevContainerError>;
    async fn get_docker_compose_config(
        &self,
        config_files: &Vec<PathBuf>,
    ) -> Result<Option<DockerComposeConfig>, DevContainerError>;
    async fn docker_compose_build(
        &self,
        config_files: &Vec<PathBuf>,
        project_name: &str,
        services: Option<&Vec<String>>,
        no_cache: bool,
    ) -> Result<(), DevContainerError>;
    async fn run_docker_exec(
        &self,
        container_id: &str,
        remote_folder: &str,
        user: &str,
        env: &HashMap<String, String>,
        inner_command: Command,
        description: Option<&str>,
    ) -> Result<(), DevContainerError>;
    /// Copies the contents of a directory of this machine into an empty
    /// directory of the container, which `user` then owns. A directory that
    /// already has contents is left as it is.
    async fn copy_directory_into_container(
        &self,
        container_id: &str,
        user: &str,
        local_directory: &Path,
        remote_directory: &str,
    ) -> Result<(), DevContainerError>;
    /// Replaces the contents of a directory of this machine with the files of
    /// a directory of the container, leaving out the ones git ignores.
    async fn copy_directory_from_container(
        &self,
        container_id: &str,
        remote_directory: &str,
        local_directory: &Path,
    ) -> Result<(), DevContainerError>;
    /// The environment the shell of `user` sets up in the container, which is
    /// where tools installed for that user are put on the `PATH`.
    async fn probe_user_environment(
        &self,
        container_id: &str,
        user: &str,
        probe: UserEnvProbe,
    ) -> Result<HashMap<String, String>, DevContainerError>;
    /// Runs a script of Zed's own in the container and returns what it
    /// prints. Unlike the commands of the configuration, it is not logged.
    async fn run_script_in_container(
        &self,
        container_id: &str,
        user: &str,
        script: &str,
    ) -> Result<String, DevContainerError>;
    async fn start_container(&self, id: &str) -> Result<(), DevContainerError>;
    async fn remove_container(&self, id: &str) -> Result<(), DevContainerError>;
    async fn find_process_by_filters(
        &self,
        filters: Vec<String>,
    ) -> Result<Option<DockerPs>, DevContainerError>;
    fn supports_compose_buildkit(&self) -> bool;
    fn engine_kind(&self) -> EngineKind;
    /// Whether containers can be given the GPUs of the machine.
    async fn supports_gpu(&self) -> bool;
    /// Whether the engine labels the files of containers for SELinux.
    async fn labels_with_selinux(&self) -> bool;
    /// This operates as an escape hatch for more custom uses of the docker API.
    /// See DevContainerManifest::create_docker_build as an example
    fn docker_cli(&self) -> String;
    /// The program that runs Docker Compose, followed by the arguments that
    /// select Compose when it is a command of the engine.
    fn compose_command(&self) -> Vec<String>;
}

/// How a lifecycle command is shown in the creation log: one written as a
/// string is run by a shell, and is shown as it is written.
pub(crate) fn describe_lifecycle_command(command: &Command) -> String {
    let arguments: Vec<_> = command.get_args().collect();
    match arguments.as_slice() {
        [] => command.get_program().display().to_string(),
        [flag, script] if *flag == "-c" => script.to_string_lossy().into_owned(),
        _ => command_to_shell_string(command),
    }
}

/// Starts a Docker Compose invocation from what `DockerClient::compose_command`
/// returned.
pub(crate) fn compose_command(program_and_arguments: &[String]) -> Command {
    let (program, arguments) = match program_and_arguments.split_first() {
        Some((program, arguments)) => (program.as_str(), arguments),
        None => ("docker", [].as_slice()),
    };
    let mut command = Command::new(program);
    command.args(arguments);
    command
}

const USER_ENVIRONMENT_MARKER: &str = "zed-user-environment-73c1f6c2";

/// The variable the probing script keeps the `PATH` of the container in.
const CONTAINER_PATH_VARIABLE: &str = "ZED_CONTAINER_PATH";

/// The `PATH` of the shell of the user, with the directories of the `PATH`
/// of the container it lacks, each placed after the directory that precedes
/// it in the container. Those of the administrator are only added for `root`.
fn merge_paths(shell_path: &str, container_path: &str, is_root: bool) -> String {
    let mut merged = shell_path.split(':').collect::<Vec<_>>();
    let mut insert_at = 0;
    for directory in container_path.split(':') {
        if let Some(position) = merged.iter().position(|existing| *existing == directory) {
            insert_at = position + 1;
        } else if is_root || !directory.split('/').any(|component| component == "sbin") {
            merged.insert(insert_at, directory);
            insert_at += 1;
        }
    }
    merged.join(":")
}

/// Reads the output of the script run by `probe_user_environment`.
fn parse_user_environment(output: &[u8]) -> HashMap<String, String> {
    let output = String::from_utf8_lossy(output);
    let marker = format!("{USER_ENVIRONMENT_MARKER}\n");
    let Some((_, environment)) = output.split_once(&marker) else {
        return HashMap::new();
    };
    let Some((environment, _)) = environment.rsplit_once(&marker) else {
        return HashMap::new();
    };
    environment
        .split('\0')
        .filter_map(|variable| variable.split_once('='))
        // These describe the probing shell itself, not the user's setup.
        .filter(|(name, _)| !matches!(*name, "PWD" | "OLDPWD" | "SHLVL" | "_"))
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
}

fn deserialize_environment<'de, D>(
    deserializer: D,
) -> Result<Option<HashMap<String, String>>, D::Error>
where
    D: Deserializer<'de>,
{
    let Some(value) = Option::<serde_json_lenient::Value>::deserialize(deserializer)? else {
        return Ok(None);
    };

    match value {
        serde_json_lenient::Value::Object(object) => Ok(Some(
            object
                .into_iter()
                .filter_map(|(key, value)| match value {
                    serde_json_lenient::Value::Null => None,
                    serde_json_lenient::Value::String(value) => Some((key, value)),
                    other => Some((key, other.to_string())),
                })
                .collect(),
        )),
        serde_json_lenient::Value::Array(values) => Ok(Some(
            values
                .into_iter()
                .filter_map(|value| {
                    let value = value.as_str()?;
                    let (key, value) = value.split_once('=').unwrap_or((value, ""));
                    Some((key.to_string(), value.to_string()))
                })
                .collect(),
        )),
        _ => Ok(None),
    }
}

fn deserialize_labels<'de, D>(deserializer: D) -> Result<Option<HashMap<String, String>>, D::Error>
where
    D: Deserializer<'de>,
{
    struct LabelsVisitor;

    impl<'de> de::Visitor<'de> for LabelsVisitor {
        type Value = Option<HashMap<String, String>>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("a sequence of strings or a map of string key-value pairs")
        }

        fn visit_seq<A>(self, seq: A) -> Result<Self::Value, A::Error>
        where
            A: de::SeqAccess<'de>,
        {
            let values = Vec::<String>::deserialize(de::value::SeqAccessDeserializer::new(seq))?;

            Ok(Some(
                values
                    .iter()
                    .filter_map(|v| {
                        let (key, value) = v.split_once('=')?;
                        Some((key.to_string(), value.to_string()))
                    })
                    .collect(),
            ))
        }

        fn visit_map<M>(self, map: M) -> Result<Self::Value, M::Error>
        where
            M: de::MapAccess<'de>,
        {
            HashMap::<String, String>::deserialize(de::value::MapAccessDeserializer::new(map))
                .map(|v| Some(v))
        }

        fn visit_none<E>(self) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(None)
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(None)
        }
    }

    deserializer.deserialize_any(LabelsVisitor)
}

fn deserialize_compose_volumes<'de, D>(deserializer: D) -> Result<Vec<MountDefinition>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum VolumeItem {
        Object(MountDefinition),
        String(String),
    }

    let items = Vec::<VolumeItem>::deserialize(deserializer)?;
    items
        .into_iter()
        .map(|item| match item {
            VolumeItem::Object(mount) => Ok(mount),
            VolumeItem::String(s) => parse_compose_volume_string(&s)
                .ok_or_else(|| de::Error::custom(format!("invalid volume string: {s}"))),
        })
        .collect()
}

/// Parses Docker Compose short volume syntax: `[SOURCE:]TARGET[:MODE]`.
/// A leading drive letter (e.g. `C:`) on the source is treated as part of the
/// path rather than as a source/target separator.
fn parse_compose_volume_string(s: &str) -> Option<MountDefinition> {
    let bytes = s.as_bytes();

    // Find the colon that separates source from target, skipping a possible
    // Windows drive-letter prefix (single ASCII letter followed by `:`).
    let separator_start = if bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && bytes.get(2).map_or(false, |&b| b == b'/' || b == b'\\')
    {
        // Skip past the drive letter prefix (e.g. "C:\")
        3
    } else {
        0
    };

    if let Some(colon_pos) = s[separator_start..].find(':') {
        let colon_pos = colon_pos + separator_start;
        let source = &s[..colon_pos];

        let rest = &s[colon_pos + 1..];

        // `rest` may itself start with a Windows drive letter, so skip past
        // that before looking for a second colon that would delimit the mode.
        let mode_search_start = if rest.len() >= 2
            && rest.as_bytes()[0].is_ascii_alphabetic()
            && rest.as_bytes()[1] == b':'
        {
            2
        } else {
            0
        };

        let (target, _mode) = if let Some(pos) = rest[mode_search_start..].find(':') {
            let pos = pos + mode_search_start;
            (&rest[..pos], Some(&rest[pos + 1..]))
        } else {
            (rest, None)
        };

        if target.is_empty() {
            return None;
        }

        Some(MountDefinition {
            source: Some(source.to_string()),
            target: target.to_string(),
            mount_type: None,
            ..Default::default()
        })
    } else {
        // No colon at all — anonymous volume with only a target path
        if s.is_empty() {
            return None;
        }
        Some(MountDefinition {
            source: None,
            target: s.to_string(),
            mount_type: None,
            ..Default::default()
        })
    }
}

fn deserialize_compose_top_level_volumes<'de, D>(
    deserializer: D,
) -> Result<HashMap<String, DockerComposeVolume>, D::Error>
where
    D: Deserializer<'de>,
{
    let map: HashMap<String, Option<DockerComposeVolume>> = HashMap::deserialize(deserializer)?;
    Ok(map
        .into_iter()
        .map(|(key, value)| (key, value.unwrap_or_default()))
        .collect())
}

fn deserialize_nullable_vec<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<Vec<T>>::deserialize(deserializer).map(|opt| opt.unwrap_or_default())
}

/// Podman reported the entrypoint of a container as one string until
/// version 5.
fn deserialize_entrypoint<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Entrypoint {
        List(Vec<String>),
        Single(String),
    }

    Ok(match Option::<Entrypoint>::deserialize(deserializer)? {
        Some(Entrypoint::List(entrypoint)) => entrypoint,
        Some(Entrypoint::Single(entrypoint)) if !entrypoint.is_empty() => vec![entrypoint],
        Some(Entrypoint::Single(_)) | None => Vec::new(),
    })
}

fn deserialize_nullable_labels<'de, D>(deserializer: D) -> Result<DockerConfigLabels, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<DockerConfigLabels>::deserialize(deserializer).map(|opt| opt.unwrap_or_default())
}

fn deserialize_metadata<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<HashMap<String, serde_json_lenient::Value>>>, D::Error>
where
    D: Deserializer<'de>,
{
    let s: Option<String> = Option::deserialize(deserializer)?;
    match s {
        Some(json_string) => {
            // The devcontainer metadata label can be either a JSON array (e.g. from
            // image-based devcontainers) or a single JSON object (e.g. from
            // docker-compose-based devcontainers created by the devcontainer CLI).
            // Handle both formats.
            let parsed: Vec<HashMap<String, serde_json_lenient::Value>> =
                serde_json_lenient::from_str(&json_string).or_else(|_| {
                    let single: HashMap<String, serde_json_lenient::Value> =
                        serde_json_lenient::from_str(&json_string).map_err(|e| {
                            log::error!("Error deserializing metadata: {e}");
                            serde::de::Error::custom(e)
                        })?;
                    Ok(vec![single])
                })?;
            Ok(Some(parsed))
        }
        None => Ok(None),
    }
}

#[cfg(test)]
mod test {
    use std::{
        collections::HashMap,
        ffi::OsStr,
        process::{ExitStatus, Output},
    };

    use crate::{
        command_json::deserialize_json_output,
        devcontainer_api::DevContainerError,
        devcontainer_json::MountDefinition,
        docker::{
            AttachTarget, DevContainerSummary, Docker, DockerClient, DockerComposeConfig,
            DockerComposeService, DockerComposeServicePort, DockerComposeVolume, DockerInspect,
            DockerPs, EngineKind, InspectOutput, RunningContainer, parse_attach_target,
            parse_dev_containers, parse_find_process_output, parse_running_containers,
            parse_volume_names,
        },
    };
    #[cfg(not(target_os = "windows"))]
    use util::command::Command;

    #[test]
    fn identifies_the_engine_from_its_version_output() {
        for (cli, version_output, expected) in [
            (
                "docker",
                "Docker version 27.3.1, build ce12230",
                EngineKind::Docker,
            ),
            ("podman", "podman version 5.2.2", EngineKind::Podman),
            // The `podman-docker` package installs Podman under Docker's name.
            ("docker", "podman version 4.9.3", EngineKind::Podman),
            (
                "/opt/tools/container-engine",
                "podman.exe version 5.4.0",
                EngineKind::Podman,
            ),
            ("wslc.exe", "wslc version 2.9.3.0", EngineKind::Wslc),
            // Without version output, the name of the binary is all there is to go on.
            ("/usr/local/bin/podman", "", EngineKind::Podman),
            (r"C:\Program Files\WSL\wslc.exe", "", EngineKind::Wslc),
            ("nerdctl", "", EngineKind::Docker),
        ] {
            assert_eq!(
                EngineKind::detect(cli, version_output),
                expected,
                "{cli}: {version_output}"
            );
        }
    }

    #[test]
    fn the_chosen_compose_program_replaces_the_compose_command_of_the_engine() {
        let podman = futures::executor::block_on(Docker::new("podman", Some(false)));
        assert_eq!(podman.compose_command(), ["podman", "compose"]);

        let podman = podman.with_compose_program(None);
        assert_eq!(podman.compose_command(), ["podman", "compose"]);

        let podman = podman.with_compose_program(Some("/opt/bin/podman-compose".to_string()));
        assert_eq!(podman.compose_command(), ["/opt/bin/podman-compose"]);
    }

    #[test]
    fn use_buildkit_setting_overrides_buildx_detection() {
        // `Some(_)` short-circuits the `buildx version` probe, so these run
        // without invoking docker.
        let forced_off = futures::executor::block_on(Docker::new("docker", Some(false)));
        assert!(
            !forced_off.supports_compose_buildkit(),
            "use_buildkit=false must force the classic builder"
        );

        let forced_on = futures::executor::block_on(Docker::new("docker", Some(true)));
        assert!(
            forced_on.supports_compose_buildkit(),
            "use_buildkit=true must enable BuildKit"
        );

        // podman never supports the BuildKit/buildx path, regardless of the setting.
        let podman = futures::executor::block_on(Docker::new("podman", Some(true)));
        assert!(!podman.supports_compose_buildkit());
    }

    #[test]
    fn should_parse_simple_env_var() {
        let config = super::DockerInspectConfig {
            labels: super::DockerConfigLabels { metadata: None },
            image_user: None,
            env: vec!["KEY=value".to_string()],
            entrypoint: Vec::new(),
            cmd: Vec::new(),
        };

        let map = config.env_as_map().unwrap();
        assert_eq!(map.get("KEY").unwrap(), "value");
    }

    #[test]
    fn should_parse_env_var_with_equals_in_value() {
        let config = super::DockerInspectConfig {
            labels: super::DockerConfigLabels { metadata: None },
            image_user: None,
            env: vec!["COMPLEX=key=val other>=1.0".to_string()],
            entrypoint: Vec::new(),
            cmd: Vec::new(),
        };

        let map = config.env_as_map().unwrap();
        assert_eq!(map.get("COMPLEX").unwrap(), "key=val other>=1.0");
    }

    #[test]
    fn should_parse_database_url_with_equals_in_query_string() {
        let config = super::DockerInspectConfig {
            labels: super::DockerConfigLabels { metadata: None },
            image_user: None,
            env: vec![
                "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_string(),
                "TEST_DATABASE_URL=postgres://postgres:postgres@db:5432/mydb?sslmode=disable"
                    .to_string(),
            ],
            entrypoint: Vec::new(),
            cmd: Vec::new(),
        };

        let map = config.env_as_map().unwrap();
        assert_eq!(
            map.get("TEST_DATABASE_URL").unwrap(),
            "postgres://postgres:postgres@db:5432/mydb?sslmode=disable"
        );
    }

    #[test]
    fn should_skip_env_var_without_equals() {
        let config = super::DockerInspectConfig {
            labels: super::DockerConfigLabels { metadata: None },
            image_user: None,
            env: vec![
                "VALID_KEY=valid_value".to_string(),
                "NO_EQUALS_VAR".to_string(),
                "ANOTHER_VALID=value".to_string(),
            ],
            entrypoint: Vec::new(),
            cmd: Vec::new(),
        };

        let map = config.env_as_map().unwrap();
        assert_eq!(map.len(), 2);
        assert_eq!(map.get("VALID_KEY").unwrap(), "valid_value");
        assert_eq!(map.get("ANOTHER_VALID").unwrap(), "value");
        assert!(!map.contains_key("NO_EQUALS_VAR"));
    }

    #[test]
    fn should_parse_simple_label() {
        let json = r#"{"volumes": [], "labels": ["com.example.key=value"]}"#;
        let service: DockerComposeService = serde_json_lenient::from_str(json).unwrap();
        let labels = service.labels.unwrap();
        assert_eq!(labels.get("com.example.key").unwrap(), "value");
    }

    #[test]
    fn should_parse_label_with_equals_in_value() {
        let json = r#"{"volumes": [], "labels": ["com.example.key=value=with=equals"]}"#;
        let service: DockerComposeService = serde_json_lenient::from_str(json).unwrap();
        let labels = service.labels.unwrap();
        assert_eq!(labels.get("com.example.key").unwrap(), "value=with=equals");
    }

    #[test]
    fn should_create_docker_inspect_command() {
        let docker = Docker {
            kind: EngineKind::Docker,
            standalone_compose: None,
            docker_cli: "docker".to_string(),
            has_buildx: false,
            creation_log: Default::default(),
        };
        let given_id = "given_docker_id";

        let command = docker.create_docker_inspect(given_id);

        assert_eq!(
            command.get_args().collect::<Vec<&OsStr>>(),
            vec![
                OsStr::new("inspect"),
                OsStr::new("--format={{json . }}"),
                OsStr::new(given_id)
            ]
        )
    }

    #[test]
    fn offers_the_named_volumes_of_the_engine() {
        assert_eq!(
            parse_volume_names(concat!(
                "project-data\r\n",
                // Anonymous volumes are named after a random identifier.
                "4f1c0a5e9b8d7c6f5e4d3c2b1a0f9e8d7c6b5a4f3e2d1c0b9a8f7e6d5c4b3a2f\r\n",
                "monorepo\r\n",
                "\r\n",
            )),
            ["project-data", "monorepo"]
        );
    }

    #[test]
    fn lists_the_running_containers_of_each_engine() {
        let docker = Docker {
            kind: EngineKind::Docker,
            standalone_compose: None,
            docker_cli: "docker".to_string(),
            has_buildx: false,
            creation_log: Default::default(),
        };
        assert_eq!(
            docker
                .create_docker_list_running_containers()
                .get_args()
                .collect::<Vec<&OsStr>>(),
            ["ps", "--format={{ json . }}"]
        );
        let wslc = Docker {
            kind: EngineKind::Wslc,
            standalone_compose: None,
            docker_cli: "wslc".to_string(),
            has_buildx: false,
            creation_log: Default::default(),
        };
        assert_eq!(
            wslc.create_docker_list_running_containers()
                .get_args()
                .collect::<Vec<&OsStr>>(),
            ["ps", "-q"]
        );

        let container = |id: &str, name: &str, image: &str| RunningContainer {
            id: id.to_string(),
            name: name.to_string(),
            image: image.to_string(),
        };
        assert_eq!(
            parse_running_containers(
                EngineKind::Docker,
                concat!(
                    r#"{"ID":"abc123","Image":"node:20","Names":"web","State":"running"}"#,
                    "\n",
                    r#"{"ID":"def456","Image":"postgres:16","Names":"db,project-db-1"}"#,
                    "\n",
                ),
            )
            .unwrap(),
            [
                container("abc123", "web", "node:20"),
                container("def456", "db", "postgres:16"),
            ]
        );
        assert_eq!(
            parse_running_containers(
                EngineKind::Podman,
                r#"{"Id":"0123","Image":"docker.io/library/redis:7","Names":["cache"]}"#,
            )
            .unwrap(),
            [container("0123", "cache", "docker.io/library/redis:7")]
        );
        assert_eq!(
            parse_running_containers(EngineKind::Wslc, "0123abcd\r\n").unwrap(),
            [container("0123abcd", "0123abcd", "")]
        );
        assert_eq!(
            parse_running_containers(EngineKind::Docker, "\n").unwrap(),
            []
        );
    }

    #[test]
    fn removes_a_volume_and_the_container_it_was_explored_in() {
        let docker = Docker {
            kind: EngineKind::Docker,
            standalone_compose: None,
            docker_cli: "docker".to_string(),
            has_buildx: false,
            creation_log: Default::default(),
        };
        assert_eq!(
            docker
                .create_docker_remove_volume("my-volume")
                .get_args()
                .collect::<Vec<&OsStr>>(),
            ["volume", "rm", "my-volume"]
        );
    }

    #[test]
    fn explores_a_volume_in_a_container_that_mounts_it() {
        let docker = Docker {
            kind: EngineKind::Docker,
            standalone_compose: None,
            docker_cli: "docker".to_string(),
            has_buildx: false,
            creation_log: Default::default(),
        };
        assert_eq!(
            docker
                .create_docker_explore_volume("my-volume")
                .get_args()
                .collect::<Vec<&OsStr>>(),
            [
                "run",
                "-d",
                "--label",
                "zed.explored_volume=my-volume",
                "--mount",
                "type=volume,source=my-volume,target=/workspaces",
                "--workdir",
                "/workspaces",
                "mcr.microsoft.com/devcontainers/base:debian",
                "sleep",
                "infinity",
            ]
        );
    }

    #[test]
    fn lists_the_dev_containers_of_the_engine() {
        let docker = Docker {
            kind: EngineKind::Docker,
            standalone_compose: None,
            docker_cli: "docker".to_string(),
            has_buildx: false,
            creation_log: Default::default(),
        };
        assert_eq!(
            docker
                .create_docker_list_all_containers()
                .get_args()
                .collect::<Vec<&OsStr>>(),
            ["ps", "-a", "-q"]
        );
        assert_eq!(
            docker
                .create_docker_inspect_containers(&["abc123".to_string(), "def456".to_string()])
                .get_args()
                .collect::<Vec<&OsStr>>(),
            ["inspect", "--format={{json . }}", "abc123", "def456"]
        );

        let dev_container =
            |id: &str, name: &str, running: bool, local_folder: &str| DevContainerSummary {
                id: id.to_string(),
                name: name.to_string(),
                image: "vsc-project-1a2b".to_string(),
                running,
                local_folder: local_folder.to_string(),
                config_file: Some(format!("{local_folder}/.devcontainer/devcontainer.json")),
            };
        let running = r#"{"Id":"abc123","Name":"/vigilant_turing","State":{"Running":true},"Config":{"Image":"vsc-project-1a2b","Labels":{"devcontainer.local_folder":"/home/me/project","devcontainer.config_file":"/home/me/project/.devcontainer/devcontainer.json"}}}"#;
        let not_a_dev_container = r#"{"Id":"def456","Name":"/db","State":{"Running":true},"Config":{"Image":"postgres:16","Labels":null}}"#;
        let stopped = r#"{"Id":"0123","Name":"/eager_lamport","State":{"Running":false},"Config":{"Image":"vsc-project-1a2b","Labels":{"devcontainer.local_folder":"/home/me/other","devcontainer.config_file":"/home/me/other/.devcontainer/devcontainer.json"}}}"#;
        assert_eq!(
            parse_dev_containers(&format!("{running}\n{not_a_dev_container}\n{stopped}\n"))
                .unwrap(),
            [
                dev_container("abc123", "vigilant_turing", true, "/home/me/project"),
                dev_container("0123", "eager_lamport", false, "/home/me/other"),
            ]
        );
        // As wslc reports them.
        assert_eq!(
            parse_dev_containers(&format!("[{running}, {not_a_dev_container}]")).unwrap(),
            [dev_container(
                "abc123",
                "vigilant_turing",
                true,
                "/home/me/project"
            )]
        );
        assert_eq!(parse_dev_containers("").unwrap(), []);
    }

    #[test]
    fn attaches_as_the_user_and_in_the_workspace_of_a_container() {
        let target = |remote_user: &str, workspace_folder: Option<&str>| AttachTarget {
            remote_user: remote_user.to_string(),
            workspace_folder: workspace_folder.map(String::from),
            container_environment: HashMap::new(),
        };

        let dev_container = r#"{
            "Id": "abc123",
            "Config": {
                "User": "root",
                "WorkingDir": "/",
                "Labels": {
                    "devcontainer.local_folder": "/home/me/project",
                    "devcontainer.metadata": "[{\"remoteUser\":\"node\"},{\"remoteUser\":\"vscode\"},{\"id\":\"feature\"}]"
                }
            },
            "Mounts": [
                { "Type": "volume", "Source": "/var/lib/docker/volumes/cache", "Destination": "/cache" },
                { "Type": "bind", "Source": "/home/me/project", "Destination": "/workspaces/project" }
            ]
        }"#;
        assert_eq!(
            parse_attach_target(dev_container).unwrap(),
            target("vscode", Some("/workspaces/project"))
        );

        let listed_container = r#"[{
            "Id": "def456",
            "Config": { "User": "app:staff", "WorkingDir": "/srv/app", "Labels": null }
        }]"#;
        assert_eq!(
            parse_attach_target(listed_container).unwrap(),
            target("app", Some("/srv/app"))
        );

        let bare_container = r#"{ "Id": "0123", "Config": { "User": "", "WorkingDir": "" } }"#;
        assert_eq!(
            parse_attach_target(bare_container).unwrap(),
            target("root", None)
        );

        let container_in_root = r#"{ "Id": "4567", "Config": { "User": "", "WorkingDir": "/" } }"#;
        assert_eq!(
            parse_attach_target(container_in_root).unwrap(),
            target("root", None)
        );

        assert!(parse_attach_target("[]").is_err());
    }

    #[test]
    fn reads_the_environment_of_the_container_to_attach_to() {
        let container = r#"{
            "Id": "abc123",
            "Config": {
                "User": "app",
                "WorkingDir": "/srv/app",
                "Env": ["PATH=/usr/local/bin:/usr/bin", "EMPTY=", "QUERY=a=b"]
            }
        }"#;

        assert_eq!(
            parse_attach_target(container)
                .unwrap()
                .container_environment,
            HashMap::from_iter([
                ("PATH".to_string(), "/usr/local/bin:/usr/bin".to_string()),
                ("EMPTY".to_string(), String::new()),
                ("QUERY".to_string(), "a=b".to_string()),
            ])
        );
    }

    #[test]
    fn wslc_is_queried_without_go_templates() {
        let wslc = Docker {
            kind: EngineKind::Wslc,
            standalone_compose: None,
            docker_cli: "wslc".to_string(),
            has_buildx: false,
            creation_log: Default::default(),
        };

        let inspect = wslc.create_docker_inspect("container");
        assert_eq!(
            inspect.get_args().collect::<Vec<&OsStr>>(),
            ["inspect", "--format", "json", "container"]
        );

        let query = wslc.create_docker_query_containers(vec!["label=a=b".to_string()]);
        assert_eq!(
            query.get_args().collect::<Vec<&OsStr>>(),
            ["ps", "-a", "--filter", "label=a=b", "-q"]
        );
    }

    #[test]
    fn finds_containers_listed_by_id() {
        assert_eq!(wslc_container("").unwrap(), None);
        assert_eq!(
            wslc_container("0123abcd\n").unwrap(),
            Some("0123abcd".to_string())
        );
        assert_eq!(
            wslc_container("0123abcd\r\n4567cdef\r\n").unwrap_err(),
            DevContainerError::MultipleMatchingContainers(vec![
                "0123abcd".to_string(),
                "4567cdef".to_string()
            ])
        );

        fn wslc_container(output: &str) -> Result<Option<String>, DevContainerError> {
            let container = parse_find_process_output(EngineKind::Wslc, output)?;
            Ok(container.map(|container| container.id))
        }
    }

    #[test]
    fn inspects_engines_that_report_a_list() {
        let inspect = |raw: &str| {
            serde_json_lenient::from_str::<InspectOutput>(raw)
                .unwrap()
                .into_inspect()
        };

        let listed = inspect(r#"[{"Id": "sha256:abc123", "Config": {"User": "node"}}]"#).unwrap();
        assert_eq!(listed.id, "sha256:abc123");
        assert_eq!(listed.config.image_user.as_deref(), Some("node"));

        let single = inspect(r#"{"Id": "sha256:abc123", "Config": {}}"#).unwrap();
        assert_eq!(single.id, "sha256:abc123");

        assert!(inspect("[]").is_none());
    }

    #[test]
    fn reads_the_user_environment_between_the_markers() {
        let output = [
            "Welcome to the dev container!\n",
            "zed-user-environment-73c1f6c2\n",
            "PATH=/home/node/.nvm/bin:/usr/bin\0",
            "PROMPT=line one\nline two\0",
            "LS_COLORS=di=01;34:ln=01;36\0",
            "EMPTY=\0",
            "PWD=/home/node\0OLDPWD=/\0SHLVL=1\0_=/usr/bin/cat\0",
            "zed-user-environment-73c1f6c2\n",
            "logout\n",
        ]
        .concat();

        let mut environment: Vec<(String, String)> =
            super::parse_user_environment(output.as_bytes())
                .into_iter()
                .collect();
        environment.sort();

        assert_eq!(
            environment,
            [
                ("EMPTY".to_string(), String::new()),
                ("LS_COLORS".to_string(), "di=01;34:ln=01;36".to_string()),
                (
                    "PATH".to_string(),
                    "/home/node/.nvm/bin:/usr/bin".to_string()
                ),
                ("PROMPT".to_string(), "line one\nline two".to_string()),
            ]
        );
        assert!(super::parse_user_environment(b"sh: 1: getent: not found\n").is_empty());
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn docker_exec_returns_error_on_nonzero_exit() {
        let docker = Docker {
            kind: EngineKind::Docker,
            standalone_compose: None,
            docker_cli: "false".to_string(),
            has_buildx: false,
            creation_log: Default::default(),
        };

        let result = gpui::block_on(docker.run_docker_exec(
            "container",
            "/workspace",
            "root",
            &HashMap::new(),
            Command::new("true"),
            None,
        ));

        assert!(matches!(
            result,
            Err(DevContainerError::DevContainerScriptsFailed)
        ));
    }

    #[test]
    fn should_deserialize_docker_ps_with_filters() {
        // First, deserializes empty
        let empty_output = Output {
            status: ExitStatus::default(),
            stderr: vec![],
            stdout: String::from("").into_bytes(),
        };

        let result: Option<DockerPs> = deserialize_json_output(empty_output).unwrap();

        assert!(result.is_none());

        let full_output = Output {
                status: ExitStatus::default(),
                stderr: vec![],
                stdout: String::from(r#"
    {
        "Command": "\"/bin/sh -c 'echo Co…\"",
        "CreatedAt": "2026-02-04 15:44:21 -0800 PST",
        "ID": "abdb6ab59573",
        "Image": "mcr.microsoft.com/devcontainers/base:ubuntu",
        "Labels": "desktop.docker.io/mounts/0/Source=/somepath/cli,desktop.docker.io/mounts/0/SourceKind=hostFile,desktop.docker.io/mounts/0/Target=/workspaces/cli,desktop.docker.io/ports.scheme=v2,dev.containers.features=common,dev.containers.id=base-ubuntu,dev.containers.release=v0.4.24,dev.containers.source=https://github.com/devcontainers/images,dev.containers.timestamp=Fri, 30 Jan 2026 16:52:34 GMT,dev.containers.variant=noble,devcontainer.config_file=/somepath/cli/.devcontainer/dev_container_2/devcontainer.json,devcontainer.local_folder=/somepath/cli,devcontainer.metadata=[{\"id\":\"ghcr.io/devcontainers/features/common-utils:2\"},{\"id\":\"ghcr.io/devcontainers/features/git:1\",\"customizations\":{\"vscode\":{\"settings\":{\"github.copilot.chat.codeGeneration.instructions\":[{\"text\":\"This dev container includes an up-to-date version of Git, built from source as needed, pre-installed and available on the `PATH`.\"}]}}}},{\"remoteUser\":\"vscode\"}],org.opencontainers.image.ref.name=ubuntu,org.opencontainers.image.version=24.04,version=2.1.6",
        "LocalVolumes": "0",
        "Mounts": "/host_mnt/User…",
        "Names": "objective_haslett",
        "Networks": "bridge",
        "Platform": {
        "architecture": "arm64",
        "os": "linux"
        },
        "Ports": "",
        "RunningFor": "47 hours ago",
        "Size": "0B",
        "State": "running",
        "Status": "Up 47 hours"
    }
                    "#).into_bytes(),
            };

        let result: Option<DockerPs> = deserialize_json_output(full_output).unwrap();

        assert!(result.is_some());
        let result = result.unwrap();
        assert_eq!(result.id, "abdb6ab59573".to_string());

        // Podman variant (Id, not ID)
        let full_output = Output {
                status: ExitStatus::default(),
                stderr: vec![],
                stdout: String::from(r#"
    {
        "Command": "\"/bin/sh -c 'echo Co…\"",
        "CreatedAt": "2026-02-04 15:44:21 -0800 PST",
        "Id": "abdb6ab59573",
        "Image": "mcr.microsoft.com/devcontainers/base:ubuntu",
        "Labels": "desktop.docker.io/mounts/0/Source=/somepath/cli,desktop.docker.io/mounts/0/SourceKind=hostFile,desktop.docker.io/mounts/0/Target=/workspaces/cli,desktop.docker.io/ports.scheme=v2,dev.containers.features=common,dev.containers.id=base-ubuntu,dev.containers.release=v0.4.24,dev.containers.source=https://github.com/devcontainers/images,dev.containers.timestamp=Fri, 30 Jan 2026 16:52:34 GMT,dev.containers.variant=noble,devcontainer.config_file=/somepath/cli/.devcontainer/dev_container_2/devcontainer.json,devcontainer.local_folder=/somepath/cli,devcontainer.metadata=[{\"id\":\"ghcr.io/devcontainers/features/common-utils:2\"},{\"id\":\"ghcr.io/devcontainers/features/git:1\",\"customizations\":{\"vscode\":{\"settings\":{\"github.copilot.chat.codeGeneration.instructions\":[{\"text\":\"This dev container includes an up-to-date version of Git, built from source as needed, pre-installed and available on the `PATH`.\"}]}}}},{\"remoteUser\":\"vscode\"}],org.opencontainers.image.ref.name=ubuntu,org.opencontainers.image.version=24.04,version=2.1.6",
        "LocalVolumes": "0",
        "Mounts": "/host_mnt/User…",
        "Names": "objective_haslett",
        "Networks": "bridge",
        "Platform": {
        "architecture": "arm64",
        "os": "linux"
        },
        "Ports": "",
        "RunningFor": "47 hours ago",
        "Size": "0B",
        "State": "running",
        "Status": "Up 47 hours"
    }
                    "#).into_bytes(),
            };

        let result: Option<DockerPs> = deserialize_json_output(full_output).unwrap();

        assert!(result.is_some());
        let result = result.unwrap();
        assert_eq!(result.id, "abdb6ab59573".to_string());
    }

    #[test]
    fn parse_find_process_output_none() {
        assert!(matches!(
            parse_find_process_output(EngineKind::Docker, ""),
            Ok(None)
        ));
        assert!(matches!(
            parse_find_process_output(EngineKind::Docker, "   \n\n"),
            Ok(None)
        ));
    }

    #[test]
    fn parse_find_process_output_single() {
        let raw = r#"{"ID":"abc123"}"#;
        let result =
            parse_find_process_output(EngineKind::Docker, raw).expect("single match must parse");
        assert_eq!(result.unwrap().id, "abc123");
    }

    #[test]
    fn parse_find_process_output_multiple_errors() {
        // `docker ps --format={{ json . }}` emits newline-delimited JSON when
        // multiple containers match the filters. The spec expects the
        // identifying labels to be unique per project, so this is an error.
        let raw = "{\"ID\":\"abc\"}\n{\"ID\":\"def\"}\n";
        match parse_find_process_output(EngineKind::Docker, raw) {
            Err(DevContainerError::MultipleMatchingContainers(ids)) => {
                assert_eq!(ids, vec!["abc".to_string(), "def".to_string()]);
            }
            other => panic!("expected MultipleMatchingContainers, got {other:?}"),
        }
    }

    #[test]
    fn should_deserialize_object_metadata_from_docker_compose_container() {
        // The devcontainer CLI writes metadata as a bare JSON object (not an array)
        // when there is only one metadata entry (e.g. docker-compose with no features).
        // See https://github.com/devcontainers/cli/issues/1054
        let given_config = r#"
    {
      "Id": "dc4e7b8ff4bf",
      "Config": {
        "Labels": {
          "devcontainer.metadata": "{\"remoteUser\":\"ubuntu\"}"
        }
      }
    }
                "#;
        let config = serde_json_lenient::from_str::<DockerInspect>(given_config).unwrap();

        assert!(config.config.labels.metadata.is_some());
        let metadata = config.config.labels.metadata.unwrap();
        assert_eq!(metadata.len(), 1);
        assert!(metadata[0].contains_key("remoteUser"));
        assert_eq!(metadata[0]["remoteUser"], "ubuntu");
    }

    #[test]
    fn should_deserialize_docker_compose_config() {
        let given_config = r#"
    {
        "name": "devcontainer",
        "networks": {
        "default": {
            "name": "devcontainer_default",
            "ipam": {}
        }
        },
        "services": {
            "app": {
                "command": [
                "sleep",
                "infinity"
                ],
                "depends_on": {
                "db": {
                    "condition": "service_started",
                    "restart": true,
                    "required": true
                }
                },
                "entrypoint": null,
                "environment": {
                "POSTGRES_DB": "postgres",
                "POSTGRES_HOSTNAME": "localhost",
                "POSTGRES_PASSWORD": "postgres",
                "POSTGRES_PORT": "5432",
                "POSTGRES_USER": "postgres"
                },
                "ports": [
                    {
                        "target": "5443",
                        "published": "5442"
                    },
                    {
                        "name": "custom port",
                        "protocol": "udp",
                        "host_ip": "127.0.0.1",
                        "app_protocol": "http",
                        "mode": "host",
                        "target": "8081",
                        "published": "8083"

                    }
                ],
                "image": "mcr.microsoft.com/devcontainers/rust:2-1-bookworm",
                "network_mode": "service:db",
                "volumes": [
                {
                    "type": "bind",
                    "source": "/path/to",
                    "target": "/workspaces",
                    "bind": {
                    "create_host_path": true
                    }
                }
                ]
            },
            "db": {
                "command": null,
                "entrypoint": null,
                "environment": {
                "POSTGRES_DB": "postgres",
                "POSTGRES_HOSTNAME": "localhost",
                "POSTGRES_PASSWORD": "postgres",
                "POSTGRES_PORT": "5432",
                "POSTGRES_USER": "postgres"
                },
                "image": "postgres:14.1",
                "networks": {
                "default": null
                },
                "restart": "unless-stopped",
                "volumes": [
                {
                    "type": "volume",
                    "source": "postgres-data",
                    "target": "/var/lib/postgresql/data",
                    "volume": {}
                }
                ]
            }
        },
        "volumes": {
        "postgres-data": {
            "name": "devcontainer_postgres-data"
        }
        }
    }
                "#;

        let docker_compose_config: DockerComposeConfig =
            serde_json_lenient::from_str(given_config).unwrap();

        let expected_config = DockerComposeConfig {
            name: Some("devcontainer".to_string()),
            services: HashMap::from([
                (
                    "app".to_string(),
                    DockerComposeService {
                        command: Some(vec!["sleep".to_string(), "infinity".to_string()]),
                        image: Some(
                            "mcr.microsoft.com/devcontainers/rust:2-1-bookworm".to_string(),
                        ),
                        volumes: vec![MountDefinition {
                            mount_type: Some("bind".to_string()),
                            source: Some("/path/to".to_string()),
                            target: "/workspaces".to_string(),
                            ..Default::default()
                        }],
                        network_mode: Some("service:db".to_string()),

                        ports: vec![
                            DockerComposeServicePort {
                                target: "5443".to_string(),
                                published: "5442".to_string(),
                                ..Default::default()
                            },
                            DockerComposeServicePort {
                                target: "8081".to_string(),
                                published: "8083".to_string(),
                                mode: Some("host".to_string()),
                                protocol: Some("udp".to_string()),
                                host_ip: Some("127.0.0.1".to_string()),
                                app_protocol: Some("http".to_string()),
                                name: Some("custom port".to_string()),
                            },
                        ],
                        environment: Some(HashMap::from([
                            ("POSTGRES_DB".to_string(), "postgres".to_string()),
                            ("POSTGRES_HOSTNAME".to_string(), "localhost".to_string()),
                            ("POSTGRES_PASSWORD".to_string(), "postgres".to_string()),
                            ("POSTGRES_PORT".to_string(), "5432".to_string()),
                            ("POSTGRES_USER".to_string(), "postgres".to_string()),
                        ])),
                        ..Default::default()
                    },
                ),
                (
                    "db".to_string(),
                    DockerComposeService {
                        image: Some("postgres:14.1".to_string()),
                        volumes: vec![MountDefinition {
                            mount_type: Some("volume".to_string()),
                            source: Some("postgres-data".to_string()),
                            target: "/var/lib/postgresql/data".to_string(),
                            ..Default::default()
                        }],
                        environment: Some(HashMap::from([
                            ("POSTGRES_DB".to_string(), "postgres".to_string()),
                            ("POSTGRES_HOSTNAME".to_string(), "localhost".to_string()),
                            ("POSTGRES_PASSWORD".to_string(), "postgres".to_string()),
                            ("POSTGRES_PORT".to_string(), "5432".to_string()),
                            ("POSTGRES_USER".to_string(), "postgres".to_string()),
                        ])),
                        ..Default::default()
                    },
                ),
            ]),
            volumes: HashMap::from([(
                "postgres-data".to_string(),
                DockerComposeVolume {
                    name: Some("devcontainer_postgres-data".to_string()),
                },
            )]),
        };

        assert_eq!(docker_compose_config, expected_config);
    }

    #[test]
    fn should_deserialize_compose_labels_as_map() {
        let given_config = r#"
        {
            "name": "devcontainer",
            "services": {
                "app": {
                    "image": "node:22-alpine",
                    "volumes": [],
                    "labels": {
                        "com.example.test": "value",
                        "another.label": "another-value"
                    }
                }
            }
        }
        "#;

        let config: DockerComposeConfig = serde_json_lenient::from_str(given_config).unwrap();
        let service = config.services.get("app").unwrap();
        let labels = service.labels.clone().unwrap();
        assert_eq!(
            labels,
            HashMap::from([
                ("another.label".to_string(), "another-value".to_string()),
                ("com.example.test".to_string(), "value".to_string())
            ])
        );
    }

    #[test]
    fn should_deserialize_compose_labels_as_array() {
        let given_config = r#"
        {
            "name": "devcontainer",
            "services": {
                "app": {
                    "image": "node:22-alpine",
                    "volumes": [],
                    "labels": ["com.example.test=value"]
                }
            }
        }
        "#;

        let config: DockerComposeConfig = serde_json_lenient::from_str(given_config).unwrap();
        let service = config.services.get("app").unwrap();
        assert_eq!(
            service.labels,
            Some(HashMap::from([(
                "com.example.test".to_string(),
                "value".to_string()
            )]))
        );
    }

    #[test]
    fn should_deserialize_compose_environment_key_only_entries() {
        let given_config = r#"
        {
            "name": "devcontainer",
            "services": {
                "array": {
                    "image": "node:22-alpine",
                    "environment": ["USER_INPUT", "DEFINED=value"]
                },
                "map": {
                    "image": "node:22-alpine",
                    "environment": {
                        "USER_INPUT": null,
                        "DEFINED": "value"
                    }
                }
            }
        }
        "#;

        let config: DockerComposeConfig = serde_json_lenient::from_str(given_config).unwrap();
        assert_eq!(
            config.services.get("array").unwrap().environment,
            Some(HashMap::from([
                ("DEFINED".to_string(), "value".to_string()),
                ("USER_INPUT".to_string(), "".to_string()),
            ]))
        );
        assert_eq!(
            config.services.get("map").unwrap().environment,
            Some(HashMap::from([(
                "DEFINED".to_string(),
                "value".to_string()
            )]))
        );
    }

    #[test]
    fn should_deserialize_compose_without_volumes() {
        let given_config = r#"
        {
            "name": "devcontainer",
            "services": {
                "app": {
                    "image": "node:22-alpine",
                    "volumes": []
                }
            }
        }
        "#;

        let config: DockerComposeConfig = serde_json_lenient::from_str(given_config).unwrap();
        assert!(config.volumes.is_empty());
    }

    #[test]
    fn should_deserialize_compose_with_missing_volumes_field() {
        let given_config = r#"
        {
            "name": "devcontainer",
            "services": {
                "sidecar": {
                    "image": "ubuntu:24.04"
                }
            }
        }
        "#;

        let config: DockerComposeConfig = serde_json_lenient::from_str(given_config).unwrap();
        let service = config.services.get("sidecar").unwrap();
        assert!(service.volumes.is_empty());
    }

    #[test]
    fn should_deserialize_compose_volume_without_source() {
        let given_config = r#"
        {
            "name": "devcontainer",
            "services": {
                "app": {
                    "image": "ubuntu:24.04",
                    "volumes": [
                        {
                            "type": "tmpfs",
                            "target": "/tmp"
                        }
                    ]
                }
            }
        }
        "#;

        let config: DockerComposeConfig = serde_json_lenient::from_str(given_config).unwrap();
        let service = config.services.get("app").unwrap();
        assert_eq!(service.volumes.len(), 1);
        assert_eq!(service.volumes[0].source, None);
        assert_eq!(service.volumes[0].target, "/tmp");
        assert_eq!(service.volumes[0].mount_type, Some("tmpfs".to_string()));
    }

    #[test]
    fn should_deserialize_compose_inline_volume_strings() {
        let given_yaml = indoc::indoc! {r#"
            name: devcontainer
            services:
              app:
                image: node:18
                volumes:
                  - postgres-data:/var/lib/postgresql/data
                  - /host/path:/container/path
                  - /anonymous/volume
                  - type: bind
                    source: /explicit
                    target: /mnt/explicit
            volumes:
              postgres-data:
                name: devcontainer_postgres-data
        "#};

        let config: DockerComposeConfig = serde_yaml::from_str(given_yaml).unwrap();
        let service = config.services.get("app").unwrap();
        assert_eq!(service.volumes.len(), 4);

        assert_eq!(service.volumes[0].source, Some("postgres-data".to_string()));
        assert_eq!(service.volumes[0].target, "/var/lib/postgresql/data");
        assert_eq!(service.volumes[0].mount_type, None);

        assert_eq!(service.volumes[1].source, Some("/host/path".to_string()));
        assert_eq!(service.volumes[1].target, "/container/path");

        assert_eq!(service.volumes[2].source, None);
        assert_eq!(service.volumes[2].target, "/anonymous/volume");

        assert_eq!(service.volumes[3].source, Some("/explicit".to_string()));
        assert_eq!(service.volumes[3].target, "/mnt/explicit");
        assert_eq!(service.volumes[3].mount_type, Some("bind".to_string()));
    }

    #[test]
    fn should_deserialize_compose_top_level_volumes_with_null_value() {
        let given_yaml = indoc::indoc! {r#"
            name: devcontainer
            services:
              app:
                image: node:18
            volumes:
              postgres-data:
              named-vol:
                name: custom-name
        "#};

        let config: DockerComposeConfig = serde_yaml::from_str(given_yaml).unwrap();
        assert_eq!(config.volumes.len(), 2);

        let bare = config
            .volumes
            .get("postgres-data")
            .expect("bare volume should exist");
        assert_eq!(bare.name, None);

        let named = config
            .volumes
            .get("named-vol")
            .expect("named volume should exist");
        assert_eq!(named.name, Some("custom-name".to_string()));
    }

    #[test]
    fn should_deserialize_inspect_without_labels() {
        let given_config = r#"
        {
            "Id": "sha256:abc123",
            "Config": {
                "Env": ["PATH=/usr/bin"],
                "Cmd": ["node"],
                "WorkingDir": "/"
            }
        }
        "#;

        let inspect: DockerInspect = serde_json_lenient::from_str(given_config).unwrap();
        assert!(inspect.config.labels.metadata.is_none());
        assert!(inspect.config.image_user.is_none());
    }

    #[test]
    fn should_deserialize_the_entrypoint_of_a_podman_4_container() {
        // Podman reported the entrypoint of a container as one string until
        // version 5, and as a list since, like Docker.
        let entrypoint_of = |entrypoint: &str| {
            let given_config = format!(
                r#"{{
                    "Id": "469e3ba390c8",
                    "State": {{ "Running": true }},
                    "Config": {{ "User": "1000:1000", "Entrypoint": {entrypoint}, "Cmd": ["-c", "true"] }}
                }}"#
            );
            serde_json_lenient::from_str::<DockerInspect>(&given_config)
                .unwrap()
                .config
                .entrypoint
        };

        assert_eq!(entrypoint_of(r#""/bin/sh""#), ["/bin/sh"]);
        assert_eq!(entrypoint_of(r#""""#), Vec::<String>::new());
        assert_eq!(entrypoint_of(r#"["/bin/sh", "-e"]"#), ["/bin/sh", "-e"]);
        assert_eq!(entrypoint_of("null"), Vec::<String>::new());
    }

    #[test]
    fn should_deserialize_inspect_with_null_labels() {
        let given_config = r#"
        {
            "Id": "sha256:abc123",
            "Config": {
                "Labels": null,
                "Env": ["PATH=/usr/bin"]
            }
        }
        "#;

        let inspect: DockerInspect = serde_json_lenient::from_str(given_config).unwrap();
        assert!(inspect.config.labels.metadata.is_none());
    }

    #[test]
    fn should_deserialize_inspect_with_labels_but_no_metadata() {
        let given_config = r#"
        {
            "Id": "sha256:abc123",
            "Config": {
                "Labels": {
                    "com.example.test": "value"
                },
                "Env": ["PATH=/usr/bin"]
            }
        }
        "#;

        let inspect: DockerInspect = serde_json_lenient::from_str(given_config).unwrap();
        assert!(inspect.config.labels.metadata.is_none());
    }
    #[cfg(unix)]
    #[test]
    fn test_a_command_the_engine_refuses_fails_with_what_the_engine_said() {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir().unwrap();
        let cli = directory.path().join("docker");
        std::fs::write(
            &cli,
            "#!/bin/sh\n\
             if [ \"$1\" = -v ]; then echo 'Docker version 29.0.0'; exit 0; fi\n\
             echo 'Cannot connect to the Docker daemon at unix:///var/run/docker.sock.' >&2\n\
             exit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();

        let error = smol::block_on(async {
            let docker = Docker::new(&cli.to_string_lossy(), Some(true)).await;
            docker.running_containers().await.unwrap_err()
        });

        assert_eq!(
            error.to_string(),
            "Cannot connect to the Docker daemon at unix:///var/run/docker.sock."
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_the_probed_path_keeps_the_directories_of_the_container_path() {
        use std::os::unix::fs::PermissionsExt as _;

        let marker = super::USER_ENVIRONMENT_MARKER;
        let directory = tempfile::tempdir().unwrap();
        let cli = directory.path().join("docker");
        // What the probe prints in a container whose image adds its tools to
        // `PATH`, and whose `/etc/profile` sets `PATH` anew.
        std::fs::write(
            &cli,
            format!(
                "#!/bin/sh\n\
                 if [ \"$1\" = -v ]; then echo 'Docker version 29.0.0'; exit 0; fi\n\
                 echo 'Welcome'\n\
                 echo {marker}\n\
                 printf 'HOME=/root\\0PATH=/home/node/.nvm/bin:/usr/bin\\0ZED_CONTAINER_PATH=/usr/local/go/bin:/usr/bin:/opt/sbin:/opt/tools\\0'\n\
                 echo {marker}\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();

        let path_of = |user: &'static str| {
            smol::block_on(async {
                let docker = Docker::new(&cli.to_string_lossy(), Some(true)).await;
                docker
                    .probe_user_environment(
                        "container",
                        user,
                        crate::devcontainer_json::UserEnvProbe::LoginShell,
                    )
                    .await
                    .unwrap()
            })
        };

        assert_eq!(
            path_of("root"),
            HashMap::from_iter([
                ("HOME".to_string(), "/root".to_string()),
                (
                    "PATH".to_string(),
                    "/usr/local/go/bin:/home/node/.nvm/bin:/usr/bin:/opt/sbin:/opt/tools"
                        .to_string()
                ),
            ])
        );
        assert_eq!(
            path_of("node")["PATH"],
            "/usr/local/go/bin:/home/node/.nvm/bin:/usr/bin:/opt/tools",
            "the directories of the administrator are left out for another user"
        );
    }
}
