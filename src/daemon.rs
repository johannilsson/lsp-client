//! Long-lived daemon that owns the stdio pipes to an LSP server and exposes a
//! Unix domain socket for short-lived CLI invocations to connect to.
//!
//! Architecture:
//!
//!   lsp-client hover ...
//!         ↓ unix socket
//!     lsp-client daemon         ← this module, long-lived
//!         ↓ stdio pipes
//!     rust-analyzer / ...
//!
//! The daemon performs the initialize/initialized handshake once and caches
//! the server's capabilities.  Each CLI invocation connects to the socket,
//! receives the cached init response, makes its LSP calls, and disconnects —
//! the server process never sees the disconnect.
//!
//! Each socket client gets its own thread, but the conversation with the
//! server stays sequential: a client holds the server lock for one message at
//! a time (a request and its response, or a notification and the settle after
//! it), so every response goes back to the client that asked.  Control
//! messages that do not need the server (`lsp-client/status`,
//! `lsp-client/stop`) are answered without waiting for that lock.

use crate::protocol::{self, write_message};
use crate::servers::{self, ImportState, ServerFacts, ServerProfile};
use crate::session_file::{Ready, SessionInfo, Stage, unix_timestamp};
use crate::text::first_chars;
use crate::transport::{MessageReader, spawn_error};
use crate::verbosity::Verbosity;
use crate::wait_while;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

// ---------------------------------------------------------------------------
// DaemonCore — owns the connection to the LSP server child process
// ---------------------------------------------------------------------------

/// The server's profile (see `servers`), which its answer to `initialize` decides.
enum Profile {
    /// The server has not answered yet. Its notifications so far are kept, to hand to
    /// the profile once it is known.
    Undecided {
        early: Vec<Value>,
    },
    Decided(Box<dyn ServerProfile>),
}

/// What [`DaemonCore::wait_for_idle`] waits for.
#[derive(Clone, Copy, PartialEq)]
enum IdleWait {
    /// The server has been quiet for 500 ms with no open progress tokens, or quiet for
    /// 2 s even with open tokens.  Used after didOpen/didChange so queries are not held
    /// up for the whole of a long background import.
    Settled,
    /// Every progress token has ended and the server has been quiet for 500 ms, or, if
    /// it leaves a token open, quiet for 2 s, unless it announced a project import that
    /// is still running.  Used by `lsp-client/waitIdle`.
    Done,
}

struct DaemonCore {
    /// Write end of the server's stdin pipe.
    server_writer: Box<dyn Write + Send>,
    /// Messages arriving from the server's stdout (via a reader thread).
    server_rx: Receiver<Value>,
    next_id: u64,
    verbosity: Verbosity,
    /// Tracks URIs the server has opened and their current document version.
    /// Used to convert a repeat textDocument/didOpen into textDocument/didChange
    /// so the server sees updated content without a protocol violation.
    opened_versions: HashMap<String, u32>,
    /// `$/progress` tokens that have begun (or been created) but not ended.
    /// Kept across calls: servers such as kotlin-lsp run a Gradle import that
    /// can stay silent for minutes while its token is still open.
    pending_progress: HashSet<Value>,
    /// Server-specific behaviour.
    profile: Profile,
    /// What the profile has learned about the server, e.g. that it is importing a
    /// project. Stays empty for servers whose profile knows nothing to record.
    facts: ServerFacts,
    /// Answer for the server's "which build tool?" question (`--build-tool`), for the
    /// profiles whose server asks one.
    build_tool: Option<String>,
    /// Copy of the import state for `lsp-client/status`, which must be answered
    /// while another client holds the server lock.
    status: Arc<Mutex<ImportState>>,
}

