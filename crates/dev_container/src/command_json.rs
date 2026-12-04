use std::{
    io::Write as _,
    path::{Path, PathBuf},
    process::Output,
    sync::Mutex,
};

use async_trait::async_trait;
use futures::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _, channel::mpsc::UnboundedSender};
use serde::Deserialize;
use util::{
    ResultExt as _,
    command::{Command, Stdio},
};

use crate::devcontainer_api::DevContainerError;

/// Where the output of the commands run to create the last dev container of
/// this machine is written.
pub fn creation_log_path() -> PathBuf {
    paths::logs_dir().join("dev_container.log")
}

struct CreationLog {
    file: std::fs::File,
    /// Where the output is sent as well, when the container is created for
    /// another machine, whose user follows the creation there.
    forward: Option<UnboundedSender<Vec<u8>>>,
}

static CREATION_LOG: Mutex<Option<CreationLog>> = Mutex::new(None);

/// Starts writing the output of the commands run to create a dev container
/// to the creation log, after `header`, in place of the log of the previous
/// creation. The output is also sent to `forward` until
/// [`finish_creation_log`].
pub fn start_creation_log(
    header: &str,
    forward: Option<UnboundedSender<Vec<u8>>>,
) -> std::io::Result<()> {
    let path = creation_log_path();
    if let Some(directory) = path.parent() {
        std::fs::create_dir_all(directory)?;
    }
    let mut file = std::fs::File::create(&path)?;
    writeln!(file, "{header}")?;
    if let Ok(mut log) = CREATION_LOG.lock() {
        *log = Some(CreationLog { file, forward });
    }
    Ok(())
}

/// Stops writing to the creation log, which closes the channel its output is
/// sent to.
pub fn finish_creation_log() {
    if let Ok(mut log) = CREATION_LOG.lock() {
        log.take();
    }
}

pub(crate) fn write_to_creation_log(bytes: &[u8]) {
    if let Ok(mut log) = CREATION_LOG.lock()
        && let Some(log) = log.as_mut()
    {
        log.file.write_all(bytes).log_err();
        if let Some(forward) = &log.forward {
            forward.unbounded_send(bytes.to_vec()).ok();
        }
    }
}

/// Runs a command like `Command::output`, while writing its output to the
/// creation log as it comes. Only `description` is written of the command
/// itself, as its arguments can hold the values of secrets.
pub(crate) async fn run_logged_command(
    command: &mut Command,
    description: &str,
    input: Option<&[u8]>,
) -> Result<Output, std::io::Error> {
    write_to_creation_log(format!("\n$ {description}\n").as_bytes());
    // The log is read as text, where color codes would show as noise.
    let mut child = command
        .env("NO_COLOR", "1")
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
        stdin.write_all(input).await?;
        stdin.flush().await?;
    }
    let (stdout, stderr) = futures::join!(
        read_logged(child.stdout.take()),
        read_logged(child.stderr.take())
    );
    let status = child.status().await?;
    Ok(Output {
        status,
        stdout: stdout?,
        stderr: stderr?,
    })
}

async fn read_logged(stream: Option<impl AsyncRead + Unpin>) -> Result<Vec<u8>, std::io::Error> {
    let Some(mut stream) = stream else {
        return Ok(Vec::new());
    };
    let mut collected = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        let read = stream.read(&mut buffer).await?;
        let Some(chunk) = buffer.get(..read).filter(|chunk| !chunk.is_empty()) else {
            return Ok(collected);
        };
        write_to_creation_log(chunk);
        collected.extend_from_slice(chunk);
    }
}

/// The program of `command` and its first argument, such as `docker build`.
pub(crate) fn describe_command(command: &Command) -> String {
    let program = Path::new(command.get_program())
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    match command.get_args().next() {
        Some(argument) => format!("{program} {}", argument.to_string_lossy()),
        None => program,
    }
}

pub(crate) struct DefaultCommandRunner;

impl DefaultCommandRunner {
    pub(crate) fn new() -> Self {
        Self
    }
}

#[async_trait]
impl CommandRunner for DefaultCommandRunner {
    async fn run_command(&self, command: &mut Command) -> Result<Output, std::io::Error> {
        let description = describe_command(command);
        run_logged_command(command, &description, None).await
    }

    async fn run_command_with_input(
        &self,
        command: &mut Command,
        input: &[u8],
    ) -> Result<Output, std::io::Error> {
        let description = describe_command(command);
        run_logged_command(command, &description, Some(input)).await
    }
}

#[async_trait]
pub(crate) trait CommandRunner: Send + Sync {
    async fn run_command(&self, command: &mut Command) -> Result<Output, std::io::Error>;
    /// Runs a command that reads `input` from its standard input.
    async fn run_command_with_input(
        &self,
        command: &mut Command,
        input: &[u8],
    ) -> Result<Output, std::io::Error>;
}

