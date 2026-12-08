use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use async_trait::async_trait;
use collections::HashMap;
use regex::Regex;
use release_channel::{AppCommitSha, AppVersion, ReleaseChannel};
use semver::Version as SemanticVersion;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::net::SocketAddr;
use std::ops::RangeInclusive;
use std::time::{Duration, Instant};
use std::{
    path::{Path, PathBuf},
    pin::pin,
    sync::Arc,
};
use util::ResultExt;
use util::command::Stdio;
use util::redact::{is_valid_environment_name, redact_command};
use util::shell::ShellKind;
use util::{
    paths::{PathStyle, RemotePathBuf},
    rel_path::RelPath,
};

use futures::channel::mpsc::{Sender, UnboundedReceiver, UnboundedSender};
use futures::future::{self, Either};
use futures::{AsyncBufReadExt as _, FutureExt as _, StreamExt, TryStreamExt};
use gpui::{App, AppContext, AsyncApp, BackgroundExecutor, FutureExt, Task};
use rpc::proto::Envelope;

use crate::{
    DetectedPort, DevContainerOrigin, ForwardedCredentials, ForwardedPort, PortProtocol,
    RemoteArch, RemoteClientDelegate, RemoteConnection, RemoteConnectionOptions, RemoteOs,
    RemotePlatform, SshConnectionOptions, UnforwardedPort, WslConnectionOptions,
    command::RemoteCommand,
    remote_client::{CommandTemplate, Interactive},
    ssh_agent::{self, LocalAgent},
    transport::parse_platform,
};

#[derive(Debug, Default, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct DockerConnectionOptions {
    pub name: String,
    pub container_id: String,
    pub remote_user: String,
    pub upload_binary_over_docker_exec: bool,
    pub use_podman: bool,
    /// The name or path of the container engine CLI, when it is not the
    /// default one for `use_podman`.
    pub engine: Option<String>,
    pub remote_env: BTreeMap<String, String>,
    /// The machine whose container engine runs the container.
    /// `None` means the engine is reachable from the machine Zed runs on.
    pub host: Option<DockerHost>,
}

/// A remote machine that runs the container engine for a dev container.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum DockerHost {
    Ssh(SshConnectionOptions),
    Wsl(WslConnectionOptions),
}

impl DockerHost {
    pub fn from_connection_options(options: &RemoteConnectionOptions) -> Option<Self> {
        match options {
            RemoteConnectionOptions::Ssh(options) => Some(Self::Ssh(options.clone())),
            RemoteConnectionOptions::Wsl(options) => Some(Self::Wsl(options.clone())),
            RemoteConnectionOptions::Docker(_) => None,
            #[cfg(any(test, feature = "test-support"))]
            RemoteConnectionOptions::Mock(_) => None,
        }
    }

    pub fn connection_options(&self) -> RemoteConnectionOptions {
        match self {
            Self::Ssh(options) => RemoteConnectionOptions::Ssh(options.clone()),
            Self::Wsl(options) => RemoteConnectionOptions::Wsl(options.clone()),
        }
    }

    pub fn display_name(&self) -> String {
        self.connection_options().display_name()
    }

    /// A copy that is safe to write to disk.
    pub fn without_secrets(&self) -> Self {
        match self {
            Self::Ssh(options) => Self::Ssh(SshConnectionOptions {
                password: None,
                ..options.clone()
            }),
            Self::Wsl(options) => Self::Wsl(options.clone()),
        }
    }
}

/// Builds an invocation of the container engine CLI, routed through `host`
/// when the engine lives on another machine.
fn docker_command_template(
    docker_cli: &str,
    host: Option<&Arc<dyn RemoteConnection>>,
    args: Vec<String>,
    interactive: Interactive,
) -> Result<CommandTemplate> {
    match host {
        Some(host) => host.build_program_command(docker_cli.to_string(), &args, interactive),
        None => Ok(CommandTemplate {
            program: docker_cli.to_string(),
            args,
            env: HashMap::default(),
        }),
    }
}

fn new_docker_command(
    docker_cli: &str,
    host: Option<&Arc<dyn RemoteConnection>>,
    args: Vec<String>,
) -> Result<util::command::Command> {
    let template = docker_command_template(docker_cli, host, args, Interactive::No)?;
    let mut command = util::command::new_command(template.program);
    command.args(template.args).envs(template.env);
    Ok(command)
}

/// Where the dev containers Zed creates have a volume for its server, which
/// can hold it when nothing else in the container can.
const SERVER_VOLUME_DIRECTORY: &str = "/zed-server";
/// Where the server goes when neither the home directory, the volume nor the
/// temporary directory of the user can hold it.
const SERVER_FALLBACK_DIRECTORIES: &[&str] = &["/var/tmp", "/dev/shm"];

/// Where the server is installed in a container.
#[derive(Debug, PartialEq, Eq)]
struct ServerInstallDirectory {
    directory: String,
    /// What points the server at directories for its state, settings and
    /// caches when it cannot keep them in the home directory of the user.
    environment: Vec<(String, String)>,
}

pub(crate) struct DockerExecConnection {
    host: Option<Arc<dyn RemoteConnection>>,
    remote_dir_for_server: String,
    server_environment: Vec<(String, String)>,
    remote_binary_relpath: Option<Arc<RelPath>>,
    connection_options: DockerConnectionOptions,
    remote_platform: Option<RemotePlatform>,
    os_version: Option<String>,
    path_style: Option<PathStyle>,
    shell: String,
    shutdown_action: ShutdownAction,
    forward_ports: Vec<ForwardTarget>,
    /// The ports of the container its engine serves on the same port of this
    /// machine.
    published_ports: BTreeSet<u16>,
    /// Whether the ports of the container are the ports of this machine,
    /// as they are with `--network=host` and an engine that runs here.
    shares_local_network: bool,
    ports_attributes: PortsAttributes,
    dev_container_origin: Option<DevContainerOrigin>,
    port_forwards: Arc<parking_lot::Mutex<PortForwards>>,
    local_ssh_agent: Option<LocalAgent>,
    ssh_agent_forwarding: parking_lot::Mutex<Option<SshAgentForwarding>>,
    /// The git program of this machine, when it is asked for credentials.
    local_git: Option<String>,
    local_gpg: Option<LocalGpg>,
    gpg_agent_forwarding: parking_lot::Mutex<Option<Task<()>>>,
    git_credential_forwarding: parking_lot::Mutex<Option<GitCredentialForwarding>>,
    local_docker: Option<LocalDocker>,
    docker_credential_forwarding: parking_lot::Mutex<Option<DockerCredentialForwarding>>,
    executor: BackgroundExecutor,
}

/// The name of a connection, made safe for the name of a socket.
fn socket_name(unique_identifier: &str) -> String {
    unique_identifier
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character
            } else {
                '-'
            }
        })
        .collect()
}

/// Answers a request of the git credential helper of the container, which is
/// the operation on a line followed by what git gave the helper, with the
/// credentials that the git of this machine knows.
async fn answer_git_credential_request(git: String, request: Vec<u8>) -> std::io::Result<Vec<u8>> {
    let request = String::from_utf8_lossy(&request);
    let (operation, description) = request.split_once('\n').unwrap_or((&request, ""));
    let operation = match operation {
        "get" => "fill",
        "store" => "approve",
        "erase" => "reject",
        _ => return Ok(Vec::new()),
    };
    let mut command = util::command::new_command(&git);
    command
        .args(["credential", operation])
        // Nobody can answer a prompt of this git: the one of the container
        // asks the user itself when this one has no credentials.
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut process = command.spawn()?;
    if let Some(mut input) = process.stdin.take() {
        futures::AsyncWriteExt::write_all(&mut input, description.as_bytes()).await?;
    }
    let output = process.output().await?;
    Ok(if output.status.success() {
        output.stdout
    } else {
        Vec::new()
    })
}

/// Where the Docker of this machine keeps the logins of registries.
#[derive(Clone)]
struct LocalDocker {
    config: PathBuf,
    /// Where the credential helpers are, when not on the `PATH`.
    helper_directory: Option<PathBuf>,
}

impl LocalDocker {
    fn find() -> Self {
        let directory = std::env::var_os("DOCKER_CONFIG")
            .filter(|directory| !directory.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| paths::home_dir().join(".docker"));
        Self {
            config: directory.join("config.json"),
            helper_directory: None,
        }
    }
}

/// The host of a registry, as it is named in the Docker configuration or
/// asked of a credential helper.
fn registry_host(server: &str) -> &str {
    let host = server
        .strip_prefix("https://")
        .or_else(|| server.strip_prefix("http://"))
        .unwrap_or(server);
    host.split_once('/').map_or(host, |(host, _)| host)
}

/// Answers a request of the Docker credential helper of the container, which
/// is the operation on a line followed by the registry, with the login that
/// the Docker of this machine has for that registry. No answer means none.
///
/// See: https://github.com/docker/docker-credential-helpers#development
async fn answer_docker_credential_request(
    local_docker: LocalDocker,
    request: Vec<u8>,
) -> std::io::Result<Vec<u8>> {
    #[derive(serde::Serialize)]
    #[serde(rename_all = "PascalCase")]
    struct Credentials<'a> {
        #[serde(rename = "ServerURL")]
        server_url: &'a str,
        username: &'a str,
        secret: &'a str,
    }

    let request = String::from_utf8_lossy(&request);
    let Some(("get", server)) = request.split_once('\n') else {
        return Ok(Vec::new());
    };
    let server = server.trim();
    let Ok(config) = smol::fs::read(&local_docker.config).await else {
        return Ok(Vec::new());
    };
    let config: serde_json::Value = match serde_json::from_slice(&config) {
        Ok(config) => config,
        Err(error) => {
            log::warn!("Ignoring {:?}: {error}", local_docker.config);
            return Ok(Vec::new());
        }
    };
    let registry = registry_host(server);

    let helper = config
        .get("credHelpers")
        .and_then(|helpers| helpers.get(registry).or_else(|| helpers.get(server)))
        .or_else(|| config.get("credsStore"))
        .and_then(|helper| helper.as_str())
        .filter(|helper| !helper.is_empty());
    if let Some(helper) = helper {
        let program = format!("docker-credential-{helper}");
        let program = match &local_docker.helper_directory {
            Some(directory) => directory.join(&program),
            None => PathBuf::from(program),
        };
        let mut command = util::command::new_command(&program);
        command
            .arg("get")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut process = command.spawn()?;
        if let Some(mut input) = process.stdin.take() {
            futures::AsyncWriteExt::write_all(&mut input, server.as_bytes()).await?;
        }
        let output = process.output().await?;
        // The helper has no login for registries the user never logged in to.
        if output.status.success() {
            return Ok(output.stdout);
        }
    }

    let login = config
        .get("auths")
        .and_then(|logins| logins.as_object())
        .and_then(|logins| {
            logins
                .iter()
                .find(|(logged_in_server, _)| registry_host(logged_in_server) == registry)
        })
        .map(|(_, login)| login);
    let Some(login) = login else {
        return Ok(Vec::new());
    };
    if let Some(identity_token) = login.get("identitytoken").and_then(|token| token.as_str()) {
        return Ok(serde_json::to_vec(&Credentials {
            server_url: server,
            username: "<token>",
            secret: identity_token,
        })?);
    }
    let decoded = login
        .get("auth")
        .and_then(|encoded| encoded.as_str())
        .and_then(|encoded| {
            use base64::Engine as _;
            base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .ok()
        })
        .and_then(|decoded| String::from_utf8(decoded).ok());
    let Some((username, secret)) = decoded
        .as_deref()
        .and_then(|decoded| decoded.split_once(':'))
    else {
        return Ok(Vec::new());
    };
    Ok(serde_json::to_vec(&Credentials {
        server_url: server,
        username,
        secret,
    })?)
}

/// The GPG programs of this machine.
#[derive(Clone)]
struct LocalGpg {
    gpg: String,
    gpgconf: String,
}

impl LocalGpg {
    fn find() -> Option<Self> {
        Some(Self {
            gpg: "gpg".to_string(),
            gpgconf: "gpgconf".to_string(),
        })
    }
}

/// The value of a line of `gpgconf --list-dirs`, in which characters such as
/// the colon of a Windows drive are percent-escaped.
fn unescape_gpgconf_value(value: &str) -> String {
    let mut unescaped = Vec::with_capacity(value.len());
    let mut index = 0;
    while let Some(&byte) = value.as_bytes().get(index) {
        let escaped = value
            .get(index + 1..index + 3)
            .filter(|_| byte == b'%')
            .and_then(|digits| u8::from_str_radix(digits, 16).ok());
        match escaped {
            Some(decoded) => {
                unescaped.push(decoded);
                index += 3;
            }
            None => {
                unescaped.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&unescaped).into_owned()
}

/// Connects to a GPG agent through the socket emulation of GnuPG for
/// Windows: a file with the port the agent listens on, then the nonce it
/// expects to be sent first.
async fn connect_to_emulated_socket(socket: &str) -> std::io::Result<smol::net::TcpStream> {
    let invalid = || {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{socket} is not the socket of a GPG agent"),
        )
    };
    let contents = smol::fs::read(socket).await?;
    let newline = contents
        .iter()
        .position(|byte| *byte == b'\n')
        .ok_or_else(invalid)?;
    let port: u16 = std::str::from_utf8(&contents[..newline])
        .ok()
        .and_then(|port| port.trim().parse().ok())
        .ok_or_else(invalid)?;
    let nonce = contents
        .get(newline + 1..newline + 17)
        .ok_or_else(invalid)?;
    let mut stream = smol::net::TcpStream::connect(("127.0.0.1", port)).await?;
    futures::AsyncWriteExt::write_all(&mut stream, nonce).await?;
    Ok(stream)
}

#[cfg(unix)]
async fn connect_to_gpg_agent(
    socket: String,
) -> std::io::Result<futures::future::Either<smol::net::unix::UnixStream, smol::net::TcpStream>> {
    if smol::fs::metadata(&socket).await?.is_file() {
        Ok(futures::future::Either::Right(
            connect_to_emulated_socket(&socket).await?,
        ))
    } else {
        Ok(futures::future::Either::Left(
            smol::net::unix::UnixStream::connect(socket).await?,
        ))
    }
}

#[cfg(not(unix))]
async fn connect_to_gpg_agent(socket: String) -> std::io::Result<smol::net::TcpStream> {
    connect_to_emulated_socket(&socket).await
}

/// Gives the container the public keys of this machine, then relays the
/// connections made to the socket of the GPG agent of the container to the
/// agent of this machine, until the container is done.
async fn relay_gpg_agent(
    local_gpg: LocalGpg,
    remote_binary_path: String,
    in_container: impl Fn(&[&str]) -> Result<util::command::Command>,
) -> Result<()> {
    async fn only_line(mut command: util::command::Command) -> Result<String> {
        let output = command
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .await?;
        let line = String::from_utf8_lossy(&output.stdout).trim().to_string();
        anyhow::ensure!(output.status.success() && !line.is_empty(), "no answer");
        Ok(unescape_gpgconf_value(&line))
    }

    // The socket that serves the programs of other machines: the agent
    // does not let them read or change the private keys.
    let mut local_socket_query = util::command::new_command(&local_gpg.gpgconf);
    local_socket_query.args(["--list-dirs", "agent-extra-socket"]);
    let local_socket = only_line(local_socket_query)
        .await
        .context("asking the gpgconf of this machine for the socket of the agent")?;
    let container_socket = only_line(in_container(&["gpgconf", "--list-dirs", "agent-socket"])?)
        .await
        .context("asking the gpgconf of the container for the socket of the agent")?;

    for (export, import) in [
        ("--export", "--import"),
        ("--export-ownertrust", "--import-ownertrust"),
    ] {
        let exported = util::command::new_command(&local_gpg.gpg)
            .arg(export)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .await
            .with_context(|| format!("running gpg {export}"))?;
        if !exported.status.success() || exported.stdout.is_empty() {
            continue;
        }
        let mut importing = in_container(&["gpg", import])?
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("running gpg {import} in the container"))?;
        if let Some(mut input) = importing.stdin.take() {
            futures::AsyncWriteExt::write_all(&mut input, &exported.stdout).await?;
        }
        if !importing.status().await?.success() {
            log::warn!("gpg {import} failed in the dev container");
        }
    }

    let mut relay = in_container(&[&remote_binary_path, "socket-relay", &container_socket])?
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("starting the socket relay of the remote server")?;
    let from_container = relay.stdout.take().context("relay has no output")?;
    let to_container = relay.stdin.take().context("relay has no input")?;
    ssh_agent::relay_streams(from_container, to_container, move || {
        connect_to_gpg_agent(local_socket.clone())
    })
    .await
}

/// The git credentials of this machine, made available in the container.
struct GitCredentialForwarding {
    /// What configures git in the container to ask for them.
    environment: Vec<(String, String)>,
    relay: Task<()>,
}

/// The Docker logins of this machine, made available in the container.
struct DockerCredentialForwarding {
    /// What tells the credential helper of the container how to ask for them.
    environment: Vec<(String, String)>,
    relay: Task<()>,
}

/// The SSH agent of this machine, made available in the container.
struct SshAgentForwarding {
    /// The socket of the agent in the container.
    socket: String,
    relay: Task<()>,
}

#[derive(Default)]
struct PortForwards {
    /// The ports relaying connections, by port of the container.
    relayed: BTreeMap<u16, RelayedPort>,
    /// The declared ports that something else serves on this machine.
    served_locally: BTreeSet<u16>,
    /// The ports that were forwarded because a program listens on them.
    detected: BTreeSet<u16>,
    /// The command lines of the programs that listen on ports of the
    /// container, where they can be told.
    listening_commands: BTreeMap<u16, String>,
    /// The ports that were opened in the browser, for those to open only once.
    opened_in_browser: BTreeSet<u16>,
    detection: Option<Task<()>>,
    detected_ports_sender: Option<UnboundedSender<DetectedPort>>,
    /// Kept until it is asked for, so that the ports detected before then
    /// are not lost.
    detected_ports_receiver: Option<UnboundedReceiver<DetectedPort>>,
    unforwarded_ports_sender: Option<UnboundedSender<UnforwardedPort>>,
    /// Kept until it is asked for, as the declared ports are forwarded
    /// before anything can ask.
    unforwarded_ports_receiver: Option<UnboundedReceiver<UnforwardedPort>>,
}

struct RelayedPort {
    local_port: u16,
    _relay: Task<()>,
}

impl PortForwards {
    fn detected_ports_sender(&mut self) -> UnboundedSender<DetectedPort> {
        if let Some(sender) = &self.detected_ports_sender {
            return sender.clone();
        }
        let (sender, receiver) = futures::channel::mpsc::unbounded();
        self.detected_ports_sender = Some(sender.clone());
        self.detected_ports_receiver = Some(receiver);
        sender
    }

    fn unforwarded_ports_sender(&mut self) -> UnboundedSender<UnforwardedPort> {
        if let Some(sender) = &self.unforwarded_ports_sender {
            return sender.clone();
        }
        let (sender, receiver) = futures::channel::mpsc::unbounded();
        self.unforwarded_ports_sender = Some(sender.clone());
        self.unforwarded_ports_receiver = Some(receiver);
        sender
    }
}

/// How long a forwarded connection waits for the port to accept it.
const PORT_FORWARD_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// What happens to the container once the last project using it is closed.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ShutdownAction {
    None,
    StopContainer,
    StopCompose { project: String },
}

impl DockerExecConnection {
    fn remote_binary_path(&self) -> Result<String> {
        let relative_path = self
            .remote_binary_relpath
            .as_ref()
            .context("Remote binary path not set")?;
        Ok(format!(
            "{}/{}",
            self.remote_dir_for_server.trim_end_matches('/'),
            relative_path.display(PathStyle::Unix),
        ))
    }

    pub async fn new(
        connection_options: DockerConnectionOptions,
        host: Option<Arc<dyn RemoteConnection>>,
        delegate: Arc<dyn RemoteClientDelegate>,
        cx: &mut AsyncApp,
    ) -> Result<Self> {
        anyhow::ensure!(
            connection_options.host.is_some() == host.is_some(),
            "a connection to the dev container host is required exactly when a host is configured"
        );
        let mut this = Self {
            host,
            remote_dir_for_server: "/".to_string(),
            server_environment: Vec::new(),
            remote_binary_relpath: None,
            connection_options,
            remote_platform: None,
            os_version: None,
            path_style: None,
            shell: "sh".to_owned(),
            shutdown_action: ShutdownAction::None,
            forward_ports: Vec::new(),
            published_ports: BTreeSet::new(),
            shares_local_network: false,
            ports_attributes: PortsAttributes::default(),
            dev_container_origin: None,
            port_forwards: Default::default(),
            local_ssh_agent: LocalAgent::find(),
            ssh_agent_forwarding: Default::default(),
            local_git: Some("git".to_string()),
            local_gpg: LocalGpg::find(),
            gpg_agent_forwarding: Default::default(),
            git_credential_forwarding: Default::default(),
            local_docker: Some(LocalDocker::find()),
            docker_credential_forwarding: Default::default(),
            executor: cx.background_executor().clone(),
        };
        let (release_channel, version, commit) = cx.update(|cx| {
            (
                ReleaseChannel::global(cx),
                AppVersion::global(cx),
                AppCommitSha::try_global(cx),
            )
        });
        let post_start = this.resume_container().await?;
        cx.background_spawn(async move {
            post_start
                .await
                .context("running the postStartCommand of the dev container")
                .log_err();
        })
        .detach();
        let remote_platform = this.check_remote_platform().await?;

        this.path_style = match remote_platform.os {
            RemoteOs::Windows => Some(PathStyle::Windows),
            _ => Some(PathStyle::Unix),
        };

        this.remote_platform = Some(remote_platform);
        log::info!("Remote platform discovered: {:?}", this.remote_platform);

        this.os_version = this.discover_os_version(remote_platform.os).await;
        log::info!("Remote OS version discovered: {:?}", this.os_version);

        this.shell = this.discover_shell().await;
        log::info!("Remote shell discovered: {}", this.shell);

        let install_directory = this
            .server_install_directory(SERVER_VOLUME_DIRECTORY, SERVER_FALLBACK_DIRECTORIES)
            .await?;
        this.remote_dir_for_server = install_directory.directory;
        this.server_environment = install_directory.environment;

        this.remote_binary_relpath = Some(
            this.ensure_server_binary(
                &delegate,
                release_channel,
                version,
                &this.remote_dir_for_server,
                commit,
                cx,
            )
            .await?,
        );
        this.start_port_forwards().await;
        if this.path_style() != PathStyle::Windows
            && let Err(error) = this.forward_detected_ports()
        {
            log::warn!("Not forwarding the ports that are listened on: {error:#}");
        }

        Ok(this)
    }

    fn docker_cli(&self) -> &str {
        match &self.connection_options.engine {
            Some(engine) => engine,
            None if self.connection_options.use_podman => "podman",
            None => "docker",
        }
    }

    /// Run a shell command inside the container and reliably extract its output
    /// using unique delimiters, so that shell initialization noise (e.g. from
    /// BASH_ENV or .bashrc) does not corrupt the result.
    async fn run_docker_exec_delimited(&self, script: &str) -> Result<String> {
        const MARKER: &str = "=====ZED_DELIM_7f3a9c=====";
        let wrapped =
            format!("printf '{MARKER}'; {script}; __exit=$?; printf '{MARKER}'; exit $__exit");
        let output = self
            .run_docker_exec("sh", None, &Default::default(), &["-c", &wrapped])
            .await?;
        let start = output.find(MARKER).map(|i| i + MARKER.len()).unwrap_or(0);
        let end = output[start..]
            .find(MARKER)
            .map(|i| start + i)
            .unwrap_or(output.len());
        Ok(output[start..end].to_string())
    }

