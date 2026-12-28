//! `lsp-client`: a command line that asks language servers questions, through a
//! daemon that keeps a server running per workspace.

#![cfg_attr(not(unix), expect(dead_code, reason = "only the daemon uses it, and the daemon needs Unix sockets"))]

mod config;
#[cfg(unix)]
mod daemon;
mod format;
mod position;
mod position_args;
mod protocol;
mod servers;
mod session;
mod session_file;
mod text;
mod transport;
mod verbosity;

use clap::{Parser, Subcommand};
use format::{
    ContextAnswers, Shown, diagnostic_items, format_calls, format_capabilities, format_code_actions, format_completion, format_context,
    format_diagnostics, format_hover, format_inlay_hints, format_locations, format_references, format_rename, format_semantic_tokens,
    format_signature_help, format_symbols, format_workspace_symbols,
};
use protocol::canonical;
use serde_json::{Value, json};
use servers::ImportState;
use session::{CallDirection, IdleResult, LspSession, Place, WaitOutcome};
use session_file::{Ready, SessionInfo, Stage, unix_timestamp};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::exit;
use std::time::{Duration, Instant};
use transport::Transport;
use verbosity::Verbosity;

type Result<T> = transport::Result<T>;

/// LSP client CLI — connects to a language server and queries it.
///
/// Place a `.lsp-client.toml` in your project root to set `server`,
/// `language-id`, and other defaults so you don't need to repeat flags.
/// Run `session start` once to launch a persistent daemon; subsequent calls
/// auto-connect without any extra flags.
#[derive(Parser)]
#[command(name = "lsp-client", version)]
#[expect(clippy::struct_excessive_bools, reason = "each is a flag of its own on the command line")]
struct Cli {
    /// LSP server host (TCP mode)
    #[arg(long, default_value = "127.0.0.1", global = true)]
    host: String,

    /// LSP server port (TCP mode)
    #[arg(long, default_value = "9999", global = true)]
    port: u16,

    /// Project root directory (defaults to .lsp-client.toml location or CWD)
    #[arg(long, global = true)]
    root: Option<String>,

    /// Language ID sent to the server in textDocument/didOpen (e.g. kotlin, swift, rust)
    #[arg(long, global = true)]
    language_id: Option<String>,

    /// Server binary to launch (e.g. kotlin-lsp, sourcekit-lsp, rust-analyzer)
    #[arg(long, global = true)]
    server: Option<String>,

    /// Force use of a session daemon even if none is auto-detected
    #[arg(long, global = true)]
    daemon: bool,

    /// Deprecated: use --daemon
    #[arg(long, global = true, hide = true)]
    stdio: bool,

    /// Connect directly over TCP, bypassing the daemon. Uses --host / --port.
    /// Useful for attaching to a server already started by an IDE (e.g. kotlin-lsp).
    /// When combined with --server, auto-starts the server if none is listening.
    #[arg(long, global = true)]
    tcp: bool,

    /// Do not pass --stdio to the server process (e.g. sourcekit-lsp uses stdio by default)
    #[arg(long, global = true)]
    no_server_stdio_flag: bool,

    /// Build tool to import the project with when it has more than one, e.g. gradle or maven.
    /// kotlin-lsp asks which to use when a folder has both a Gradle and a Maven build; this
    /// answers that question (the server remembers the answer for the workspace)
    #[arg(long, global = true, value_name = "TOOL")]
    build_tool: Option<String>,
    /// Behaviour specific to one server: auto (default: chosen from what the server calls
    /// itself), generic (none), or kotlin-lsp
    #[arg(long, global = true, value_name = "NAME")]
    server_profile: Option<String>,

    /// Maximum time to wait for a response (e.g. 10s, 2m). Default: no timeout.
    #[arg(long, global = true, value_parser = parse_duration)]
    timeout: Option<Duration>,

    /// Output raw LSP result as JSON
    #[arg(long, global = true)]
    json: bool,

    /// Enable verbose debug logging to stderr
    #[arg(long, short, global = true)]
    verbose: bool,

    /// Wait for the server to finish indexing before querying (daemon: sends
    /// waitIdle; direct: uses a 5-minute timeout instead of the default 60s)
    #[arg(long, global = true)]
    wait_for_index: bool,

    /// For a position query: find this name on the given line instead of giving a
    /// column (`query hover src/a.rs 12 --symbol total`; the first occurrence is used)
    #[arg(long, global = true, value_name = "NAME")]
    symbol: Option<String>,

    #[command(subcommand)]
    command: Command,
}

impl Cli {
    fn verbosity(&self) -> Verbosity {
        if self.verbose { Verbosity::Verbose } else { Verbosity::Quiet }
    }

    fn output(&self) -> Output {
        if self.json { Output::Json } else { Output::Text }
    }
}

/// How to print an answer.
#[derive(Clone, Copy, PartialEq)]
enum Output {
    Text,
    /// `--json`: what the server answered, as it is.
    Json,
}

impl Output {
    /// Print the answer `resp`, which `text` turns into text.
    fn print(self, resp: &Value, text: impl FnOnce() -> String) {
        match self {
            Output::Json => {
                println!("{}", json!({"ok": resp.get("error").is_none(), "result": resp.get("result"), "error": resp.get("error")}));
            }
            Output::Text => println!("{}", text()),
        }
    }
}

/// Options that take a separate value (`--root DIR`), in every subcommand.
fn value_flags(cmd: &clap::Command, out: &mut std::collections::HashSet<String>) {
    for arg in cmd.get_arguments() {
        if arg.get_action().takes_values() && !arg.is_positional() {
            if let Some(long) = arg.get_long() {
                out.insert(format!("--{long}"));
            }
            if let Some(short) = arg.get_short() {
                out.insert(format!("-{short}"));
            }
        }
    }
    for sub in cmd.get_subcommands() {
        value_flags(sub, out);
    }
}

/// Parse the command line, after turning `file:line:col` and `--symbol` into
/// plain `<file> <line> <col>` arguments (see `position_args`).
fn parse_cli() -> Cli {
    use clap::{CommandFactory, Parser as _};
    let mut flags = std::collections::HashSet::new();
    value_flags(&Cli::command(), &mut flags);
    let expanded = position_args::expand(std::env::args().collect(), &flags, &|path| std::fs::read_to_string(path).ok(), &|path| {
        std::path::Path::new(path).exists()
    });
    match expanded {
        Ok(e) => {
            if let Some(note) = e.note {
                eprintln!("{note}");
            }
            Cli::parse_from(e.args)
        }
        Err(msg) => {
            eprintln!("Error: {msg}");
            std::process::exit(2);
        }
    }
}