/// Lock a mutex even if a thread panicked while holding it: the daemon's state
/// stays usable, and one failed client must not stop the others.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Answer to a server-initiated request that no profile answered.
/// `workspace/configuration` needs one entry per requested item; everything else
/// (`window/workDoneProgress/create`, `client/registerCapability`, ...) takes `null`.
fn server_request_result(method: &str, params: &Value) -> Value {
    match method {
        "workspace/configuration" => {
            let n = params["items"].as_array().map_or(0, Vec::len);
            Value::Array(vec![Value::Null; n])
        }
        _ => Value::Null,
    }
}

impl DaemonCore {
    fn send(&mut self, msg: &Value) -> io::Result<()> {
        write_message(self.server_writer.as_mut(), msg)
    }

    /// Switch to `profile` (chosen after `initialize`), and let it see the
    /// notifications the server sent before we knew which profile to use.
    fn use_profile(&mut self, mut profile: Box<dyn ServerProfile>) {
        if let Profile::Undecided { early } = &self.profile {
            for msg in early {
                profile.on_message(msg, &mut self.facts);
            }
        }
        self.profile = Profile::Decided(profile);
        self.publish_status();
    }

    fn publish_status(&self) {
        *lock(&self.status) = self.facts.import.clone();
    }

    /// Notes for `lsp-client/waitIdle` that are not failures.
    fn notes(&self) -> Vec<String> {
        let mut notes = Vec::new();
        // --build-tool only answers a question; if an import finished without one,
        // the server chose by itself, possibly from an answer it remembered (#38).
        if let Some(tool) = &self.build_tool
            && matches!(self.facts.import, ImportState::Finished { .. })
            && !self.facts.build_tool_asked
        {
            notes.push(format!(
                "--build-tool {tool} was not used: the server did not ask which build tool to import with. \
                 It found only one, or it is reusing the answer it remembered for this workspace."
            ));
        }
        notes
    }

