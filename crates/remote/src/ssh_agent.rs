//! Makes the SSH agent of this machine usable from a container.
//!
//! A process in the container listens on a socket and writes each request it
//! receives there to its standard output. This side reads the requests, has
//! the local agent answer them, and writes the answers back.
//!
//! Requests for git credentials travel the same way, in the same framing.
//!
//! The GPG agent holds a conversation with the programs that connect to it,
//! so its connections are relayed as streams instead, several at a time.

use std::{future::Future, io, path::PathBuf};

use anyhow::{Context as _, Result};
use futures::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

/// The reply of an agent that could not do what it was asked.
const SSH_AGENT_FAILURE: u8 = 5;

/// The longest message OpenSSH accepts from an agent.
const MAX_MESSAGE_LENGTH: usize = 256 * 1024;

/// The agent that holds the SSH keys of the user of this machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocalAgent {
    /// The socket that `SSH_AUTH_SOCK` names.
    Socket(PathBuf),
    /// The named pipe of the OpenSSH agent of Windows.
    #[cfg(windows)]
    Pipe,
}

#[cfg(windows)]
const WINDOWS_AGENT_PIPE: &str = r"\\.\pipe\openssh-ssh-agent";

impl LocalAgent {
    pub fn find() -> Option<Self> {
        if let Some(socket) = std::env::var_os("SSH_AUTH_SOCK").filter(|socket| !socket.is_empty())
        {
            return Some(Self::Socket(PathBuf::from(socket)));
        }
        // The pipe only exists while the agent service runs.
        #[cfg(windows)]
        if std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(WINDOWS_AGENT_PIPE)
            .is_ok()
        {
            return Some(Self::Pipe);
        }
        None
    }

    /// Has the agent answer one request. This blocks until it has, which can
    /// take as long as the user needs to confirm the use of a key.
    pub fn exchange(&self, request: &[u8]) -> io::Result<Vec<u8>> {
        match self {
            #[cfg(unix)]
            Self::Socket(socket) => {
                exchange_blocking(std::os::unix::net::UnixStream::connect(socket)?, request)
            }
            #[cfg(not(unix))]
            Self::Socket(socket) => exchange_blocking(
                std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(socket)?,
                request,
            ),
            #[cfg(windows)]
            Self::Pipe => exchange_blocking(
                std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(WINDOWS_AGENT_PIPE)?,
                request,
            ),
        }
    }
}

fn exchange_blocking(
    mut connection: impl io::Read + io::Write,
    request: &[u8],
) -> io::Result<Vec<u8>> {
    connection.write_all(&message_length(request)?.to_be_bytes())?;
    connection.write_all(request)?;
    connection.flush()?;
    let mut length = [0; 4];
    connection.read_exact(&mut length)?;
    let mut reply = vec![0; checked_length(length)?];
    connection.read_exact(&mut reply)?;
    Ok(reply)
}

fn message_length(message: &[u8]) -> io::Result<u32> {
    u32::try_from(message.len())
        .ok()
        .filter(|length| *length as usize <= MAX_MESSAGE_LENGTH)
        .ok_or_else(|| io::Error::other("SSH agent message is too long"))
}

fn checked_length(length: [u8; 4]) -> io::Result<usize> {
    let length = u32::from_be_bytes(length) as usize;
    if length > MAX_MESSAGE_LENGTH {
        return Err(io::Error::other("SSH agent message is too long"));
    }
    Ok(length)
}