#[derive(Subcommand)]
enum Command {
    /// Run an LSP query against a file or workspace
    Query {
        #[command(subcommand)]
        command: QueryCommand,
    },
    /// Manage the persistent LSP session daemon
    Session {
        #[command(subcommand)]
        command: SessionCommand,
    },
    /// List capabilities reported by the server
    Capabilities,
}

/// True when a response carries no result (null, or an empty list).
fn result_is_empty(resp: &Value) -> bool {
    match &resp["result"] {
        Value::Null => true,
        Value::Array(a) => a.is_empty(),
        _ => false,
    }
}

/// After an empty answer to a position query, say on stderr what is at the
/// position (the answer itself and `--json` output stay as they are).
fn explain_empty(output: Output, resp: &Value, at: &Place) {
    if output == Output::Json || !result_is_empty(resp) {
        return;
    }
    if let Ok(text) = std::fs::read_to_string(&at.file) {
        eprintln!("Note: {}", position::describe(&text, at.line, at.col));
    }
}

#[derive(Subcommand)]
enum QueryCommand {
    /// Get type/doc info at a position
    Hover(Place),
    /// Jump to definition
    Definition(Place),
    /// Find implementations of an interface, abstract member or open class
    Implementation(Place),
    /// Jump to the declaration of the symbol's type
    TypeDefinition(Place),
    /// List the callers of the function at a position
    IncomingCalls(Place),
    /// List the functions called by the function at a position
    OutgoingCalls(Place),
    /// Find all references
    References(Place),
    /// List all symbols in a file
    Symbols { file: String },
    /// Search symbols across the workspace
    WorkspaceSymbols {
        query: String,
        /// Open this file first to trigger workspace indexing
        #[arg(long)]
        file: Option<String>,
        /// Retry up to N times if result is empty (waits 1s between attempts)
        #[arg(long, default_value = "10")]
        retries: u32,
    },
    /// Get errors and warnings for a file
    Diagnostics {
        file: String,
        /// Also show the diagnostics the server profile leaves out (see `servers`;
        /// for kotlin-lsp: `FunctionName` warnings on @Composable functions)
        #[arg(long)]
        all: bool,
    },
    /// Get completions at a position
    Completion(Place),
    /// Get function signature help at a position
    SignatureHelp(Place),
    /// Get available code actions at a position (quick fixes, refactors)
    CodeAction(Place),
    /// Rename a symbol across the workspace
    Rename {
        #[command(flatten)]
        at: Place,
        new_name: String,
    },
    /// Get semantic tokens for a file
    SemanticTokens { file: String },
    /// Get inlay hints for a file or line range
    InlayHints {
        file: String,
        /// First line to include hints for (1-based, default: 1)
        #[arg(long, default_value = "1", value_parser = clap::value_parser!(u32).range(1..))]
        start_line: u32,
        /// Last line to include hints for (1-based, default: end of file)
        #[arg(long)]
        end_line: Option<u32>,
    },
    /// Combined hover + definition + references + diagnostics for AI context
    Context(Place),
}

impl QueryCommand {
    /// The file to open before asking, if there is one.
    fn file(&self) -> Option<&str> {
        match self {
            QueryCommand::Hover(at)
            | QueryCommand::Definition(at)
            | QueryCommand::Implementation(at)
            | QueryCommand::TypeDefinition(at)
            | QueryCommand::IncomingCalls(at)
            | QueryCommand::OutgoingCalls(at)
            | QueryCommand::References(at)
            | QueryCommand::Completion(at)
            | QueryCommand::SignatureHelp(at)
            | QueryCommand::CodeAction(at)
            | QueryCommand::Rename { at, .. }
            | QueryCommand::Context(at) => Some(&at.file),
            QueryCommand::Symbols { file }
            | QueryCommand::Diagnostics { file, .. }
            | QueryCommand::SemanticTokens { file }
            | QueryCommand::InlayHints { file, .. } => Some(file),
            QueryCommand::WorkspaceSymbols { file, .. } => file.as_deref(),
        }
    }
}

#[derive(Subcommand)]
enum SessionCommand {
    /// Start a persistent LSP session daemon for this workspace.
    ///
    /// The daemon owns the server process and exposes a Unix socket so that
    /// subsequent calls avoid the server startup cost.  Uses --root as the
    /// workspace and --server as the binary to launch.
    Start {
        /// Seconds of inactivity before the daemon stops itself (0 = never)
        #[arg(long, default_value = "300")]
        idle_timeout: u64,
        /// Block until the server reports indexing complete before returning
        #[arg(long)]
        wait: bool,
        /// Open this file to trigger full workspace indexing while waiting
        #[arg(long)]
        wait_file: Option<String>,
    },

    /// Show status of the session daemon for this workspace.
    Status,

    /// Stop the running LSP session daemon for this workspace.
    Stop,

    /// Print the end of the language server's own log file (for servers that
    /// announce one, such as kotlin-lsp). `session status` shows the path.
    Log {
        /// Number of lines to print
        #[arg(long, short = 'n', default_value_t = 50)]
        lines: usize,
    },

    /// Wait until the LSP server has finished indexing (no pending progress).
    ///
    /// Useful in scripts: `lsp-client session wait-ready && lsp-client query hover ...`
    WaitReady {
        /// Maximum time to wait (default: 60s)
        #[arg(long, default_value = "60s", value_parser = parse_duration)]
        wait_timeout: Duration,
    },

    /// Internal: run as the daemon process (spawned by `session start`).
    #[command(hide = true)]
    DaemonRun {
        #[arg(long, default_value = "300")]
        idle_timeout: u64,
    },
}

// ---------------------------------------------------------------------------
// Effective configuration (CLI args merged with .lsp-client.toml)
// ---------------------------------------------------------------------------

struct EffectiveConfig {
    root: String,
    server: Option<String>,
    language_id: Option<String>,
    no_server_stdio_flag: bool,
    build_tool: Option<String>,
    /// `[initialization_options]` from the config file, as JSON.
    initialization_options: Option<serde_json::Value>,
    server_profile: Option<String>,
    timeout: Option<Duration>,
}