    async fn discover_shell(&self) -> String {
        let default_shell = "sh";
        match self.run_docker_exec_delimited("echo $SHELL").await {
            Ok(shell) => match shell.trim() {
                "" => {
                    log::info!("$SHELL is not set, checking passwd for user");
                }
                shell => {
                    return shell.to_owned();
                }
            },
            Err(e) => {
                log::error!("Failed to get $SHELL: {e}. Checking passwd for user");
            }
        }

        match self
            .run_docker_exec_delimited("getent passwd \"$(id -un)\" | cut -d: -f7")
            .await
        {
            Ok(shell) => match shell.trim() {
                "" => {
                    log::info!("No shell found in passwd, falling back to {default_shell}");
                }
                shell => {
                    return shell.to_owned();
                }
            },
            Err(e) => {
                log::info!("Error getting shell from passwd: {e}. Falling back to {default_shell}");
            }
        }
        default_shell.to_owned()
    }

    async fn check_remote_platform(&self) -> Result<RemotePlatform> {
        let uname = self.run_docker_exec_delimited("uname -sm").await?;
        parse_platform(&uname)
    }

    /// Best-effort detection of the container's OS version for telemetry.
    async fn discover_os_version(&self, os: RemoteOs) -> Option<String> {
        let (program, args) = super::os_version_command(os);
        match self
            .run_docker_exec(program, None, &Default::default(), args)
            .await
        {
            Ok(output) => super::parse_os_version(os, &output),
            Err(error) => {
                log::warn!("Failed to determine remote OS version: {error:#}");
                None
            }
        }
    }

    async fn ensure_server_binary(
        &self,
        delegate: &Arc<dyn RemoteClientDelegate>,
        release_channel: ReleaseChannel,
        version: SemanticVersion,
        remote_dir_for_server: &str,
        commit: Option<AppCommitSha>,
        cx: &mut AsyncApp,
    ) -> Result<Arc<RelPath>> {
        let remote_platform = self
            .remote_platform
            .context("No remote platform defined; cannot proceed.")?;

        let version_str = match release_channel {
            ReleaseChannel::Nightly => {
                let commit = commit.map(|s| s.full()).unwrap_or_default();
                format!("{}-{}", version, commit)
            }
            ReleaseChannel::Dev => "build".to_string(),
            _ => version.to_string(),
        };
        let binary_name = format!(
            "zed-remote-server-{}-{}",
            release_channel.dev_name(),
            version_str
        );
        let dst_path =
            paths::remote_server_dir_relative().join(RelPath::from_unix_str(&binary_name).unwrap());

        let binary_exists_on_server = self
            .run_docker_exec(
                &dst_path.display(self.path_style()),
                Some(&remote_dir_for_server),
                &Default::default(),
                &["version"],
            )
            .await
            .is_ok();
        #[cfg(any(debug_assertions, feature = "build-remote-server-binary"))]
        if let Some(remote_server_path) = super::build_remote_server_from_source(
            &remote_platform,
            delegate.as_ref(),
            binary_exists_on_server,
            cx,
        )
        .await?
        {
            let tmp_path = paths::remote_server_dir_relative().join(
                RelPath::from_unix_str(&format!(
                    "download-{}-{}",
                    std::process::id(),
                    remote_server_path.file_name().unwrap().to_string_lossy()
                ))
                .unwrap(),
            );
            self.upload_local_server_binary(
                &remote_server_path,
                &tmp_path,
                &remote_dir_for_server,
                delegate,
                cx,
            )
            .await?;
            self.extract_server_binary(&dst_path, &tmp_path, &remote_dir_for_server, delegate, cx)
                .await?;
            return Ok(dst_path.into());
        }

        if binary_exists_on_server {
            return Ok(dst_path.into());
        }

        let wanted_version = cx.update(|cx| match release_channel {
            ReleaseChannel::Nightly => Ok(None),
            ReleaseChannel::Dev => {
                anyhow::bail!(
                    "ZED_BUILD_REMOTE_SERVER is not set and no remote server exists at ({:?})",
                    dst_path
                )
            }
            _ => Ok(Some(AppVersion::global(cx))),
        })?;

        let tmp_path_gz = paths::remote_server_dir_relative().join(
            RelPath::from_unix_str(&format!(
                "{}-download-{}.gz",
                binary_name,
                std::process::id()
            ))
            .unwrap(),
        );
        if !self.connection_options.upload_binary_over_docker_exec
            && let Some(url) = delegate
                .get_download_url(remote_platform, release_channel, wanted_version.clone(), cx)
                .await?
        {
            match self
                .download_binary_on_server(&url, &tmp_path_gz, &remote_dir_for_server, delegate, cx)
                .await
            {
                Ok(_) => {
                    self.extract_server_binary(
                        &dst_path,
                        &tmp_path_gz,
                        &remote_dir_for_server,
                        delegate,
                        cx,
                    )
                    .await
                    .context("extracting server binary")?;
                    return Ok(dst_path.into());
                }
                Err(e) => {
                    log::error!(
                        "Failed to download binary on server, attempting to download locally and then upload it the server: {e:#}",
                    )
                }
            }
        }

        let src_path = delegate
            .download_server_binary_locally(remote_platform, release_channel, wanted_version, cx)
            .await
            .context("downloading server binary locally")?;
        self.upload_local_server_binary(
            &src_path,
            &tmp_path_gz,
            &remote_dir_for_server,
            delegate,
            cx,
        )
        .await
        .context("uploading server binary")?;
        self.extract_server_binary(
            &dst_path,
            &tmp_path_gz,
            &remote_dir_for_server,
            delegate,
            cx,
        )
        .await
        .context("extracting server binary")?;
        Ok(dst_path.into())
    }

