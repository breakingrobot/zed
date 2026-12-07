use std::{
    io::Write as _,
    path::{Path, PathBuf},
    process::Output,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use anyhow::Context as _;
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

/// The log of the commands run to create one dev container.
///
/// Each creation writes to its own log, so that two containers created at
/// once do not write into the output of each other. The default log keeps
/// nothing.
#[derive(Clone, Default)]
pub struct CreationLog {
    state: Arc<Mutex<Option<CreationLogState>>>,
}

/// What happens once the creation is over, while the commands that follow
/// `waitFor` run.
#[derive(Debug, PartialEq)]
pub enum LateEvent {
    Output(Vec<u8>),
    Failure(String),
}

struct CreationLogState {
    /// The file at [`creation_log_path`], which only the creation that
    /// started last writes to.
    file: Option<std::fs::File>,
    generation: usize,
    /// Where the output is sent as well, when the container is created for
    /// another machine, whose user follows the creation there.
    forward: Option<UnboundedSender<Vec<u8>>>,
    finished: bool,
    commands_deferred: bool,
    late_events: Option<UnboundedSender<LateEvent>>,
}

static LAST_CREATION: AtomicUsize = AtomicUsize::new(0);

impl CreationLog {
    /// Starts the log of a creation with `header`, in place of the log of
    /// the previous creation. The output is also sent to `forward` until
    /// [`CreationLog::finish`].
    pub fn start(header: &str, forward: Option<UnboundedSender<Vec<u8>>>) -> Self {
        let generation = LAST_CREATION.fetch_add(1, Ordering::SeqCst) + 1;
        let file = create_creation_log_file(header)
            .context("creating the dev container creation log")
            .log_err();
        Self {
            state: Arc::new(Mutex::new(Some(CreationLogState {
                file,
                generation,
                forward,
                finished: false,
                commands_deferred: false,
                late_events: None,
            }))),
        }
    }

    #[cfg(test)]
    pub(crate) fn without_file() -> Self {
        Self {
            state: Arc::new(Mutex::new(Some(CreationLogState {
                file: None,
                generation: 0,
                forward: None,
                finished: false,
                commands_deferred: false,
                late_events: None,
            }))),
        }
    }

    /// What happens once the creation is over, until the commands that
    /// follow `waitFor` are over as well, which closes the channel. Only the
    /// receiver asked for last gets it.
    pub fn late_events(&self) -> futures::channel::mpsc::UnboundedReceiver<LateEvent> {
        let (sender, receiver) = futures::channel::mpsc::unbounded();
        if let Ok(mut state) = self.state.lock()
            && let Some(state) = state.as_mut()
        {
            state.late_events = Some(sender);
        }
        receiver
    }

    /// Keeps the channel of the late events open past the creation, until
    /// [`CreationLog::finish_deferred_commands`].
    pub(crate) fn defer_commands(&self) {
        if let Ok(mut state) = self.state.lock()
            && let Some(state) = state.as_mut()
        {
            state.commands_deferred = true;
        }
    }

    pub(crate) fn finish_deferred_commands(&self) {
        if let Ok(mut state) = self.state.lock()
            && let Some(state) = state.as_mut()
        {
            state.commands_deferred = false;
            if state.finished {
                state.late_events.take();
            }
        }
    }

    pub(crate) fn report_late_failure(&self, failure: String) {
        self.write(format!("\n{failure}\n").as_bytes());
        self.notify_of_late_failure(failure);
    }

    /// Tells of a failure that the output already shows.
    pub(crate) fn notify_of_late_failure(&self, failure: String) {
        if let Ok(state) = self.state.lock()
            && let Some(state) = state.as_ref()
            && let Some(late_events) = &state.late_events
        {
            late_events.unbounded_send(LateEvent::Failure(failure)).ok();
        }
    }

    /// Stops sending the output, which closes the channel it is sent to. The
    /// file still gets what is written afterwards, as the commands that
    /// follow `waitFor` run once the creation is over.
    pub fn finish(&self) {
        if let Ok(mut state) = self.state.lock()
            && let Some(state) = state.as_mut()
        {
            state.forward.take();
            state.finished = true;
            if !state.commands_deferred {
                state.late_events.take();
            }
        }
    }

    pub fn write(&self, bytes: &[u8]) {
        if let Ok(mut state) = self.state.lock()
            && let Some(state) = state.as_mut()
        {
            if state.generation == LAST_CREATION.load(Ordering::SeqCst)
                && let Some(file) = state.file.as_mut()
            {
                file.write_all(bytes).log_err();
            }
            if let Some(forward) = &state.forward {
                forward.unbounded_send(bytes.to_vec()).ok();
            } else if state.finished
                && let Some(late_events) = &state.late_events
            {
                late_events
                    .unbounded_send(LateEvent::Output(bytes.to_vec()))
                    .ok();
            }
        }
    }
}

fn create_creation_log_file(header: &str) -> std::io::Result<std::fs::File> {
    let path = creation_log_path();
    if let Some(directory) = path.parent() {
        std::fs::create_dir_all(directory)?;
    }
    let mut file = std::fs::File::create(&path)?;
    writeln!(file, "{header}")?;
    Ok(file)
}

/// Runs a command like `Command::output`, while writing its output to the
/// creation log as it comes. Only `description` is written of the command
/// itself, as its arguments can hold the values of secrets.
pub(crate) async fn run_logged_command(
    creation_log: &CreationLog,
    command: &mut Command,
    description: &str,
    input: Option<&[u8]>,
) -> Result<Output, std::io::Error> {
    creation_log.write(format!("\n$ {description}\n").as_bytes());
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
        // A creation that is cancelled must not leave its build running.
        .kill_on_drop(true)
        .spawn()?;
    if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
        stdin.write_all(input).await?;
        stdin.flush().await?;
    }
    let (stdout, stderr) = futures::join!(
        read_logged(creation_log, child.stdout.take()),
        read_logged(creation_log, child.stderr.take())
    );
    let status = child.status().await?;
    Ok(Output {
        status,
        stdout: stdout?,
        stderr: stderr?,
    })
}