/// Reads one message, or nothing when the other end is done.
async fn read_message(mut reader: impl AsyncRead + Unpin) -> io::Result<Option<Vec<u8>>> {
    let mut length = [0; 4];
    match reader.read_exact(&mut length).await {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let mut message = vec![0; checked_length(length)?];
    reader.read_exact(&mut message).await?;
    Ok(Some(message))
}

async fn write_message(mut writer: impl AsyncWrite + Unpin, message: &[u8]) -> io::Result<()> {
    writer
        .write_all(&message_length(message)?.to_be_bytes())
        .await?;
    writer.write_all(message).await?;
    writer.flush().await
}

/// Answers the requests read from `requests` with `exchange`, writing the
/// replies to `responses`, until there are no more requests.
pub async fn relay<Exchange>(
    mut requests: impl AsyncRead + Unpin,
    mut responses: impl AsyncWrite + Unpin,
    exchange: impl Fn(Vec<u8>) -> Exchange,
) -> Result<()>
where
    Exchange: Future<Output = io::Result<Vec<u8>>>,
{
    while let Some(request) = read_message(&mut requests)
        .await
        .context("reading an SSH agent request")?
    {
        let reply = match exchange(request).await {
            Ok(reply) => reply,
            Err(error) => {
                log::warn!("Failed to answer a relayed request: {error}");
                vec![SSH_AGENT_FAILURE]
            }
        };
        write_message(&mut responses, &reply)
            .await
            .context("writing an SSH agent reply")?;
    }
    Ok(())
}

/// Has whatever serves `socket` answer one request.
#[cfg(unix)]
pub async fn request(socket: &std::path::Path, request: &[u8]) -> io::Result<Vec<u8>> {
    let mut connection = smol::net::unix::UnixStream::connect(socket).await?;
    write_message(&mut connection, request).await?;
    read_message(&mut connection)
        .await?
        .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))
}

/// Serves the programs that connect to `listener` like an SSH agent does:
/// each of their requests is written to `requests`, and answered with the
/// reply that is then read from `responses`.
#[cfg(unix)]
pub async fn serve(
    listener: smol::net::unix::UnixListener,
    requests: impl AsyncWrite + Unpin,
    responses: impl AsyncRead + Unpin,
    disconnected: impl Future<Output = io::Result<()>>,
) -> Result<()> {
    use futures::{FutureExt as _, StreamExt as _};

    // One request is answered at a time, so that a reply cannot be taken for
    // the reply to another request.
    let channel = futures::lock::Mutex::new((requests, responses));
    let serve_connection = async |mut connection: smol::net::unix::UnixStream| {
        while let Some(request) = read_message(&mut connection).await? {
            let reply = {
                let mut channel = channel.lock().await;
                let (requests, responses) = &mut *channel;
                write_message(requests, &request).await?;
                read_message(responses)
                    .await?
                    .context("the SSH agent relay is gone")?
            };
            write_message(&mut connection, &reply).await?;
        }
        anyhow::Ok(())
    };

    let mut connections = futures::stream::FuturesUnordered::new();
    let disconnected = disconnected.fuse();
    futures::pin_mut!(disconnected);
    loop {
        futures::select! {
            result = disconnected => return result.context("waiting for the SSH agent relay"),
            connection = listener.accept().fuse() => {
                let (connection, _) = connection.context("accepting an SSH agent connection")?;
                connections.push(serve_connection(connection));
            }
            result = connections.select_next_some() => {
                if let Err(error) = result {
                    log::debug!("SSH agent connection ended: {error:#}");
                }
            }
        }
    }
}

/// Serves the programs that connect to `listener` with whatever program the
/// other end of `to_relay` and `from_relay` connects them to.
#[cfg(unix)]
pub async fn serve_streams(
    listener: smol::net::unix::UnixListener,
    to_relay: impl AsyncWrite + Unpin,
    from_relay: impl AsyncRead + Unpin,
    disconnected: impl Future<Output = io::Result<()>>,
) -> Result<()> {
    use futures::FutureExt as _;

    let refuse = || async {
        Err::<smol::net::unix::UnixStream, _>(io::Error::other(
            "only the programs of this machine open connections",
        ))
    };
    let disconnected = disconnected.fuse();
    futures::pin_mut!(disconnected);
    futures::select! {
        result = disconnected => result.context("waiting for the relay"),
        result = multiplex(from_relay, to_relay, listener.incoming(), refuse).fuse() => result,
    }
}