    /// The directory of the container the server is installed under: the
    /// home directory of the user, or another one when that one cannot hold
    /// programs, as in a container with a read-only file system or whose user
    /// has no home directory.
    async fn server_install_directory(
        &self,
        volume_directory: &str,
        fallback_directories: &[&str],
    ) -> Result<ServerInstallDirectory> {
        let quoted_volume_directory = ShellKind::Posix
            .try_quote(volume_directory)
            .context("shell quoting")?;
        let mut quoted_fallback_directories = String::new();
        for fallback_directory in fallback_directories {
            quoted_fallback_directories.push(' ');
            quoted_fallback_directories.push_str(
                &ShellKind::Posix
                    .try_quote(fallback_directory)
                    .context("shell quoting")?,
            );
        }
        // Temporary directories are often mounted so that nothing in them can
        // be run, hence running a file and not only writing one. The volume
        // is shared by the users of every dev container, hence a directory
        // for each of them.
        let script = format!(
            r#"(volume={quoted_volume_directory}
user_volume=
failures=
if [ -d "$volume" ]; then
  user_volume="$volume/$(id -u)"
else
  failures="no volume is mounted at \`$volume\`"
fi
for directory in "$HOME" "$user_volume" "$XDG_CACHE_HOME" "${{TMPDIR:-/tmp}}"{quoted_fallback_directories}; do
  [ -n "$directory" ] || continue
  probe="$directory/.zed_server/.probe-$$"
  if ! mkdir -p "$directory/.zed_server" 2>/dev/null || ! printf '#!/bin/sh\n' > "$probe" 2>/dev/null; then
    failure="\`$directory\` cannot be written to"
  elif chmod +x "$probe" 2>/dev/null && "$probe" 2>/dev/null; then
    rm -f "$probe"
    printf '%s\n%s\n%s' "$directory" "$HOME" "${{HOSTNAME:-$(cat /etc/hostname 2>/dev/null)}}"
    exit 0
  else
    failure="\`$directory\` cannot run programs"
  fi
  rm -f "$probe" 2>/dev/null
  if [ "$directory" = "$HOME" ]; then
    failures="$failure${{failures:+, $failures}}"
  else
    failures="${{failures:+$failures, }}$failure"
  fi
done
printf '\n%s\n\n%s' "$HOME" "$failures")"#
        );
        let output = self.run_docker_exec_delimited(&script).await?;
        let mut lines = output.lines().map(str::trim);
        let directory = lines.next().unwrap_or_default();
        let home_directory = lines.next().unwrap_or_default();
        let host_name = lines.next().unwrap_or_default();
        let failures = lines.next().unwrap_or_default();
        anyhow::ensure!(
            !directory.is_empty(),
            "Zed found no directory in the container to install its server in: {failures}. \
             Rebuild the dev container, which mounts a volume for the server, or connect as a \
             user whose home directory can be written to."
        );
        let mut state_directory = format!("{}/.zed_server", directory.trim_end_matches('/'));
        // The state of a server is the one of a container, while the volume
        // outlives the containers and is mounted in all of them.
        if Path::new(directory).starts_with(volume_directory) && !host_name.is_empty() {
            state_directory = format!("{state_directory}/containers/{host_name}");
        }
        Ok(ServerInstallDirectory {
            directory: directory.to_string(),
            environment: if directory == home_directory {
                Vec::new()
            } else {
                [
                    ("XDG_DATA_HOME", "data"),
                    ("XDG_CONFIG_HOME", "config"),
                    ("XDG_CACHE_HOME", "cache"),
                ]
                .into_iter()
                .map(|(name, subdirectory)| {
                    (
                        name.to_string(),
                        format!("{state_directory}/{subdirectory}"),
                    )
                })
                .collect()
            },
        })
    }

    async fn extract_server_binary(
        &self,
        dst_path: &RelPath,
        tmp_path: &RelPath,
        remote_dir_for_server: &str,
        delegate: &Arc<dyn RemoteClientDelegate>,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        delegate.set_status(Some("Extracting remote development server"), cx);
        let server_mode = 0o755;

        let shell_kind = ShellKind::Posix;
        let orig_tmp_path = tmp_path.display(self.path_style());
        let server_mode = format!("{:o}", server_mode);
        let server_mode = shell_kind
            .try_quote(&server_mode)
            .context("shell quoting")?;
        let dst_path = dst_path.display(self.path_style());
        let dst_path = shell_kind.try_quote(&dst_path).context("shell quoting")?;
        let script = if let Some(tmp_path) = orig_tmp_path.strip_suffix(".gz") {
            let orig_tmp_path = shell_kind
                .try_quote(&orig_tmp_path)
                .context("shell quoting")?;
            let tmp_path = shell_kind.try_quote(&tmp_path).context("shell quoting")?;
            format!(
                "gunzip -f {orig_tmp_path} && chmod {server_mode} {tmp_path} && mv {tmp_path} {dst_path}",
            )
        } else {
            let orig_tmp_path = shell_kind
                .try_quote(&orig_tmp_path)
                .context("shell quoting")?;
            format!("chmod {server_mode} {orig_tmp_path} && mv {orig_tmp_path} {dst_path}",)
        };
        let args = shell_kind.args_for_shell(false, script.to_string());
        self.run_docker_exec(
            "sh",
            Some(&remote_dir_for_server),
            &Default::default(),
            &args,
        )
        .await
        .log_err();
        Ok(())
    }

    async fn upload_local_server_binary(
        &self,
        src_path: &Path,
        tmp_path_gz: &RelPath,
        remote_dir_for_server: &str,
        delegate: &Arc<dyn RemoteClientDelegate>,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        if let Some(parent) = tmp_path_gz.parent() {
            self.run_docker_exec(
                "mkdir",
                Some(remote_dir_for_server),
                &Default::default(),
                &["-p", parent.display(self.path_style()).as_ref()],
            )
            .await?;
        }

        let src_stat = smol::fs::metadata(&src_path).await?;
        let size = src_stat.len();

        let t0 = Instant::now();
        delegate.set_status(Some("Uploading remote development server"), cx);
        log::info!(
            "uploading remote development server to {:?} ({}kb)",
            tmp_path_gz,
            size / 1024
        );
        self.upload_file(src_path, tmp_path_gz, remote_dir_for_server, cx)
            .await
            .context("failed to upload server binary")?;
        log::info!("uploaded remote development server in {:?}", t0.elapsed());
        Ok(())
    }

    /// Uploads the regular files under `src_path` to the same paths under `dst_path`
    /// as the remote user, creating files with mode 600 and directories with mode 700;
    /// symlinks to files are uploaded as copies of their targets,
    /// other entries are not supported, and empty directories are not created.
    async fn upload_directory_as_remote_user(
        docker_cli: String,
        host: Option<Arc<dyn RemoteConnection>>,
        connection_options: DockerConnectionOptions,
        src_path: PathBuf,
        dst_path: String,
        executor: BackgroundExecutor,
    ) -> Result<()> {
        // More parallel podman --remote calls over SSH, as Podman machine makes,
        // start failing at sshd's default MaxStartups of 10.
        const MAX_CONCURRENT_UPLOADS: usize = 4;
        let mut files = Vec::new();
        let mut pending = vec![(src_path, dst_path)];
        while let Some((local_directory, remote_directory)) = pending.pop() {
            let mut entries = smol::fs::read_dir(&local_directory)
                .await
                .with_context(|| format!("failed to read {local_directory:?}"))?;
            while let Some(entry) = entries.next().await {
                let entry = entry?;
                let remote_path =
                    format!("{remote_directory}/{}", entry.file_name().to_string_lossy());
                if entry.file_type().await?.is_dir() {
                    pending.push((entry.path(), remote_path));
                } else {
                    files.push((entry.path(), remote_path));
                }
            }
        }

        let docker_cli = docker_cli.as_str();
        let host = host.as_ref();
        let connection_options = &connection_options;
        let executor = &executor;
        futures::stream::iter(files.into_iter().map(anyhow::Ok))
            .try_for_each_concurrent(
                MAX_CONCURRENT_UPLOADS,
                |(local_path, remote_path)| async move {
                    Self::upload_file_as_remote_user(
                        docker_cli,
                        host,
                        connection_options,
                        &local_path,
                        &remote_path,
                        executor,
                        EXIT_AFTER_UPLOAD_TIMEOUT,
                    )
                    .await
                },
            )
            .await
    }

    async fn upload_file_as_remote_user(
        docker_cli: &str,
        host: Option<&Arc<dyn RemoteConnection>>,
        connection_options: &DockerConnectionOptions,
        src_path: &Path,
        dst_path: &str,
        executor: &BackgroundExecutor,
        exit_timeout: Duration,
    ) -> Result<()> {
        let file = smol::fs::File::open(src_path)
            .await
            .with_context(|| format!("failed to read {src_path:?}"))?;
        // OrbStack can lose the end of an empty docker exec -i stdin
        // and leave cat waiting forever.
        let content = if file.metadata().await?.len() == 0 {
            None
        } else {
            Some(file)
        };
        let mut args = vec!["exec".to_string()];
        if content.is_some() {
            args.push("-i".to_string());
        }
        args.extend(
            [
                "-u",
                connection_options.remote_user.as_str(),
                connection_options.container_id.as_str(),
                "sh",
                "-c",
                r#"umask 077 && mkdir -p "${1%/*}" && cat > "$1""#,
                "sh",
                dst_path,
            ]
            .map(str::to_string),
        );
        let mut command = new_docker_command(docker_cli, host, args)?;
        command
            .kill_on_drop(true)
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        if content.is_some() {
            command.stdin(Stdio::piped());
        } else {
            command.stdin(Stdio::null());
        }
        async move {
            let mut child = command.spawn()?;
            let stdin = child.stdin.take();
            let copy = pin!(async move {
                if let Some(content) = content {
                    let mut stdin = stdin.context("failed to open the stdin of docker exec")?;
                    futures::io::copy(content, &mut stdin).await?;
                }
                anyhow::Ok(())
            });
            let output = pin!(child.output());
            let (written, output) = match future::select(copy, output).await {
                Either::Left((written, output)) => {
                    let Ok(output) = output.with_timeout(exit_timeout, executor).await else {
                        written?;
                        anyhow::bail!(
                            "{docker_cli} exec did not exit within {exit_timeout:?} after its input was closed"
                        );
                    };
                    (written, output)
                }
                Either::Right((output, copy)) => (copy.await, output),
            };
            let output = output?;
            let status = output.status;
            if !status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                anyhow::bail!("{docker_cli} exec ({status}): {}", stderr.trim());
            }
            written
        }
        .await
        .with_context(|| format!("failed to upload {src_path:?} -> {dst_path}"))
    }

    async fn upload_file(
        &self,
        src_path: &Path,
        dest_path: &RelPath,
        remote_dir_for_server: &str,
        cx: &AsyncApp,
    ) -> Result<()> {
        log::debug!("uploading file {:?} to {:?}", src_path, dest_path);

        let dest_path_str = dest_path.display(self.path_style());
        let full_server_path = format!("{}/{}", remote_dir_for_server, dest_path_str);

        let docker_cli = self.docker_cli().to_string();
        let host = self.host.clone();
        let connection_options = self.connection_options.clone();
        let src_path = src_path.to_path_buf();
        let executor = cx.background_executor().clone();
        cx.background_spawn(async move {
            Self::upload_file_as_remote_user(
                &docker_cli,
                host.as_ref(),
                &connection_options,
                &src_path,
                &full_server_path,
                &executor,
                EXIT_AFTER_UPLOAD_TIMEOUT,
            )
            .await
        })
        .await
    }

    /// Brings the container back to the state its project expects. The
    /// container of a project opened earlier may have been stopped since, by a
    /// reboot or by closing the project.
    ///
    /// Returns the `postStartCommand`s to run when the container had to be
    /// started. They are not awaited here because they may never return, like
    /// a development server.
    async fn resume_container(&mut self) -> Result<impl Future<Output = Result<()>> + use<>> {
        let container_id = self.connection_options.container_id.clone();
        let inspect = self
            .run_docker_command("inspect", &["--format", "{{json .}}", &container_id])
            .await
            .context("inspecting the dev container")?;
        let container =
            parse_container_inspect(&inspect).context("reading the state of the dev container")?;
        let labels = container.config.labels.clone().unwrap_or_default();
        self.shutdown_action = shutdown_action_from_labels(&labels);
        self.forward_ports = forwarded_ports(&labels);
        self.ports_attributes = PortsAttributes::from_labels(&labels);
        // The ports published on a remote machine are not served here, but
        // WSL makes the ones of its distributions reachable on this machine.
        self.published_ports = match &self.connection_options.host {
            None | Some(DockerHost::Wsl(_)) => container.ports_published_as_themselves(),
            Some(DockerHost::Ssh(_)) => BTreeSet::new(),
        };
        self.shares_local_network =
            self.connection_options.host.is_none() && container.uses_host_network();

        let workspace_folder = labels.get("devcontainer.local_folder").and_then(|folder| {
            let mounts = container.mounts.as_deref().unwrap_or_default();
            let mount = mounts.iter().find(|mount| &mount.source == folder)?;
            Some(mount.destination.as_str())
        });
        self.dev_container_origin =
            labels
                .get("devcontainer.local_folder")
                .map(|local_folder| DevContainerOrigin {
                    local_folder: local_folder.clone(),
                    config_file: labels.get("devcontainer.config_file").cloned(),
                    workspace_folder: workspace_folder.map(String::from),
                });

        let mut post_start_scripts = Vec::new();
        if !container.state.running {
            self.run_docker_command("start", &[&container_id])
                .await
                .context("starting the dev container")?;

            for script in metadata_post_start_scripts(&labels) {
                let mut commands = Vec::new();
                for arguments in script {
                    let Some((program, arguments)) = arguments.split_first() else {
                        continue;
                    };
                    let mut exec_arguments = vec!["exec".to_string()];
                    exec_arguments.extend(self.docker_exec_arguments(
                        program,
                        workspace_folder,
                        &HashMap::default(),
                        arguments,
                    ));
                    commands.push(new_docker_command(
                        self.docker_cli(),
                        self.host.as_ref(),
                        exec_arguments,
                    )?);
                }
                post_start_scripts.push(commands);
            }
        }

        Ok(async move {
            for commands in post_start_scripts {
                // The named commands of one script are independent of each
                // other and run in parallel; scripts run one after the other.
                let commands = commands.into_iter().map(|mut command| async move {
                    let output = command.output().await?;
                    anyhow::ensure!(
                        output.status.success(),
                        "postStartCommand failed: {}",
                        String::from_utf8_lossy(&output.stderr)
                    );
                    Ok(())
                });
                futures::future::try_join_all(commands).await?;
            }
            Ok(())
        })
    }

    /// The local command whose standard input and output are a connection to
    /// `port` in the container.
    fn port_forward_command(&self, port: u16) -> Result<CommandTemplate> {
        // The proxy runs in the container, where the other services of its
        // Docker Compose project are known by their names.
        let service = self
            .forward_ports
            .iter()
            .find(|target| target.port == port)
            .and_then(|target| target.host.as_deref());
        self.service_port_forward_command(service, port)
    }

    /// The local command whose standard input and output are a connection to
    /// `port` of `service`, or of the container itself without one.
    fn service_port_forward_command(
        &self,
        service: Option<&str>,
        port: u16,
    ) -> Result<CommandTemplate> {
        let address = match service {
            Some(service) => format!("{service}:{port}"),
            None => SocketAddr::from(([127, 0, 0, 1], port)).to_string(),
        };
        self.build_command(
            Some(self.remote_binary_path()?),
            &[
                "tcp".to_string(),
                address,
                PORT_FORWARD_CONNECT_TIMEOUT.as_millis().to_string(),
            ],
            &HashMap::default(),
            None,
            None,
            Interactive::No,
        )
    }

    /// Starts relaying the requests that programs of the container make to
    /// an SSH agent to the agent of this machine, and returns the socket they
    /// find it at. The identifier keeps the socket the same when reconnecting,
    /// as the remote server keeps running with the environment it started with.
    fn forward_ssh_agent(&self, unique_identifier: &str) -> Result<Option<String>> {
        let Some(forwarding) = self.start_ssh_agent_forwarding(unique_identifier)? else {
            return Ok(None);
        };
        let socket = forwarding.socket.clone();
        *self.ssh_agent_forwarding.lock() = Some(forwarding);
        Ok(Some(socket))
    }

    fn start_ssh_agent_forwarding(
        &self,
        unique_identifier: &str,
    ) -> Result<Option<SshAgentForwarding>> {
        let Some(agent) = self.local_ssh_agent.clone() else {
            return Ok(None);
        };
        if self
            .connection_options
            .remote_env
            .contains_key("SSH_AUTH_SOCK")
            || self.path_style() == PathStyle::Windows
        {
            return Ok(None);
        }
        let socket = format!("/tmp/zed-ssh-agent-{}.sock", socket_name(unique_identifier));
        let relay = self.start_relay("ssh-agent", &socket, move |request| {
            let agent = agent.clone();
            smol::unblock(move || agent.exchange(&request))
        })?;
        Ok(Some(SshAgentForwarding { socket, relay }))
    }

    /// Has the GPG agent of this machine sign and decrypt for the programs of
    /// the container, which are given the public keys of this machine. This
    /// happens in the background: a machine or a container without GPG is
    /// left alone.
    fn forward_gpg_agent(&self) -> Result<()> {
        let Some(local_gpg) = self.local_gpg.clone() else {
            return Ok(());
        };
        if self.path_style() == PathStyle::Windows {
            return Ok(());
        }
        let docker_cli = self.docker_cli().to_string();
        let host = self.host.clone();
        let exec_arguments = vec![
            "exec".to_string(),
            "-u".to_string(),
            self.connection_options.remote_user.clone(),
            "-i".to_string(),
            self.connection_options.container_id.clone(),
        ];
        let remote_binary_path = self.remote_binary_path()?;
        let in_container = move |program: &[&str]| {
            let mut arguments = exec_arguments.clone();
            arguments.extend(program.iter().map(|argument| argument.to_string()));
            new_docker_command(&docker_cli, host.as_ref(), arguments)
        };
        let forwarding = self.executor.spawn(async move {
            if let Err(error) = relay_gpg_agent(local_gpg, remote_binary_path, in_container).await {
                log::info!("Not forwarding the GPG agent: {error:#}");
            }
        });
        *self.gpg_agent_forwarding.lock() = Some(forwarding);
        Ok(())
    }

    /// Has git in the container ask the git of this machine for credentials,
    /// and returns the environment that configures it to.
    fn forward_git_credentials(&self, unique_identifier: &str) -> Result<Vec<(String, String)>> {
        let Some(forwarding) = self.start_git_credential_forwarding(unique_identifier)? else {
            return Ok(Vec::new());
        };
        let environment = forwarding.environment.clone();
        *self.git_credential_forwarding.lock() = Some(forwarding);
        Ok(environment)
    }

    fn start_git_credential_forwarding(
        &self,
        unique_identifier: &str,
    ) -> Result<Option<GitCredentialForwarding>> {
        let Some(git) = self.local_git.clone() else {
            return Ok(None);
        };
        if self
            .connection_options
            .remote_env
            .contains_key("GIT_CONFIG_COUNT")
            || self.path_style() == PathStyle::Windows
        {
            return Ok(None);
        }
        let socket = format!(
            "/tmp/zed-git-credential-{}.sock",
            socket_name(unique_identifier)
        );
        let quote = |argument: String| {
            ShellKind::Posix
                .try_quote(&argument)
                .map(|quoted| quoted.into_owned())
                .with_context(|| format!("quoting {argument:?} for a git credential helper"))
        };
        let helper = format!(
            "{} git-credential {}",
            quote(self.remote_binary_path()?)?,
            quote(socket.clone())?
        );
        let relay = self.start_relay("git-credential-relay", &socket, move |request| {
            answer_git_credential_request(git.clone(), request)
        })?;
        // The empty value drops the helpers of the configuration files, such
        // as the one of the copied `~/.gitconfig`, which the container lacks.
        let environment = vec![
            ("GIT_CONFIG_COUNT".to_string(), "2".to_string()),
            (
                "GIT_CONFIG_KEY_0".to_string(),
                "credential.helper".to_string(),
            ),
            ("GIT_CONFIG_VALUE_0".to_string(), String::new()),
            (
                "GIT_CONFIG_KEY_1".to_string(),
                "credential.helper".to_string(),
            ),
            ("GIT_CONFIG_VALUE_1".to_string(), format!("!{helper}")),
        ];
        Ok(Some(GitCredentialForwarding { environment, relay }))
    }

    /// Has the Docker credential helper that Zed installs in dev containers
    /// ask this machine for the logins of registries, and returns the
    /// environment that tells it how to.
    fn forward_docker_credentials(&self, unique_identifier: &str) -> Result<Vec<(String, String)>> {
        let Some(forwarding) = self.start_docker_credential_forwarding(unique_identifier)? else {
            return Ok(Vec::new());
        };
        let environment = forwarding.environment.clone();
        *self.docker_credential_forwarding.lock() = Some(forwarding);
        Ok(environment)
    }

    fn start_docker_credential_forwarding(
        &self,
        unique_identifier: &str,
    ) -> Result<Option<DockerCredentialForwarding>> {
        let Some(local_docker) = self.local_docker.clone() else {
            return Ok(None);
        };
        if self.path_style() == PathStyle::Windows {
            return Ok(None);
        }
        let socket = format!(
            "/tmp/zed-docker-credential-{}.sock",
            socket_name(unique_identifier)
        );
        let relay = self.start_relay("docker-credential-relay", &socket, move |request| {
            answer_docker_credential_request(local_docker.clone(), request)
        })?;
        let environment = vec![
            (
                "ZED_DOCKER_CREDENTIAL_SERVER".to_string(),
                self.remote_binary_path()?,
            ),
            ("ZED_DOCKER_CREDENTIAL_SOCK".to_string(), socket),
        ];
        Ok(Some(DockerCredentialForwarding { environment, relay }))
    }

    /// Runs a subcommand of the remote server in the container that listens
    /// on `socket` and writes the requests it receives there to its output,
    /// and answers each of them with `exchange`.
    fn start_relay<Exchange>(
        &self,
        subcommand: &str,
        socket: &str,
        exchange: impl Fn(Vec<u8>) -> Exchange + Send + 'static,
    ) -> Result<Task<()>>
    where
        Exchange: Future<Output = std::io::Result<Vec<u8>>> + Send,
    {
        let mut command = new_docker_command(
            self.docker_cli(),
            self.host.as_ref(),
            vec![
                "exec".to_string(),
                "-u".to_string(),
                self.connection_options.remote_user.clone(),
                "-i".to_string(),
                self.connection_options.container_id.clone(),
                self.remote_binary_path()?,
                subcommand.to_string(),
                socket.to_string(),
            ],
        )?;
        command
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut process = command
            .spawn()
            .with_context(|| format!("starting the {subcommand} of the remote server"))?;
        let requests = process.stdout.take().context("relay has no output")?;
        let responses = process.stdin.take().context("relay has no input")?;
        let subcommand = subcommand.to_string();
        Ok(self.executor.spawn(async move {
            // Dropping the process with the task ends it in the container too.
            let _process = process;
            if let Err(error) = ssh_agent::relay(requests, responses, exchange).await {
                log::warn!("The {subcommand} of the remote server stopped: {error:#}");
            }
        }))
    }

    /// Makes the ports the container asks to forward reachable on this
    /// machine. A port that cannot be listened on is taken to be served
    /// already, as it is when a container engine running here publishes it.
    /// Makes the ports that programs of the container start listening on
    /// reachable on this machine, for as long as they are listened on. The
    /// remote server writes the ports each time they change.
    fn forward_detected_ports(&self) -> Result<()> {
        // Relaying a port would listen on another port of this machine,
        // which would be detected and relayed in turn, without end.
        if self.shares_local_network {
            return Ok(());
        }
        let remote_server = self.remote_server_commands()?;
        let template = remote_server.command(vec!["listening-ports".to_string()])?;
        let mut command = util::command::new_command(template.program);
        command
            .args(template.args)
            .envs(template.env)
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut process = command
            .spawn()
            .context("asking the remote server for the ports that are listened on")?;
        let output = process
            .stdout
            .take()
            .context("the remote server has no output")?;
        let declared: BTreeSet<u16> = self
            .forward_ports
            .iter()
            .map(|target| target.port)
            .collect();
        let ports_attributes = self.ports_attributes.clone();
        let port_forwards = self.port_forwards.clone();
        let detected_ports = self.port_forwards.lock().detected_ports_sender();
        let unforwarded_ports = self.port_forwards.lock().unforwarded_ports_sender();
        let executor = self.executor.clone();
        let detection = self.executor.spawn(async move {
            // The remote server stops when its input is closed, which
            // dropping the process with this task does.
            let _process = process;
            let mut lines = futures::io::BufReader::new(output).lines();
            while let Some(Ok(line)) = lines.next().await {
                let listening_commands = listening_commands(&line);
                let listening: BTreeSet<u16> = listening_commands.keys().copied().collect();
                let (closed, opened) = {
                    let mut port_forwards = port_forwards.lock();
                    let closed: Vec<u16> = port_forwards
                        .detected
                        .difference(&listening)
                        .copied()
                        .collect();
                    for port in &closed {
                        port_forwards.detected.remove(port);
                        port_forwards.relayed.remove(port);
                    }
                    let opened: Vec<u16> = listening
                        .iter()
                        .copied()
                        .filter(|port| {
                            !declared.contains(port)
                                && !port_forwards.detected.contains(port)
                                && !port_forwards.relayed.contains_key(port)
                                && ports_attributes.forwards_when_detected(
                                    *port,
                                    listening_commands.get(port).and_then(|command| command.as_deref()),
                                )
                        })
                        .collect();
                    port_forwards.listening_commands = listening_commands
                        .iter()
                        .filter_map(|(port, command)| Some((*port, command.clone()?)))
                        .collect();
                    // A port the user stops forwarding stays stopped until
                    // it is listened on anew.
                    port_forwards.detected.extend(opened.iter().copied());
                    (closed, opened)
                };
                for port in closed {
                    log::info!("Port {port} of the dev container is no longer listened on");
                }
                for port in opened {
                    let command = listening_commands
                        .get(&port)
                        .and_then(|command| command.as_deref());
                    let address = SocketAddr::from(([127, 0, 0, 1], port)).to_string();
                    let forwarded = match remote_server.command(vec![
                        "tcp".to_string(),
                        address,
                        PORT_FORWARD_CONNECT_TIMEOUT.as_millis().to_string(),
                    ]) {
                        Ok(proxy_command) => {
                            relay_port(
                                port,
                                !ports_attributes.requires_local_port(port, command),
                                proxy_command,
                                &port_forwards,
                                &executor,
                            )
                            .await
                        }
                        Err(error) => Err(error),
                    };
                    match forwarded {
                        Ok(local_port) => {
                            log::info!(
                                "Forwarding port {port} of the dev container to local port {local_port}"
                            );
                            let detected_port = ports_attributes.describe_detected(
                                port,
                                local_port,
                                command,
                                &mut port_forwards.lock().opened_in_browser,
                            );
                            if let Some(detected_port) = detected_port {
                                // Nobody may be listening, which is fine.
                                detected_ports.unbounded_send(detected_port).ok();
                            }
                        }
                        Err(error) => {
                            log::info!("Not forwarding port {port}: {error:#}");
                            let unforwarded_port = UnforwardedPort {
                                port,
                                label: ports_attributes
                                    .describe(None, port, port, true, command)
                                    .label,
                                reason: format!("{error:#}"),
                            };
                            // Nobody may be listening, which is fine.
                            unforwarded_ports.unbounded_send(unforwarded_port).ok();
                        }
                    }
                }
            }
        });
        self.port_forwards.lock().detection = Some(detection);
        Ok(())
    }

    fn remote_server_commands(&self) -> Result<RemoteServerCommands> {
        let mut exec_arguments = vec![
            "exec".to_string(),
            "-u".to_string(),
            self.connection_options.remote_user.clone(),
        ];
        push_environment(&mut exec_arguments, &self.connection_options.remote_env);
        exec_arguments.push("-i".to_string());
        exec_arguments.push(self.connection_options.container_id.clone());
        exec_arguments.push(self.remote_binary_path()?);
        Ok(RemoteServerCommands {
            docker_cli: self.docker_cli().to_string(),
            host: self.host.clone(),
            exec_arguments,
        })
    }

    async fn start_port_forwards(&self) {
        for ForwardTarget { host, port } in &self.forward_ports {
            if self.shares_local_network && host.is_none() {
                self.port_forwards.lock().served_locally.insert(*port);
                continue;
            }
            // The local port of a port the engine publishes, here or for
            // another service of the Docker Compose project, is taken by the
            // engine itself; any other program leaves the port to another
            // local port.
            let may_be_served_locally = host.is_some() || self.published_ports.contains(port);
            let may_use_another_local_port =
                !may_be_served_locally && !self.ports_attributes.requires_local_port(*port, None);
            let forwarded = match self.port_forward_command(*port) {
                Ok(proxy_command) => {
                    relay_port(
                        *port,
                        may_use_another_local_port,
                        proxy_command,
                        &self.port_forwards,
                        &self.executor,
                    )
                    .await
                }
                Err(error) => Err(error),
            };
            match forwarded {
                Ok(local_port) => log::info!(
                    "Forwarding port {port} of the dev container to local port {local_port}"
                ),
                Err(error) if may_be_served_locally => {
                    log::info!("Not forwarding port {port}, which is served locally: {error:#}");
                    self.port_forwards.lock().served_locally.insert(*port);
                }
                Err(error) => {
                    log::warn!("Not forwarding port {port}: {error:#}");
                    let unforwarded_port = UnforwardedPort {
                        port: *port,
                        label: self
                            .ports_attributes
                            .describe(None, *port, *port, true, None)
                            .label,
                        reason: format!("{error:#}"),
                    };
                    // Nobody may be listening, which is fine.
                    self.port_forwards
                        .lock()
                        .unforwarded_ports_sender()
                        .unbounded_send(unforwarded_port)
                        .ok();
                }
            }
        }
    }

    async fn run_docker_command(
        &self,
        subcommand: &str,
        args: &[impl AsRef<str>],
    ) -> Result<String> {
        let mut command_args = vec![subcommand.to_string()];
        command_args.extend(args.iter().map(|arg| arg.as_ref().to_string()));
        let mut command = new_docker_command(self.docker_cli(), self.host.as_ref(), command_args)?;
        let output = command.output().await?;
        log::debug!(
            "{}: {:?}",
            redact_arguments(self.docker_cli(), subcommand, args),
            output.status
        );
        if !output.status.success() {
            anyhow::bail!(docker_command_error(
                self.docker_cli(),
                subcommand,
                args,
                &String::from_utf8_lossy(&output.stderr),
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }

    fn docker_exec_arguments(
        &self,
        inner_program: &str,
        working_directory: Option<&str>,
        env: &HashMap<String, String>,
        program_args: &[impl AsRef<str>],
    ) -> Vec<String> {
        let mut args = match working_directory {
            Some(dir) => vec!["-w".to_string(), dir.to_string()],
            None => vec![],
        };

        args.push("-u".to_string());
        args.push(self.connection_options.remote_user.clone());

        push_environment(&mut args, &self.connection_options.remote_env);
        push_environment(&mut args, env);

        args.push(self.connection_options.container_id.clone());
        args.push(inner_program.to_string());

        for arg in program_args {
            args.push(arg.as_ref().to_owned());
        }
        args
    }

    async fn run_docker_exec(
        &self,
        inner_program: &str,
        working_directory: Option<&str>,
        env: &HashMap<String, String>,
        program_args: &[impl AsRef<str>],
    ) -> Result<String> {
        let args = self.docker_exec_arguments(inner_program, working_directory, env, program_args);
        self.run_docker_command("exec", args.as_ref()).await
    }

    async fn download_binary_on_server(
        &self,
        url: &str,
        tmp_path_gz: &RelPath,
        remote_dir_for_server: &str,
        delegate: &Arc<dyn RemoteClientDelegate>,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        if let Some(parent) = tmp_path_gz.parent() {
            self.run_docker_exec(
                "mkdir",
                Some(remote_dir_for_server),
                &Default::default(),
                &["-p", parent.display(self.path_style()).as_ref()],
            )
            .await?;
        }

        delegate.set_status(Some("Downloading remote development server on host"), cx);

        match self
            .run_docker_exec(
                "curl",
                Some(remote_dir_for_server),
                &Default::default(),
                &[
                    "-f",
                    "-L",
                    url,
                    "-o",
                    &tmp_path_gz.display(self.path_style()),
                ],
            )
            .await
        {
            Ok(_) => {}
            Err(e) => {
                if self
                    .run_docker_exec("which", None, &Default::default(), &["curl"])
                    .await
                    .is_ok()
                {
                    return Err(e);
                }

                log::info!("curl is not available, trying wget");
                match self
                    .run_docker_exec(
                        "wget",
                        Some(remote_dir_for_server),
                        &Default::default(),
                        &[url, "-O", &tmp_path_gz.display(self.path_style())],
                    )
                    .await
                {
                    Ok(_) => {}
                    Err(e) => {
                        if self
                            .run_docker_exec("which", None, &Default::default(), &["wget"])
                            .await
                            .is_ok()
                        {
                            return Err(e);
                        } else {
                            anyhow::bail!("Neither curl nor wget is available");
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

#[async_trait(?Send)]
impl RemoteConnection for DockerExecConnection {
    fn has_wsl_interop(&self) -> bool {
        false
    }
    fn start_proxy(
        &self,
        unique_identifier: String,
        reconnect: bool,
        incoming_tx: UnboundedSender<Envelope>,
        outgoing_rx: UnboundedReceiver<Envelope>,
        connection_activity_tx: Sender<()>,
        delegate: Arc<dyn RemoteClientDelegate>,
        cx: &mut AsyncApp,
    ) -> Task<Result<i32>> {
        delegate.set_status(Some("Starting proxy"), cx);

        let Some(remote_binary_relpath) = self.remote_binary_relpath.clone() else {
            return Task::ready(Err(anyhow!("Remote binary path not set")));
        };

        let mut docker_args = vec!["exec".to_string()];

        push_environment(&mut docker_args, &self.connection_options.remote_env);
        match self.forward_ssh_agent(&unique_identifier) {
            Ok(Some(socket)) => {
                docker_args.push("-e".to_string());
                docker_args.push(format!("SSH_AUTH_SOCK={socket}"));
            }
            Ok(None) => {}
            Err(error) => log::warn!("Not forwarding the SSH agent: {error:#}"),
        }
        match self.forward_git_credentials(&unique_identifier) {
            Ok(environment) => {
                for (name, value) in environment {
                    docker_args.push("-e".to_string());
                    docker_args.push(format!("{name}={value}"));
                }
            }
            Err(error) => log::warn!("Not forwarding the git credentials: {error:#}"),
        }
        match self.forward_docker_credentials(&unique_identifier) {
            Ok(environment) => {
                for (name, value) in environment {
                    docker_args.push("-e".to_string());
                    docker_args.push(format!("{name}={value}"));
                }
            }
            Err(error) => log::warn!("Not forwarding the Docker credentials: {error:#}"),
        }
        if let Err(error) = self.forward_gpg_agent() {
            log::warn!("Not forwarding the GPG agent: {error:#}");
        }
        for env_var in ["RUST_LOG", "RUST_BACKTRACE", "ZED_GENERATE_MINIDUMPS"] {
            if let Some(value) = std::env::var(env_var).ok() {
                docker_args.push("-e".to_string());
                docker_args.push(format!("{env_var}={value}"));
            }
        }

        for (name, value) in &self.server_environment {
            docker_args.push("-e".to_string());
            docker_args.push(format!("{name}={value}"));
        }

        docker_args.extend([
            "-u".to_string(),
            self.connection_options.remote_user.to_string(),
            "-w".to_string(),
            self.remote_dir_for_server.clone(),
            "-i".to_string(),
            self.connection_options.container_id.to_string(),
        ]);

        let val = remote_binary_relpath
            .display(self.path_style())
            .into_owned();
        docker_args.push(val);
        docker_args.push("proxy".to_string());
        docker_args.push("--identifier".to_string());
        docker_args.push(unique_identifier);
        if reconnect {
            docker_args.push("--reconnect".to_string());
        }
        let mut command =
            match new_docker_command(self.docker_cli(), self.host.as_ref(), docker_args) {
                Ok(command) => command,
                Err(error) => return Task::ready(Err(error)),
            };
        command
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let Ok(child) = command.spawn() else {
            return Task::ready(Err(anyhow::anyhow!(
                "Failed to start remote server process"
            )));
        };

        cx.spawn(async move |cx| {
            super::handle_rpc_messages_over_child_process_stdio(
                child,
                incoming_tx,
                outgoing_rx,
                connection_activity_tx,
                cx,
            )
            .await
            .and_then(|status| {
                if status != 0 {
                    anyhow::bail!("Remote server exited with status {status}");
                }
                Ok(0)
            })
        })
    }

    fn upload_directory(
        &self,
        src_path: PathBuf,
        dest_path: RemotePathBuf,
        cx: &App,
    ) -> Task<Result<()>> {
        let upload_task = Self::upload_directory_as_remote_user(
            self.docker_cli().to_string(),
            self.host.clone(),
            self.connection_options.clone(),
            src_path,
            dest_path.to_string(),
            cx.background_executor().clone(),
        );

        cx.background_spawn(upload_task)
    }

    async fn kill(&self) -> Result<()> {
        Ok(())
    }

    fn close(&self) -> futures::future::BoxFuture<'static, Result<()>> {
        let docker_cli = self.docker_cli().to_string();
        let host = self.host.clone();
        let run = move |arguments: Vec<String>| {
            let command = new_docker_command(&docker_cli, host.as_ref(), arguments);
            async move { anyhow::Ok(command?.output().await?) }
        };
        match self.shutdown_action.clone() {
            ShutdownAction::None => future::ready(Ok(())).boxed(),
            ShutdownAction::StopContainer => {
                let container_id = self.connection_options.container_id.clone();
                async move {
                    let output = run(vec!["stop".to_string(), container_id])
                        .await
                        .context("stopping the dev container")?;
                    anyhow::ensure!(
                        output.status.success(),
                        "stopping the dev container: {}",
                        String::from_utf8_lossy(&output.stderr)
                    );
                    Ok(())
                }
                .boxed()
            }
            ShutdownAction::StopCompose { project } => async move {
                let failure = "stopping the services of the dev container";
                let output = run(vec![
                    "compose".to_string(),
                    "-p".to_string(),
                    project.clone(),
                    "stop".to_string(),
                ])
                .await
                .context(failure)?;
                if output.status.success() {
                    return Ok(());
                }
                // An engine without a `compose` command, whose project was
                // started by a standalone Docker Compose, can still stop the
                // containers of the project.
                let compose_failure = String::from_utf8_lossy(&output.stderr).into_owned();
                let listed = run(vec![
                    "ps".to_string(),
                    "-q".to_string(),
                    "--filter".to_string(),
                    format!("label=com.docker.compose.project={project}"),
                ])
                .await
                .context(failure)?;
                let containers: Vec<String> = String::from_utf8_lossy(&listed.stdout)
                    .lines()
                    .map(|line| line.trim().to_string())
                    .filter(|line| !line.is_empty())
                    .collect();
                anyhow::ensure!(
                    listed.status.success() && !containers.is_empty(),
                    "{failure}: {compose_failure}"
                );
                let mut arguments = vec!["stop".to_string()];
                arguments.extend(containers);
                let output = run(arguments).await.context(failure)?;
                anyhow::ensure!(
                    output.status.success(),
                    "{failure}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                Ok(())
            }
            .boxed(),
        }
    }

    fn forwarded_ports(&self) -> Vec<ForwardedPort> {
        let port_forwards = self.port_forwards.lock();
        let mut forwarded_ports: Vec<ForwardedPort> = port_forwards
            .relayed
            .iter()
            .map(|(port, relayed)| (*port, relayed.local_port, true))
            .chain(
                port_forwards
                    .served_locally
                    .iter()
                    .map(|port| (*port, *port, false)),
            )
            .map(|(port, local_port, relayed)| {
                let service = self
                    .forward_ports
                    .iter()
                    .find(|target| target.port == port)
                    .and_then(|target| target.host.as_deref());
                let command = port_forwards
                    .listening_commands
                    .get(&port)
                    .map(|command| command.as_str());
                self.ports_attributes
                    .describe(service, port, local_port, relayed, command)
            })
            .collect();
        forwarded_ports.sort_by_key(|forwarded| forwarded.port);
        forwarded_ports
    }

    fn forward_port(&self, port: u16) -> futures::future::BoxFuture<'static, Result<u16>> {
        let proxy_command = self.port_forward_command(port);
        let may_use_another_local_port = {
            let port_forwards = self.port_forwards.lock();
            let command = port_forwards
                .listening_commands
                .get(&port)
                .map(|command| command.as_str());
            !self.ports_attributes.requires_local_port(port, command)
        };
        let port_forwards = self.port_forwards.clone();
        let executor = self.executor.clone();
        async move {
            relay_port(
                port,
                may_use_another_local_port,
                proxy_command?,
                &port_forwards,
                &executor,
            )
            .await
        }
        .boxed()
    }

    fn forward_service_port(
        &self,
        service: &str,
        port: u16,
    ) -> futures::future::BoxFuture<'static, Result<u16>> {
        let proxy_command = self.service_port_forward_command(Some(service), port);
        let may_use_another_local_port = !self.ports_attributes.requires_local_port(port, None);
        let port_forwards = self.port_forwards.clone();
        let executor = self.executor.clone();
        async move {
            relay_port(
                port,
                may_use_another_local_port,
                proxy_command?,
                &port_forwards,
                &executor,
            )
            .await
        }
        .boxed()
    }

    fn stop_forwarding_port(&self, port: u16) {
        self.port_forwards.lock().relayed.remove(&port);
    }

    fn detected_ports(&self) -> Option<UnboundedReceiver<DetectedPort>> {
        let mut port_forwards = self.port_forwards.lock();
        port_forwards.detected_ports_sender();
        port_forwards.detected_ports_receiver.take()
    }

    fn unforwarded_ports(&self) -> Option<UnboundedReceiver<UnforwardedPort>> {
        let mut port_forwards = self.port_forwards.lock();
        port_forwards.unforwarded_ports_sender();
        port_forwards.unforwarded_ports_receiver.take()
    }

    fn forward_credentials(&self, unique_identifier: &str) -> Result<ForwardedCredentials> {
        let mut environment = Vec::new();
        let mut forwarding = Vec::new();
        if let Some(ssh_agent) = self.start_ssh_agent_forwarding(unique_identifier)? {
            environment.push(("SSH_AUTH_SOCK".to_string(), ssh_agent.socket));
            forwarding.push(ssh_agent.relay);
        }
        if let Some(git_credentials) = self.start_git_credential_forwarding(unique_identifier)? {
            environment.extend(git_credentials.environment);
            forwarding.push(git_credentials.relay);
        }
        if let Some(docker_credentials) =
            self.start_docker_credential_forwarding(unique_identifier)?
        {
            environment.extend(docker_credentials.environment);
            forwarding.push(docker_credentials.relay);
        }
        Ok(ForwardedCredentials::new(environment, forwarding))
    }

    fn dev_container_origin(&self) -> Option<DevContainerOrigin> {
        self.dev_container_origin.clone()
    }

    fn has_been_killed(&self) -> bool {
        self.host
            .as_ref()
            .is_some_and(|host| host.has_been_killed())
    }

    fn tcp_proxy_commands(
        &self,
        address: SocketAddr,
        timeout: u64,
        program: Option<&str>,
        args: &[String],
    ) -> Result<Option<(CommandTemplate, CommandTemplate)>> {
        let proxy_program = self.remote_binary_path()?;
        let mut arguments = vec!["tcp".to_owned(), address.to_string(), timeout.to_string()];
        let attach_arguments = arguments.clone();
        if let Some(program) = program {
            arguments.extend(["--".to_owned(), program.to_owned()]);
            arguments.extend_from_slice(args);
        }
        Ok(Some((
            CommandTemplate {
                program: proxy_program.clone(),
                args: arguments,
                env: Default::default(),
            },
            CommandTemplate {
                program: proxy_program,
                args: attach_arguments,
                env: Default::default(),
            },
        )))
    }

    fn build_command(
        &self,
        program: Option<String>,
        args: &[String],
        env: &HashMap<String, String>,
        working_dir: Option<String>,
        port_forward: Option<(u16, String, u16)>,
        interactive: Interactive,
    ) -> Result<CommandTemplate> {
        anyhow::ensure!(
            port_forward.is_none(),
            "Port forwarding is not supported by docker exec"
        );
        let mut parsed_working_dir = None;

        let path_style = self.path_style();

        if let Some(working_dir) = working_dir {
            let working_dir = RemotePathBuf::new(working_dir, path_style).to_string();

            const TILDE_PREFIX: &'static str = "~/";
            if working_dir.starts_with(TILDE_PREFIX) {
                let working_dir = working_dir.trim_start_matches("~").trim_start_matches("/");
                parsed_working_dir =
                    Some(format!("{}/{}", self.remote_dir_for_server, working_dir));
            } else {
                parsed_working_dir = Some(working_dir);
            }
        }

        let mut inner_program = Vec::new();

        if let Some(program) = program {
            inner_program.push(program);
            for arg in args {
                inner_program.push(arg.clone());
            }
        } else {
            inner_program.push(self.shell());
            inner_program.push("-l".to_string());
        };

        let mut docker_args = vec![
            "exec".to_string(),
            "-u".to_string(),
            self.connection_options.remote_user.clone(),
        ];

        if let Some(parsed_working_dir) = parsed_working_dir {
            docker_args.push("-w".to_string());
            docker_args.push(parsed_working_dir);
        }

        push_environment(&mut docker_args, &self.connection_options.remote_env);
        if let Some(forwarding) = self.ssh_agent_forwarding.lock().as_ref() {
            docker_args.push("-e".to_string());
            docker_args.push(format!("SSH_AUTH_SOCK={}", forwarding.socket));
        }
        if let Some(forwarding) = self.git_credential_forwarding.lock().as_ref() {
            for (name, value) in &forwarding.environment {
                docker_args.push("-e".to_string());
                docker_args.push(format!("{name}={value}"));
            }
        }
        if let Some(forwarding) = self.docker_credential_forwarding.lock().as_ref() {
            for (name, value) in &forwarding.environment {
                docker_args.push("-e".to_string());
                docker_args.push(format!("{name}={value}"));
            }
        }
        push_environment(&mut docker_args, env);

        match interactive {
            Interactive::Yes => docker_args.push("-it".to_string()),
            Interactive::No => docker_args.push("-i".to_string()),
        }
        docker_args.push(self.connection_options.container_id.to_string());

        docker_args.append(&mut inner_program);

        // Docker-exec pipes in environment via the "-e" argument
        docker_command_template(
            self.docker_cli(),
            self.host.as_ref(),
            docker_args,
            interactive,
        )
    }

    fn build_stdio_command(
        &self,
        mut command: RemoteCommand,
    ) -> Result<(CommandTemplate, Vec<u8>)> {
        let mut env = self
            .connection_options
            .remote_env
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect::<HashMap<_, _>>();
        env.extend(command.env);
        command.env = env;
        command.retain_valid_env();
        if let Some(working_dir) = command.working_dir.take() {
            let working_dir = RemotePathBuf::new(working_dir, self.path_style()).to_string();
            command.working_dir = Some(match working_dir.strip_prefix("~/") {
                Some(remainder) => format!(
                    "{}/{}",
                    self.remote_dir_for_server.trim_end_matches('/'),
                    remainder.trim_start_matches('/')
                ),
                None => working_dir,
            });
        }
        let mut args = vec![
            String::from("exec"),
            String::from("-u"),
            self.connection_options.remote_user.clone(),
        ];
        if let Some(working_dir) = &command.working_dir {
            args.push(String::from("-w"));
            args.push(working_dir.clone());
        }
        args.extend([
            String::from("-i"),
            self.connection_options.container_id.clone(),
            self.remote_binary_path()?,
            String::from("exec"),
        ]);
        Ok((
            docker_command_template(self.docker_cli(), self.host.as_ref(), args, Interactive::No)?,
            command.encode()?,
        ))
    }

    fn build_forward_ports_command(
        &self,
        _forwards: Vec<(u16, String, u16)>,
    ) -> Result<CommandTemplate> {
        Err(anyhow::anyhow!("Not currently supported for docker_exec"))
    }

    fn connection_options(&self) -> RemoteConnectionOptions {
        RemoteConnectionOptions::Docker(self.connection_options.clone())
    }

    fn path_style(&self) -> PathStyle {
        self.path_style.unwrap_or(PathStyle::Unix)
    }

    fn remote_platform(&self) -> RemotePlatform {
        // Docker containers are always Linux; the platform is populated during
        // setup, so this fallback is only for the brief pre-detection window.
        self.remote_platform.unwrap_or(RemotePlatform {
            os: RemoteOs::Linux,
            arch: RemoteArch::X86_64,
        })
    }

    fn remote_os_version(&self) -> Option<String> {
        self.os_version.clone()
    }

    fn shell(&self) -> String {
        self.shell.clone()
    }

    fn default_system_shell(&self) -> String {
        String::from("/bin/sh")
    }
}

const EXIT_AFTER_UPLOAD_TIMEOUT: Duration = Duration::from_secs(10 * 60);

#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ContainerInspect {
    state: ContainerState,
    config: ContainerConfig,
    mounts: Option<Vec<ContainerMount>>,
    network_settings: Option<ContainerNetworkSettings>,
    host_config: Option<ContainerHostConfig>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ContainerHostConfig {
    network_mode: Option<String>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ContainerNetworkSettings {
    /// The host ports each port of the container is published on, by port
    /// and protocol, such as `3000/tcp`.
    ports: Option<HashMap<String, Option<Vec<PortBinding>>>>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct PortBinding {
    host_port: String,
}

impl ContainerInspect {
    /// The ports of the container that are published on the same port of
    /// the machine that runs it.
    fn uses_host_network(&self) -> bool {
        self.host_config
            .as_ref()
            .and_then(|host_config| host_config.network_mode.as_deref())
            == Some("host")
    }

    fn ports_published_as_themselves(&self) -> BTreeSet<u16> {
        let Some(ports) = self
            .network_settings
            .as_ref()
            .and_then(|network_settings| network_settings.ports.as_ref())
        else {
            return BTreeSet::new();
        };
        ports
            .iter()
            .filter_map(|(port, bindings)| {
                let port: u16 = port.split('/').next()?.parse().ok()?;
                bindings
                    .iter()
                    .flatten()
                    .any(|binding| binding.host_port == port.to_string())
                    .then_some(port)
            })
            .collect()
    }
}

/// Reads what the engine answers to `inspect` for one container. The shell
/// of a host may write before the engine does, and an engine may answer
/// with a list of containers, as `inspect` does without a template.
fn parse_container_inspect(output: &str) -> Result<ContainerInspect> {
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Inspected {
        List(Vec<ContainerInspect>),
        Single(ContainerInspect),
    }

    let mut line_start = 0;
    for line in output.split_inclusive('\n') {
        if line.starts_with(['{', '[']) {
            let rest = output.get(line_start..).unwrap_or_default();
            let inspected = serde_json::Deserializer::from_str(rest)
                .into_iter::<Inspected>()
                .next();
            match inspected {
                Some(Ok(Inspected::Single(container))) => return Ok(container),
                Some(Ok(Inspected::List(containers))) => {
                    if let Some(container) = containers.into_iter().next() {
                        return Ok(container);
                    }
                }
                Some(Err(_)) | None => {}
            }
        }
        line_start += line.len();
    }
    let output = output.trim().chars().take(200).collect::<String>();
    anyhow::bail!("the engine did not describe the container: {output}")
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ContainerState {
    running: bool,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ContainerConfig {
    labels: Option<HashMap<String, String>>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ContainerMount {
    #[serde(default)]
    source: String,
    #[serde(default)]
    destination: String,
}

/// Serves every connection made to `listener` with a new process built from
/// `proxy_command`, whose standard input and output are the two directions of
/// the connection.
/// Runs the remote server in the container for the tasks that outlive a
/// borrow of the connection.
#[derive(Clone)]
struct RemoteServerCommands {
    docker_cli: String,
    host: Option<Arc<dyn RemoteConnection>>,
    /// The arguments of the engine up to and including the remote server.
    exec_arguments: Vec<String>,
}

impl RemoteServerCommands {
    fn command(&self, arguments: Vec<String>) -> Result<CommandTemplate> {
        let mut docker_arguments = self.exec_arguments.clone();
        docker_arguments.extend(arguments);
        docker_command_template(
            &self.docker_cli,
            self.host.as_ref(),
            docker_arguments,
            Interactive::No,
        )
    }
}

/// Listens on `port` of this machine, or on another port when another
/// program listens there and `may_use_another_local_port`, and relays its
/// connections through `proxy_command`. Returns the port listened on.
async fn relay_port(
    port: u16,
    may_use_another_local_port: bool,
    proxy_command: CommandTemplate,
    port_forwards: &Arc<parking_lot::Mutex<PortForwards>>,
    executor: &BackgroundExecutor,
) -> Result<u16> {
    anyhow::ensure!(
        !port_forwards.lock().relayed.contains_key(&port),
        "port {port} is already forwarded"
    );
    let listener = match smol::net::TcpListener::bind(("127.0.0.1", port)).await {
        Err(error)
            if may_use_another_local_port && error.kind() == std::io::ErrorKind::AddrInUse =>
        {
            smol::net::TcpListener::bind(("127.0.0.1", 0)).await
        }
        listener => listener,
    }
    .map_err(|error| match error.kind() {
        std::io::ErrorKind::AddrInUse => {
            anyhow!("local port {port} is used by another program")
        }
        _ => anyhow!(error).context(format!("listening on local port {port}")),
    })?;
    let local_port = listener.local_addr()?.port();
    let mut port_forwards = port_forwards.lock();
    port_forwards.served_locally.remove(&port);
    port_forwards.relayed.insert(
        port,
        RelayedPort {
            local_port,
            _relay: executor.spawn(forward_connections(listener, proxy_command)),
        },
    );
    Ok(local_port)
}

async fn forward_connections(listener: smol::net::TcpListener, proxy_command: CommandTemplate) {
    let mut connections = futures::stream::FuturesUnordered::new();
    loop {
        futures::select! {
            connection = listener.accept().fuse() => match connection {
                Ok((stream, _)) => {
                    connections.push(pipe_through_command(stream, proxy_command.clone()));
                }
                Err(error) => {
                    log::warn!("Stopped forwarding a port: {error}");
                    return;
                }
            },
            result = connections.select_next_some() => {
                if let Err(error) = result {
                    log::debug!("Forwarded connection ended: {error:#}");
                }
            }
        }
    }
}

async fn pipe_through_command(
    stream: smol::net::TcpStream,
    proxy_command: CommandTemplate,
) -> Result<()> {
    let mut command = util::command::new_command(&proxy_command.program);
    command
        .args(&proxy_command.args)
        .envs(&proxy_command.env)
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut process = command.spawn()?;
    let mut process_input = process.stdin.take().context("proxy has no input")?;
    let process_output = process.stdout.take().context("proxy has no output")?;
    let (incoming, mut outgoing) = (stream.clone(), stream.clone());

    let upload = async {
        futures::io::copy(incoming, &mut process_input).await?;
        // Tells the proxy that the client is done sending, while it may still
        // have a reply to deliver.
        futures::AsyncWriteExt::close(&mut process_input).await?;
        anyhow::Ok(())
    };
    let download = async {
        futures::io::copy(process_output, &mut outgoing).await?;
        // The other end hung up: stop waiting for the client to do the same.
        stream.shutdown(std::net::Shutdown::Both)?;
        anyhow::Ok(())
    };
    let (upload, download) = futures::future::join(upload, download).await;
    upload.and(download)
}

/// A port to make available locally: one of the container, or one of another
/// service of its Docker Compose project, written `service:port`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ForwardTarget {
    host: Option<String>,
    port: u16,
}

/// The ports that the metadata of the container asks to make available
/// locally.
fn forwarded_ports(labels: &HashMap<String, String>) -> Vec<ForwardTarget> {
    let mut targets: Vec<ForwardTarget> = Vec::new();
    for entry in metadata_entries(labels) {
        let Some(forward_ports) = entry.get("forwardPorts").and_then(|ports| ports.as_array())
        else {
            continue;
        };
        for forward_port in forward_ports {
            let target = match forward_port {
                serde_json::Value::Number(port) => port
                    .as_u64()
                    .and_then(|port| u16::try_from(port).ok())
                    .map(|port| ForwardTarget { host: None, port }),
                serde_json::Value::String(target) => match target.rsplit_once(':') {
                    Some((host, port)) => port.parse().ok().map(|port| ForwardTarget {
                        host: (host != "localhost").then(|| host.to_string()),
                        port,
                    }),
                    None => target
                        .parse()
                        .ok()
                        .map(|port| ForwardTarget { host: None, port }),
                },
                _ => None,
            };
            // Two targets cannot listen on the same local port.
            if let Some(target) = target
                && !targets.iter().any(|other| other.port == target.port)
            {
                targets.push(target);
            }
        }
    }
    targets
}

/// The `portsAttributes` and `otherPortsAttributes` a dev container was
/// created with.
#[derive(Clone, Debug, Default)]
struct PortsAttributes {
    by_ports: Vec<(RangeInclusive<u16>, PortAttributes)>,
    /// Those of the ports of other services of the Docker Compose project,
    /// written `service:port`.
    by_service_ports: Vec<((String, u16), PortAttributes)>,
    /// Those of the ports that a program whose command line matches the
    /// pattern listens on.
    by_commands: Vec<(Regex, PortAttributes)>,
    other: PortAttributes,
}

#[derive(Clone, Debug, Default)]
struct PortAttributes {
    label: Option<String>,
    protocol: Option<PortProtocol>,
    on_detected: Option<OnDetected>,
    requires_local_port: Option<bool>,
}

/// The `onAutoForward` of a port: what happens once a program listens on it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum OnDetected {
    #[default]
    Notify,
    OpenBrowser,
    OpenBrowserOnce,
    Silent,
    Ignore,
}

impl PortsAttributes {
    fn from_labels(labels: &HashMap<String, String>) -> Self {
        let mut ports_attributes = Self::default();
        for entry in metadata_entries(labels) {
            if let Some(by_ports) = entry
                .get("portsAttributes")
                .and_then(|attributes| attributes.as_object())
            {
                for (ports, attributes) in by_ports {
                    let attributes = PortAttributes::from_json(attributes);
                    let ports = match ports.rsplit_once(':') {
                        Some(("localhost", port)) => port,
                        Some((service, port)) => match port.trim().parse() {
                            Ok(port) => {
                                let service_port = (service.to_string(), port);
                                ports_attributes
                                    .by_service_ports
                                    .retain(|(existing, _)| *existing != service_port);
                                ports_attributes
                                    .by_service_ports
                                    .push((service_port, attributes));
                                continue;
                            }
                            Err(_) => ports,
                        },
                        None => ports,
                    };
                    let Some(ports) = port_range(ports) else {
                        // Any other key is a pattern for the command line of
                        // the program that listens on the port.
                        match Regex::new(ports) {
                            Ok(pattern) => {
                                ports_attributes
                                    .by_commands
                                    .retain(|(existing, _)| existing.as_str() != pattern.as_str());
                                ports_attributes.by_commands.push((pattern, attributes));
                            }
                            Err(error) => {
                                log::warn!("Ignoring the port attributes of {ports:?}: {error}")
                            }
                        }
                        continue;
                    };
                    ports_attributes
                        .by_ports
                        .retain(|(existing, _)| *existing != ports);
                    ports_attributes.by_ports.push((ports, attributes));
                }
            }
            if let Some(other) = entry.get("otherPortsAttributes") {
                ports_attributes.other = PortAttributes::from_json(other);
            }
        }
        // The port itself comes before the ranges that contain it, which
        // come in the order of their first port, as in VS Code.
        ports_attributes
            .by_ports
            .sort_by_key(|(ports, _)| (ports.start() != ports.end(), *ports.start()));
        ports_attributes
    }

    /// The attributes of a port, each taken from the first of the port
    /// itself, the ranges that contain it and the patterns that match the
    /// command of its program to give it. `otherPortsAttributes` only apply
    /// to a port that none of them gives an attribute to.
    fn attributes(&self, port: u16, command: Option<&str>) -> PortAttributes {
        let by_ports = self
            .by_ports
            .iter()
            .filter(|(ports, _)| ports.contains(&port))
            .map(|(_, attributes)| attributes);
        let by_commands = self
            .by_commands
            .iter()
            .filter(|(pattern, _)| command.is_some_and(|command| pattern.is_match(command)))
            .map(|(_, attributes)| attributes);
        let mut merged = PortAttributes::default();
        for attributes in by_ports.chain(by_commands) {
            merged.label = merged.label.or_else(|| attributes.label.clone());
            merged.protocol = merged.protocol.or(attributes.protocol);
            merged.on_detected = merged.on_detected.or(attributes.on_detected);
            merged.requires_local_port = merged
                .requires_local_port
                .or(attributes.requires_local_port);
        }
        if merged.is_empty() {
            self.other.clone()
        } else {
            merged
        }
    }

    /// Whether `onAutoForward` lets the port be forwarded once a program
    /// listens on it.
    fn forwards_when_detected(&self, port: u16, command: Option<&str>) -> bool {
        self.attributes(port, command).on_detected() != OnDetected::Ignore
    }

    /// Whether `requireLocalPort` keeps the port from being forwarded from
    /// another port of this machine.
    fn requires_local_port(&self, port: u16, command: Option<&str>) -> bool {
        self.attributes(port, command)
            .requires_local_port
            .unwrap_or(false)
    }

    /// What to tell the user about a port that was forwarded because a
    /// program listens on it, unless `onAutoForward` asks for silence.
    fn describe_detected(
        &self,
        port: u16,
        local_port: u16,
        command: Option<&str>,
        opened_in_browser: &mut BTreeSet<u16>,
    ) -> Option<DetectedPort> {
        let open_in_browser = match self.attributes(port, command).on_detected() {
            OnDetected::Notify => false,
            OnDetected::OpenBrowser => true,
            OnDetected::OpenBrowserOnce => {
                if !opened_in_browser.insert(port) {
                    return None;
                }
                true
            }
            OnDetected::Silent | OnDetected::Ignore => return None,
        };
        Some(DetectedPort {
            port: self.describe(None, port, local_port, true, command),
            open_in_browser,
        })
    }

    fn describe(
        &self,
        service: Option<&str>,
        port: u16,
        local_port: u16,
        relayed: bool,
        command: Option<&str>,
    ) -> ForwardedPort {
        let attributes = match service {
            Some(service) => self
                .by_service_ports
                .iter()
                .find(|((other_service, other_port), _)| {
                    other_service == service && *other_port == port
                })
                .map_or_else(|| self.other.clone(), |(_, attributes)| attributes.clone()),
            None => self.attributes(port, command),
        };
        ForwardedPort {
            port,
            local_port,
            relayed,
            protocol: attributes.protocol.unwrap_or_default(),
            label: attributes.label,
        }
    }
}

impl PortAttributes {
    fn from_json(attributes: &serde_json::Value) -> Self {
        let text = |name: &str| attributes.get(name).and_then(|value| value.as_str());
        Self {
            label: text("label").map(String::from),
            protocol: match text("protocol") {
                Some("https") => Some(PortProtocol::Https),
                Some("http") => Some(PortProtocol::Http),
                _ => None,
            },
            on_detected: match text("onAutoForward") {
                Some("notify") => Some(OnDetected::Notify),
                Some("openBrowser" | "openPreview") => Some(OnDetected::OpenBrowser),
                Some("openBrowserOnce") => Some(OnDetected::OpenBrowserOnce),
                Some("silent") => Some(OnDetected::Silent),
                Some("ignore") => Some(OnDetected::Ignore),
                _ => None,
            },
            requires_local_port: attributes
                .get("requireLocalPort")
                .and_then(|value| value.as_bool()),
        }
    }

    fn is_empty(&self) -> bool {
        self.label.is_none()
            && self.protocol.is_none()
            && self.on_detected.is_none()
            && self.requires_local_port.is_none()
    }

    fn on_detected(&self) -> OnDetected {
        self.on_detected.unwrap_or_default()
    }
}

/// The ports that the remote server reports as listened on, each written as
/// the port alone or as `<port>=<command line in hexadecimal>`, with the
/// command line of the program that listens on it when it could be told.
fn listening_commands(line: &str) -> BTreeMap<u16, Option<String>> {
    line.split_whitespace()
        .filter_map(|listening| {
            let (port, command) = match listening.split_once('=') {
                Some((port, command)) => (port, hex::decode(command).ok()),
                None => (listening, None),
            };
            let command = command.map(|command| String::from_utf8_lossy(&command).into_owned());
            Some((port.parse().ok()?, command))
        })
        .collect()
}

/// The ports a key of `portsAttributes` stands for: `3000` or `8000-8999`.
fn port_range(ports: &str) -> Option<RangeInclusive<u16>> {
    let (start, end) = ports.split_once('-').unwrap_or((ports, ports));
    let start = start.trim().parse().ok()?;
    let end = end.trim().parse().ok()?;
    (start <= end).then_some(start..=end)
}

/// The entries of the dev container metadata a container was created with.
fn metadata_entries(labels: &HashMap<String, String>) -> Vec<serde_json::Value> {
    let metadata = labels
        .get("devcontainer.metadata")
        .and_then(|metadata| serde_json::from_str::<serde_json::Value>(metadata).ok());
    match metadata {
        Some(serde_json::Value::Array(entries)) => entries,
        Some(entry) => vec![entry],
        None => Vec::new(),
    }
}

/// The `postStartCommand` of each metadata entry, as the argument lists of
/// the commands it stands for.
fn metadata_post_start_scripts(labels: &HashMap<String, String>) -> Vec<Vec<Vec<String>>> {
    fn command(value: &serde_json::Value) -> Option<Vec<String>> {
        match value {
            serde_json::Value::String(script) => {
                Some(vec!["sh".to_string(), "-c".to_string(), script.clone()])
            }
            serde_json::Value::Array(arguments) => arguments
                .iter()
                .map(|argument| argument.as_str().map(String::from))
                .collect(),
            _ => None,
        }
    }

    metadata_entries(labels)
        .iter()
        .filter_map(|entry| match entry.get("postStartCommand")? {
            serde_json::Value::Object(commands) => {
                Some(commands.values().filter_map(command).collect())
            }
            value => Some(vec![command(value)?]),
        })
        .collect()
}

/// The `shutdownAction` of a dev container. The last entry of its metadata
/// that sets one wins.
fn shutdown_action_from_labels(labels: &HashMap<String, String>) -> ShutdownAction {
    // A container Zed merely attached to is not Zed's to stop. Its metadata
    // does not tell, since images pass theirs on to every container.
    if !labels.contains_key("devcontainer.local_folder") {
        return ShutdownAction::None;
    }
    let compose_project = labels.get("com.docker.compose.project").cloned();
    let entries = metadata_entries(labels);
    let configured = entries
        .iter()
        .rev()
        .find_map(|entry| entry.get("shutdownAction")?.as_str());
    match (configured, compose_project) {
        (Some("none"), _) => ShutdownAction::None,
        (Some("stopContainer"), _) | (_, None) => ShutdownAction::StopContainer,
        (_, Some(project)) => ShutdownAction::StopCompose { project },
    }
}

fn push_environment<'a>(
    args: &mut Vec<String>,
    environment: impl IntoIterator<Item = (&'a String, &'a String)>,
) {
    for (name, value) in environment {
        if !is_valid_environment_name(name) {
            log::warn!("Skipping environment variable with invalid name");
            continue;
        }
        args.push("-e".to_string());
        args.push(format!("{name}={value}"));
    }
}

fn redact_arguments(docker_cli: &str, subcommand: &str, args: &[impl AsRef<str>]) -> String {
    let mut redacted = format!("{docker_cli:?} {subcommand:?}");
    let mut next_argument_is_environment = false;

    for arg in args {
        let arg = arg.as_ref();
        let argument = if next_argument_is_environment {
            next_argument_is_environment = false;
            redact_environment(arg)
        } else if arg == "-e" {
            next_argument_is_environment = true;
            arg.to_string()
        } else {
            redact_command(arg)
        };
        write!(redacted, " {argument:?}").ok();
    }

    redacted
}

fn docker_command_error(
    docker_cli: &str,
    subcommand: &str,
    args: &[impl AsRef<str>],
    stderr: &str,
) -> String {
    format!(
        "failed to run command {}: {}",
        redact_arguments(docker_cli, subcommand, args),
        redact_command(stderr)
    )
}

fn redact_environment(assignment: &str) -> String {
    match assignment.split_once('=') {
        Some((name, _)) => format!("{name}=<redacted>"),
        None => assignment.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn test_reading_the_state_of_a_container() -> Result<()> {
        let object = r#"{"State":{"Running":true},"Config":{"Labels":{"devcontainer.local_folder":"/home/me/project"}}}"#;

        let container = parse_container_inspect(&format!("{object}\n"))?;
        assert!(container.state.running);

        // The startup files of the shell of a host may write before the
        // engine does.
        let container =
            parse_container_inspect(&format!("\nWelcome back!\n[tip] Run updates\n{object}\n"))?;
        assert!(container.state.running);
        assert_eq!(
            container.config.labels.unwrap_or_default()["devcontainer.local_folder"],
            "/home/me/project"
        );

        let list = "[\n     {\n          \"State\": {\n               \"Running\": false\n          },\n          \"Config\": {}\n     }\n]\n";
        let container = parse_container_inspect(list)?;
        assert!(!container.state.running);

        let error = parse_container_inspect("\nWelcome back!\n")
            .err()
            .context("output without a container")?;
        assert!(format!("{error:#}").contains("Welcome back!"), "{error:#}");
        Ok(())
    }

    #[test]
    fn redacts_forwarded_env() {
        let connection = connection(&[
            ("DATABASE_URL", "postgres://user:password@host/db"),
            ("GH_TOKEN", "ghp_supersecret"),
            ("PATH", "/usr/bin"),
            ("lowercase_token", "secret"),
        ]);

        assert_eq!(
            redacted_docker_exec(&connection, &[], &["-c", "echo hi"]),
            concat!(
                "\"docker\" \"exec\" \"-w\" \"/workspace\" \"-u\" \"user\"",
                " \"-e\" \"DATABASE_URL=<redacted>\" \"-e\" \"GH_TOKEN=<redacted>\"",
                " \"-e\" \"PATH=<redacted>\" \"-e\" \"lowercase_token=<redacted>\"",
                " \"container_id\" \"sh\" \"-c\" \"echo hi\""
            )
        );
    }

    #[test]
    fn preserves_argument_boundaries_and_escapes_control_characters() {
        let connection = connection(&[]);

        assert_eq!(
            redacted_docker_exec(&connection, &[], &["-c", "first argument\nsecond argument"]),
            concat!(
                "\"docker\" \"exec\" \"-w\" \"/workspace\" \"-u\" \"user\"",
                " \"container_id\" \"sh\" \"-c\" \"first argument\\nsecond argument\""
            )
        );
    }

    #[test]
    fn redacts_assignments_in_command_arguments() {
        assert_eq!(
            redact_arguments(
                "docker",
                "exec",
                &["container_id", "sh", "-c", "GH_TOKEN=ghp_supersecret run"]
            ),
            concat!(
                "\"docker\" \"exec\" \"container_id\" \"sh\" \"-c\"",
                " \"GH_TOKEN=\\\"[REDACTED]\\\" run\""
            )
        );
    }

    #[test]
    fn redacts_failure_message() {
        let connection = connection(&[("API_KEY", "remote-secret")]);
        let env = [("COMMAND_SECRET".to_string(), "command-secret".to_string())]
            .into_iter()
            .collect::<HashMap<_, _>>();
        let args = connection.docker_exec_arguments("sh", None, &env, &["-c", "echo hi"]);

        assert_eq!(
            docker_command_error(
                connection.docker_cli(),
                "exec",
                &args,
                "sh: 1: /usr/local/cargo/bin/zed-remote-server: not found\nGH_TOKEN=ghp_supersecret run",
            ),
            concat!(
                "failed to run command \"docker\" \"exec\" \"-u\" \"user\"",
                " \"-e\" \"API_KEY=<redacted>\" \"-e\" \"COMMAND_SECRET=<redacted>\"",
                " \"container_id\" \"sh\" \"-c\" \"echo hi\"",
                ": sh: 1: /usr/local/cargo/bin/zed-remote-server: not found\nGH_TOKEN=\"[REDACTED]\" run"
            )
        );
    }

    #[test]
    fn skips_invalid_env_names() {
        let connection = connection(&[
            ("", "empty"),
            ("NAME=VALUE", "equals"),
            ("LINE\nBREAK", "newline"),
            ("NAME\0NUL", "nul"),
            ("GH_TOKEN", "ghp_supersecret"),
        ]);
        let env = HashMap::default();
        let program_args = Vec::<&str>::new();
        let args = connection.docker_exec_arguments("sh", None, &env, &program_args);

        assert_eq!(
            args,
            vec![
                "-u",
                "user",
                "-e",
                "GH_TOKEN=ghp_supersecret",
                "container_id",
                "sh"
            ]
        );
    }

    #[test]
    fn uses_podman_cli() {
        let mut connection = connection(&[("GH_TOKEN", "ghp_supersecret")]);
        connection.connection_options.use_podman = true;

        assert_eq!(
            redacted_docker_exec(&connection, &[], &[]),
            concat!(
                "\"podman\" \"exec\" \"-w\" \"/workspace\" \"-u\" \"user\"",
                " \"-e\" \"GH_TOKEN=<redacted>\" \"container_id\" \"sh\""
            )
        );
    }

    #[test]
    fn tcp_proxy_runs_inside_container() -> Result<()> {
        let mut connection = connection(&[("PATH", "/custom/bin")]);
        connection.remote_binary_relpath = Some(RelPath::from_unix_str("remote server")?.into());
        for use_podman in [false, true] {
            connection.connection_options.use_podman = use_podman;
            for address in ["127.0.0.1:4567", "[::1]:4567"] {
                for program in [Some("/python with spaces"), None] {
                    let (proxy, attach_proxy) = connection
                        .tcp_proxy_commands(
                            address.parse()?,
                            1234,
                            program,
                            &["argument with spaces".to_owned(), "--flag".to_owned()],
                        )?
                        .context("Missing proxy")?;
                    assert_eq!(attach_proxy.program, proxy.program);
                    assert_eq!(attach_proxy.args, ["tcp", address, "1234"]);
                    let template = connection.build_command(
                        Some(proxy.program),
                        &proxy.args,
                        &HashMap::default(),
                        Some("/workspace".to_owned()),
                        None,
                        Interactive::No,
                    )?;
                    assert_eq!(
                        template.program,
                        if use_podman { "podman" } else { "docker" }
                    );
                    let mut expected = vec![
                        "exec",
                        "-u",
                        "user",
                        "-w",
                        "/workspace",
                        "-e",
                        "PATH=/custom/bin",
                        "-i",
                        "container_id",
                        "/tmp/zed/remote server",
                        "tcp",
                        address,
                        "1234",
                    ];
                    if let Some(program) = program {
                        expected.extend(["--", program, "argument with spaces", "--flag"]);
                    }
                    assert_eq!(template.args, expected);
                }
            }
        }
        Ok(())
    }

    #[test]
    fn rejects_unsupported_port_forwarding() {
        assert!(
            connection(&[])
                .build_command(
                    None,
                    &[],
                    &HashMap::default(),
                    None,
                    Some((1234, "localhost".to_owned(), 5678)),
                    Interactive::No,
                )
                .is_err()
        );
    }

    #[test]
    fn test_build_stdio_command() -> Result<()> {
        let mut connection = connection(&[("API_KEY", "remote-secret"), ("NAME\0NUL", "dropped")]);
        let command = |env, working_dir: Option<&str>| RemoteCommand {
            program: String::from("agent"),
            args: vec![String::from("--token=argument-secret")],
            env,
            working_dir: working_dir.map(str::to_owned),
        };
        assert_eq!(
            connection
                .build_stdio_command(command(HashMap::default(), None))
                .unwrap_err()
                .to_string(),
            "Remote binary path not set"
        );

        connection.remote_binary_relpath = Some(Arc::from(RelPath::from_unix_str(
            ".local/share/zed/remote server",
        )?));
        for (env_override, working_dir, expected_working_dir, use_podman, expected_program) in [
            (None, None, None, false, "docker"),
            (
                Some("agent-secret"),
                Some("~/project"),
                Some("/tmp/zed/project"),
                true,
                "podman",
            ),
            (
                None,
                Some("/workspace"),
                Some("/workspace"),
                false,
                "docker",
            ),
        ] {
            connection.connection_options.use_podman = use_podman;
            let expected_env = HashMap::from_iter([(
                String::from("API_KEY"),
                String::from(env_override.unwrap_or("remote-secret")),
            )]);
            let expected_payload = command(expected_env, expected_working_dir).encode()?;
            let mut env = env_override
                .map(|value| (String::from("API_KEY"), value.to_owned()))
                .into_iter()
                .collect::<HashMap<_, _>>();
            env.insert(String::from("NAME=VALUE"), String::from("dropped"));
            let (template, payload) = connection.build_stdio_command(command(env, working_dir))?;
            assert_eq!(template.program, expected_program);
            let mut expected_args = vec!["exec", "-u", "user"];
            if let Some(expected_working_dir) = expected_working_dir {
                expected_args.extend(["-w", expected_working_dir]);
            }
            expected_args.extend([
                "-i",
                "container_id",
                "/tmp/zed/.local/share/zed/remote server",
                "exec",
            ]);
            assert_eq!(template.args, expected_args);
            assert_eq!(template.env, HashMap::default());
            assert_eq!(payload, expected_payload);
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn installs_the_server_elsewhere_when_the_home_directory_cannot_be_written() -> Result<()> {
        let directory = tempfile::tempdir()?;
        // A directory cannot be made under a file, whoever runs the test.
        let unwritable_home = directory.path().join("home");
        std::fs::write(&unwritable_home, "")?;
        let writable_home = directory.path().join("writable home");
        std::fs::create_dir_all(&writable_home)?;
        let temporary = directory.path().join("temporary");
        std::fs::create_dir_all(&temporary)?;

        let relocated = temporary.join(".zed_server");
        let relocated_environment = vec![
            (
                "XDG_DATA_HOME".to_string(),
                relocated.join("data").to_string_lossy().into_owned(),
            ),
            (
                "XDG_CONFIG_HOME".to_string(),
                relocated.join("config").to_string_lossy().into_owned(),
            ),
            (
                "XDG_CACHE_HOME".to_string(),
                relocated.join("cache").to_string_lossy().into_owned(),
            ),
        ];
        let volume = directory.path().join("volume");
        std::fs::create_dir_all(&volume)?;
        let user_id = std::os::unix::fs::MetadataExt::uid(&std::fs::metadata(&volume)?);
        let in_volume = volume.join(user_id.to_string());
        let container_state = in_volume
            .join(".zed_server")
            .join("containers")
            .join("container-host");
        let volume_environment = vec![
            (
                "XDG_DATA_HOME".to_string(),
                container_state.join("data").to_string_lossy().into_owned(),
            ),
            (
                "XDG_CONFIG_HOME".to_string(),
                container_state
                    .join("config")
                    .to_string_lossy()
                    .into_owned(),
            ),
            (
                "XDG_CACHE_HOME".to_string(),
                container_state.join("cache").to_string_lossy().into_owned(),
            ),
        ];
        let missing_volume = unwritable_home.join("volume");
        for (home, volume, expected_directory, expected_environment) in [
            (&writable_home, &volume, &writable_home, Vec::new()),
            (
                &unwritable_home,
                &missing_volume,
                &temporary,
                relocated_environment,
            ),
            (&unwritable_home, &volume, &in_volume, volume_environment),
        ] {
            let docker_cli = fake_docker_cli(
                &directory
                    .path()
                    .join(format!("engine-{}", expected_directory.display()).replace('/', "-")),
                &format!(
                    "shift\nshift 3\nexport HOME='{}' TMPDIR='{}' HOSTNAME=container-host\nunset XDG_CACHE_HOME\nexec \"$@\"\n",
                    home.display(),
                    temporary.display()
                ),
            )?;
            let mut connection = connection(&[]);
            connection.connection_options.engine = Some(docker_cli);
            assert_eq!(
                smol::block_on(connection.server_install_directory(
                    &volume.to_string_lossy(),
                    SERVER_FALLBACK_DIRECTORIES
                ))
                .map_err(|error| format!("{error:#}")),
                Ok(ServerInstallDirectory {
                    directory: expected_directory.to_string_lossy().into_owned(),
                    environment: expected_environment,
                }),
            );
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn tells_why_each_directory_cannot_hold_the_server() -> Result<()> {
        let directory = tempfile::tempdir()?;
        // A directory cannot be made under a file, whoever runs the test.
        let blocked = directory.path().join("blocked");
        std::fs::write(&blocked, "")?;
        let home = blocked.join("home");
        let temporary = blocked.join("temporary");
        let volume = blocked.join("volume");
        let fallback = blocked.join("fallback");
        let docker_cli = fake_docker_cli(
            &directory.path().join("engine"),
            &format!(
                "shift\nshift 3\nexport HOME='{}' TMPDIR='{}'\nunset XDG_CACHE_HOME\nexec \"$@\"\n",
                home.display(),
                temporary.display()
            ),
        )?;
        let mut connection = connection(&[]);
        connection.connection_options.engine = Some(docker_cli);

        let failure =
            smol::block_on(connection.server_install_directory(
                &volume.to_string_lossy(),
                &[&fallback.to_string_lossy()],
            ))
            .map(|_| ())
            .expect_err("no directory can be written to");

        assert_eq!(
            failure.to_string(),
            format!(
                "Zed found no directory in the container to install its server in: `{}` cannot \
                 be written to, no volume is mounted at `{}`, `{}` cannot be written to, `{}` \
                 cannot be written to. Rebuild the dev container, which mounts a volume for the \
                 server, or connect as a user whose home directory can be written to.",
                home.display(),
                volume.display(),
                temporary.display(),
                fallback.display()
            )
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn uploads_as_the_remote_user() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let extension = directory.path().join("extension");
        let language = extension.join("languages").join("rust");
        std::fs::create_dir_all(&language)?;
        std::fs::write(extension.join("extension.toml"), "id = \"rust\"")?;
        std::fs::write(language.join("config.toml"), "name = \"Rust\"")?;
        std::fs::write(extension.join("extension.wasm"), "")?;
        let large_server = directory.path().join("large-server.gz");
        std::fs::write(&large_server, vec![0; 1 << 22])?;
        let remote_home = directory.path().join("remote home");
        let remote_server = remote_home
            .join(".zed_server")
            .join("server.gz")
            .to_string_lossy()
            .into_owned();
        let remote_extension = remote_home.join("uploads").join("rust");
        let mut connection_options = connection(&[]).connection_options;
        connection_options.remote_user = "user:group".to_string();
        let executor = BackgroundExecutor::new(Arc::new(gpui::TestDispatcher::new(0)));
        let logged_calls = |docker_cli: &str| -> Result<Vec<Vec<String>>> {
            let mut calls = std::fs::read_dir(format!("{docker_cli}.calls"))?
                .map(|entry| {
                    Ok(std::fs::read_to_string(entry?.path())?
                        .lines()
                        .map(String::from)
                        .collect::<Vec<_>>())
                })
                .collect::<Result<Vec<_>>>()?;
            calls.sort();
            Ok(calls)
        };
        let call = |arguments: &[&str]| {
            arguments
                .iter()
                .map(|argument| argument.to_string())
                .collect::<Vec<_>>()
        };
        let upload_script = r#"umask 077 && mkdir -p "${1%/*}" && cat > "$1""#;
        let run_in_place = "shift\n[ \"$1\" = -i ] && shift\nshift 3\numask 0\nexec \"$@\"\n";

        let directory_docker_cli =
            fake_docker_cli(&directory.path().join("directory"), run_in_place)?;
        let remote_extension_path = remote_extension.to_string_lossy().into_owned();
        let remote_rust_path = format!("{remote_extension_path}/languages/rust");
        assert_eq!(
            smol::block_on(DockerExecConnection::upload_directory_as_remote_user(
                directory_docker_cli.clone(),
                None,
                connection_options.clone(),
                extension,
                remote_extension_path.clone(),
                executor.clone(),
            ))
            .map_err(|error| format!("{error:#}")),
            Ok(())
        );
        let mut expected_calls = vec![
            call(&[
                "exec",
                "-i",
                "-u",
                "user:group",
                "container_id",
                "sh",
                "-c",
                upload_script,
                "sh",
                &format!("{remote_extension_path}/extension.toml"),
            ]),
            call(&[
                "exec",
                "-u",
                "user:group",
                "container_id",
                "sh",
                "-c",
                upload_script,
                "sh",
                &format!("{remote_extension_path}/extension.wasm"),
            ]),
            call(&[
                "exec",
                "-i",
                "-u",
                "user:group",
                "container_id",
                "sh",
                "-c",
                upload_script,
                "sh",
                &format!("{remote_rust_path}/config.toml"),
            ]),
        ];
        expected_calls.sort();
        assert_eq!(logged_calls(&directory_docker_cli)?, expected_calls);
        assert_eq!(
            [
                std::fs::read_to_string(remote_extension.join("extension.toml"))?,
                std::fs::read_to_string(remote_extension.join("extension.wasm"))?,
                std::fs::read_to_string(
                    remote_extension
                        .join("languages")
                        .join("rust")
                        .join("config.toml")
                )?,
            ],
            ["id = \"rust\"", "", "name = \"Rust\""]
        );
        assert_eq!(
            [
                std::fs::metadata(&remote_rust_path)?.permissions().mode() & 0o777,
                std::fs::metadata(format!("{remote_rust_path}/config.toml"))?
                    .permissions()
                    .mode()
                    & 0o777,
            ],
            [0o700, 0o600]
        );

        let failing_docker_cli = fake_docker_cli(
            &directory.path().join("failing"),
            "echo 'exit 1' >&2\nexit 1\n",
        )?;
        assert_eq!(
            smol::block_on(DockerExecConnection::upload_file_as_remote_user(
                &failing_docker_cli,
                None,
                &connection_options,
                &large_server,
                &remote_server,
                &executor,
                EXIT_AFTER_UPLOAD_TIMEOUT,
            ))
            .map_err(|error| format!("{error:#}")),
            Err(format!(
                "failed to upload {large_server:?} -> {remote_server}: {failing_docker_cli} exec (exit status: 1): exit 1"
            ))
        );

        let quiet_docker_cli = fake_docker_cli(&directory.path().join("quiet"), "exit 0\n")?;
        assert_eq!(
            smol::block_on(DockerExecConnection::upload_file_as_remote_user(
                &quiet_docker_cli,
                None,
                &connection_options,
                &large_server,
                &remote_server,
                &executor,
                EXIT_AFTER_UPLOAD_TIMEOUT,
            ))
            .map_err(|error| format!("{error:#}")),
            Err(format!(
                "failed to upload {large_server:?} -> {remote_server}: Broken pipe (os error 32)"
            ))
        );

        let hanging_docker_cli = fake_docker_cli(
            &directory.path().join("hanging"),
            "cat > /dev/null\nexec sleep 10\n",
        )?;
        let exit_timeout = Duration::ZERO;
        assert_eq!(
            smol::block_on(DockerExecConnection::upload_file_as_remote_user(
                &hanging_docker_cli,
                None,
                &connection_options,
                &large_server,
                &remote_server,
                &executor,
                exit_timeout,
            ))
            .map_err(|error| format!("{error:#}")),
            Err(format!(
                "failed to upload {large_server:?} -> {remote_server}: {hanging_docker_cli} exec did not exit within {exit_timeout:?} after its input was closed"
            ))
        );

        let closing_docker_cli = fake_docker_cli(
            &directory.path().join("closing"),
            "exec 0<&-\nexec sleep 10\n",
        )?;
        assert_eq!(
            smol::block_on(DockerExecConnection::upload_file_as_remote_user(
                &closing_docker_cli,
                None,
                &connection_options,
                &large_server,
                &remote_server,
                &executor,
                exit_timeout,
            ))
            .map_err(|error| format!("{error:#}")),
            Err(format!(
                "failed to upload {large_server:?} -> {remote_server}: Broken pipe (os error 32)"
            ))
        );
        Ok(())
    }

    /// A host that prefixes every command with `host-shell --`, standing in
    /// for the SSH and WSL transports.
    struct FakeHost {
        killed: bool,
    }

    #[async_trait(?Send)]
    impl RemoteConnection for FakeHost {
        fn start_proxy(
            &self,
            _unique_identifier: String,
            _reconnect: bool,
            _incoming_tx: UnboundedSender<Envelope>,
            _outgoing_rx: UnboundedReceiver<Envelope>,
            _connection_activity_tx: Sender<()>,
            _delegate: Arc<dyn RemoteClientDelegate>,
            _cx: &mut AsyncApp,
        ) -> Task<Result<i32>> {
            Task::ready(Err(anyhow!("not supported")))
        }

        fn upload_directory(
            &self,
            _src_path: PathBuf,
            _dest_path: RemotePathBuf,
            _cx: &App,
        ) -> Task<Result<()>> {
            Task::ready(Err(anyhow!("not supported")))
        }

        async fn kill(&self) -> Result<()> {
            Ok(())
        }

        fn has_been_killed(&self) -> bool {
            self.killed
        }

        fn build_command(
            &self,
            program: Option<String>,
            args: &[String],
            _env: &HashMap<String, String>,
            _working_dir: Option<String>,
            _port_forward: Option<(u16, String, u16)>,
            interactive: Interactive,
        ) -> Result<CommandTemplate> {
            let mut host_args = vec![match interactive {
                Interactive::Yes => "--tty".to_string(),
                Interactive::No => "--no-tty".to_string(),
            }];
            host_args.push("--".to_string());
            host_args.extend(program);
            host_args.extend(args.iter().cloned());
            Ok(CommandTemplate {
                program: "host-shell".to_string(),
                args: host_args,
                env: HashMap::default(),
            })
        }

        fn build_forward_ports_command(
            &self,
            _forwards: Vec<(u16, String, u16)>,
        ) -> Result<CommandTemplate> {
            Err(anyhow!("not supported"))
        }

        fn connection_options(&self) -> RemoteConnectionOptions {
            RemoteConnectionOptions::Wsl(WslConnectionOptions {
                distro_name: "Ubuntu".to_string(),
                user: None,
            })
        }

        fn path_style(&self) -> PathStyle {
            PathStyle::Unix
        }

        fn remote_platform(&self) -> RemotePlatform {
            RemotePlatform {
                os: RemoteOs::Linux,
                arch: RemoteArch::X86_64,
            }
        }

        fn remote_os_version(&self) -> Option<String> {
            None
        }

        fn shell(&self) -> String {
            "sh".to_string()
        }

        fn default_system_shell(&self) -> String {
            "/bin/sh".to_string()
        }

        fn has_wsl_interop(&self) -> bool {
            false
        }
    }

    fn hosted_connection(killed: bool) -> DockerExecConnection {
        let mut connection = connection(&[]);
        connection.remote_binary_relpath =
            Some(RelPath::from_unix_str("remote-server").unwrap().into());
        connection.host = Some(Arc::new(FakeHost { killed }));
        connection.connection_options.host = Some(DockerHost::Wsl(WslConnectionOptions {
            distro_name: "Ubuntu".to_string(),
            user: None,
        }));
        connection
    }

    #[test]
    fn runs_the_engine_on_the_container_host() -> Result<()> {
        let connection = hosted_connection(false);

        let terminal = connection.build_command(
            Some("ls".to_string()),
            &["-la".to_string()],
            &HashMap::default(),
            Some("/workspace".to_string()),
            None,
            Interactive::Yes,
        )?;
        assert_eq!(terminal.program, "host-shell");
        assert_eq!(
            terminal.args,
            [
                "--tty",
                "--",
                "docker",
                "exec",
                "-u",
                "user",
                "-w",
                "/workspace",
                "-it",
                "container_id",
                "ls",
                "-la"
            ]
        );

        let (stdio, _) = connection.build_stdio_command(RemoteCommand {
            program: "cat".to_string(),
            args: Vec::new(),
            env: HashMap::default(),
            working_dir: None,
        })?;
        assert_eq!(stdio.program, "host-shell");
        assert_eq!(
            stdio.args,
            [
                "--no-tty",
                "--",
                "docker",
                "exec",
                "-u",
                "user",
                "-i",
                "container_id",
                "/tmp/zed/remote-server",
                "exec"
            ]
        );

        let command = new_docker_command(
            connection.docker_cli(),
            connection.host.as_ref(),
            vec!["inspect".to_string()],
        )?;
        assert_eq!(command.get_program(), "host-shell");
        Ok(())
    }

    #[test]
    fn runs_the_configured_engine() -> Result<()> {
        let mut connection = connection(&[]);
        connection.connection_options.use_podman = true;
        connection.connection_options.engine = Some("/opt/engines/bin/nerdctl".to_string());

        let terminal = connection.build_command(
            Some("ls".to_string()),
            &[],
            &HashMap::default(),
            None,
            None,
            Interactive::No,
        )?;
        assert_eq!(terminal.program, "/opt/engines/bin/nerdctl");

        let mut hosted = hosted_connection(false);
        hosted.connection_options.engine = Some("nerdctl".to_string());
        let terminal = hosted.build_command(
            Some("ls".to_string()),
            &[],
            &HashMap::default(),
            None,
            None,
            Interactive::No,
        )?;
        assert_eq!(terminal.program, "host-shell");
        assert_eq!(terminal.args.get(2).map(String::as_str), Some("nerdctl"));
        Ok(())
    }

    /// Runs the fake engine for a container whose `inspect` output is
    /// `inspect`, and returns the other calls it received, sorted.
    #[cfg(unix)]
    fn engine_calls(
        directory: &Path,
        inspect: &str,
        use_connection: impl AsyncFnOnce(&mut DockerExecConnection) -> Result<()>,
    ) -> Result<Vec<String>> {
        engine_calls_with_behaviour(
            directory,
            &format!("[ \"$1\" = inspect ] && cat <<'INSPECT'\n{inspect}\nINSPECT\nexit 0"),
            use_connection,
        )
    }

    #[cfg(unix)]
    fn engine_calls_with_behaviour(
        directory: &Path,
        behaviour: &str,
        use_connection: impl AsyncFnOnce(&mut DockerExecConnection) -> Result<()>,
    ) -> Result<Vec<String>> {
        let docker_cli = fake_docker_cli(directory, behaviour)?;
        let mut connection = connection(&[]);
        connection.connection_options.engine = Some(docker_cli.clone());

        smol::block_on(use_connection(&mut connection))?;

        let mut calls = std::fs::read_dir(format!("{docker_cli}.calls"))?
            .map(|entry| Ok(std::fs::read_to_string(entry?.path())?.replace('\n', " ")))
            .collect::<Result<Vec<_>>>()?;
        calls.retain(|call| !call.starts_with("inspect "));
        calls.sort();
        Ok(calls)
    }

    #[cfg(unix)]
    fn calls_when_resuming(directory: &Path, inspect: &str) -> Result<Vec<String>> {
        engine_calls(directory, inspect, async |connection| {
            connection.resume_container().await?.await
        })
    }

    #[cfg(unix)]
    fn calls_when_closing(directory: &Path, labels: &str) -> Result<Vec<String>> {
        let inspect = format!(r#"{{"State":{{"Running":true}},"Config":{{"Labels":{labels}}}}}"#);
        engine_calls(directory, &inspect, async |connection| {
            connection.resume_container().await?.await?;
            connection.close().await
        })
    }

    #[cfg(unix)]
    #[test]
    fn starts_a_stopped_container_before_using_it() -> Result<()> {
        let directory = tempfile::tempdir()?;
        assert_eq!(
            calls_when_resuming(
                directory.path(),
                r#"{"State":{"Running":false},"Config":{"Labels":null}}"#
            )?,
            ["start container_id "]
        );
        assert_eq!(
            calls_when_resuming(
                &directory.path().join("running"),
                r#"{"State":{"Running":true},"Config":{"Labels":null}}"#
            )?,
            Vec::<String>::new()
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn knows_the_project_a_dev_container_was_created_from() -> Result<()> {
        let origin_after_resuming = |directory: &Path, inspect: &str| {
            let mut origin = None;
            engine_calls(directory, inspect, async |connection| {
                connection.resume_container().await?.await?;
                origin = connection.dev_container_origin();
                Ok(())
            })?;
            anyhow::Ok(origin)
        };
        let directory = tempfile::tempdir()?;

        let dev_container = r#"{
            "State": {"Running": true},
            "Config": {"Labels": {
                "devcontainer.local_folder": "/home/me/project",
                "devcontainer.config_file": "/home/me/project/.devcontainer/devcontainer.json"
            }},
            "Mounts": [
                {"Source": "/var/lib/docker/volumes/cache", "Destination": "/cache"},
                {"Source": "/home/me/project", "Destination": "/workspaces/project"}
            ]
        }"#;
        assert_eq!(
            origin_after_resuming(directory.path(), dev_container)?,
            Some(DevContainerOrigin {
                local_folder: "/home/me/project".to_string(),
                config_file: Some("/home/me/project/.devcontainer/devcontainer.json".to_string()),
                workspace_folder: Some("/workspaces/project".to_string()),
            })
        );

        let other_container = r#"{"State":{"Running":true},"Config":{"Labels":{"app":"web"}}}"#;
        assert_eq!(
            origin_after_resuming(&directory.path().join("other"), other_container)?,
            None
        );
        Ok(())
    }

    #[test]
    fn locates_the_configuration_of_a_dev_container_in_its_project() {
        let relative_config_file = |local_folder: &str, config_file: Option<&str>| {
            DevContainerOrigin {
                local_folder: local_folder.to_string(),
                config_file: config_file.map(String::from),
                workspace_folder: None,
            }
            .relative_config_file()
        };

        assert_eq!(
            relative_config_file(
                "/home/me/project",
                Some("/home/me/project/.devcontainer/api/devcontainer.json")
            ),
            Some(".devcontainer/api/devcontainer.json".to_string())
        );
        assert_eq!(
            relative_config_file(
                "C:\\Users\\me\\project\\",
                Some("C:\\Users\\me\\project\\.devcontainer\\devcontainer.json")
            ),
            Some(".devcontainer/devcontainer.json".to_string())
        );
        assert_eq!(
            relative_config_file(
                "/home/me/project",
                Some("/home/me/project-two/.devcontainer.json")
            ),
            None
        );
        assert_eq!(relative_config_file("/home/me/project", None), None);
    }

    #[cfg(unix)]
    #[test]
    fn runs_the_post_start_commands_of_a_container_it_started() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let inspect = r#"{
            "State": { "Running": false },
            "Config": { "Labels": {
                "devcontainer.local_folder": "/projects/shop",
                "devcontainer.metadata": "[{\"postStartCommand\":\"service postgresql start\"},{\"postStartCommand\":{\"cache\":[\"redis-server\",\"--daemonize\",\"yes\"]}}]"
            } },
            "Mounts": [
                { "Source": "/var/cache", "Destination": "/cache" },
                { "Source": "/projects/shop", "Destination": "/workspaces/shop" }
            ]
        }"#;
        assert_eq!(
            calls_when_resuming(directory.path(), inspect)?,
            [
                "exec -w /workspaces/shop -u user container_id redis-server --daemonize yes ",
                "exec -w /workspaces/shop -u user container_id sh -c service postgresql start ",
                "start container_id ",
            ]
        );

        let running = inspect.replace(r#""Running": false"#, r#""Running": true"#);
        assert_eq!(
            calls_when_resuming(&directory.path().join("running"), &running)?,
            Vec::<String>::new()
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn does_not_wait_for_the_post_start_commands() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let docker_cli = fake_docker_cli(
            directory.path(),
            r#"[ "$1" = exec ] && sleep 20
[ "$1" = inspect ] && echo '{"State":{"Running":false},"Config":{"Labels":{"devcontainer.metadata":"{\"postStartCommand\":\"serve\"}"}}}'
exit 0"#,
        )?;
        let mut connection = connection(&[]);
        connection.connection_options.engine = Some(docker_cli);

        let started_at = std::time::Instant::now();
        smol::block_on(connection.resume_container()).map(|_| ())?;
        assert!(
            started_at.elapsed() < std::time::Duration::from_secs(10),
            "a long-running postStartCommand held up the connection"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn reports_a_container_that_cannot_be_started() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let docker_cli = fake_docker_cli(
            directory.path(),
            "echo 'Error response from daemon: No such container: container_id' >&2\nexit 1",
        )?;
        let mut connection = connection(&[]);
        connection.connection_options.engine = Some(docker_cli);

        let error = smol::block_on(connection.resume_container())
            .map(|_| ())
            .expect_err("the engine does not know the container");
        assert!(
            format!("{error:#}").contains("No such container"),
            "{error:#}"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn stops_the_container_when_closing() -> Result<()> {
        let directory = tempfile::tempdir()?;
        assert_eq!(
            calls_when_closing(
                directory.path(),
                r#"{"devcontainer.local_folder":"/home/me/project","devcontainer.metadata":"[{\"remoteUser\":\"dev\"}]"}"#
            )?,
            ["stop container_id "]
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn leaves_the_container_running_when_asked_to() -> Result<()> {
        let directory = tempfile::tempdir()?;
        assert_eq!(
            calls_when_closing(
                directory.path(),
                r#"{"devcontainer.local_folder":"/home/me/project","devcontainer.metadata":"[{\"shutdownAction\":\"stopContainer\"},{\"shutdownAction\":\"none\"}]"}"#
            )?,
            Vec::<String>::new()
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn stops_the_services_of_a_compose_project_when_closing() -> Result<()> {
        let directory = tempfile::tempdir()?;
        assert_eq!(
            calls_when_closing(
                directory.path(),
                r#"{"com.docker.compose.project":"shop","devcontainer.local_folder":"/projects/shop"}"#
            )?,
            ["compose -p shop stop "]
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn stops_the_containers_of_a_compose_project_when_the_engine_has_no_compose_command()
    -> Result<()> {
        let directory = tempfile::tempdir()?;
        let calls = engine_calls_with_behaviour(
            directory.path(),
            r#"case "$1" in
inspect) echo '{"State":{"Running":true},"Config":{"Labels":{"com.docker.compose.project":"shop","devcontainer.local_folder":"/projects/shop"}}}' ;;
compose) echo "docker: 'compose' is not a docker command." >&2; exit 1 ;;
ps) printf 'one\ntwo\n' ;;
esac
exit 0"#,
            async |connection| {
                connection.resume_container().await?.await?;
                connection.close().await
            },
        )?;
        assert_eq!(
            calls,
            [
                "compose -p shop stop ",
                "ps -q --filter label=com.docker.compose.project=shop ",
                "stop one two "
            ]
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn leaves_containers_that_are_not_dev_containers_running() -> Result<()> {
        let directory = tempfile::tempdir()?;
        assert_eq!(
            calls_when_closing(directory.path(), r#"{"maintainer":"someone"}"#)?,
            Vec::<String>::new()
        );
        // Dev container images carry their metadata into any container
        // started from them, even one Zed did not create.
        assert_eq!(
            calls_when_closing(
                &directory.path().join("from_a_dev_container_image"),
                r#"{"devcontainer.metadata":"[{\"remoteUser\":\"vscode\"}]"}"#
            )?,
            Vec::<String>::new()
        );
        assert_eq!(
            calls_when_closing(&directory.path().join("unlabelled"), "null")?,
            Vec::<String>::new()
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn pipes_local_connections_through_the_proxy_command() -> Result<()> {
        use futures::{AsyncReadExt as _, AsyncWriteExt as _};

        let directory = tempfile::tempdir()?;
        let docker_cli = fake_docker_cli(directory.path(), "exec cat")?;
        let proxy_command = CommandTemplate {
            program: docker_cli.clone(),
            args: vec!["exec".to_string(), "tcp".to_string()],
            env: HashMap::default(),
        };

        let echoed = smol::block_on(async {
            let listener = smol::net::TcpListener::bind("127.0.0.1:0").await?;
            let address = listener.local_addr()?;
            let forwarding = forward_connections(listener, proxy_command).fuse();
            let client = async {
                let mut replies = Vec::new();
                for message in ["first", "second"] {
                    let mut stream = smol::net::TcpStream::connect(address).await?;
                    stream.write_all(message.as_bytes()).await?;
                    let mut reply = vec![0; message.len()];
                    stream.read_exact(&mut reply).await?;
                    replies.push(String::from_utf8(reply)?);
                }
                anyhow::Ok(replies)
            }
            .fuse();
            futures::pin_mut!(forwarding, client);
            futures::select! {
                _ = forwarding => anyhow::bail!("stopped accepting connections"),
                replies = client => replies,
            }
        })?;

        assert_eq!(echoed, ["first", "second"]);
        let calls = std::fs::read_dir(format!("{docker_cli}.calls"))?
            .map(|entry| Ok(std::fs::read_to_string(entry?.path())?))
            .collect::<Result<Vec<_>>>()?;
        assert_eq!(calls, ["exec\ntcp\n", "exec\ntcp\n"]);
        Ok(())
    }

    #[test]
    fn forwards_the_ports_declared_by_the_container_metadata() {
        let labels = HashMap::from_iter([(
            "devcontainer.metadata".to_string(),
            r#"[
                { "forwardPorts": [3000, "localhost:9229"] },
                { "id": "feature" },
                { "forwardPorts": ["db:5432", 3000, "8080", 70000, "not a port"] }
            ]"#
            .to_string(),
        )]);

        let container_port = |port| ForwardTarget { host: None, port };
        assert_eq!(
            forwarded_ports(&labels),
            [
                container_port(3000),
                container_port(9229),
                ForwardTarget {
                    host: Some("db".to_string()),
                    port: 5432
                },
                container_port(8080)
            ]
        );
        assert_eq!(forwarded_ports(&HashMap::default()), []);
    }

    #[test]
    fn forwards_the_port_of_another_service_through_the_container() -> Result<()> {
        let mut connection = connection(&[]);
        connection.remote_binary_relpath = Some(RelPath::from_unix_str("remote-server")?.into());
        connection.forward_ports = vec![
            ForwardTarget {
                host: None,
                port: 3000,
            },
            ForwardTarget {
                host: Some("db".to_string()),
                port: 5432,
            },
        ];

        let proxy_arguments = |port| -> Result<Vec<String>> {
            let arguments = connection.port_forward_command(port)?.args;
            Ok(arguments[arguments.len() - 3..].to_vec())
        };
        assert_eq!(proxy_arguments(5432)?, ["tcp", "db:5432", "10000"]);
        assert_eq!(proxy_arguments(3000)?, ["tcp", "127.0.0.1:3000", "10000"]);
        assert_eq!(proxy_arguments(8080)?, ["tcp", "127.0.0.1:8080", "10000"]);
        Ok(())
    }

    #[test]
    fn forwards_a_port_with_the_proxy_of_the_remote_server() -> Result<()> {
        let proxy_command = hosted_connection(false).port_forward_command(3000)?;

        assert_eq!(proxy_command.program, "host-shell");
        assert_eq!(
            proxy_command.args,
            [
                "--no-tty",
                "--",
                "docker",
                "exec",
                "-u",
                "user",
                "-i",
                "container_id",
                "/tmp/zed/remote-server",
                "tcp",
                "127.0.0.1:3000",
                "10000"
            ]
        );
        Ok(())
    }

    #[test]
    fn forwards_and_stops_forwarding_ports_on_demand() -> Result<()> {
        let mut connection = connection(&[]);
        connection.remote_binary_relpath = Some(RelPath::from_unix_str("remote-server")?.into());
        let dispatcher = Arc::new(gpui::TestDispatcher::new(0));
        connection.executor = BackgroundExecutor::new(dispatcher.clone());
        // Another test can take a free port between finding it and forwarding
        // it, hence the attempts.
        let forward_free_port = |connection: &DockerExecConnection| -> Result<u16> {
            let mut attempts = 0;
            loop {
                let port = std::net::TcpListener::bind("127.0.0.1:0")?
                    .local_addr()?
                    .port();
                match smol::block_on(connection.forward_port(port)) {
                    Ok(_) => return Ok(port),
                    Err(error) if attempts == 20 => return Err(error),
                    Err(_) => attempts += 1,
                }
            }
        };
        let second_port = forward_free_port(&connection)?;
        let first_port = forward_free_port(&connection)?;
        let mut expected_ports = vec![first_port, second_port];
        expected_ports.sort();
        let relayed_ports = |connection: &DockerExecConnection| -> Vec<u16> {
            connection
                .forwarded_ports()
                .into_iter()
                .filter(|forwarded| forwarded.relayed)
                .map(|forwarded| forwarded.port)
                .collect()
        };
        assert_eq!(relayed_ports(&connection), expected_ports);

        let error = smol::block_on(connection.forward_port(first_port))
            .expect_err("the port is already forwarded");
        assert!(
            format!("{error:#}").contains(&first_port.to_string()),
            "{error:#}"
        );

        connection.stop_forwarding_port(second_port);
        dispatcher.run_until_parked();
        assert_eq!(relayed_ports(&connection), [first_port]);
        // The listener is closed shortly after its task is cancelled, not
        // synchronously.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while let Err(error) = std::net::TcpListener::bind(("127.0.0.1", second_port)) {
            assert!(
                std::time::Instant::now() < deadline,
                "the local port is free again: {error}"
            );
            std::thread::yield_now();
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn forwards_the_credentials_of_this_machine_to_commands_run_without_the_server() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let docker_cli = fake_docker_cli(directory.path(), "sleep 60")?;
        let mut connection = connection(&[]);
        connection.connection_options.engine = Some(docker_cli.clone());
        connection.remote_binary_relpath = Some(RelPath::from_unix_str("remote-server")?.into());
        let dispatcher = Arc::new(gpui::TestDispatcher::new(0));
        connection.executor = BackgroundExecutor::new(dispatcher.clone());
        connection.local_ssh_agent = Some(LocalAgent::Socket(directory.path().join("agent.sock")));
        connection.local_git = Some("git".to_string());

        let credentials = connection.forward_credentials("lifecycle 1")?;

        let expected_environment = [
            ("SSH_AUTH_SOCK", "/tmp/zed-ssh-agent-lifecycle-1.sock"),
            ("GIT_CONFIG_COUNT", "2"),
            ("GIT_CONFIG_KEY_0", "credential.helper"),
            ("GIT_CONFIG_VALUE_0", ""),
            ("GIT_CONFIG_KEY_1", "credential.helper"),
            (
                "GIT_CONFIG_VALUE_1",
                "!/tmp/zed/remote-server git-credential /tmp/zed-git-credential-lifecycle-1.sock",
            ),
        ]
        .map(|(name, value)| (name.to_string(), value.to_string()));
        assert_eq!(credentials.environment, expected_environment);
        let relays = [
            "exec -u user -i container_id /tmp/zed/remote-server ssh-agent /tmp/zed-ssh-agent-lifecycle-1.sock ",
            "exec -u user -i container_id /tmp/zed/remote-server git-credential-relay /tmp/zed-git-credential-lifecycle-1.sock ",
        ];
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            dispatcher.run_until_parked();
            let calls = std::fs::read_dir(format!("{docker_cli}.calls"))?
                .map(|entry| Ok(std::fs::read_to_string(entry?.path())?.replace('\n', " ")))
                .collect::<Result<Vec<_>>>()?;
            if relays
                .iter()
                .all(|relay| calls.contains(&relay.to_string()))
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the relays of the credentials run: {calls:?}"
            );
            std::thread::yield_now();
        }

        // The terminals and the server keep their own forwarding, which lasts
        // as long as the connection, unlike these credentials.
        let terminal = connection.build_command(
            None,
            &[],
            &HashMap::default(),
            None,
            None,
            Interactive::Yes,
        )?;
        assert!(
            !terminal
                .args
                .iter()
                .any(|argument| argument.contains("lifecycle-1")),
            "{:?}",
            terminal.args
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn forwards_the_local_ssh_agent_into_the_container() -> Result<()> {
        use std::io::{Read as _, Write as _};

        let directory = tempfile::tempdir()?;
        // Stands for the agent of this machine.
        let local_agent_socket = directory.path().join("agent.sock");
        let local_agent = std::os::unix::net::UnixListener::bind(&local_agent_socket)?;
        std::thread::spawn(move || {
            while let Ok((mut connection, _)) = local_agent.accept() {
                let mut request = [0; 7];
                if connection.read_exact(&mut request).is_ok() {
                    connection.write_all(b"\0\0\0\x06signed").ok();
                }
            }
        });
        // Stands for the process in the container: a program there asks the
        // agent something, and the answer comes back on its standard input.
        let docker_cli = fake_docker_cli(
            directory.path(),
            "printf '\\000\\000\\000\\003key'\ndd bs=1 count=10 2>/dev/null > \"$0.reply\"\nsleep 60",
        )?;
        let mut connection = connection(&[]);
        connection.connection_options.engine = Some(docker_cli.clone());
        connection.remote_binary_relpath = Some(RelPath::from_unix_str("remote-server")?.into());
        let dispatcher = Arc::new(gpui::TestDispatcher::new(0));
        connection.executor = BackgroundExecutor::new(dispatcher.clone());
        connection.local_ssh_agent = Some(LocalAgent::Socket(local_agent_socket));

        let socket = connection.forward_ssh_agent("workspace 7/a")?;

        assert_eq!(
            socket.as_deref(),
            Some("/tmp/zed-ssh-agent-workspace-7-a.sock")
        );
        let reply_path = format!("{docker_cli}.reply");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::fs::read(&reply_path).unwrap_or_default().len() < 10 {
            assert!(
                std::time::Instant::now() < deadline,
                "the agent answers the container"
            );
            dispatcher.run_until_parked();
            std::thread::yield_now();
        }
        assert_eq!(std::fs::read(&reply_path)?, b"\0\0\0\x06signed");
        let calls = std::fs::read_dir(format!("{docker_cli}.calls"))?
            .map(|entry| Ok(std::fs::read_to_string(entry?.path())?.replace('\n', " ")))
            .collect::<Result<Vec<_>>>()?;
        assert!(
            calls.contains(
                &"exec -u user -i container_id /tmp/zed/remote-server ssh-agent /tmp/zed-ssh-agent-workspace-7-a.sock "
                    .to_string()
            ),
            "{calls:?}"
        );

        let terminal = connection.build_command(
            None,
            &[],
            &HashMap::default(),
            None,
            None,
            Interactive::Yes,
        )?;
        let environment: Vec<&String> = terminal
            .args
            .iter()
            .filter(|argument| argument.starts_with("SSH_AUTH_SOCK="))
            .collect();
        assert_eq!(
            environment,
            ["SSH_AUTH_SOCK=/tmp/zed-ssh-agent-workspace-7-a.sock"]
        );

        // An agent that the configuration sets up itself is left alone.
        connection
            .connection_options
            .remote_env
            .insert("SSH_AUTH_SOCK".to_string(), "/ssh-agent".to_string());
        assert_eq!(connection.forward_ssh_agent("workspace 7/a")?, None);
        connection.connection_options.remote_env.clear();
        connection.local_ssh_agent = None;
        assert_eq!(connection.forward_ssh_agent("workspace 7/a")?, None);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn forwards_a_gpg_agent_reached_through_tcp_like_gnupg_for_windows() -> Result<()> {
        use std::io::{Read as _, Write as _};

        let directory = tempfile::tempdir()?;
        // GnuPG for Windows has no Unix sockets: its "socket" is a file with
        // the port the agent listens on, then a nonce the agent wants first.
        let nonce = *b"0123456789abcdef";
        let local_agent = std::net::TcpListener::bind("127.0.0.1:0")?;
        // Like `C:` in the paths of Windows, the colon is escaped by gpgconf.
        let home_directory = directory.path().join("gnupg:home");
        std::fs::create_dir(&home_directory)?;
        let local_agent_socket = home_directory.join("S.gpg-agent.extra");
        let mut socket_file = format!("{}\n", local_agent.local_addr()?.port()).into_bytes();
        socket_file.extend(nonce);
        std::fs::write(&local_agent_socket, socket_file)?;
        std::thread::spawn(move || {
            while let Ok((mut connection, _)) = local_agent.accept() {
                let mut received = [0; 16];
                if connection.read_exact(&mut received).is_ok() && received == nonce {
                    connection.write_all(b"OK\n").ok();
                }
                std::thread::sleep(std::time::Duration::from_secs(60));
            }
        });
        let script = |name: &str, contents: String| -> Result<String> {
            let path = directory.path().join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{contents}"))?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
            Ok(path.display().to_string())
        };
        let gpgconf = script(
            "gpgconf",
            format!(
                "[ \"$*\" = '--list-dirs agent-extra-socket' ] && echo '{}'",
                local_agent_socket.display().to_string().replace(':', "%3a")
            ),
        )?;
        let gpg = script("gpg", String::new())?;
        let docker_cli = fake_docker_cli(
            &directory.path().join("engine"),
            r#"case "$*" in
*"gpgconf --list-dirs agent-socket") echo /home/user/.gnupg/S.gpg-agent ;;
*socket-relay*) printf '\000\000\000\005\000\000\000\000\000'; dd bs=1 count=12 2>/dev/null > "$0.reply"; sleep 60 ;;
esac"#,
        )?;
        let mut connection = connection(&[]);
        connection.connection_options.engine = Some(docker_cli.clone());
        connection.remote_binary_relpath = Some(RelPath::from_unix_str("remote-server")?.into());
        let dispatcher = Arc::new(gpui::TestDispatcher::new(0));
        connection.executor = BackgroundExecutor::new(dispatcher.clone());
        connection.local_gpg = Some(LocalGpg { gpg, gpgconf });

        connection.forward_gpg_agent()?;

        let reply_path = format!("{docker_cli}.reply");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::fs::read(&reply_path).unwrap_or_default().len() < 12 {
            assert!(
                std::time::Instant::now() < deadline,
                "the local agent greets the program of the container"
            );
            dispatcher.run_until_parked();
            std::thread::yield_now();
        }
        assert_eq!(std::fs::read(&reply_path)?, b"\0\0\0\x08\0\0\0\0\x01OK\n");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn forwards_the_local_gpg_agent_and_public_keys_into_the_container() -> Result<()> {
        use std::io::Write as _;

        let directory = tempfile::tempdir()?;
        // Stands for the agent of this machine, which speaks first.
        let local_agent_socket = directory.path().join("S.gpg-agent.extra");
        let local_agent = std::os::unix::net::UnixListener::bind(&local_agent_socket)?;
        std::thread::spawn(move || {
            while let Ok((mut connection, _)) = local_agent.accept() {
                connection.write_all(b"OK\n").ok();
                std::thread::sleep(std::time::Duration::from_secs(60));
            }
        });
        let script = |name: &str, contents: String| -> Result<String> {
            let path = directory.path().join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{contents}"))?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
            Ok(path.display().to_string())
        };
        let gpgconf = script(
            "gpgconf",
            format!(
                "[ \"$*\" = '--list-dirs agent-extra-socket' ] && echo '{}'",
                local_agent_socket.display()
            ),
        )?;
        let gpg = script(
            "gpg",
            "case \"$*\" in --export) printf 'PUBLIC KEYS' ;; --export-ownertrust) printf 'TRUST' ;; esac"
                .to_string(),
        )?;
        // Stands for the container. Its side of the relay opens a connection,
        // as it does when a program there connects to the agent, and what
        // the agent says comes back on its standard input.
        let docker_cli = fake_docker_cli(
            &directory.path().join("engine"),
            r#"case "$*" in
*"gpgconf --list-dirs agent-socket") echo /home/user/.gnupg/S.gpg-agent ;;
*"gpg --import-ownertrust") cat > "$0.ownertrust" ;;
*"gpg --import") cat > "$0.keys" ;;
*socket-relay*) printf '\000\000\000\005\000\000\000\000\000'; dd bs=1 count=12 2>/dev/null > "$0.reply"; sleep 60 ;;
esac"#,
        )?;
        let mut connection = connection(&[]);
        connection.connection_options.engine = Some(docker_cli.clone());
        connection.remote_binary_relpath = Some(RelPath::from_unix_str("remote-server")?.into());
        let dispatcher = Arc::new(gpui::TestDispatcher::new(0));
        connection.executor = BackgroundExecutor::new(dispatcher.clone());
        connection.local_gpg = Some(LocalGpg { gpg, gpgconf });

        connection.forward_gpg_agent()?;

        let reply_path = format!("{docker_cli}.reply");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::fs::read(&reply_path).unwrap_or_default().len() < 12 {
            assert!(
                std::time::Instant::now() < deadline,
                "the local agent greets the program of the container"
            );
            dispatcher.run_until_parked();
            std::thread::yield_now();
        }
        assert_eq!(std::fs::read(&reply_path)?, b"\0\0\0\x08\0\0\0\0\x01OK\n");
        assert_eq!(
            std::fs::read_to_string(format!("{docker_cli}.keys"))?,
            "PUBLIC KEYS"
        );
        assert_eq!(
            std::fs::read_to_string(format!("{docker_cli}.ownertrust"))?,
            "TRUST"
        );
        let mut calls = std::fs::read_dir(format!("{docker_cli}.calls"))?
            .map(|entry| Ok(std::fs::read_to_string(entry?.path())?.replace('\n', " ")))
            .collect::<Result<Vec<_>>>()?;
        calls.sort();
        assert_eq!(
            calls,
            [
                "exec -u user -i container_id /tmp/zed/remote-server socket-relay /home/user/.gnupg/S.gpg-agent ",
                "exec -u user -i container_id gpg --import ",
                "exec -u user -i container_id gpg --import-ownertrust ",
                "exec -u user -i container_id gpgconf --list-dirs agent-socket ",
            ]
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn forwards_git_credential_requests_to_the_local_git() -> Result<()> {
        let directory = tempfile::tempdir()?;
        // Stands for the git of this machine, which knows the credentials.
        let git = directory.path().join("git");
        std::fs::write(
            &git,
            "#!/bin/sh\nprintf '%s ' \"$@\" > \"$0.arguments\"\ncat > \"$0.input\"\nprintf 'protocol=https\\nhost=example.com\\nusername=me\\npassword=secret\\n'",
        )?;
        std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o755))?;
        // Stands for the process in the container: git there asks for the
        // credentials of a host, and the answer comes back on its standard input.
        let docker_cli = fake_docker_cli(
            &directory.path().join("engine"),
            "printf '\\000\\000\\000\\044get\\nprotocol=https\\nhost=example.com\\n'\ndd bs=1 count=64 2>/dev/null > \"$0.reply\"\nsleep 60",
        )?;
        let mut connection = connection(&[]);
        connection.connection_options.engine = Some(docker_cli.clone());
        connection.remote_binary_relpath = Some(RelPath::from_unix_str("remote-server")?.into());
        let dispatcher = Arc::new(gpui::TestDispatcher::new(0));
        connection.executor = BackgroundExecutor::new(dispatcher.clone());
        connection.local_git = Some(git.display().to_string());

        let environment = connection.forward_git_credentials("workspace 7/a")?;

        let expected_environment = [
            ("GIT_CONFIG_COUNT", "2"),
            ("GIT_CONFIG_KEY_0", "credential.helper"),
            ("GIT_CONFIG_VALUE_0", ""),
            ("GIT_CONFIG_KEY_1", "credential.helper"),
            (
                "GIT_CONFIG_VALUE_1",
                "!/tmp/zed/remote-server git-credential /tmp/zed-git-credential-workspace-7-a.sock",
            ),
        ]
        .map(|(name, value)| (name.to_string(), value.to_string()));
        assert_eq!(environment, expected_environment);
        let reply_path = format!("{docker_cli}.reply");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::fs::read(&reply_path).unwrap_or_default().len() < 64 {
            assert!(
                std::time::Instant::now() < deadline,
                "the local git answers the container"
            );
            dispatcher.run_until_parked();
            std::thread::yield_now();
        }
        assert_eq!(
            std::fs::read(&reply_path)?,
            b"\0\0\0\x3cprotocol=https\nhost=example.com\nusername=me\npassword=secret\n"
        );
        assert_eq!(
            std::fs::read_to_string(format!("{}.arguments", git.display()))?,
            "credential fill "
        );
        assert_eq!(
            std::fs::read_to_string(format!("{}.input", git.display()))?,
            "protocol=https\nhost=example.com\n"
        );
        let calls = std::fs::read_dir(format!("{docker_cli}.calls"))?
            .map(|entry| Ok(std::fs::read_to_string(entry?.path())?.replace('\n', " ")))
            .collect::<Result<Vec<_>>>()?;
        assert!(
            calls.contains(
                &"exec -u user -i container_id /tmp/zed/remote-server git-credential-relay /tmp/zed-git-credential-workspace-7-a.sock "
                    .to_string()
            ),
            "{calls:?}"
        );

        let terminal = connection.build_command(
            None,
            &[],
            &HashMap::default(),
            None,
            None,
            Interactive::Yes,
        )?;
        for (name, value) in &expected_environment {
            assert!(
                terminal.args.contains(&format!("{name}={value}")),
                "{name} in {:?}",
                terminal.args
            );
        }

        // A dev container that configures git through its environment keeps
        // its configuration.
        connection
            .connection_options
            .remote_env
            .insert("GIT_CONFIG_COUNT".to_string(), "0".to_string());
        assert_eq!(connection.forward_git_credentials("workspace 7/a")?, []);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn forwards_docker_credential_requests_to_the_docker_login_of_this_machine() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let config = directory.path().join("config.json");
        // `bWU6c2VjcmV0` is `me:secret`.
        std::fs::write(
            &config,
            r#"{
                "auths": { "https://ghcr.io/v1/": { "auth": "bWU6c2VjcmV0" } },
                "credHelpers": { "example.com": "fake" }
            }"#,
        )?;
        // Stands for a credential helper of this machine, such as the one of
        // the keychain.
        let helper = directory.path().join("docker-credential-fake");
        let helper_reply = r#"{"ServerURL":"example.com","Username":"you","Secret":"token"}"#;
        std::fs::write(
            &helper,
            format!(
                "#!/bin/sh\nprintf '%s' \"$1\" > \"$0.operation\"\ncat > \"$0.input\"\nprintf '%s' '{helper_reply}'"
            ),
        )?;
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755))?;
        let file_reply = r#"{"ServerURL":"ghcr.io","Username":"me","Secret":"secret"}"#;
        let framed = |reply: &str| {
            let mut frame = (reply.len() as u32).to_be_bytes().to_vec();
            frame.extend_from_slice(reply.as_bytes());
            frame
        };
        let expected_replies = [framed(file_reply), framed(helper_reply), framed("")].concat();
        // Stands for the process in the container: docker there asks for the
        // login of three registries, the last of which this machine lacks.
        let docker_cli = fake_docker_cli(
            &directory.path().join("engine"),
            &format!(
                "printf '\\000\\000\\000\\013get\\nghcr.io'\nprintf '\\000\\000\\000\\017get\\nexample.com'\nprintf '\\000\\000\\000\\020get\\nunknown.test'\ndd bs=1 count={} 2>/dev/null > \"$0.reply\"\nsleep 60",
                expected_replies.len()
            ),
        )?;
        let mut connection = connection(&[]);
        connection.connection_options.engine = Some(docker_cli.clone());
        connection.remote_binary_relpath = Some(RelPath::from_unix_str("remote-server")?.into());
        let dispatcher = Arc::new(gpui::TestDispatcher::new(0));
        connection.executor = BackgroundExecutor::new(dispatcher.clone());
        connection.local_docker = Some(LocalDocker {
            config,
            helper_directory: Some(directory.path().to_path_buf()),
        });

        let environment = connection.forward_docker_credentials("workspace 7/a")?;

        let expected_environment = [
            ("ZED_DOCKER_CREDENTIAL_SERVER", "/tmp/zed/remote-server"),
            (
                "ZED_DOCKER_CREDENTIAL_SOCK",
                "/tmp/zed-docker-credential-workspace-7-a.sock",
            ),
        ]
        .map(|(name, value)| (name.to_string(), value.to_string()));
        assert_eq!(environment, expected_environment);
        let reply_path = format!("{docker_cli}.reply");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::fs::read(&reply_path).unwrap_or_default().len() < expected_replies.len() {
            assert!(
                std::time::Instant::now() < deadline,
                "this machine answers the container"
            );
            dispatcher.run_until_parked();
            std::thread::yield_now();
        }
        assert_eq!(std::fs::read(&reply_path)?, expected_replies);
        assert_eq!(
            std::fs::read_to_string(format!("{}.operation", helper.display()))?,
            "get"
        );
        assert_eq!(
            std::fs::read_to_string(format!("{}.input", helper.display()))?,
            "example.com"
        );
        let calls = std::fs::read_dir(format!("{docker_cli}.calls"))?
            .map(|entry| Ok(std::fs::read_to_string(entry?.path())?.replace('\n', " ")))
            .collect::<Result<Vec<_>>>()?;
        assert!(
            calls.contains(
                &"exec -u user -i container_id /tmp/zed/remote-server docker-credential-relay /tmp/zed-docker-credential-workspace-7-a.sock "
                    .to_string()
            ),
            "{calls:?}"
        );

        let terminal = connection.build_command(
            None,
            &[],
            &HashMap::default(),
            None,
            None,
            Interactive::Yes,
        )?;
        for (name, value) in &expected_environment {
            assert!(
                terminal.args.contains(&format!("{name}={value}")),
                "{name} in {:?}",
                terminal.args
            );
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn forwards_the_ports_that_programs_of_the_container_listen_on() -> Result<()> {
        let free_port = || -> Result<u16> {
            Ok(std::net::TcpListener::bind("127.0.0.1:0")?
                .local_addr()?
                .port())
        };
        let (listening, closed, ignored) = (free_port()?, free_port()?, free_port()?);
        let directory = tempfile::tempdir()?;
        // Stands for the remote server, which writes the ports each time
        // they change, until its input is closed.
        let docker_cli = fake_docker_cli(
            directory.path(),
            &format!(
                "case \"$*\" in *listening-ports*) echo '{listening} {closed} {ignored}'; while [ ! -e \"$0.closed\" ]; do sleep 0.01; done; echo '{ignored} {listening}'; cat > /dev/null ;; esac\nexit 0"
            ),
        )?;
        let mut connection = connection(&[]);
        connection.connection_options.engine = Some(docker_cli.clone());
        connection.remote_binary_relpath = Some(RelPath::from_unix_str("remote-server")?.into());
        let dispatcher = Arc::new(gpui::TestDispatcher::new(0));
        connection.executor = BackgroundExecutor::new(dispatcher.clone());
        connection.ports_attributes = PortsAttributes::from_labels(&HashMap::from_iter([(
            "devcontainer.metadata".to_string(),
            serde_json::json!([{
                "portsAttributes": { ignored.to_string(): { "onAutoForward": "ignore" } }
            }])
            .to_string(),
        )]));

        connection.forward_detected_ports()?;

        let wait_for_relayed_ports = |mut expected: Vec<u16>| {
            expected.sort();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                dispatcher.run_until_parked();
                let relayed: Vec<u16> = connection
                    .forwarded_ports()
                    .into_iter()
                    .filter(|forwarded| forwarded.relayed)
                    .map(|forwarded| forwarded.port)
                    .collect();
                if relayed == expected {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "expected {expected:?} to be forwarded, got {relayed:?}"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        wait_for_relayed_ports(vec![listening, closed]);
        std::fs::write(format!("{docker_cli}.closed"), "")?;
        wait_for_relayed_ports(vec![listening]);

        let calls = std::fs::read_dir(format!("{docker_cli}.calls"))?
            .map(|entry| Ok(std::fs::read_to_string(entry?.path())?.replace('\n', " ")))
            .collect::<Result<Vec<_>>>()?;
        assert_eq!(
            calls,
            ["exec -u user -i container_id /tmp/zed/remote-server listening-ports "]
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn tells_what_to_do_about_the_ports_it_forwards_when_detected() -> Result<()> {
        let free_port = || -> Result<u16> {
            Ok(std::net::TcpListener::bind("127.0.0.1:0")?
                .local_addr()?
                .port())
        };
        let (announced, opened, silent) = (free_port()?, free_port()?, free_port()?);
        let directory = tempfile::tempdir()?;
        let docker_cli = fake_docker_cli(
            directory.path(),
            &format!(
                "case \"$*\" in *listening-ports*) echo '{announced}'; echo '{announced} {opened}'; echo '{announced} {opened} {silent}'; cat > /dev/null ;; esac\nexit 0"
            ),
        )?;
        let mut connection = connection(&[]);
        connection.connection_options.engine = Some(docker_cli);
        connection.remote_binary_relpath = Some(RelPath::from_unix_str("remote-server")?.into());
        let dispatcher = Arc::new(gpui::TestDispatcher::new(0));
        connection.executor = BackgroundExecutor::new(dispatcher.clone());
        connection.ports_attributes = PortsAttributes::from_labels(&HashMap::from_iter([(
            "devcontainer.metadata".to_string(),
            serde_json::json!([{
                "portsAttributes": {
                    announced.to_string(): { "label": "Application" },
                    opened.to_string(): { "onAutoForward": "openBrowser", "protocol": "https" },
                    silent.to_string(): { "onAutoForward": "silent" }
                }
            }])
            .to_string(),
        )]));
        let mut detected_ports = connection
            .detected_ports()
            .context("the connection tells about detected ports once")?;
        assert!(connection.detected_ports().is_none());

        connection.forward_detected_ports()?;

        let mut detected = Vec::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while connection.forwarded_ports().len() < 3 {
            dispatcher.run_until_parked();
            assert!(
                std::time::Instant::now() < deadline,
                "the three ports are forwarded"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        while let Ok(port) = detected_ports.try_recv() {
            detected.push(port);
        }
        assert_eq!(
            detected,
            [
                DetectedPort {
                    port: ForwardedPort {
                        port: announced,
                        local_port: announced,
                        relayed: true,
                        label: Some("Application".to_string()),
                        protocol: PortProtocol::Http,
                    },
                    open_in_browser: false,
                },
                DetectedPort {
                    port: ForwardedPort {
                        port: opened,
                        local_port: opened,
                        relayed: true,
                        label: None,
                        protocol: PortProtocol::Https,
                    },
                    open_in_browser: true,
                },
            ]
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn opens_a_port_in_the_browser_once_when_asked_to_open_it_only_once() -> Result<()> {
        let free_port = || -> Result<u16> {
            Ok(std::net::TcpListener::bind("127.0.0.1:0")?
                .local_addr()?
                .port())
        };
        let (once, always, last) = (free_port()?, free_port()?, free_port()?);
        let directory = tempfile::tempdir()?;
        // The programs stop and start listening anew twice.
        let docker_cli = fake_docker_cli(
            directory.path(),
            &format!(
                "case \"$*\" in *listening-ports*) echo '{once} {always}'; echo; echo '{once} {always}'; echo; echo '{once} {always}'; echo '{once} {always} {last}'; cat > /dev/null ;; esac\nexit 0"
            ),
        )?;
        let mut connection = connection(&[]);
        connection.connection_options.engine = Some(docker_cli);
        connection.remote_binary_relpath = Some(RelPath::from_unix_str("remote-server")?.into());
        let dispatcher = Arc::new(gpui::TestDispatcher::new(0));
        connection.executor = BackgroundExecutor::new(dispatcher.clone());
        connection.ports_attributes = PortsAttributes::from_labels(&HashMap::from_iter([(
            "devcontainer.metadata".to_string(),
            serde_json::json!([{
                "portsAttributes": {
                    once.to_string(): { "onAutoForward": "openBrowserOnce" },
                    always.to_string(): { "onAutoForward": "openBrowser" }
                }
            }])
            .to_string(),
        )]));
        let mut detected_ports = connection
            .detected_ports()
            .context("the connection tells about detected ports")?;

        connection.forward_detected_ports()?;

        let mut opened_in_browser = Vec::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            dispatcher.run_until_parked();
            match detected_ports.try_recv() {
                Ok(detected) if detected.port.port == last => break,
                Ok(detected) => {
                    assert!(detected.open_in_browser);
                    opened_in_browser.push(detected.port.port);
                }
                Err(_) => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the last port is forwarded"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
        }
        opened_in_browser.retain(|port| *port == once);
        assert_eq!(opened_in_browser, [once]);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn tells_which_detected_port_cannot_get_the_local_port_it_requires() -> Result<()> {
        // Stands for another program of this machine.
        let taken = std::net::TcpListener::bind("127.0.0.1:0")?;
        let taken_port = taken.local_addr()?.port();
        let directory = tempfile::tempdir()?;
        let docker_cli = fake_docker_cli(
            directory.path(),
            &format!(
                "case \"$*\" in *listening-ports*) echo '{taken_port}'; cat > /dev/null ;; esac\nexit 0"
            ),
        )?;
        let mut connection = connection(&[]);
        connection.connection_options.engine = Some(docker_cli);
        connection.remote_binary_relpath = Some(RelPath::from_unix_str("remote-server")?.into());
        let dispatcher = Arc::new(gpui::TestDispatcher::new(0));
        connection.executor = BackgroundExecutor::new(dispatcher.clone());
        connection.ports_attributes = PortsAttributes::from_labels(&HashMap::from_iter([(
            "devcontainer.metadata".to_string(),
            serde_json::json!([{
                "portsAttributes": {
                    taken_port.to_string(): { "label": "Back", "requireLocalPort": true }
                }
            }])
            .to_string(),
        )]));
        let mut unforwarded_ports = connection
            .unforwarded_ports()
            .context("the ports that are not forwarded can be taken")?;

        connection.forward_detected_ports()?;

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let unforwarded = loop {
            dispatcher.run_until_parked();
            match unforwarded_ports.try_recv() {
                Ok(unforwarded) => break unforwarded,
                Err(_) => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the port that is not forwarded is told"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
        };
        assert_eq!(
            unforwarded,
            UnforwardedPort {
                port: taken_port,
                label: Some("Back".to_string()),
                reason: format!("local port {taken_port} is used by another program"),
            }
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn applies_the_attributes_of_the_command_that_listens_on_a_detected_port() -> Result<()> {
        let free_port = || -> Result<u16> {
            Ok(std::net::TcpListener::bind("127.0.0.1:0")?
                .local_addr()?
                .port())
        };
        let (server, debugger, other) = (free_port()?, free_port()?, free_port()?);
        let directory = tempfile::tempdir()?;
        // "node /app/server.js" and "node --inspect /app/worker.js".
        let docker_cli = fake_docker_cli(
            directory.path(),
            &format!(
                "case \"$*\" in *listening-ports*) echo '{server}=6e6f6465202f6170702f7365727665722e6a73 {debugger}=6e6f6465202d2d696e7370656374202f6170702f776f726b65722e6a73'; echo '{server}=6e6f6465202f6170702f7365727665722e6a73 {debugger}=6e6f6465202d2d696e7370656374202f6170702f776f726b65722e6a73 {other}'; cat > /dev/null ;; esac\nexit 0"
            ),
        )?;
        let mut connection = connection(&[]);
        connection.connection_options.engine = Some(docker_cli);
        connection.remote_binary_relpath = Some(RelPath::from_unix_str("remote-server")?.into());
        let dispatcher = Arc::new(gpui::TestDispatcher::new(0));
        connection.executor = BackgroundExecutor::new(dispatcher.clone());
        connection.ports_attributes = PortsAttributes::from_labels(&HashMap::from_iter([(
            "devcontainer.metadata".to_string(),
            serde_json::json!([{
                "portsAttributes": {
                    ".+/server\\.js": { "label": "Server" },
                    "--inspect": { "onAutoForward": "ignore" }
                }
            }])
            .to_string(),
        )]));
        let mut detected_ports = connection
            .detected_ports()
            .context("the connection tells about detected ports")?;

        connection.forward_detected_ports()?;

        let mut detected = Vec::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !detected
            .iter()
            .any(|detected: &DetectedPort| detected.port.port == other)
        {
            dispatcher.run_until_parked();
            match detected_ports.try_recv() {
                Ok(port) => detected.push(port),
                Err(_) => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the last port is forwarded"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
        }
        let labels: Vec<(u16, Option<String>)> = detected
            .into_iter()
            .map(|detected| (detected.port.port, detected.port.label))
            .collect();
        assert_eq!(
            labels,
            [(server, Some("Server".to_string())), (other, None)]
        );
        let listed: Vec<(u16, Option<String>)> = connection
            .forwarded_ports()
            .into_iter()
            .map(|forwarded| (forwarded.port, forwarded.label))
            .collect();
        let mut expected = vec![(server, Some("Server".to_string())), (other, None)];
        expected.sort();
        assert_eq!(listed, expected);
        Ok(())
    }

    #[test]
    fn forwards_a_port_taken_here_from_another_local_port() -> Result<()> {
        let mut connection = connection(&[]);
        connection.remote_binary_relpath = Some(RelPath::from_unix_str("remote-server")?.into());
        let dispatcher = Arc::new(gpui::TestDispatcher::new(0));
        connection.executor = BackgroundExecutor::new(dispatcher);
        // Stands for another program of this machine listening on the port.
        let taken = std::net::TcpListener::bind("127.0.0.1:0")?;
        let port = taken.local_addr()?.port();

        let local_port = smol::block_on(connection.forward_port(port))?;

        assert_ne!(local_port, port);
        assert_eq!(
            connection.forwarded_ports(),
            [ForwardedPort {
                port,
                local_port,
                relayed: true,
                label: None,
                protocol: PortProtocol::Http,
            }]
        );
        let error = std::net::TcpListener::bind(("127.0.0.1", local_port))
            .expect_err("the other local port is listened on");
        assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse);
        Ok(())
    }

    #[test]
    fn does_not_forward_a_port_taken_here_that_requires_its_local_port() -> Result<()> {
        let mut connection = connection(&[]);
        connection.remote_binary_relpath = Some(RelPath::from_unix_str("remote-server")?.into());
        let taken = std::net::TcpListener::bind("127.0.0.1:0")?;
        let port = taken.local_addr()?.port();
        connection.ports_attributes = PortsAttributes::from_labels(&HashMap::from_iter([(
            "devcontainer.metadata".to_string(),
            format!(r#"[{{ "portsAttributes": {{ "{port}": {{ "requireLocalPort": true }} }} }}]"#),
        )]));

        let error =
            smol::block_on(connection.forward_port(port)).expect_err("the local port is taken");

        assert!(
            format!("{error:#}").contains(&format!("local port {port}")),
            "{error:#}"
        );
        assert_eq!(connection.forwarded_ports(), []);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn relays_the_declared_ports_that_the_container_does_not_publish() -> Result<()> {
        let directory = tempfile::tempdir()?;
        // Stands for the port the container engine publishes here.
        let published = std::net::TcpListener::bind("127.0.0.1:0")?;
        let published_port = published.local_addr()?.port();
        // Stands for another program of this machine.
        let taken = std::net::TcpListener::bind("127.0.0.1:0")?;
        let taken_port = taken.local_addr()?.port();
        let inspect = serde_json::json!({
            "State": { "Running": true },
            "Config": {
                "Labels": {
                    "devcontainer.metadata": serde_json::json!([
                        { "forwardPorts": [published_port, taken_port] }
                    ])
                    .to_string()
                }
            },
            "NetworkSettings": {
                "Ports": {
                    format!("{published_port}/tcp"): [
                        { "HostIp": "0.0.0.0", "HostPort": published_port.to_string() }
                    ],
                    format!("{taken_port}/tcp"): null
                }
            }
        });
        let docker_cli = fake_docker_cli(
            directory.path(),
            &format!("[ \"$1\" = inspect ] && echo '{inspect}'\nexit 0"),
        )?;
        let mut connection = connection(&[]);
        connection.connection_options.engine = Some(docker_cli);
        connection.remote_binary_relpath = Some(RelPath::from_unix_str("remote-server")?.into());

        smol::block_on(async {
            connection.resume_container().await?.await?;
            connection.start_port_forwards().await;
            anyhow::Ok(())
        })?;

        let forwarded_ports = connection.forwarded_ports();
        let forwarded = |port: u16| {
            forwarded_ports
                .iter()
                .find(|forwarded| forwarded.port == port)
                .cloned()
        };
        assert_eq!(
            forwarded(published_port),
            Some(ForwardedPort {
                port: published_port,
                local_port: published_port,
                relayed: false,
                label: None,
                protocol: PortProtocol::Http,
            })
        );
        let taken_forward = forwarded(taken_port).context("the taken port is forwarded")?;
        assert!(taken_forward.relayed);
        assert_ne!(taken_forward.local_port, taken_port);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn leaves_the_ports_of_a_container_on_the_network_of_this_machine_alone() -> Result<()> {
        let directory = tempfile::tempdir()?;
        // Stands for a program of the container, whose ports are the ports
        // of this machine.
        let served = std::net::TcpListener::bind("127.0.0.1:0")?;
        let served_port = served.local_addr()?.port();
        let inspect = serde_json::json!({
            "State": { "Running": true },
            "Config": {
                "Labels": {
                    "devcontainer.metadata": serde_json::json!([{
                        "forwardPorts": [served_port],
                        "portsAttributes": {
                            served_port.to_string(): { "requireLocalPort": true }
                        }
                    }])
                    .to_string()
                }
            },
            "HostConfig": { "NetworkMode": "host" },
            "NetworkSettings": { "Ports": {} }
        });
        // Relaying a port the remote server lists would listen on another
        // port of this machine, which it would list in turn, without end.
        let docker_cli = fake_docker_cli(
            directory.path(),
            &format!(
                "case \"$*\" in inspect*) echo '{inspect}' ;; *listening-ports*) echo '{served_port}'; cat > /dev/null ;; esac\nexit 0"
            ),
        )?;
        let mut connection = connection(&[]);
        connection.connection_options.engine = Some(docker_cli.clone());
        connection.remote_binary_relpath = Some(RelPath::from_unix_str("remote-server")?.into());

        smol::block_on(async {
            connection.resume_container().await?.await?;
            connection.start_port_forwards().await;
            connection.forward_detected_ports()?;
            anyhow::Ok(())
        })?;
        // Leaves the engine the time to record a call it should not get.
        std::thread::sleep(std::time::Duration::from_millis(300));

        assert_eq!(
            connection.forwarded_ports(),
            [ForwardedPort {
                port: served_port,
                local_port: served_port,
                relayed: false,
                label: None,
                protocol: PortProtocol::Http,
            }]
        );
        let calls = std::fs::read_dir(format!("{docker_cli}.calls"))?
            .map(|entry| Ok(std::fs::read_to_string(entry?.path())?.replace('\n', " ")))
            .collect::<Result<Vec<_>>>()?;
        assert!(
            !calls.iter().any(|call| call.contains("listening-ports")),
            "{calls:?}"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn tells_which_declared_port_cannot_get_the_local_port_it_requires() -> Result<()> {
        let directory = tempfile::tempdir()?;
        // Stands for another program of this machine.
        let taken = std::net::TcpListener::bind("127.0.0.1:0")?;
        let taken_port = taken.local_addr()?.port();
        let inspect = serde_json::json!({
            "State": { "Running": true },
            "Config": {
                "Labels": {
                    "devcontainer.metadata": serde_json::json!([{
                        "forwardPorts": [taken_port],
                        "portsAttributes": {
                            taken_port.to_string(): { "label": "Vite", "requireLocalPort": true }
                        }
                    }])
                    .to_string()
                }
            },
            "NetworkSettings": { "Ports": {} }
        });
        let docker_cli = fake_docker_cli(
            directory.path(),
            &format!("[ \"$1\" = inspect ] && echo '{inspect}'\nexit 0"),
        )?;
        let mut connection = connection(&[]);
        connection.connection_options.engine = Some(docker_cli);
        connection.remote_binary_relpath = Some(RelPath::from_unix_str("remote-server")?.into());
        let mut unforwarded_ports = connection
            .unforwarded_ports()
            .context("the ports that are not forwarded can be taken")?;

        smol::block_on(async {
            connection.resume_container().await?.await?;
            connection.start_port_forwards().await;
            anyhow::Ok(())
        })?;

        assert_eq!(connection.forwarded_ports(), []);
        assert_eq!(
            unforwarded_ports.try_recv().ok(),
            Some(UnforwardedPort {
                port: taken_port,
                label: Some("Vite".to_string()),
                reason: format!("local port {taken_port} is used by another program"),
            })
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn forwards_a_port_of_another_service_on_demand() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let docker_cli = fake_docker_cli(directory.path(), "cat > /dev/null\nexit 0")?;
        let mut connection = connection(&[]);
        connection.connection_options.engine = Some(docker_cli.clone());
        connection.remote_binary_relpath = Some(RelPath::from_unix_str("remote-server")?.into());
        let dispatcher = Arc::new(gpui::TestDispatcher::new(0));
        connection.executor = BackgroundExecutor::new(dispatcher.clone());

        let local_port = smol::block_on(connection.forward_service_port("db", 5432))?;

        assert_eq!(
            connection.forwarded_ports(),
            [ForwardedPort {
                port: 5432,
                local_port,
                relayed: true,
                label: None,
                protocol: PortProtocol::Http,
            }]
        );
        let _client = std::net::TcpStream::connect(("127.0.0.1", local_port))?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            dispatcher.run_until_parked();
            let calls = std::fs::read_dir(format!("{docker_cli}.calls"))?
                .map(|entry| Ok(std::fs::read_to_string(entry?.path())?.replace('\n', " ")))
                .collect::<Result<Vec<_>>>()?;
            if calls.iter().any(|call| call.contains(" tcp db:5432 ")) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the service is connected to: {calls:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        Ok(())
    }

    #[test]
    fn describes_the_port_of_another_service_with_its_own_attributes() {
        let labels = HashMap::from_iter([(
            "devcontainer.metadata".to_string(),
            r#"[{
                "portsAttributes": {
                    "db:5432": { "label": "Database" },
                    "localhost:3000": { "label": "App" },
                    "5432": { "label": "Local database" }
                }
            }]"#
            .to_string(),
        )]);
        let attributes = PortsAttributes::from_labels(&labels);
        let label =
            |host: Option<&str>, port: u16| attributes.describe(host, port, port, true, None).label;

        assert_eq!(label(Some("db"), 5432), Some("Database".to_string()));
        assert_eq!(label(None, 5432), Some("Local database".to_string()));
        assert_eq!(label(None, 3000), Some("App".to_string()));
        assert_eq!(label(Some("cache"), 5432), None);
    }

    #[test]
    fn completes_the_attributes_of_a_port_with_those_of_its_range_and_of_its_command() {
        let labels = HashMap::from_iter([(
            "devcontainer.metadata".to_string(),
            r#"[{
                "portsAttributes": {
                    "8080": { "label": "API" },
                    "8000-8999": { "label": "Services", "protocol": "https" },
                    "8050-8100": { "label": "Narrow", "onAutoForward": "ignore" },
                    "node": { "label": "Node", "requireLocalPort": true }
                },
                "otherPortsAttributes": { "label": "Other", "requireLocalPort": true }
            }]"#
            .to_string(),
        )]);
        let attributes = PortsAttributes::from_labels(&labels);
        let command = Some("node /app/server.js");

        let api = attributes.describe(None, 8080, 8080, true, command);
        assert_eq!(api.label, Some("API".to_string()));
        assert_eq!(api.protocol, PortProtocol::Https);
        assert!(!attributes.forwards_when_detected(8080, command));
        assert!(attributes.requires_local_port(8080, command));

        let service = attributes.describe(None, 8001, 8001, true, None);
        assert_eq!(service.label, Some("Services".to_string()));
        assert!(attributes.forwards_when_detected(8001, None));
        assert!(!attributes.requires_local_port(8001, None));

        let other = attributes.describe(None, 9000, 9000, true, None);
        assert_eq!(other.label, Some("Other".to_string()));
        assert!(attributes.requires_local_port(9000, None));
    }

    #[test]
    fn describes_forwarded_ports_with_their_attributes() {
        let labels = HashMap::from_iter([(
            "devcontainer.metadata".to_string(),
            r#"[
                {
                    "portsAttributes": {
                        "3000": { "label": "App", "protocol": "https" },
                        "8000-8999": { "label": "Services", "protocol": "https" },
                        "9229": { "label": "Debugger" }
                    },
                    "otherPortsAttributes": { "label": "Other" }
                },
                { "portsAttributes": { "3000": { "label": "Frontend" } } }
            ]"#
            .to_string(),
        )]);
        let attributes = PortsAttributes::from_labels(&labels);
        let described = |port: u16| {
            let forwarded = attributes.describe(None, port, port, true, None);
            (forwarded.label, forwarded.protocol)
        };

        assert_eq!(
            described(3000),
            (Some("Frontend".to_string()), PortProtocol::Http)
        );
        assert_eq!(
            described(8080),
            (Some("Services".to_string()), PortProtocol::Https)
        );
        assert_eq!(
            described(9229),
            (Some("Debugger".to_string()), PortProtocol::Http)
        );
        assert_eq!(
            described(5432),
            (Some("Other".to_string()), PortProtocol::Http)
        );
        assert_eq!(
            PortsAttributes::default().describe(None, 5432, 5432, false, None),
            ForwardedPort {
                port: 5432,
                local_port: 5432,
                relayed: false,
                label: None,
                protocol: PortProtocol::Http,
            }
        );
    }

    #[test]
    fn is_killed_together_with_its_host() {
        assert!(!connection(&[]).has_been_killed());
        assert!(!hosted_connection(false).has_been_killed());
        assert!(hosted_connection(true).has_been_killed());
    }

    fn connection(remote_env: &[(&str, &str)]) -> DockerExecConnection {
        DockerExecConnection {
            host: None,
            remote_dir_for_server: "/tmp/zed".to_string(),
            server_environment: Vec::new(),
            remote_binary_relpath: None,
            connection_options: DockerConnectionOptions {
                name: "container".to_string(),
                container_id: "container_id".to_string(),
                remote_user: "user".to_string(),
                upload_binary_over_docker_exec: false,
                use_podman: false,
                engine: None,
                remote_env: remote_env
                    .iter()
                    .map(|(key, value)| (key.to_string(), value.to_string()))
                    .collect(),
                host: None,
            },
            remote_platform: None,
            os_version: None,
            path_style: None,
            shell: "/bin/sh".to_string(),
            shutdown_action: ShutdownAction::None,
            forward_ports: Vec::new(),
            published_ports: BTreeSet::new(),
            shares_local_network: false,
            ports_attributes: PortsAttributes::default(),
            dev_container_origin: None,
            port_forwards: Default::default(),
            local_ssh_agent: None,
            ssh_agent_forwarding: Default::default(),
            local_git: None,
            local_gpg: None,
            gpg_agent_forwarding: Default::default(),
            git_credential_forwarding: Default::default(),
            local_docker: None,
            docker_credential_forwarding: Default::default(),
            executor: BackgroundExecutor::new(Arc::new(gpui::TestDispatcher::new(0))),
        }
    }

    fn redacted_docker_exec(
        connection: &DockerExecConnection,
        env: &[(&str, &str)],
        program_args: &[&str],
    ) -> String {
        let env = env
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect::<HashMap<_, _>>();
        let args = connection.docker_exec_arguments("sh", Some("/workspace"), &env, program_args);
        redact_arguments(connection.docker_cli(), "exec", &args)
    }

    #[cfg(unix)]
    fn fake_docker_cli(directory: &Path, behaviour: &str) -> Result<String> {
        std::fs::create_dir_all(directory)?;
        let docker_cli = directory.join("docker");
        std::fs::write(
            &docker_cli,
            format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$0.calls/$$\"\n{behaviour}"),
        )?;
        std::fs::set_permissions(&docker_cli, std::fs::Permissions::from_mode(0o755))?;
        // A test running in parallel may have forked while the script was open
        // for writing, and the kernel refuses to run it until that copy of the
        // file descriptor is gone.
        loop {
            let probe = smol::process::Command::new(&docker_cli)
                .stdin(smol::process::Stdio::null())
                .stdout(smol::process::Stdio::null())
                .stderr(smol::process::Stdio::null())
                .spawn();
            match probe {
                Err(error) if error.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                    std::thread::yield_now()
                }
                Err(error) => return Err(error.into()),
                Ok(mut probe) => {
                    // Only starting it matters: its behaviour may never return.
                    probe.kill()?;
                    smol::block_on(probe.status())?;
                    break;
                }
            }
        }
        // Created last, so that the probe above is not recorded as a call.
        std::fs::create_dir_all(directory.join("docker.calls"))?;
        Ok(docker_cli.to_string_lossy().into_owned())
    }
}