fn build_effective_config(cli: &Cli) -> EffectiveConfig {
    let cwd = std::env::current_dir().expect("the current directory can be read").to_string_lossy().into_owned();
    let search_start = cli.root.as_deref().unwrap_or(&cwd);

    let (config_dir, file_config) = match config::find_config(search_start) {
        Some(found) => (Some(found.dir.to_string_lossy().into_owned()), found.config),
        None => (None, config::FileConfig::default()),
    };

    // CLI > config file `root` field > directory containing config file > CWD
    let root = cli.root.clone().or_else(|| file_config.root.clone()).or(config_dir).unwrap_or(cwd);
    // Canonicalize so the CLI and the daemon always hash the same string.
    // Without this, symlinked paths (common with git worktrees) produce a
    // different hash than the canonical path the daemon stores, causing the
    // CLI to fail to find a running daemon.
    let root = canonical(&root);

    let config_timeout = file_config
        .timeout
        .as_deref()
        .and_then(|s| parse_duration(s).inspect_err(|e| eprintln!("Warning: ignoring `timeout` in .lsp-client.toml: {e}")).ok());

    EffectiveConfig {
        root,
        server: cli.server.clone().or(file_config.server),
        language_id: cli.language_id.clone().or(file_config.language_id),
        no_server_stdio_flag: cli.no_server_stdio_flag || file_config.no_server_stdio_flag.unwrap_or(false),
        build_tool: cli.build_tool.clone().or(file_config.build_tool),
        initialization_options: file_config.initialization_options.and_then(|v| serde_json::to_value(v).ok()),
        server_profile: cli.server_profile.clone().or(file_config.server_profile),
        timeout: cli.timeout.or(config_timeout),
    }
}

impl EffectiveConfig {
    /// The arguments that make the server talk over its stdin and stdout.
    fn server_args(&self) -> &'static [&'static str] {
        if self.no_server_stdio_flag { &[] } else { &["--stdio"] }
    }
}

/// How the server is reached.
#[derive(Clone, Copy, PartialEq)]
enum Route<'a> {
    /// Through the daemon, which is started if none is running.
    Daemon,
    /// A server of our own, over its stdin and stdout.
    Spawned { server: &'a str },
    /// Over TCP.
    Tcp,
}

impl<'a> Route<'a> {
    fn choose(cli: &Cli, effective: &'a EffectiveConfig, session: Option<&SessionInfo>) -> Self {
        // `capabilities --server <bin>` means "query this specific server directly":
        // bypass any running daemon so we don't return a different server's capabilities.
        if matches!(cli.command, Command::Capabilities)
            && let Some(server) = &effective.server
        {
            return Route::Spawned { server };
        }
        if cli.tcp {
            return Route::Tcp;
        }
        // --stdio is the deprecated name of --daemon. Without either, a live daemon for
        // this root is used, and a configured server gets one started.
        let has_daemon = session.is_some_and(SessionInfo::is_alive) || effective.server.is_some();
        if cli.daemon || cli.stdio || has_daemon { Route::Daemon } else { Route::Tcp }
    }

    fn connect(self, cli: &Cli, effective: &EffectiveConfig) -> Result<Transport> {
        match self {
            Route::Daemon => connect_or_start_daemon(effective, cli.verbosity(), 300),
            Route::Spawned { server } => Transport::stdio(server, effective.server_args()),
            Route::Tcp => {
                // The server is optional: if it is given and nothing is listening, it is
                // started. It is not running yet, so there is no `serverInfo` to pick its
                // profile from: the profile asked for, or else the server's binary name,
                // says how to start it.
                let autostart = match effective.server.as_deref() {
                    Some(bin) => {
                        let profile = servers::for_binary(effective.server_profile.as_deref(), bin)?;
                        Some(transport::AutoStart { bin, args: profile.tcp_start_args(&cli.host, cli.port) })
                    }
                    None => None,
                };
                Transport::tcp_with_autostart(&cli.host, cli.port, autostart, cli.verbosity())
            }
        }
    }
}

/// A command that asks the server something.
#[derive(Clone, Copy)]
enum Task<'a> {
    Query(&'a QueryCommand),
    Capabilities,
    WaitReady { max_wait: Duration },
}

fn main() {
    let cli = parse_cli();
    let effective = build_effective_config(&cli);
    if let Some(name) = &effective.server_profile
        && let Err(e) = servers::select(Some(name), None)
    {
        eprintln!("Error: {e}");
        exit(2);
    }

    match &cli.command {
        Command::Query { command } => run_task(&cli, &effective, Task::Query(command)),
        Command::Capabilities => run_task(&cli, &effective, Task::Capabilities),
        Command::Session { command } => match command {
            SessionCommand::Start { idle_timeout, wait, wait_file } => {
                session_start(&effective, cli.verbosity(), *idle_timeout);
                if *wait {
                    session_start_wait(&effective, cli.verbosity(), wait_file.as_deref());
                }
            }
            SessionCommand::Status => session_status(&effective.root, cli.output()),
            SessionCommand::Stop => session_stop(&effective.root, cli.verbosity()),
            SessionCommand::Log { lines } => session_log(&effective.root, *lines),
            SessionCommand::WaitReady { wait_timeout } => {
                run_task(&cli, &effective, Task::WaitReady { max_wait: *wait_timeout });
            }
            SessionCommand::DaemonRun { idle_timeout } => daemon_run(&effective, cli.verbosity(), *idle_timeout),
        },
    }
}

/// `value`, or an error that says `name` is required.
fn required<'a>(value: Option<&'a String>, name: &str) -> &'a str {
    value.unwrap_or_else(|| {
        eprintln!("Error: {name} is required");
        exit(1);
    })
}

// ---------------------------------------------------------------------------
// Session management commands (no LSP session needed)
// ---------------------------------------------------------------------------

fn session_start(effective: &EffectiveConfig, verbosity: Verbosity, idle_timeout: u64) {
    let root = &effective.root;
    // One daemon per workspace: one that runs, or is still starting, is used rather
    // than started again next to it.
    let started = match SessionInfo::load(root).filter(SessionInfo::is_alive) {
        Some(SessionInfo { pid, stage: Stage::Ready(_), .. }) => {
            eprintln!("lsp-client daemon already running for {root} (PID {pid})");
            return;
        }
        Some(SessionInfo { pid, stage: Stage::Starting, .. }) => {
            eprintln!("lsp-client daemon is already starting for {root} (PID {pid}); waiting for it");
            wait_for_starting_daemon(root, effective.timeout).map(|_| ())
        }
        None => start_daemon(effective, verbosity, idle_timeout),
    };
    if let Err(e) = started {
        eprintln!("Error: {e}");
        exit(1);
    }
    eprintln!("lsp-client daemon started for {root}");
}