/// Connects, with `connect`, each program that the other end of
/// `from_server` and `to_server` serves.
pub async fn relay_streams<Connection, Connect>(
    from_server: impl AsyncRead + Unpin,
    to_server: impl AsyncWrite + Unpin,
    connect: impl Fn() -> Connect,
) -> Result<()>
where
    Connect: Future<Output = io::Result<Connection>>,
    Connection: AsyncRead + AsyncWrite + Unpin,
{
    multiplex(
        from_server,
        to_server,
        futures::stream::pending::<io::Result<Connection>>(),
        connect,
    )
    .await
}

/// What the two ends tell each other about one of the connections they
/// relay, which the end that accepted it numbered.
struct StreamMessage {
    connection: u32,
    event: StreamEvent,
}

enum StreamEvent {
    Opened,
    Data(Vec<u8>),
    Closed,
}

impl StreamMessage {
    fn encode(&self) -> Vec<u8> {
        let (kind, data) = match &self.event {
            StreamEvent::Opened => (0, [].as_slice()),
            StreamEvent::Data(data) => (1, data.as_slice()),
            StreamEvent::Closed => (2, [].as_slice()),
        };
        let mut message = self.connection.to_be_bytes().to_vec();
        message.push(kind);
        message.extend_from_slice(data);
        message
    }

    fn decode(message: &[u8]) -> io::Result<Self> {
        let malformed = || io::Error::other("malformed relay message");
        let (connection, rest) = message.split_first_chunk::<4>().ok_or_else(malformed)?;
        let (kind, data) = rest.split_first().ok_or_else(malformed)?;
        Ok(Self {
            connection: u32::from_be_bytes(*connection),
            event: match kind {
                0 => StreamEvent::Opened,
                1 => StreamEvent::Data(data.to_vec()),
                2 => StreamEvent::Closed,
                _ => return Err(malformed()),
            },
        })
    }
}

const STREAM_CHUNK_LENGTH: usize = 16 * 1024;

