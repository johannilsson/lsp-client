use crate::protocol::write_message;
use crate::verbosity::Verbosity;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::process::{ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// What came of waiting for data.
#[derive(PartialEq)]
enum Fill {
    Read,
    TimedOut,
}

/// Framed LSP message reader — owns a byte accumulator so partial reads work correctly.
pub struct MessageReader {
    inner: Box<dyn Read>,
    buf: Vec<u8>,
}

impl MessageReader {
    pub fn new(r: impl Read + 'static) -> Self {
        Self { inner: Box::new(r), buf: Vec::new() }
    }

    /// Read what has arrived, waiting no longer than the read timeout (if there is one).
    fn fill(&mut self) -> io::Result<Fill> {
        let mut tmp = [0u8; 4096];
        match self.inner.read(&mut tmp) {
            Ok(0) => Err(io::Error::new(io::ErrorKind::UnexpectedEof, "server closed connection")),
            Ok(n) => { self.buf.extend_from_slice(&tmp[..n]); Ok(Fill::Read) }
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                Ok(Fill::TimedOut)
            }
            Err(e) => Err(e),
        }
    }

    pub fn read_message(&mut self) -> Result<serde_json::Value> {
        loop {
            if let Some(msg) = self.try_parse()? {
                return Ok(msg);
            }
            if self.fill()? == Fill::TimedOut {
                return Err(io::Error::from(io::ErrorKind::TimedOut).into());
            }
        }
    }

    /// Returns None if no complete message is available yet (timeout or partial data).
    pub fn try_read_message(&mut self) -> Result<Option<serde_json::Value>> {
        if let Some(msg) = self.try_parse()? {
            return Ok(Some(msg));
        }
        match self.fill()? {
            Fill::Read => self.try_parse(),
            Fill::TimedOut => Ok(None),
        }
    }

    fn try_parse(&mut self) -> Result<Option<serde_json::Value>> {
        let Some(header_end) = find_bytes(&self.buf, b"\r\n\r\n") else {
            return Ok(None);
        };

        let header_block = std::str::from_utf8(&self.buf[..header_end])?.to_owned();

        let content_length = header_block
            .lines()
            .find_map(|line| {
                let lower = line.to_ascii_lowercase();
                lower.strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().ok())
            })
            .flatten()
            .ok_or("missing or invalid Content-Length header")?;

        if self.buf.len() < header_end + 4 + content_length {
            return Ok(None); // body not yet complete
        }

        self.buf.drain(..header_end + 4);
        let body: Vec<u8> = self.buf.drain(..content_length).collect();
        Ok(Some(serde_json::from_slice(&body)?))
    }
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// What a [`Transport`] talks to.
enum Peer {
    /// A server listening on a TCP port. The stream is for setting its read timeout.
    Tcp(TcpStream),
    /// The daemon. The stream is for setting its read timeout.
    #[cfg(unix)]
    Daemon(std::os::unix::net::UnixStream),
    /// A server we started, over its stdin and stdout, which have no read timeout.
    Child,
}

/// What to tell the user when `bin` could not be started.
pub fn spawn_error(bin: &str, e: &io::Error) -> String {
    if e.kind() == io::ErrorKind::NotFound {
        format!("'{bin}' not found. Is it installed, and on your PATH?")
    } else {
        format!("failed to start {bin}: {e}")
    }
}

/// How to start a server that is not listening yet: its binary, and the arguments
/// that make it listen on the TCP port (from its server profile), if they are known.
pub struct AutoStart<'a> {
    pub bin: &'a str,
    pub args: Option<Vec<String>>,
}

/// A connection to a language server, or to the daemon that runs one.
pub struct Transport {
    pub reader: MessageReader,
    writer: Box<dyn Write>,
    peer: Peer,
}