/// `session start --wait`: the daemon keeps running however this ends; the exit code
/// matches `session wait-ready` (2 = timed out, 3 = project import failed).
fn session_start_wait(effective: &EffectiveConfig, verbosity: Verbosity, wait_file: Option<&str>) {
    let root = &effective.root;
    // The daemon may have stopped since it was started, and another one may be starting.
    let ready = wait_for_starting_daemon(root, effective.timeout);
    // Starting a daemon requires a language ID, so there is one.
    let language_id = effective.language_id.clone().or_else(|| SessionInfo::load(root)?.language_id);
    let open_first = wait_file.map(|file| OpenFirst { file, language_id: required(language_id.as_ref(), "--language-id") });
    let outcome = ready.and_then(|r| wait_for_daemon_ready(&r.socket, open_first, verbosity, effective.timeout)).unwrap_or_else(|e| {
        eprintln!("Warning: wait-for-idle failed: {e}");
        exit(2);
    });
    outcome.print_notes();
    if !outcome.idle {
        eprintln!("Warning: server still busy (indexing not finished) for {root}");
        exit(2);
    }
    exit_if_import_failed(&outcome);
    eprintln!("lsp-client daemon ready (indexing complete) for {root}");
}

fn exit_if_import_failed(outcome: &WaitOutcome) {
    if !outcome.import_failures.is_empty() {
        outcome.warn_import_failures();
        exit(3);
    }
}

fn session_status(root: &str, output: Output) {
    match SessionInfo::load(root) {
        Some(info) if info.is_alive() => match &info.stage {
            Stage::Starting => print_starting(&info, output),
            Stage::Ready(ready) => print_running(&info, ready, output),
        },
        Some(info) => {
            let server_log = info.ready().and_then(|r| r.server_log.as_ref());
            match output {
                Output::Json => println!("{}", json!({"status": "dead", "server_log": server_log})),
                Output::Text => {
                    eprintln!("status:      dead (stale session)");
                    if let Some(log) = server_log {
                        eprintln!("server log:  {log}");
                    }
                }
            }
            exit(1);
        }
        None => {
            match output {
                Output::Json => println!("{}", json!({"status": "not running"})),
                Output::Text => eprintln!("status:      not running"),
            }
            exit(1);
        }
    }
}

/// The status of a daemon whose server has not answered `initialize` yet.
fn print_starting(info: &SessionInfo, output: Output) {
    let uptime = uptime(info);
    if output == Output::Json {
        println!(
            "{}",
            json!({
                "status":      "starting",
                "pid":         info.pid,
                "server_pid":  info.server_pid,
                "server":      info.server,
                "language_id": info.language_id,
                "workspace":   info.workspace,
                "uptime":      uptime,
                "server_stderr": info.server_stderr,
                "version":     info.version,
                "build":       info.build,
            })
        );
        return;
    }
    println!("status:      starting (the server has not answered initialize yet)");
    println!("pid:         {}", info.pid);
    if let Some(server) = info.server_pid {
        println!("server pid:  {server}");
    }
    println!("server:      {}", info.server);
    println!("language_id: {}", language_id_or_unknown(info));
    println!("uptime:      {uptime}");
    if let Some(stderr) = &info.server_stderr {
        println!("stderr:      {stderr}");
    }
}

fn uptime(info: &SessionInfo) -> String {
    format_uptime(unix_timestamp().saturating_sub(info.started_at))
}

fn language_id_or_unknown(info: &SessionInfo) -> &str {
    info.language_id.as_deref().unwrap_or("unknown")
}

/// The status of a daemon that serves clients.
fn print_running(info: &SessionInfo, ready: &Ready, output: Output) {
    let uptime = uptime(info);
    let import = fetch_import_state(&ready.socket);
    if output == Output::Json {
        println!(
            "{}",
            json!({
                "status":      "running",
                "pid":         info.pid,
                "socket":      ready.socket,
                "server":      info.server,
                "language_id": info.language_id,
                "workspace":   info.workspace,
                "uptime":      uptime,
                "server_log":  ready.server_log,
                "server_stderr": info.server_stderr,
                "import":      import.as_ref().map(ImportState::to_json),
                "profile":     ready.profile,
                "version":     info.version,
                "build":       info.build,
            })
        );
        return;
    }
    println!("status:      running");
    println!("pid:         {}", info.pid);
    println!("socket:      {}", ready.socket);
    println!("server:      {}", info.server);
    println!("language_id: {}", language_id_or_unknown(info));
    println!("uptime:      {uptime}");
    if let Some(profile) = &ready.profile {
        println!("profile:     {profile}");
    }
    println!("version:     {}", info.version.as_deref().unwrap_or("unknown (older than this feature)"));
    if let Some(w) = info.version_mismatch_warning() {
        eprintln!("{w}");
    }
    if let Some(log) = &ready.server_log {
        println!("server log:  {log}");
    } else if let Some(stderr) = &info.server_stderr {
        println!("stderr:      {stderr}");
    }
    let Some(import) = import else {
        println!("import:      unknown (the daemon did not answer)");
        return;
    };
    match &import {
        ImportState::NotReported => println!("import:      n/a (the server does not report project imports)"),
        reported => println!("import:      {}", reported.name()),
    }
    // While an import runs, the problems are those of the one before it, which it may fix.
    let label = if matches!(import, ImportState::Running { .. }) { "the import before this one: " } else { "" };
    for p in import.problems() {
        println!("             {label}{p}");
    }
}

fn session_stop(root: &str, verbosity: Verbosity) {
    match SessionInfo::load(root) {
        Some(info) if info.is_alive() => {
            match &info.stage {
                // There is no socket to ask it on: stop the server (the daemon then
                // fails its start and cleans up) and the daemon itself.
                Stage::Starting => {
                    eprintln!("Stopping lsp-client daemon (PID {}), which is still starting...", info.pid);
                    if let Some(server) = info.server_pid {
                        kill_process(server);
                    }
                    kill_process(info.pid);
                    let is_server_alive = || info.server_pid.is_some_and(session_file::is_process_alive);
                    wait_while(Duration::from_secs(10), || info.is_alive() || is_server_alive());
                }
                // Ask the daemon to stop cleanly via its control message.
                // Fall back to SIGTERM if we can't connect.
                Stage::Ready(ready) => {
                    eprintln!("Stopping lsp-client daemon (PID {})...", info.pid);
                    if send_stop_to_daemon(&ready.socket, verbosity).is_err() {
                        kill_process(info.pid);
                    }
                    // The daemon removes its session file when it has stopped.
                    wait_while(Duration::from_secs(10), || session_file::session_path(root).exists());
                }
            }
            // If the file is still there, remove it ourselves.
            SessionInfo::delete(root);
            eprintln!("Done.");
        }
        Some(_) => {
            SessionInfo::delete(root);
            eprintln!("Removed stale session for {root}.");
        }
        None => eprintln!("No active daemon session for {root}."),
    }
}

