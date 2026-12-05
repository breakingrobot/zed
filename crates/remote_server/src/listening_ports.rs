//! Reports the TCP ports that programs of this machine listen on, so that
//! Zed can make the ports of a dev container reachable where it runs.

use std::{
    collections::{BTreeMap, HashMap},
    io::{Read as _, Write as _},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::Result;

const POLL_INTERVAL: Duration = Duration::from_secs(2);

/// The state of a listening socket in `/proc/net/tcp`.
const LISTEN: &str = "0A";

/// 127.0.0.11, as `/proc/net/tcp` writes it: the address of the DNS server
/// that Docker runs for the containers of a user-defined network. Its socket
/// is in the network of the container, but served from outside of it.
const DOCKER_DNS_ADDRESS: &str = "0B00007F";

/// Writes the listening ports, separated by spaces on one line, each time
/// they change, until the standard input is closed. A port whose program
/// can be told is followed by `=` and the command line of that program in
/// hexadecimal, for the port attributes that depend on it.
pub fn report() -> Result<()> {
    std::thread::spawn(|| {
        let mut input = std::io::stdin();
        let mut buffer = [0; 64];
        while input.read(&mut buffer).is_ok_and(|read| read > 0) {}
        std::process::exit(0);
    });

    let editor = std::env::current_exe().ok();
    let mut known_sockets: HashMap<ListeningSocket, SocketProgram> = HashMap::new();
    let mut reported = None;
    loop {
        let sockets = listening_sockets();
        known_sockets.retain(|socket, _| sockets.contains(socket));
        let mut ports = BTreeMap::new();
        for socket in &sockets {
            let program = known_sockets
                .entry(*socket)
                .or_insert_with(|| SocketProgram::of(*socket, editor.as_deref()));
            if !program.serves_the_editor {
                // A port can be listened on for IPv4 and IPv6 by two sockets.
                let command: &mut Option<String> = ports.entry(socket.port).or_default();
                if command.is_none() {
                    *command = program.command.clone();
                }
            }
        }
        if reported.as_ref() != Some(&ports) {
            let line = report_line(&ports);
            let mut output = std::io::stdout().lock();
            writeln!(output, "{line}")?;
            output.flush()?;
            reported = Some(ports);
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn report_line(ports: &BTreeMap<u16, Option<String>>) -> String {
    ports
        .iter()
        .map(|(port, command)| match command {
            Some(command) => format!("{port}={}", hex::encode(command)),
            None => port.to_string(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// What is known of the program that listens on a socket.
struct SocketProgram {
    /// Whether the editor started the program for itself, such as a language
    /// server, rather than the user in a terminal or the container.
    serves_the_editor: bool,
    command: Option<String>,
}

impl SocketProgram {
    fn of(socket: ListeningSocket, editor: Option<&Path>) -> Self {
        let owner = socket_owner(socket.inode);
        Self {
            serves_the_editor: owner
                .zip(editor)
                .is_some_and(|(owner, editor)| serves_the_editor(owner, editor)),
            command: match owner {
                Some(owner) => command_line(owner),
                None => command_naming_port(commands_of_other_users(), socket.port),
            },
        }
    }
}

/// The command lines of the processes whose sockets cannot be told, which
/// are those of other users.
fn commands_of_other_users() -> impl Iterator<Item = String> {
    std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u32>().ok())
        .filter(|process| std::fs::read_dir(process_directory(*process).join("fd")).is_err())
        .filter_map(command_line)
}

/// The command line that names the port among its arguments. The socket of
/// a program of another user cannot be traced back to it, so the program is
/// guessed from the port it was most likely told to listen on.
fn command_naming_port(mut commands: impl Iterator<Item = String>, port: u16) -> Option<String> {
    let port = port.to_string();
    commands.find(|command| {
        command
            .split(|character: char| !character.is_ascii_digit())
            .any(|number| number == port)
    })
}

/// The command line of a process, with its arguments separated by spaces.
fn command_line(process: u32) -> Option<String> {
    let command = std::fs::read(process_directory(process).join("cmdline")).ok()?;
    let command = String::from_utf8_lossy(&command);
    let command = command.trim_end_matches('\0').replace('\0', " ");
    (!command.is_empty()).then_some(command)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct ListeningSocket {
    port: u16,
    inode: u64,
}

fn listening_sockets() -> Vec<ListeningSocket> {
    ["/proc/net/tcp", "/proc/net/tcp6"]
        .into_iter()
        .filter_map(|table| std::fs::read_to_string(table).ok())
        .flat_map(|table| parse_socket_table(&table))
        .collect()
}

/// Reads a table in the format of `/proc/net/tcp`, whose rows hold the local
/// address as `<hexadecimal address>:<hexadecimal port>` in the second
/// column, the state in the fourth and the inode in the tenth.
fn parse_socket_table(table: &str) -> Vec<ListeningSocket> {
    table
        .lines()
        .skip(1)
        .filter_map(|row| {
            let columns: Vec<&str> = row.split_whitespace().collect();
            if *columns.get(3)? != LISTEN {
                return None;
            }
            let (address, port) = columns.get(1)?.rsplit_once(':')?;
            if address == DOCKER_DNS_ADDRESS {
                return None;
            }
            Some(ListeningSocket {
                port: u16::from_str_radix(port, 16).ok()?,
                inode: columns.get(9)?.parse().ok()?,
            })
        })
        .collect()
}

/// Whether the editor started the process for itself, such as a language
/// server, rather than the user in a terminal or the container.
fn serves_the_editor(owner: u32, editor: &Path) -> bool {
    let Some(status) = ProcessStatus::read(owner) else {
        return false;
    };
    if status.has_terminal {
        return false;
    }
    let mut ancestor = status.parent;
    // The depth of a process tree is small: the bound only guards against
    // a tree that changes while it is walked.
    for _ in 0..64 {
        if ancestor <= 1 {
            return false;
        }
        if std::fs::read_link(process_directory(ancestor).join("exe"))
            .is_ok_and(|exe| exe == editor)
        {
            return true;
        }
        match ProcessStatus::read(ancestor) {
            Some(status) => ancestor = status.parent,
            None => return false,
        }
    }
    false
}

fn process_directory(process: u32) -> PathBuf {
    PathBuf::from(format!("/proc/{process}"))
}

/// The process that holds the socket open, when it can be told: the files
/// of the processes of other users cannot be read.
fn socket_owner(inode: u64) -> Option<u32> {
    let socket = format!("socket:[{inode}]");
    std::fs::read_dir("/proc")
        .ok()?
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u32>().ok())
        .find(|process| {
            std::fs::read_dir(process_directory(*process).join("fd")).is_ok_and(|descriptors| {
                descriptors
                    .filter_map(|descriptor| std::fs::read_link(descriptor.ok()?.path()).ok())
                    .any(|target| target.as_os_str() == socket.as_str())
            })
        })
}

struct ProcessStatus {
    parent: u32,
    has_terminal: bool,
}

impl ProcessStatus {
    fn read(process: u32) -> Option<Self> {
        let status = std::fs::read_to_string(process_directory(process).join("stat")).ok()?;
        // The name of the program, in parentheses, can itself hold spaces
        // and parentheses. It is followed by the state, the parent, the
        // process group, the session and the controlling terminal.
        let (_, fields) = status.rsplit_once(')')?;
        let mut fields = fields.split_whitespace();
        let parent = fields.nth(1)?.parse().ok()?;
        let terminal: i64 = fields.nth(2)?.parse().ok()?;
        Some(Self {
            parent,
            has_terminal: terminal != 0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_a_port_with_the_command_line_of_the_program_that_listens_on_it() -> Result<()> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let socket = listening_sockets()
            .into_iter()
            .find(|socket| socket.port == port)
            .expect("the socket of the listener is listed");

        let program = SocketProgram::of(socket, None);

        let arguments: Vec<String> = std::env::args().collect();
        assert_eq!(program.command, Some(arguments.join(" ")));
        assert_eq!(
            report_line(&BTreeMap::from_iter([
                (3000, Some("node /app/server.js".to_string())),
                (8080, None),
            ])),
            "3000=6e6f6465202f6170702f7365727665722e6a73 8080"
        );
        Ok(())
    }

    #[test]
    fn takes_a_port_of_another_user_to_be_listened_on_by_the_command_that_names_it() {
        let commands = || {
            [
                "sshd -D",
                "node server.js --port 30000",
                "node server.js --port=3000",
                "python3 -m http.server 3000",
            ]
            .into_iter()
            .map(String::from)
        };

        assert_eq!(
            command_naming_port(commands(), 3000),
            Some("node server.js --port=3000".to_string())
        );
        assert_eq!(command_naming_port(commands(), 300), None);
    }

    #[test]
    fn leaves_out_the_dns_server_of_docker() {
        let table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0B00007F:96A3 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 22374 2 0000000009bdc8d8 100 0 0 10 0
   1: 00000000:0BB8 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 22375 1 0000000000000000 100 0 0 10 0
   2: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 22376 1 0000000000000000 100 0 0 10 0
   3: 0100007F:1F91 0100007F:9C40 01 00000000:00000000 00:00000000 00000000  1000        0 22377 1 0000000000000000 100 0 0 10 0
";
        assert_eq!(
            parse_socket_table(table),
            [
                ListeningSocket {
                    port: 3000,
                    inode: 22375
                },
                ListeningSocket {
                    port: 8080,
                    inode: 22376
                },
            ]
        );
    }
}