async fn read_logged(
    creation_log: &CreationLog,
    stream: Option<impl AsyncRead + Unpin>,
) -> Result<Vec<u8>, std::io::Error> {
    let Some(mut stream) = stream else {
        return Ok(Vec::new());
    };
    let mut collected = Vec::new();
    let mut escape_sequences = EscapeSequenceFilter::default();
    let mut buffer = [0; 8192];
    loop {
        let read = stream.read(&mut buffer).await?;
        let Some(chunk) = buffer.get(..read).filter(|chunk| !chunk.is_empty()) else {
            return Ok(collected);
        };
        creation_log.write(&escape_sequences.strip(chunk));
        collected.extend_from_slice(chunk);
    }
}

/// Removes the terminal escape sequences from output that comes in chunks,
/// where a sequence can start in one chunk and end in a later one.
///
/// Programs such as `podman compose` write them even when asked for no
/// color, and the log is read as text, where they would show as noise.
#[derive(Default)]
enum EscapeSequenceFilter {
    #[default]
    Text,
    Escape,
    ControlSequence,
    OperatingSystemCommand,
    OperatingSystemCommandEscape,
}

impl EscapeSequenceFilter {
    fn strip(&mut self, bytes: &[u8]) -> Vec<u8> {
        const ESCAPE: u8 = 0x1b;
        const BELL: u8 = 0x07;
        let mut text = Vec::with_capacity(bytes.len());
        for &byte in bytes {
            *self = match (&*self, byte) {
                (Self::Text, ESCAPE) => Self::Escape,
                (Self::Text, _) => {
                    text.push(byte);
                    Self::Text
                }
                (Self::Escape, b'[') => Self::ControlSequence,
                (Self::Escape, b']') => Self::OperatingSystemCommand,
                (Self::Escape, _) => Self::Text,
                (Self::ControlSequence, 0x40..=0x7e) => Self::Text,
                (Self::ControlSequence, _) => Self::ControlSequence,
                (Self::OperatingSystemCommand, BELL) => Self::Text,
                (Self::OperatingSystemCommand, ESCAPE) => Self::OperatingSystemCommandEscape,
                (Self::OperatingSystemCommand, _) => Self::OperatingSystemCommand,
                (Self::OperatingSystemCommandEscape, b'\\') => Self::Text,
                (Self::OperatingSystemCommandEscape, _) => Self::OperatingSystemCommand,
            };
        }
        text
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

pub(crate) struct DefaultCommandRunner {
    creation_log: CreationLog,
}

impl DefaultCommandRunner {
    pub(crate) fn new(creation_log: CreationLog) -> Self {
        Self { creation_log }
    }
}

#[async_trait]
impl CommandRunner for DefaultCommandRunner {
    async fn run_command(&self, command: &mut Command) -> Result<Output, std::io::Error> {
        let description = describe_command(command);
        run_logged_command(&self.creation_log, command, &description, None).await
    }

    async fn run_command_with_input(
        &self,
        command: &mut Command,
        input: &[u8],
    ) -> Result<Output, std::io::Error> {
        let description = describe_command(command);
        run_logged_command(&self.creation_log, command, &description, Some(input)).await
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
    fn should_keep_in_the_file_what_is_written_once_the_creation_is_over() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("dev_container.log");
        let (sender, mut receiver) = futures::channel::mpsc::unbounded();
        let creation_log = CreationLog {
            state: Arc::new(Mutex::new(Some(CreationLogState {
                file: Some(std::fs::File::create(&path).unwrap()),
                generation: LAST_CREATION.load(Ordering::SeqCst),
                forward: Some(sender),
                finished: false,
                commands_deferred: false,
                late_events: None,
            }))),
        };

        creation_log.write(b"created\n");
        creation_log.finish();
        creation_log.write(b"output of the postCreateCommand\n");

        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "created\noutput of the postCreateCommand\n"
        );
        assert_eq!(receiver.try_recv().unwrap(), b"created\n".to_vec());
        assert!(
            matches!(receiver.try_recv(), Err(error) if error.is_closed()),
            "the output stops being sent when the creation is over"
        );
    }

    #[cfg(unix)]
    #[test]
    fn should_log_the_output_of_a_command_without_terminal_escape_sequences() {
        let (sender, mut receiver) = futures::channel::mpsc::unbounded();
        let creation_log = CreationLog {
            state: Arc::new(Mutex::new(Some(CreationLogState {
                file: None,
                generation: 0,
                forward: Some(sender),
                finished: false,
                commands_deferred: false,
                late_events: None,
            }))),
        };
        let mut command = Command::new("/bin/sh");
        command.args([
            "-c",
            // The pause makes the two halves of one sequence arrive apart.
            r#"printf '\033[4m>>>> provider <<<<\033[0m\n\033]0;title\007\033[1;3'; sleep 0.3; printf '2mdone\033[0m\n'"#,
        ]);

        let output = smol::block_on(run_logged_command(
            &creation_log,
            &mut command,
            "print",
            None,
        ))
        .unwrap();
        creation_log.finish();

        let mut logged = Vec::new();
        while let Ok(chunk) = receiver.try_recv() {
            logged.extend(chunk);
        }
        assert_eq!(
            String::from_utf8(logged).unwrap(),
            "\n$ print\n>>>> provider <<<<\ndone\n"
        );
        assert!(
            output.stdout.starts_with(b"\x1b[4m"),
            "the caller still gets the output as the command wrote it"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_abandoning_a_command_stops_it() {
        let directory = tempfile::tempdir().unwrap();
        let started = directory.path().join("started");
        let mut command = Command::new("/bin/sh");
        command.args([
            "-c",
            "echo $$ > \"$0\"; exec sleep 600",
            &started.to_string_lossy(),
        ]);

        let process_id = smol::block_on(async {
            let creation_log = CreationLog::default();
            let run = run_logged_command(&creation_log, &mut command, "sleep", None);
            futures::pin_mut!(run);
            loop {
                assert!(futures::poll!(&mut run).is_pending());
                let process_id = std::fs::read_to_string(&started).unwrap_or_default();
                if process_id.ends_with('\n') {
                    break process_id.trim().to_string();
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        });

        // A killed process stays as a zombie until it is reaped.
        let is_running = || {
            std::fs::read_to_string(format!("/proc/{process_id}/stat"))
                .is_ok_and(|stat| !stat.contains(") Z "))
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while is_running() {
            assert!(
                std::time::Instant::now() < deadline,
                "the command still runs after it was abandoned"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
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
            Some(vec!["sleep".to_string(), "infinity".to_string()])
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