/// Send SIGTERM to `pid`; it is fine if the process is already gone.
fn kill_process(pid: u32) {
    use std::process::Stdio;
    let _ = std::process::Command::new("kill").arg(pid.to_string()).stdout(Stdio::null()).stderr(Stdio::null()).status();
}

/// Wait for `condition` to end, but no longer than `max_wait`.
fn wait_while(max_wait: Duration, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + max_wait;
    while condition() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The server's own log if it announced one; else its stderr, which the daemon keeps
/// after the server died, even once the daemon is gone.
fn server_log_path(root: &str) -> Option<PathBuf> {
    let announced = SessionInfo::load(root).and_then(|info| {
        let server_log = info.ready().and_then(|r| r.server_log.clone());
        server_log.or(info.server_stderr)
    });
    announced.map(PathBuf::from).or_else(|| Some(session_file::stderr_path(root)).filter(|path| path.exists()))
}

fn session_log(root: &str, lines: usize) {
    let Some(path) = server_log_path(root) else {
        eprintln!("No server log known for {root}: no daemon is running, and no server output was kept.");
        exit(1);
    };
    match text::tail_lines(&path, lines) {
        Ok(text) => print!("{text}"),
        Err(e) => {
            eprintln!("Cannot read the server log {}: {e}", path.display());
            exit(1);
        }
    }
}

/// What each daemon function fails with where there are no Unix sockets.
const NO_DAEMON: &str = "the lsp-client daemon needs Unix sockets, which this platform does not have; use --tcp";

#[cfg(unix)]
fn run_daemon(effective: &EffectiveConfig, verbosity: Verbosity, idle_timeout: u64) -> Result<()> {
    let options = daemon::DaemonOptions {
        build_tool: effective.build_tool.clone(),
        initialization_options: effective.initialization_options.clone(),
        profile: effective.server_profile.clone(),
    };
    daemon::run_daemon(
        &effective.root,
        required(effective.server.as_ref(), "--server"),
        effective.server_args(),
        idle_timeout,
        verbosity,
        required(effective.language_id.as_ref(), "--language-id"),
        options,
    )
}

#[cfg(not(unix))]
fn run_daemon(_effective: &EffectiveConfig, _verbosity: Verbosity, _idle_timeout: u64) -> Result<()> {
    Err(NO_DAEMON.into())
}

fn daemon_run(effective: &EffectiveConfig, verbosity: Verbosity, idle_timeout: u64) {
    if let Err(e) = run_daemon(effective, verbosity, idle_timeout) {
        eprintln!("daemon error: {e}");
        // For `session start`, which does not see this stderr without --verbose.
        let _ = std::fs::write(session_file::startup_error_path(&effective.root), e.to_string());
        // A start that failed leaves neither its "starting" session file nor its
        // server behind (the server may not exit by itself).
        if let Some(info) = SessionInfo::load(&effective.root).filter(|i| i.pid == std::process::id()) {
            if let Some(server) = info.server_pid {
                kill_process(server);
            }
            SessionInfo::delete(&effective.root);
        }
        exit(1);
    }
}

// ---------------------------------------------------------------------------
// Commands that ask the server something
// ---------------------------------------------------------------------------

/// What every such command needs.
struct Context<'a> {
    cli: &'a Cli,
    effective: &'a EffectiveConfig,
    route: Route<'a>,
    session: LspSession,
}

fn run_task(cli: &Cli, effective: &EffectiveConfig, task: Task) {
    let session_info = SessionInfo::load(&effective.root);
    let route = Route::choose(cli, effective, session_info.as_ref());

    if route == Route::Daemon
        && let Some(info) = session_info.as_ref().filter(|i| i.is_alive())
        && let Some(warning) = info.version_mismatch_warning()
    {
        eprintln!("{warning}");
    }

    let transport = route.connect(cli, effective).unwrap_or_else(|e| {
        eprintln!("Error: {e}");
        exit(1);
    });
    if effective.timeout.is_some() {
        transport.set_read_timeout(effective.timeout);
    }

    let mut session = LspSession::new(transport, cli.verbosity(), effective.timeout);
    session.set_initialization_options(effective.initialization_options.clone());
    let mut context = Context { cli, effective, route, session };

    // The explicit flag, or else what the daemon was started with.
    let language_id = || {
        let known = effective.language_id.as_ref().or(session_info.as_ref().and_then(|i| i.language_id.as_ref()));
        known.unwrap_or_else(|| {
            eprintln!("Error: --language-id is required (or start a daemon first with --language-id)");
            exit(1);
        })
    };
    let result = match task {
        Task::WaitReady { max_wait } => context.wait_ready(max_wait),
        Task::Capabilities => {
            language_id();
            context.capabilities()
        }
        Task::Query(command) => context.query(command, language_id()),
    };

    let mut session = context.session;
    // After a query against a daemon, say so if the project was not imported (or is
    // still being imported): an empty answer then does not mean there is nothing to
    // find.  On stderr, so the answer on stdout (and `--json`) is unchanged.
    if route == Route::Daemon && result.is_ok() && matches!(task, Task::Query(_)) {
        session.transport.set_read_timeout(Some(Duration::from_secs(5)));
        for warning in session.import_state().iter().flat_map(ImportState::query_warnings) {
            eprintln!("{warning}");
        }
    }

    // In daemon mode: just drop the session (EOF → daemon loops back to accept).
    // Otherwise: send shutdown + exit cleanly.
    if route != Route::Daemon {
        session.shutdown();
    }

    if let Err(e) = result {
        match cli.output() {
            Output::Json => println!("{}", json!({"ok": false, "error": e.to_string()})),
            Output::Text => eprintln!("LSP error: {e}"),
        }
        exit(1);
    }
}

