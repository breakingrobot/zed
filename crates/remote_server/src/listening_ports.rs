//! Reports the TCP ports that programs of this machine listen on, so that
//! Zed can make the ports of a dev container reachable where it runs.

use std::{
    collections::{BTreeSet, HashMap},
    io::{Read as _, Write as _},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::Result;

const POLL_INTERVAL: Duration = Duration::from_secs(2);

/// The state of a listening socket in `/proc/net/tcp`.
const LISTEN: &str = "0A";

/// Writes the listening ports, separated by spaces on one line, each time
/// they change, until the standard input is closed.
pub fn report() -> Result<()> {
    std::thread::spawn(|| {
        let mut input = std::io::stdin();
        let mut buffer = [0; 64];
        while input.read(&mut buffer).is_ok_and(|read| read > 0) {}
        std::process::exit(0);
    });

    let editor = std::env::current_exe().ok();
    let mut hidden_sockets = HashMap::new();
    let mut reported = None;
    loop {
        let sockets = listening_sockets();
        hidden_sockets.retain(|socket, _| sockets.contains(socket));
        let ports: BTreeSet<u16> = sockets
            .iter()
            .filter(|socket| {
                !*hidden_sockets
                    .entry(**socket)
                    .or_insert_with(|| serves_the_editor(socket.inode, editor.as_deref()))
            })
            .map(|socket| socket.port)
            .collect();
        if reported.as_ref() != Some(&ports) {
            let line = ports
                .iter()
                .map(|port| port.to_string())
                .collect::<Vec<_>>()
                .join(" ");
            let mut output = std::io::stdout().lock();
            writeln!(output, "{line}")?;
            output.flush()?;
            reported = Some(ports);
        }
        std::thread::sleep(POLL_INTERVAL);
    }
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
            let (_, port) = columns.get(1)?.rsplit_once(':')?;
            Some(ListeningSocket {
                port: u16::from_str_radix(port, 16).ok()?,
                inode: columns.get(9)?.parse().ok()?,
            })
        })
        .collect()
}

/// Whether the socket belongs to a program that the editor started for
/// itself, such as a language server, rather than one the user runs in a
/// terminal or that the container starts.
fn serves_the_editor(inode: u64, editor: Option<&Path>) -> bool {
    let Some(editor) = editor else {
        return false;
    };
    let Some(owner) = socket_owner(inode) else {
        return false;
    };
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