    /// Send a JSON-RPC request to the server and return its response.
    /// Notifications and server-initiated requests that arrive while waiting
    /// are handled inline (acked or discarded).
    fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&protocol::request(id, method, params)).map_err(|e| format!("write to server: {e}"))?;
        if self.verbosity.is_verbose() {
            eprintln!("[DAEMON] >>> {method} (id={id})");
        }
        loop {
            let resp = self.server_rx.recv().map_err(|_| "server reader thread died")?;
            if self.observe(&resp) {
                continue;
            }
            if resp.get("id") == Some(&json!(id)) {
                if self.verbosity.is_verbose() {
                    eprintln!("[DAEMON] <<< response (id={id})");
                }
                return Ok(resp);
            }
        }
    }

    fn notify(&mut self, method: &str, params: Value) -> io::Result<()> {
        self.send(&protocol::notification(method, params))
    }

    /// Handle a server-initiated message (request or notification): ack
    /// requests and track `$/progress` state.  Returns `true` if `msg` was a
    /// server-initiated message, `false` if it is a response to one of ours.
    fn observe(&mut self, msg: &Value) -> bool {
        let Some(method) = msg.get("method").and_then(|v| v.as_str()) else {
            return false;
        };
        match &mut self.profile {
            // A request is answered below, once and for all: only notifications can wait.
            Profile::Undecided { early } if msg.get("id").is_none() => early.push(msg.clone()),
            Profile::Undecided { .. } => {}
            Profile::Decided(profile) => {
                profile.on_message(msg, &mut self.facts);
                self.publish_status();
            }
        }
        match method {
            // A created token only counts once it begins: kotlin-lsp creates
            // tokens and then cancels the create request without using them.
            "window/workDoneProgress/create" => {}
            "$/progress" => {
                let token = &msg["params"]["token"];
                let kind = msg["params"]["value"]["kind"].as_str().unwrap_or("");
                match kind {
                    "begin" => {
                        self.pending_progress.insert(token.clone());
                    }
                    "end" => {
                        self.pending_progress.remove(token);
                    }
                    _ => {}
                }
                if self.verbosity.is_verbose() {
                    let value = &msg["params"]["value"];
                    let text = protocol::progress_text(value);
                    let pct = value["percentage"].as_u64().map_or_default(|p| format!(" {p}%"));
                    eprintln!("[DAEMON] $/progress {kind}{pct} {text} (pending: {})", self.pending_progress.len());
                }
            }
            _ => {
                if self.verbosity.is_verbose() {
                    eprintln!("[DAEMON] <<< {method} {}", first_chars(&msg["params"].to_string(), 400));
                }
            }
        }
        if let Some(id) = msg.get("id") {
            let params = &msg["params"];
            let from_profile = match &mut self.profile {
                Profile::Undecided { .. } => None,
                Profile::Decided(profile) => profile.answer_request(method, params, self.build_tool.as_deref()),
            };
            let result = from_profile.unwrap_or_else(|| server_request_result(method, params));
            if self.verbosity.is_verbose() && method == "window/showMessageRequest" {
                eprintln!("[DAEMON] answering {method} with {result}");
            }
            let _ = self.send(&protocol::response(id, result));
        }
        true
    }

    /// Drain server messages until the server is as idle as `wait` asks, or `max_wait`
    /// elapses.  Returns whether it got there.
    fn wait_for_idle(&mut self, max_wait: Duration, wait: IdleWait) -> bool {
        let deadline = Instant::now() + max_wait;
        let mut last_activity = Instant::now();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            match self.server_rx.recv_timeout(remaining.min(Duration::from_millis(500))) {
                Ok(msg) => {
                    last_activity = Instant::now();
                    self.observe(&msg);
                }
                Err(RecvTimeoutError::Timeout) => {
                    let quiet = last_activity.elapsed();
                    let import_running = matches!(self.facts.import, ImportState::Running { .. });
                    let idle = self.pending_progress.is_empty() && !import_running && quiet >= Duration::from_millis(500);
                    // Some servers never end a progress token, so a server that has gone
                    // quiet for 2 s counts as done even with one still open.  The one
                    // exception is a project import the server announced and has not
                    // finished (kotlin-lsp's Gradle sync): that is waited for, however
                    // quiet it is, until `max_wait`.
                    let quiet_done = quiet >= Duration::from_secs(2) && !(wait == IdleWait::Done && import_running);
                    if idle || quiet_done {
                        return true;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return false,
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Per-connection handler
// ---------------------------------------------------------------------------

/// State shared by the accept loop and the client threads.
struct Shared {
    core: Mutex<DaemonCore>,
    /// Same as the core's, reachable without the server lock.
    status: Arc<Mutex<ImportState>>,
    init_result: Value,
    verbosity: Verbosity,
    /// Set by `lsp-client/stop`, or when the server is gone.
    stop: AtomicBool,
    /// The server stopped answering: skip the graceful shutdown.
    server_dead: AtomicBool,
    /// Connected clients; the idle timeout only runs while there are none.
    active: AtomicUsize,
    last_activity: Mutex<Instant>,
}

impl Shared {
    fn touch(&self) {
        *lock(&self.last_activity) = Instant::now();
    }

    fn server_gone(&self) {
        self.server_dead.store(true, Ordering::SeqCst);
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// The server could not be written to, so it is gone.
struct ServerGone;

/// Pass a client's message on to the server. If that fails the daemon stops.
fn forward(core: &mut DaemonCore, msg: &Value, shared: &Shared) -> std::result::Result<(), ServerGone> {
    core.send(msg).map_err(|e| {
        if core.verbosity.is_verbose() {
            eprintln!("[DAEMON] write to server failed: {e}");
        }
        shared.server_gone();
        ServerGone
    })
}

/// Handle one connected CLI client until it disconnects.  Asks the daemon to
/// stop (through `shared`) on `lsp-client/stop`, or if the server is gone.
fn handle_connection(stream: UnixStream, shared: &Shared) {
    // Not from the core: that would wait for the server lock.
    let verbosity = shared.verbosity;
    let mut reader = match stream.try_clone() {
        Ok(s) => MessageReader::new(s),
        Err(e) => {
            if verbosity.is_verbose() {
                eprintln!("[DAEMON] failed to clone socket: {e}");
            }
            return;
        }
    };
    let mut writer = stream;

    loop {
        let Ok(msg) = reader.read_message() else {
            return; // client disconnected
        };
        shared.touch();

        let method = msg["method"].as_str();
        let mut answer = |result: Value| {
            // A client that has gone is noticed by the next read.
            let _ = write_message(&mut writer, &protocol::response(&msg["id"], result));
        };

        if verbosity.is_verbose()
            && let Some(m) = method
        {
            eprintln!("[DAEMON] client >>> {m}");
        }

        match method {
            // ------------------------------------------------------------------
            // Intercepted lifecycle messages (no server lock needed)
            // ------------------------------------------------------------------
            Some("initialize") => {
                // Return the cached init result so the client's LspSession works
                // without modification.
                answer(shared.init_result.clone());
            }
            Some("initialized") => {
                // Already done — absorb silently (notification, no response).
            }
            Some("shutdown") => {
                // Keep the server alive; just satisfy the client's request.
                answer(Value::Null);
            }
            Some("exit") => {
                // Client is done — close this connection, daemon keeps running.
                return;
            }

            // ------------------------------------------------------------------
            // Internal control messages
            // ------------------------------------------------------------------
            Some("lsp-client/stop") => {
                // Signal to the main loop that the daemon should shut down.
                shared.stop.store(true, Ordering::SeqCst);
                return;
            }
            Some("lsp-client/status") => {
                // Messages the server sent while no client was connected are
                // still queued: if nobody holds the server, take them into
                // account first.  If somebody does, it is reading them already.
                if let Ok(mut core) = shared.core.try_lock() {
                    while let Ok(queued) = core.server_rx.try_recv() {
                        core.observe(&queued);
                    }
                }
                answer(json!({
                    "version": env!("CARGO_PKG_VERSION"),
                    "build": crate::session_file::build_id(),
                    "import": lock(&shared.status).to_json(),
                }));
            }
            Some("lsp-client/waitIdle") => {
                // Block until the server finishes all in-progress work, then
                // respond so the caller knows it's safe to query.
                let max_wait = msg["params"]["timeoutMs"].as_u64().map_or(Duration::from_secs(300), Duration::from_millis);
                let mut core = lock(&shared.core);
                let idle = core.wait_for_idle(max_wait, IdleWait::Done);
                let result = json!({
                    "status": if idle { "idle" } else { "timeout" },
                    "importFailures": core.facts.import.problems(),
                    "notes": core.notes(),
                });
                drop(core);
                answer(result);
            }

            // ------------------------------------------------------------------
            // Notifications (no id): forward to server, wait for it to settle.
            // ------------------------------------------------------------------
            Some(_) if msg.get("id").is_none() => {
                let mut core = lock(&shared.core);
                let forwarded = rewrite_repeat_open(&mut core, msg);
                if forward(&mut core, &forwarded, shared).is_err() {
                    return;
                }
                // Block until the server finishes any background work triggered
                // by this notification (e.g., indexing after didOpen/didChange).
                // The client is already waiting for its next response, so this
                // delay is invisible to it.
                core.wait_for_idle(Duration::from_secs(60), IdleWait::Settled);
            }

            // ------------------------------------------------------------------
            // Requests: proxy to server, route response back.  The lock is held
            // until the response arrives, so it can only be this client's.
            // ------------------------------------------------------------------
            _ => {
                let mut core = lock(&shared.core);
                if forward(&mut core, &msg, shared).is_err() {
                    return;
                }
                let response = loop {
                    let Ok(server_msg) = core.server_rx.recv() else {
                        // server reader thread died
                        shared.server_gone();
                        return;
                    };

                    // Server-initiated messages are acked/tracked internally,
                    // never forwarded to the CLI client.
                    if core.observe(&server_msg) {
                        continue;
                    }

                    if server_msg.get("id") == msg.get("id") {
                        break server_msg;
                    }
                };
                drop(core);
                let _ = write_message(&mut writer, &response);
            }
        }
    }
}

/// Convert a repeat textDocument/didOpen into textDocument/didChange.
/// Each CLI invocation sends didOpen with current file content, but the LSP
/// spec forbids opening a document that is already open.  By rewriting to
/// didChange after the first open, the server sees correct content updates
/// without a protocol violation.
fn rewrite_repeat_open(core: &mut DaemonCore, msg: Value) -> Value {
    if msg.get("method").and_then(|v| v.as_str()) != Some("textDocument/didOpen") {
        return msg;
    }
    let uri = msg["params"]["textDocument"]["uri"].as_str().unwrap_or("").to_string();
    let Some(version) = core.opened_versions.get_mut(&uri) else {
        core.opened_versions.insert(uri, 1);
        return msg;
    };
    *version += 1;
    let new_version = *version;
    let text = msg["params"]["textDocument"]["text"].as_str().unwrap_or("").to_string();
    if core.verbosity.is_verbose() {
        eprintln!("[DAEMON] rewriting didOpen → didChange v{new_version} for {uri}");
    }
    protocol::notification(
        "textDocument/didChange",
        json!({
            "textDocument": {"uri": uri, "version": new_version},
            "contentChanges": [{"text": text}],
        }),
    )
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// Most of the server's stderr kept on disk; older output is dropped.
const STDERR_CAP: u64 = 1024 * 1024;

/// Copy the server's stderr into `path`, keeping at most about `cap` bytes of
/// the most recent output: when the file would grow past it, it starts over
/// with a note that earlier output was dropped.  Keeps reading even if the file
/// cannot be written, so a full pipe never blocks the server.
fn copy_capped(mut from: impl Read, path: &std::path::Path, cap: u64) {
    const DROPPED: &[u8] = b"[lsp-client: earlier output dropped]\n";
    let mut file = std::fs::File::create(path).ok();
    let mut written: u64 = 0;
    let mut buf = [0u8; 8192];
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let Some(f) = file.as_mut() else { continue };
        if written + n as u64 > cap {
            let restarted = f.set_len(0).and_then(|()| f.seek(SeekFrom::Start(0))).and_then(|_| f.write_all(DROPPED));
            if restarted.is_err() {
                file = None;
                continue;
            }
            written = DROPPED.len() as u64;
        }
        if f.write_all(&buf[..n]).is_err() {
            file = None;
            continue;
        }
        written += n as u64;
    }
}

/// Settings that only matter to the daemon process.
#[derive(Default)]
pub struct DaemonOptions {
    /// Answer for the server's "which build tool?" question (`--build-tool`).
    pub build_tool: Option<String>,
    /// `initializationOptions` for `initialize` (`[initialization_options]` in the config file).
    pub initialization_options: Option<Value>,
    /// Server profile asked for by name (`--server-profile`); `None` means auto.
    pub profile: Option<String>,
}

/// Ask the server to initialize. If it does not, the error says how the server failed.
fn initialize(core: &mut DaemonCore, child: &mut Child, params: Value) -> Result<Value> {
    let resp = core.request("initialize", params).map_err(|e| {
        // Without an answer the server has usually exited: say so, with how it ended
        // (an exit code, or a signal such as SIGKILL from macOS refusing to run it).
        match exit_within(child, Duration::from_secs(1)) {
            Some(status) => format!("the language server exited ({status}) before it answered initialize").into(),
            None => e,
        }
    })?;
    // A server that refused `initialize` cannot answer anything: fail the start with
    // its reason rather than serve a server that never initialized.
    match protocol::initialize_refusal(&resp) {
        Some(refusal) => Err(refusal.into()),
        None => Ok(resp),
    }
}

/// How `child` ended, if it does so before `max_wait` has passed.
fn exit_within(child: &mut Child, max_wait: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + max_wait;
    loop {
        // A child we cannot ask about is treated as one that is still running.
        let exited = child.try_wait().ok().flatten();
        if exited.is_some() || Instant::now() >= deadline {
            return exited;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Stop the server, which may have exited already.
fn kill(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Run the daemon process.  This function blocks until the daemon shuts down
/// (idle timeout, server crash, or explicit stop request).
pub fn run_daemon(
    workspace: &str,
    server_bin: &str,
    server_args: &[&str],
    idle_secs: u64,
    verbosity: Verbosity,
    language_id: &str,
    options: DaemonOptions,
) -> Result<()> {
    // ---- Spawn the LSP server child process ---------------------------------

    let canonical_root = protocol::canonical(workspace);

    // With --verbose the server's stderr goes to the terminal, as before.
    // Otherwise it goes to a file next to the session file, so a startup error
    // or a crash message is not lost (`session log`, and `session start` when
    // the server fails).
    let stderr_file = (!verbosity.is_verbose()).then(|| crate::session_file::stderr_path(&canonical_root));
    if let Some(parent) = stderr_file.as_ref().and_then(|p| p.parent()) {
        let _ = std::fs::create_dir_all(parent);
    }

    let mut child: Child = Command::new(server_bin)
        .args(server_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(if stderr_file.is_some() { Stdio::piped() } else { Stdio::inherit() })
        .spawn()
        .map_err(|e| spawn_error(server_bin, &e))?;

    let copying_stderr = stderr_file
        .clone()
        .zip(child.stderr.take())
        .map(|(path, server_stderr)| std::thread::spawn(move || copy_capped(server_stderr, &path, STDERR_CAP)));

    // Say at once that this daemon exists, though it is not ready: `initialize` can
    // take minutes (a first kotlin-lsp import), and `session status`, `stop` and
    // `start` have to see it meanwhile (#53). If the start fails, `daemon-run`
    // removes this.
    let mut info = SessionInfo {
        workspace: canonical_root.clone(),
        server: server_bin.to_owned(),
        language_id: Some(language_id.to_owned()),
        pid: std::process::id(),
        server_pid: Some(child.id()),
        started_at: unix_timestamp(),
        stage: Stage::Starting,
        server_stderr: stderr_file.as_ref().map(|p| p.to_string_lossy().into_owned()),
        version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        build: crate::session_file::build_id(),
    };
    info.save().inspect_err(|_| kill(&mut child))?;

    let server_stdin = child.stdin.take().expect("spawned with stdin piped");
    let server_stdout = child.stdout.take().expect("spawned with stdout piped");

    // ---- Reader thread: server stdout → channel -----------------------------

    let (tx, rx) = mpsc::channel::<Value>();
    std::thread::spawn(move || {
        let mut reader = MessageReader::new(server_stdout);
        while let Ok(msg) = reader.read_message() {
            if tx.send(msg).is_err() {
                break;
            }
        }
    });

    let mut core = DaemonCore {
        server_writer: Box::new(server_stdin),
        server_rx: rx,
        next_id: 1,
        verbosity,
        opened_versions: HashMap::new(),
        pending_progress: HashSet::new(),
        profile: Profile::Undecided { early: Vec::new() },
        facts: ServerFacts::default(),
        build_tool: options.build_tool,
        status: Arc::default(),
    };

    // ---- LSP initialisation -------------------------------------------------

    if verbosity.is_verbose() {
        eprintln!("[DAEMON] initialising {server_bin} for {canonical_root}");
    }
    let init_params = protocol::initialize_params(&canonical_root, options.initialization_options);
    let init_resp = initialize(&mut core, &mut child, init_params).inspect_err(|_| {
        kill(&mut child);
        // This process ends now, and `session start` shows the end of the file. Not
        // for long: a process that the server started may keep its stderr open.
        if let Some(copying) = &copying_stderr {
            wait_while(Duration::from_secs(1), || !copying.is_finished());
        }
    })?;

    // Now the server has said what it is, choose its profile (see `servers`).
    let server_name = init_resp["result"]["serverInfo"]["name"].as_str();
    let profile = servers::select(options.profile.as_deref(), server_name)?;
    let profile_name = profile.name();
    core.use_profile(profile);
    if verbosity.is_verbose() {
        eprintln!("[DAEMON] server profile: {profile_name}");
    }

    core.notify("initialized", json!({}))?;
    core.wait_for_idle(Duration::from_secs(60), IdleWait::Settled);

    let init_result = init_resp["result"].clone();

    // ---- Unix domain socket -------------------------------------------------

    let socket_path = format!("/tmp/lsp-client-{}.sock", std::process::id());
    // Remove any leftover socket from a previous run with the same PID.
    let _ = std::fs::remove_file(&socket_path);
    let listener = UnixListener::bind(&socket_path)?;
    listener.set_nonblocking(true)?;

    // ---- Write session file (signals to `start` that we are ready) ----------

    info.stage = Stage::Ready(Ready {
        socket: socket_path.clone(),
        server_log: core.facts.server_log.clone(),
        profile: Some(profile_name.to_owned()),
    });
    info.save()?;

    eprintln!("[DAEMON] ready — listening on {socket_path} (idle timeout: {idle_secs}s)");

    // ---- Main accept loop ---------------------------------------------------

    let shared = Arc::new(Shared {
        status: core.status.clone(),
        core: Mutex::new(core),
        init_result,
        verbosity,
        stop: AtomicBool::new(false),
        server_dead: AtomicBool::new(false),
        active: AtomicUsize::new(0),
        last_activity: Mutex::new(Instant::now()),
    });

    loop {
        if shared.stop.load(Ordering::SeqCst) {
            break;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                // The listener is non-blocking (for the idle-timeout loop), but accepted
                // sockets inherit that flag on Unix.  Set back to blocking so that
                // read_message() in handle_connection works correctly.
                let _ = stream.set_nonblocking(false);
                shared.touch();
                shared.active.fetch_add(1, Ordering::SeqCst);
                if verbosity.is_verbose() {
                    eprintln!("[DAEMON] client connected");
                }
                let shared = Arc::clone(&shared);
                std::thread::spawn(move || {
                    handle_connection(stream, &shared);
                    shared.touch();
                    shared.active.fetch_sub(1, Ordering::SeqCst);
                    if verbosity.is_verbose() {
                        eprintln!("[DAEMON] client disconnected");
                    }
                });
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                let idle = shared.active.load(Ordering::SeqCst) == 0 && lock(&shared.last_activity).elapsed().as_secs() >= idle_secs;
                if idle_secs > 0 && idle {
                    eprintln!("[DAEMON] idle timeout — shutting down");
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                eprintln!("[DAEMON] accept error: {e}");
                break;
            }
        }
    }

    // ---- Cleanup ------------------------------------------------------------

    // Remove the session file first, so `session stop` sees the daemon go at
    // once even if another client is still in the middle of a query.
    SessionInfo::delete(&canonical_root);
    let _ = std::fs::remove_file(&socket_path);

    // Gracefully shut down the LSP server after an idle timeout (as before, not
    // after a stop request or a dead server).  Another client may still hold the
    // server: give it a few seconds, then just kill the server.
    if !shared.stop.load(Ordering::SeqCst) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(mut core) = shared.core.try_lock() {
                let _ = core.request("shutdown", json!({}));
                let _ = core.notify("exit", json!({}));
                break;
            }
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    // Give the server a moment to exit before we drop the pipes.
    std::thread::sleep(Duration::from_millis(500));
    kill(&mut child);

    // The server's stderr is kept only if the server died: then its last words
    // are what `session log` should show.
    if !shared.server_dead.load(Ordering::SeqCst)
        && let Some(path) = &stderr_file
    {
        let _ = std::fs::remove_file(path);
    }

    eprintln!("[DAEMON] stopped");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn core_for_test() -> DaemonCore {
        let (_tx, rx) = mpsc::channel();
        DaemonCore {
            server_writer: Box::new(io::sink()),
            server_rx: rx,
            next_id: 1,
            verbosity: Verbosity::Quiet,
            opened_versions: HashMap::new(),
            pending_progress: HashSet::new(),
            profile: Profile::Undecided { early: Vec::new() },
            facts: ServerFacts::default(),
            build_tool: None,
            status: Arc::default(),
        }
    }

    fn failed_import() -> Value {
        json!({"jsonrpc": "2.0", "method": "intellij/workspaceImportState", "params": {
            "phase": "FINISHED",
            "folders": [{"folderUri": "file:///p/", "message": "Gradle sync failed", "status": "FAILED"}],
        }})
    }

    #[test]
    fn what_arrives_before_the_profile_is_known_is_replayed_to_it() {
        let mut core = core_for_test();
        // Sent while `initialize` is still being answered: nobody knows the server yet.
        core.observe(&failed_import());
        assert_eq!(core.facts.import, ImportState::NotReported);
        core.use_profile(servers::by_name("kotlin-lsp").unwrap());
        assert_eq!(core.facts.import.problems().len(), 1);
        assert_eq!(*lock(&core.status), core.facts.import);
        assert!(matches!(core.profile, Profile::Decided(_)));
    }

    #[test]
    fn nothing_reaches_the_facts_of_a_server_without_a_profile() {
        let mut core = core_for_test();
        core.observe(&failed_import());
        core.use_profile(servers::generic());
        core.observe(&failed_import());
        assert_eq!(core.facts.import, ImportState::NotReported);
    }

    #[test]
    fn the_default_answers_to_server_requests() {
        // `workspace/configuration` needs one entry per requested item.
        let cfg = json!({"items": [{}, {}]});
        assert_eq!(server_request_result("workspace/configuration", &cfg), json!([null, null]));
        for method in ["window/workDoneProgress/create", "client/registerCapability", "window/showMessageRequest"] {
            assert_eq!(server_request_result(method, &json!({})), Value::Null, "{method}");
        }
    }

    #[test]
    fn the_server_stderr_file_keeps_the_latest_output_within_the_cap() {
        let dir = std::env::temp_dir().join(format!("lsp-client-stderr-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("server.stderr");

        copy_capped(&b"started\n"[..], &path, 1024);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "started\n");

        // 3000 bytes through a 1000-byte cap: the file stays small and ends with the latest.
        let noisy: Vec<u8> = (0..300).flat_map(|i| format!("line {i:04}\n").into_bytes()).collect();
        copy_capped(&noisy[..], &path, 1000);
        let kept = std::fs::read_to_string(&path).unwrap();
        assert!(kept.len() <= 1000 + 8192, "{}", kept.len());
        assert!(kept.starts_with("[lsp-client: earlier output dropped]"), "{kept}");
        assert!(kept.ends_with("line 0299\n"), "{kept}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unused_build_tool_gets_a_note_once_the_import_finished() {
        let mut core = core_for_test();
        core.build_tool = Some("maven".into());
        assert!(core.notes().is_empty(), "no import yet");
        core.facts.import = ImportState::Finished { problems: vec![] };
        let notes = core.notes();
        assert_eq!(notes.len(), 1);
        assert!(notes[0].starts_with("--build-tool maven was not used"), "{}", notes[0]);
        core.facts.build_tool_asked = true;
        assert_eq!(core.notes(), [""; 0]);
        core.build_tool = None;
        core.facts.build_tool_asked = false;
        assert_eq!(core.notes(), [""; 0]);
    }

    #[test]
    fn requests_from_the_server_are_not_replayed() {
        // Only notifications are kept; a request has an id and is answered on the spot.
        let mut core = core_for_test();
        core.observe(&json!({"jsonrpc": "2.0", "id": 7, "method": "intellij/workspaceImportState", "params": {}}));
        assert!(matches!(&core.profile, Profile::Undecided { early } if early.is_empty()));
    }
}