impl Transport {
    /// Connect to a running server over TCP, auto-starting it if not available.
    ///
    /// `server_bin` is optional. If `None` and the connection is refused, an error is
    /// returned immediately. If `Some`, the server is spawned with `--socket host:port
    /// --multi-client` and the client polls until it becomes ready (up to 30 s).
    pub fn tcp_with_autostart(
        host: &str,
        port: u16,
        server: Option<AutoStart<'_>>,
        verbosity: Verbosity,
    ) -> Result<Self> {
        match TcpStream::connect((host, port)) {
            Ok(stream) => Self::from_tcp(stream),
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
                let Some(AutoStart { bin, args }) = server else {
                    return Err(format!(
                        "No server listening on {host}:{port}. \
                         Pass --server <binary> to auto-start one."
                    )
                    .into());
                };
                let Some(args) = args else {
                    return Err(format!(
                        "No server listening on {host}:{port}, and lsp-client does not know which \
                         flags make '{bin}' listen on a port. Start it yourself and run again with \
                         --tcp, or leave out --tcp to let lsp-client talk to it over stdio."
                    )
                    .into());
                };
                if verbosity.is_verbose() {
                    eprintln!("[DEBUG] Connection refused, starting {bin}...");
                }
                eprintln!("No server listening on {host}:{port} — starting {bin}...");

                Command::new(bin)
                    .args(&args)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .map_err(|e| spawn_error(bin, &e))?;

                let deadline = Instant::now() + Duration::from_secs(30);
                loop {
                    std::thread::sleep(Duration::from_secs(2));
                    match TcpStream::connect((host, port)) {
                        Ok(stream) => return Self::from_tcp(stream),
                        Err(_) if Instant::now() < deadline => {}
                        Err(_) => {
                            return Err(format!(
                                "{bin} did not become ready on {host}:{port} within 30s"
                            )
                            .into())
                        }
                    }
                }
            }
            Err(e) => Err(Box::new(e)),
        }
    }

    fn from_tcp(stream: TcpStream) -> Result<Self> {
        stream.set_read_timeout(Some(Duration::from_secs(60)))?;
        let writer = stream.try_clone()?;
        let peer = Peer::Tcp(stream.try_clone()?);
        Ok(Self { reader: MessageReader::new(stream), writer: Box::new(writer), peer })
    }

    /// Spawn an LSP server and communicate over its stdin/stdout.
    pub fn stdio(server_bin: &str, server_args: &[&str]) -> Result<Self> {
        let mut child = Command::new(server_bin)
            .args(server_args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| spawn_error(server_bin, &e))?;

        let stdin: ChildStdin = child.stdin.take().expect("spawned with stdin piped");
        let stdout: ChildStdout = child.stdout.take().expect("spawned with stdout piped");

        Ok(Self { reader: MessageReader::new(stdout), writer: Box::new(stdin), peer: Peer::Child })
    }

    /// Connect to a running lsp-client daemon over a Unix domain socket.
    ///
    /// `waits_for_idle_here()` returns false for Unix socket connections so that
    /// `LspSession` does not call `wait_for_idle` on the client side (the daemon
    /// handles idle detection internally).  However, an explicit `--timeout` flag
    /// will still apply via `set_read_timeout` to cap hanging requests.
    #[cfg(unix)]
    pub fn unix_socket(path: &str) -> Result<Self> {
        use std::os::unix::net::UnixStream;
        let stream = UnixStream::connect(path)
            .map_err(|e| format!("cannot connect to daemon socket {path}: {e}"))?;
        let writer = stream.try_clone()?;
        let peer = Peer::Daemon(stream.try_clone()?);
        Ok(Self { reader: MessageReader::new(stream), writer: Box::new(writer), peer })
    }

    pub fn set_read_timeout(&self, d: Option<Duration>) {
        // A timeout that cannot be set only means waiting longer.
        let _ = match &self.peer {
            Peer::Tcp(stream) => stream.set_read_timeout(d),
            #[cfg(unix)]
            Peer::Daemon(stream) => stream.set_read_timeout(d),
            Peer::Child => Ok(()),
        };
    }

    /// Whether the client itself waits until the server is idle, which needs a read
    /// timeout: only over TCP. The daemon waits on its side.
    pub fn waits_for_idle_here(&self) -> bool {
        matches!(self.peer, Peer::Tcp(_))
    }

    pub fn send(&mut self, msg: &serde_json::Value) -> io::Result<()> {
        write_message(self.writer.as_mut(), msg)
    }
}