pub(crate) async fn evaluate_json_command<T>(
    mut command: Command,
) -> Result<Option<T>, DevContainerError>
where
    T: for<'de> Deserialize<'de>,
{
    let output = command.output().await.map_err(|e| {
        log::error!("Error running command {:?}: {e}", command);
        DevContainerError::CommandFailed(command.get_program().display().to_string())
    })?;

    deserialize_json_output(output).map_err(|e| {
        log::error!("Error running command {:?}: {e}", command);
        DevContainerError::CommandFailed(command.get_program().display().to_string())
    })
}

pub(crate) async fn evaluate_yaml_command<T>(
    mut command: Command,
) -> Result<Option<T>, DevContainerError>
where
    T: for<'de> Deserialize<'de>,
{
    let output = command.output().await.map_err(|e| {
        log::error!("Error running command {:?}: {e}", command);
        DevContainerError::CommandFailed(command.get_program().display().to_string())
    })?;

    deserialize_yaml_output(output).map_err(|e| {
        log::error!("Error running command {:?}: {e}", command);
        DevContainerError::CommandFailed(command.get_program().display().to_string())
    })
}

pub(crate) fn deserialize_yaml_output<T>(output: Output) -> Result<Option<T>, String>
where
    T: for<'de> Deserialize<'de>,
{
    if output.status.success() {
        let raw = String::from_utf8_lossy(&output.stdout);
        if raw.is_empty() || raw.trim() == "[]" || raw.trim() == "{}" {
            return Ok(None);
        }
        serde_yaml::from_str(&raw)
            .map(Some)
            .map_err(|e| format!("Error deserializing from raw yaml: {e}"))
    } else {
        let std_err = String::from_utf8_lossy(&output.stderr);
        Err(format!(
            "Sent non-successful output; cannot deserialize. StdErr: {std_err}"
        ))
    }
}

pub(crate) fn deserialize_json_output<T>(output: Output) -> Result<Option<T>, String>
where
    T: for<'de> Deserialize<'de>,
{
    if output.status.success() {
        let raw = String::from_utf8_lossy(&output.stdout);
        if raw.is_empty() || raw.trim() == "[]" || raw.trim() == "{}" {
            return Ok(None);
        }
        serde_json_lenient::from_str(&raw)
            .map_err(|e| format!("Error deserializing from raw json: {e}"))
    } else {
        let std_err = String::from_utf8_lossy(&output.stderr);
        Err(format!(
            "Sent non-successful output; cannot deserialize. StdErr: {std_err}"
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::process::ExitStatus;

    use crate::docker::{DockerComposeConfig, DockerComposeServiceBuild};

    use super::*;

    fn success_output(stdout: &str) -> Output {
        Output {
            status: ExitStatus::default(),
            stdout: stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
        }
    }

    #[derive(Debug, Deserialize, PartialEq)]
    struct TestItem {
        id: String,
    }

    #[test]
    fn test_deserialize_newline_delimited_json_rejected() {
        // Strict single-value contract: NDJSON must be rejected. Commands that
        // may legitimately return multiple rows (e.g. `docker ps`) parse their
        // output themselves rather than routing through this helper.
        let output = success_output("{\"id\":\"first\"}\n{\"id\":\"second\"}\n");
        let result: Result<Option<TestItem>, String> = deserialize_json_output(output);
        assert!(result.is_err(), "expected parse error, got {result:?}");
    }

    #[test]
    fn test_deserialize_empty_output() {
        let output = success_output("");
        let result: Option<TestItem> = deserialize_json_output(output).unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn test_deserialize_empty_object() {
        let output = success_output("{}");
        let result: Option<TestItem> = deserialize_json_output(output).unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn test_deserialize_yaml_docker_compose_config() {
        let yaml = indoc::indoc! {"
            name: my-project
            services:
              app:
                image: node:18
                command:
                  - sleep
                  - infinity
                build:
                  context: .
                  dockerfile: Dockerfile
              db:
                image: postgres:15
            volumes: {}
        "};
        let output = success_output(yaml);
        let result: DockerComposeConfig = deserialize_yaml_output(output)
            .expect("deserialization should succeed")
            .expect("result should not be None");

        assert_eq!(result.name, Some("my-project".to_string()));
        assert_eq!(result.services.len(), 2);

        let app = result
            .services
            .get("app")
            .expect("app service should exist");
        assert_eq!(app.image, Some("node:18".to_string()));
        assert_eq!(
            app.command,
            vec!["sleep".to_string(), "infinity".to_string()]
        );
        assert_eq!(
            app.build,
            Some(DockerComposeServiceBuild {
                context: Some(".".to_string()),
                dockerfile: Some("Dockerfile".to_string()),
                ..Default::default()
            })
        );

        let db = result.services.get("db").expect("db service should exist");
        assert_eq!(db.image, Some("postgres:15".to_string()));
    }

    #[test]
    fn test_deserialize_yaml_empty_output() {
        let output = success_output("");
        let result: Option<DockerComposeConfig> = deserialize_yaml_output(output).unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn test_deserialize_yaml_empty_object() {
        let output = success_output("{}");
        let result: Option<DockerComposeConfig> = deserialize_yaml_output(output).unwrap();
        assert_eq!(result, None);
    }
}