/// Relays connections between this end and the other one: those that are
/// `accepted` here are opened there, and those opened there are connected
/// here with `connect`.
async fn multiplex<Connection, Connect>(
    from_peer: impl AsyncRead + Unpin,
    mut to_peer: impl AsyncWrite + Unpin,
    accepted: impl futures::Stream<Item = io::Result<Connection>>,
    connect: impl Fn() -> Connect,
) -> Result<()>
where
    Connect: Future<Output = io::Result<Connection>>,
    Connection: AsyncRead + AsyncWrite + Unpin,
{
    use futures::{FutureExt as _, StreamExt as _, channel::oneshot};
    use std::collections::HashMap;

    struct Open<Writer> {
        writer: Writer,
        /// Dropped to stop reading the connection.
        _stop_reading: oneshot::Sender<()>,
    }

    // Reads what the program on this end writes, until it is done or the
    // other end is. Returns what to tell the other end, if anything.
    async fn read_connection(
        connection: u32,
        mut reader: impl AsyncRead + Unpin,
        mut stopped: oneshot::Receiver<()>,
        outgoing: futures::channel::mpsc::UnboundedSender<StreamMessage>,
    ) {
        let mut chunk = vec![0; STREAM_CHUNK_LENGTH];
        loop {
            let read = futures::select! {
                _ = stopped => return,
                read = reader.read(&mut chunk).fuse() => read,
            };
            let event = match read {
                Ok(length) if length > 0 => StreamEvent::Data(chunk[..length].to_vec()),
                _ => StreamEvent::Closed,
            };
            let closed = matches!(event, StreamEvent::Closed);
            if outgoing
                .unbounded_send(StreamMessage { connection, event })
                .is_err()
                || closed
            {
                return;
            }
        }
    }

    let (outgoing, mut outgoing_messages) = futures::channel::mpsc::unbounded();
    let mut open = HashMap::new();
    let mut readers = futures::stream::FuturesUnordered::new();
    let mut next_connection = 0u32;
    let accepted = accepted.fuse();
    futures::pin_mut!(accepted);
    // A stream, so that a message that is read in part is not lost when
    // something else happens first.
    let incoming_messages = futures::stream::unfold(from_peer, |mut from_peer| async {
        let message = read_message(&mut from_peer).await.transpose()?;
        Some((message, from_peer))
    })
    .fuse();
    futures::pin_mut!(incoming_messages);
    let register =
        |readers: &futures::stream::FuturesUnordered<_>, connection: u32, stream: Connection| {
            let (reader, writer) = stream.split();
            let (stop_reading, stopped) = oneshot::channel();
            readers.push(read_connection(
                connection,
                reader,
                stopped,
                outgoing.clone(),
            ));
            Open {
                writer,
                _stop_reading: stop_reading,
            }
        };
    loop {
        futures::select! {
            stream = accepted.select_next_some() => {
                let stream = stream.context("accepting a connection to relay")?;
                let connection = next_connection;
                next_connection = next_connection.wrapping_add(1);
                open.insert(connection, register(&readers, connection, stream));
                outgoing
                    .unbounded_send(StreamMessage { connection, event: StreamEvent::Opened })
                    .ok();
            }
            message = outgoing_messages.select_next_some() => {
                if matches!(message.event, StreamEvent::Closed) {
                    open.remove(&message.connection);
                }
                write_message(&mut to_peer, &message.encode())
                    .await
                    .context("writing to the other end of the relay")?;
            }
            message = incoming_messages.next() => {
                let Some(message) = message else {
                    return Ok(());
                };
                let message = message.context("reading from the other end of the relay")?;
                let StreamMessage { connection, event } = StreamMessage::decode(&message)?;
                let failed = match event {
                    StreamEvent::Opened => match connect().await {
                        Ok(stream) => {
                            open.insert(connection, register(&readers, connection, stream));
                            false
                        }
                        Err(error) => {
                            log::warn!("Failed to connect a relayed connection: {error}");
                            true
                        }
                    },
                    StreamEvent::Data(data) => match open.get_mut(&connection) {
                        Some(open) => open.writer.write_all(&data).await.is_err(),
                        None => false,
                    },
                    StreamEvent::Closed => {
                        if let Some(mut closed) = open.remove(&connection) {
                            closed.writer.close().await.ok();
                        }
                        false
                    }
                };
                if failed {
                    open.remove(&connection);
                    outgoing
                        .unbounded_send(StreamMessage { connection, event: StreamEvent::Closed })
                        .ok();
                }
            }
            _ = readers.select_next_some() => {}
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use smol::net::unix::{UnixListener, UnixStream};

    async fn send(connection: &mut UnixStream, message: &[u8]) -> Vec<u8> {
        connection
            .write_all(&(message.len() as u32).to_be_bytes())
            .await
            .unwrap();
        connection.write_all(message).await.unwrap();
        let mut length = [0; 4];
        connection.read_exact(&mut length).await.unwrap();
        let mut reply = vec![0; u32::from_be_bytes(length) as usize];
        connection.read_exact(&mut reply).await.unwrap();
        reply
    }

    #[test]
    fn relays_requests_to_the_local_agent() {
        let directory = tempfile::tempdir().unwrap();
        let local_agent_socket = directory.path().join("local-agent.sock");
        let container_socket = directory.path().join("container-agent.sock");

        smol::block_on(async {
            // Stands for the agent of this machine: it answers every request
            // with the request itself, prefixed.
            let local_agent = UnixListener::bind(&local_agent_socket).unwrap();
            let _local_agent = smol::spawn(async move {
                loop {
                    let (mut connection, _) = local_agent.accept().await.unwrap();
                    let mut length = [0; 4];
                    if connection.read_exact(&mut length).await.is_err() {
                        continue;
                    }
                    let mut request = vec![0; u32::from_be_bytes(length) as usize];
                    connection.read_exact(&mut request).await.unwrap();
                    let reply = [b"signed:".as_slice(), &request].concat();
                    connection
                        .write_all(&(reply.len() as u32).to_be_bytes())
                        .await
                        .unwrap();
                    connection.write_all(&reply).await.unwrap();
                }
            });

            let (requests_writer, requests_reader) = UnixStream::pair().unwrap();
            let (responses_writer, responses_reader) = UnixStream::pair().unwrap();
            let _in_container = smol::spawn(serve(
                UnixListener::bind(&container_socket).unwrap(),
                requests_writer,
                responses_reader,
                futures::future::pending(),
            ));
            let agent = LocalAgent::Socket(local_agent_socket.clone());
            let _on_this_machine =
                smol::spawn(relay(requests_reader, responses_writer, move |request| {
                    let agent = agent.clone();
                    smol::unblock(move || agent.exchange(&request))
                }));

            let mut first = UnixStream::connect(&container_socket).await.unwrap();
            let mut second = UnixStream::connect(&container_socket).await.unwrap();
            assert_eq!(send(&mut first, b"one").await, b"signed:one");
            assert_eq!(send(&mut second, b"two").await, b"signed:two");
            assert_eq!(send(&mut first, b"three").await, b"signed:three");

            // An agent that cannot be reached fails the request rather than
            // leaving the program that asked waiting.
            std::fs::remove_file(&local_agent_socket).unwrap();
            assert_eq!(send(&mut second, b"four").await, [SSH_AGENT_FAILURE]);
        });
    }

    #[test]
    fn relays_connections_to_a_local_socket_as_streams() {
        let directory = tempfile::tempdir().unwrap();
        let local_socket = directory.path().join("local.sock");
        let container_socket = directory.path().join("container.sock");

        smol::block_on(async {
            // Stands for a program of this machine that, like the GPG agent,
            // speaks first and then answers until the other end is done.
            let local = UnixListener::bind(&local_socket).unwrap();
            let _local = smol::spawn(async move {
                let mut connections = Vec::new();
                loop {
                    let (mut connection, _) = local.accept().await.unwrap();
                    connections.push(smol::spawn(async move {
                        connection.write_all(b"OK ready\n").await.unwrap();
                        let mut request = [0; 5];
                        while connection.read_exact(&mut request).await.is_ok() {
                            let reply = [b"did ".as_slice(), &request].concat();
                            connection.write_all(&reply).await.unwrap();
                        }
                    }));
                }
            });

            let (to_machine, from_container) = UnixStream::pair().unwrap();
            let (to_container, from_machine) = UnixStream::pair().unwrap();
            let _in_container = smol::spawn(serve_streams(
                UnixListener::bind(&container_socket).unwrap(),
                to_machine,
                from_machine,
                futures::future::pending(),
            ));
            let _on_this_machine = smol::spawn(relay_streams(from_container, to_container, {
                let local_socket = local_socket.clone();
                move || UnixStream::connect(local_socket.clone())
            }));

            let mut first = UnixStream::connect(&container_socket).await.unwrap();
            let mut second = UnixStream::connect(&container_socket).await.unwrap();
            let mut greeting = [0; 9];
            first.read_exact(&mut greeting).await.unwrap();
            assert_eq!(&greeting, b"OK ready\n");
            second.read_exact(&mut greeting).await.unwrap();
            assert_eq!(&greeting, b"OK ready\n");

            let mut reply = [0; 9];
            second.write_all(b"sign\n").await.unwrap();
            second.read_exact(&mut reply).await.unwrap();
            assert_eq!(&reply, b"did sign\n");
            first.write_all(b"list\n").await.unwrap();
            first.read_exact(&mut reply).await.unwrap();
            assert_eq!(&reply, b"did list\n");

            // The program of this machine hangs up once the program of the
            // container has, and the latter is told.
            first.close().await.unwrap();
            drop(first);
            second.write_all(b"more\n").await.unwrap();
            second.read_exact(&mut reply).await.unwrap();
            assert_eq!(&reply, b"did more\n");

            // A socket nobody listens on hangs up on the program that
            // connects, rather than leaving it waiting.
            std::fs::remove_file(&local_socket).unwrap();
            let mut third = UnixStream::connect(&container_socket).await.unwrap();
            assert_eq!(third.read(&mut reply).await.unwrap(), 0);
        });
    }
}