impl Context<'_> {
    /// `session wait-ready`.
    fn wait_ready(&mut self, max_wait: Duration) -> Result<()> {
        let timed_out = if self.route == Route::Daemon {
            let outcome = self.session.wait_idle_request(max_wait)?;
            outcome.print_notes();
            if outcome.idle {
                exit_if_import_failed(&outcome);
            }
            !outcome.idle
        } else {
            self.session.initialize(&self.effective.root)?;
            self.session.wait_for_index(max_wait);
            self.is_still_indexing()
        };
        if timed_out {
            eprintln!("Timed out waiting for server to become idle.");
            exit(2);
        }
        Ok(())
    }

    /// Whether the last wait for the server to be idle, on our side, was in vain.
    fn is_still_indexing(&self) -> bool {
        self.session.last_idle_result == Some(IdleResult::TimedOut)
    }

    fn capabilities(&mut self) -> Result<()> {
        let init_resp = self.session.initialize(&self.effective.root)?;
        self.cli.output().print(&init_resp, || format_capabilities(&init_resp["result"]["capabilities"]));
        Ok(())
    }

    /// Give the server the current content of `file`, and wait for it as `--wait-for-index` asks.
    fn open(&mut self, file: &str, language_id: &str) -> Result<()> {
        let file = canonical(file);
        let session = &mut self.session;
        let configured = self.effective.timeout;
        let long = Duration::from_secs(300);
        match self.route {
            _ if !self.cli.wait_for_index => session.ensure_current(&file, language_id)?,
            Route::Daemon => {
                session.ensure_current(&file, language_id)?;
                // The daemon answers once the server is fully indexed.
                let wait = configured.unwrap_or(long);
                let outcome = session.wait_idle_request(wait)?;
                if !outcome.idle && self.cli.verbosity().is_verbose() {
                    eprintln!("[DEBUG] server still busy after {wait:?}; querying anyway");
                }
                // Restore the configured timeout for subsequent queries.
                session.transport.set_read_timeout(configured);
            }
            Route::Spawned { .. } | Route::Tcp => {
                // Opening waits here, for as long as the session's timeout.
                session.timeout = Some(long);
                session.ensure_current(&file, language_id)?;
                session.timeout = configured;
                session.transport.set_read_timeout(configured);
            }
        }
        Ok(())
    }

    fn query(&mut self, command: &QueryCommand, language_id: &str) -> Result<()> {
        // The daemon has the answer to `initialize` already, and re-sending it wastes a
        // round trip.
        let init_resp = match self.route {
            Route::Daemon => None,
            Route::Spawned { .. } | Route::Tcp => Some(self.session.initialize(&self.effective.root)?),
        };
        // What to tidy in the answers depends on the server: see `servers`.
        let profile = output_profile(self.effective, init_resp.as_ref());
        let profile = &*profile;

        if let Some(file) = command.file() {
            self.open(file, language_id)?;
        }

        let output = self.cli.output();
        let session = &mut self.session;
        match command {
            QueryCommand::Hover(at) => {
                let resp = session.hover(at)?;
                output.print(&resp, || format_hover(&resp, profile));
                explain_empty(output, &resp, at);
            }
            QueryCommand::Definition(at) => {
                let resp = session.definition(at)?;
                output.print(&resp, || format_locations(&resp, "No definition found."));
                explain_empty(output, &resp, at);
            }
            QueryCommand::Implementation(at) => {
                let resp = session.implementation(at)?;
                output.print(&resp, || format_locations(&resp, "No implementations found."));
                explain_empty(output, &resp, at);
            }
            QueryCommand::TypeDefinition(at) => {
                let resp = session.type_definition(at)?;
                output.print(&resp, || format_locations(&resp, "No type definition found."));
                explain_empty(output, &resp, at);
            }
            QueryCommand::IncomingCalls(at) => {
                let resp = session.calls(at, CallDirection::Incoming)?;
                output.print(&resp, || format_calls(&resp, CallDirection::Incoming));
            }
            QueryCommand::OutgoingCalls(at) => {
                let resp = session.calls(at, CallDirection::Outgoing)?;
                output.print(&resp, || format_calls(&resp, CallDirection::Outgoing));
            }
            QueryCommand::References(at) => {
                let resp = session.references(at)?;
                // If empty and we know the server was still indexing, signal that
                // rather than silently returning nothing.
                if result_is_empty(&resp) && self.is_still_indexing() {
                    match output {
                        Output::Json => {
                            println!("{}", json!({"ok": false, "error": "server not ready", "indexing": true}));
                        }
                        Output::Text => {
                            eprintln!("server not ready: still indexing (use --wait-for-index to wait)");
                        }
                    }
                    exit(2);
                }
                output.print(&resp, || format_references(&resp));
            }
            QueryCommand::Symbols { file } => {
                let resp = session.document_symbols(file)?;
                output.print(&resp, || format_symbols(&resp));
            }
            QueryCommand::WorkspaceSymbols { query, retries, .. } => {
                let mut resp = session.workspace_symbols(query)?;
                for _ in 0..*retries {
                    if !result_is_empty(&resp) {
                        break;
                    }
                    if self.cli.verbosity().is_verbose() {
                        eprintln!("[DEBUG] empty result, retrying...");
                    }
                    std::thread::sleep(Duration::from_secs(1));
                    resp = session.workspace_symbols(query)?;
                }
                output.print(&resp, || format_workspace_symbols(&resp, profile));
            }
            QueryCommand::Diagnostics { file, all } => {
                let resp = session.diagnostics(file)?;
                let source = std::fs::read_to_string(file).ok();
                let shown = if *all { Shown::All } else { Shown::ByProfile { profile, source: source.as_deref() } };
                output.print(&resp, || format_diagnostics(&resp, &shown));
                // What a known error means with this server (kotlin-lsp: missing
                // generated sources). On stderr, so the answer is unchanged.
                for note in profile.diagnostics_notes(&diagnostic_items(&resp)) {
                    eprintln!("Note: {note}");
                }
            }
            QueryCommand::Completion(at) => {
                let resp = session.completion(at)?;
                output.print(&resp, || format_completion(&resp));
            }
            QueryCommand::SignatureHelp(at) => {
                let resp = session.signature_help(at)?;
                output.print(&resp, || format_signature_help(&resp));
            }
            QueryCommand::CodeAction(at) => {
                let resp = session.code_action(at)?;
                output.print(&resp, || format_code_actions(&resp));
            }
            QueryCommand::Rename { at, new_name } => {
                let resp = session.rename(at, new_name)?;
                output.print(&resp, || format_rename(&resp));
            }
            QueryCommand::SemanticTokens { file } => {
                let resp = session.semantic_tokens(file)?;
                // The token legend is in the server's capabilities, which the daemon
                // has not been asked for yet.
                let init_resp = match (init_resp, output) {
                    (Some(init_resp), _) => init_resp,
                    (None, Output::Text) => session.initialize(&self.effective.root)?,
                    (None, Output::Json) => Value::Null, // printed without a legend
                };
                output.print(&resp, || format_semantic_tokens(&resp, &init_resp["result"]["capabilities"]));
            }
            QueryCommand::InlayHints { file, start_line, end_line } => {
                let line_count = || u32::try_from(std::fs::read_to_string(file).ok()?.lines().count()).ok();
                let last = end_line.or_else(line_count).unwrap_or(u32::MAX / 2);
                let resp = session.inlay_hints(file, *start_line, last)?;
                output.print(&resp, || format_inlay_hints(&resp));
            }
            QueryCommand::Context(at) => {
                // One question that fails does not take the other answers with it.
                let or_null = |what: &str, answer: Result<Value>| {
                    answer.unwrap_or_else(|e| {
                        eprintln!("Warning: no answer about {what}: {e}");
                        Value::Null
                    })
                };
                let answers = ContextAnswers {
                    hover: or_null("hover", session.hover(at)),
                    definition: or_null("the definition", session.definition(at)),
                    references: or_null("references", session.references(at)),
                    diagnostics: or_null("diagnostics", session.diagnostics(&at.file)),
                };
                match output {
                    Output::Json => println!(
                        "{}",
                        json!({
                            "hover": answers.hover,
                            "definition": answers.definition,
                            "references": answers.references,
                            "diagnostics": answers.diagnostics,
                        })
                    ),
                    Output::Text => {
                        let source = std::fs::read_to_string(&at.file).ok();
                        print!("{}", format_context(&answers, source.as_deref(), profile));
                    }
                }
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Daemon helpers
// ---------------------------------------------------------------------------

/// Connect to an existing daemon for `root`, or auto-start one if none is
/// running.  Falls back to a direct stdio spawn if starting the daemon fails
/// (e.g., on non-Unix platforms).
#[cfg(unix)]
fn connect_or_start_daemon(effective: &EffectiveConfig, verbosity: Verbosity, idle_timeout: u64) -> Result<Transport> {
    let root = &effective.root;
    // Try an existing live session first.
    if let Some(info) = SessionInfo::load(root) {
        if info.is_alive() {
            let ready = match info.stage {
                Stage::Ready(ready) => ready,
                Stage::Starting => {
                    if verbosity.is_verbose() {
                        eprintln!("[DEBUG] waiting for the daemon that is starting (PID {})", info.pid);
                    }
                    wait_for_starting_daemon(root, effective.timeout)?
                }
            };
            if verbosity.is_verbose() {
                eprintln!("[DEBUG] connecting to daemon at {}", ready.socket);
            }
            return Transport::unix_socket(&ready.socket);
        }
        // Stale entry — clean up and fall through to auto-start.
        if verbosity.is_verbose() {
            eprintln!("[DEBUG] removing stale daemon session");
        }
        SessionInfo::delete(root);
    }

    // Auto-start a new daemon and wait for it to signal readiness.
    if verbosity.is_verbose() {
        eprintln!("[DEBUG] auto-starting daemon for {root}");
    }
    start_daemon(effective, verbosity, idle_timeout).map_err(|e| format!("failed to start daemon: {e}"))?;

    match SessionInfo::load(root).as_ref().and_then(SessionInfo::ready) {
        Some(ready) => Transport::unix_socket(&ready.socket),
        None => Err("daemon started but session file not found".into()),
    }
}

#[cfg(not(unix))]
fn connect_or_start_daemon(effective: &EffectiveConfig, _verbosity: Verbosity, _idle_timeout: u64) -> Result<Transport> {
    let server = effective.server.as_deref().ok_or("--server is required")?;
    Transport::stdio(server, effective.server_args())
}

/// How long a daemon may take to start: `--timeout`, but at least 30 s.
fn longest_start(timeout: Option<Duration>) -> Duration {
    let least = Duration::from_secs(30);
    timeout.map_or(least, |t| t.max(least))
}

/// Wait for the daemon for `root`, which this or another command started, to become ready.
fn wait_for_starting_daemon(root: &str, timeout: Option<Duration>) -> Result<Ready> {
    let max_wait = longest_start(timeout);
    let deadline = Instant::now() + max_wait;
    loop {
        match SessionInfo::load(root) {
            Some(SessionInfo { stage: Stage::Ready(ready), .. }) => return Ok(ready),
            Some(info) if info.is_alive() => {}
            _ => {
                return Err(format!("the daemon for {root} stopped before it was ready (`lsp-client session log` may say why)").into());
            }
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "the daemon for {root} is still starting after {max_wait:?} (raise --timeout, or check `lsp-client session status`)"
            )
            .into());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Spawn `lsp-client session daemon-run` as a background process and block
/// until the session file appears (daemon has finished initialising), or the
/// configured `--timeout` (at least 30 s) elapses.  JVM-based servers such as
/// kotlin-lsp can take longer than 30 s just to answer `initialize` on a large
/// Gradle/Android workspace.
fn start_daemon(effective: &EffectiveConfig, verbosity: Verbosity, idle_timeout: u64) -> Result<()> {
    use std::process::Stdio;

    if !cfg!(unix) {
        return Err(NO_DAEMON.into());
    }
    let server = effective.server.as_deref().ok_or("--server is required to start a daemon")?;
    let language_id = effective.language_id.as_deref().ok_or("--language-id is required to start a daemon")?;

    let exe = std::env::current_exe()?;
    let mut cmd = std::process::Command::new(&exe);

    // Global flags must come before the subcommand.
    cmd.arg("--root").arg(&effective.root);
    cmd.arg("--server").arg(server);
    cmd.arg("--language-id").arg(language_id);
    if effective.no_server_stdio_flag {
        cmd.arg("--no-server-stdio-flag");
    }
    if let Some(tool) = &effective.build_tool {
        cmd.arg("--build-tool").arg(tool);
    }
    if let Some(profile) = &effective.server_profile {
        cmd.arg("--server-profile").arg(profile);
    }
    if verbosity.is_verbose() {
        cmd.arg("--verbose");
    }
    cmd.arg("session");
    cmd.arg("daemon-run");
    cmd.arg("--idle-timeout").arg(idle_timeout.to_string());

    // Daemon's stdin/stdout are irrelevant; stderr visible only in verbose mode.
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::null());
    cmd.stderr(if verbosity.is_verbose() { Stdio::inherit() } else { Stdio::null() });

    // A reason left by an earlier daemon that failed is not this one's.
    let startup_error = session_file::startup_error_path(&effective.root);
    let _ = std::fs::remove_file(&startup_error);
    let mut child = cmd.spawn()?;

    // Poll for the session file to appear — this means the daemon has
    // successfully initialised the LSP server and is ready to accept clients.
    let root = &effective.root;
    let max_wait = longest_start(effective.timeout);
    let deadline = Instant::now() + max_wait;
    loop {
        if SessionInfo::load(root).is_some_and(|i| i.ready().is_some()) {
            return Ok(());
        }
        // A daemon that has exited (typically because the language server failed to
        // start) will never become ready: say so now rather than after `max_wait`,
        // which follows `--timeout` and can be minutes.
        if let Some(status) = child.try_wait()? {
            // The daemon's own reason, when it gave one: then there is no need to guess.
            let reason = std::fs::read_to_string(&startup_error).unwrap_or_default();
            let _ = std::fs::remove_file(&startup_error);
            let mut msg = match reason.trim() {
                "" => format!(
                    "the daemon exited ({status}) before it was ready; the language server probably failed to start (check that '{server}' runs, or use '{} --verbose session start' to see its output)",
                    exe.display()
                ),
                reason => format!(
                    "the daemon could not start: {reason} (use '{} --verbose session start' to see the server's output)",
                    exe.display()
                ),
            };
            // Without --verbose the daemon kept the server's stderr: show its end.
            let stderr = session_file::stderr_path(root);
            if let Ok(text) = text::tail_lines(&stderr, 20)
                && !text.trim().is_empty()
            {
                let _ = write!(
                    msg,
                    "\nThe server's last output (all of it: `lsp-client session log`, or {}):\n{}",
                    stderr.display(),
                    text.trim_end()
                );
            }
            return Err(msg.into());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "daemon did not become ready within {max_wait:?} (raise --timeout, or check '{} --verbose session start')",
                exe.display()
            )
            .into());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// The server profile for tidying answers. With a daemon it is the one the daemon runs
/// with (stored in the session file); without one, it is chosen from `init_resp`, the
/// server's own `initialize` answer, as the daemon does.
fn output_profile(effective: &EffectiveConfig, init_resp: Option<&Value>) -> Box<dyn servers::ServerProfile> {
    let from_daemon = || servers::by_name(SessionInfo::load(&effective.root)?.ready()?.profile.as_deref()?);
    if init_resp.is_none()
        && let Some(profile) = from_daemon()
    {
        return profile;
    }
    let server_name = init_resp.and_then(|r| r["result"]["serverInfo"]["name"].as_str());
    servers::select(effective.server_profile.as_deref(), server_name).expect("`main` has checked the profile asked for")
}

/// Ask the daemon at `socket` for its project import state, waiting a few
/// seconds at most (it answers between clients, so a busy daemon may not).
#[cfg(unix)]
fn fetch_import_state(socket: &str) -> Option<ImportState> {
    let transport = Transport::unix_socket(socket).ok()?;
    transport.set_read_timeout(Some(Duration::from_secs(5)));
    LspSession::new(transport, Verbosity::Quiet, None).import_state()
}

#[cfg(not(unix))]
fn fetch_import_state(_socket: &str) -> Option<ImportState> {
    None
}

/// A file to open before waiting, so that the server indexes the whole workspace.
#[derive(Clone, Copy)]
struct OpenFirst<'a> {
    file: &'a str,
    language_id: &'a str,
}

/// Connect to the daemon, optionally open a file to trigger indexing, then
/// send `lsp-client/waitIdle` to block until the server is fully idle.
#[cfg(unix)]
fn wait_for_daemon_ready(
    socket: &str,
    wait_file: Option<OpenFirst<'_>>,
    verbosity: Verbosity,
    timeout: Option<Duration>,
) -> Result<WaitOutcome> {
    let max_wait = timeout.unwrap_or(Duration::from_secs(300));
    let transport = Transport::unix_socket(socket)?;
    transport.set_read_timeout(Some(max_wait));
    let mut session = LspSession::new(transport, verbosity, timeout);
    // No initialize needed — daemon has the cached result.
    if let Some(OpenFirst { file, language_id }) = wait_file {
        session.did_open(&canonical(file), language_id)?;
    }
    session.wait_idle_request(max_wait)
}

#[cfg(not(unix))]
fn wait_for_daemon_ready(
    _socket: &str,
    _wait_file: Option<OpenFirst<'_>>,
    _verbosity: Verbosity,
    _timeout: Option<Duration>,
) -> Result<WaitOutcome> {
    Err(NO_DAEMON.into())
}

/// Connect to the daemon socket and send the internal `lsp-client/stop`
/// notification to ask it to shut down gracefully.
#[cfg(unix)]
fn send_stop_to_daemon(socket_path: &str, verbosity: Verbosity) -> Result<()> {
    let mut stream = std::os::unix::net::UnixStream::connect(socket_path)?;
    // We bypass LspSession here and write a raw notification directly.
    protocol::write_message(&mut stream, &protocol::notification("lsp-client/stop", json!({})))?;
    if verbosity.is_verbose() {
        eprintln!("[DEBUG] sent stop notification to daemon");
    }
    Ok(())
}

#[cfg(not(unix))]
fn send_stop_to_daemon(_socket_path: &str, _verbosity: Verbosity) -> Result<()> {
    Err(NO_DAEMON.into())
}

// ---------------------------------------------------------------------------
// Utilities
// ---------------------------------------------------------------------------

/// A number of seconds, or a number with a unit: `10s`, `2m`, `1h`.
fn parse_duration(s: &str) -> std::result::Result<Duration, String> {
    for (unit, secs) in [('s', 1), ('m', 60), ('h', 3600)] {
        if let Some(n) = s.strip_suffix(unit) {
            let n: u64 = n.parse().map_err(|e: std::num::ParseIntError| e.to_string())?;
            return n.checked_mul(secs).map(Duration::from_secs).ok_or_else(|| format!("'{s}' is too long"));
        }
    }
    s.parse().map(Duration::from_secs).map_err(|_| format!("invalid duration '{s}': use e.g. 10s, 2m, 1h"))
}

fn format_uptime(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_have_a_unit_or_are_seconds() {
        for (text, secs) in [("90", 90), ("10s", 10), ("2m", 120), ("1h", 3600)] {
            assert_eq!(parse_duration(text), Ok(Duration::from_secs(secs)), "{text}");
        }
        for bad in ["", "m", "1d", "-1s", "9999999999999999999h", "999999999999999999h"] {
            assert!(parse_duration(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn positions_count_from_one() {
        let parse = |col| Cli::try_parse_from(["lsp-client", "query", "hover", "a.rs", "1", col]);
        assert!(parse("1").is_ok());
        assert!(parse("0").is_err());
    }
}
