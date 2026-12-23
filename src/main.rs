mod config;
mod daemon;
mod format;
mod position;
mod position_args;
mod servers;
mod session;
mod session_file;
mod transport;

use clap::{Parser, Subcommand};
use format::*;
use session::{DaemonStatus, IdleResult, LspSession, WaitOutcome};
use session_file::{unix_timestamp, SessionInfo};
use transport::Transport;

/// LSP client CLI — connects to a language server and queries it.
///
/// Place a `.lsp-client.toml` in your project root to set `server`,
/// `language-id`, and other defaults so you don't need to repeat flags.
/// Run `session start` once to launch a persistent daemon; subsequent calls
/// auto-connect without any extra flags.
#[derive(Parser)]
#[command(name = "lsp-client", version)]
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
    timeout: Option<std::time::Duration>,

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
    let expanded = position_args::expand(
        std::env::args().collect(),
        &flags,
        &|path| std::fs::read_to_string(path).ok(),
        &|path| std::path::Path::new(path).exists(),
    );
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
fn result_is_empty(resp: &serde_json::Value) -> bool {
    match resp.get("result") {
        None | Some(serde_json::Value::Null) => true,
        Some(serde_json::Value::Array(a)) => a.is_empty(),
        _ => false,
    }
}

/// After an empty answer to a position query, say on stderr what is at the
/// position (the answer itself and `--json` output stay as they are).
fn explain_empty(json: bool, resp: &serde_json::Value, file: &str, line: u32, col: u32) {
    if json || !result_is_empty(resp) {
        return;
    }
    if let Ok(text) = std::fs::read_to_string(file) {
        eprintln!("Note: {}", position::describe(&text, line, col));
    }
}

#[derive(Subcommand)]
enum QueryCommand {
    /// Get type/doc info at a position
    Hover {
        file: String,
        /// Line number (1-based)
        line: u32,
        /// Column number (1-based)
        col: u32,
    },
    /// Jump to definition
    Definition {
        file: String,
        line: u32,
        col: u32,
    },
    /// Find implementations of an interface, abstract member or open class
    Implementation {
        file: String,
        line: u32,
        col: u32,
    },
    /// Jump to the declaration of the symbol's type
    TypeDefinition {
        file: String,
        line: u32,
        col: u32,
    },
    /// List the callers of the function at a position
    IncomingCalls {
        file: String,
        line: u32,
        col: u32,
    },
    /// List the functions called by the function at a position
    OutgoingCalls {
        file: String,
        line: u32,
        col: u32,
    },
    /// Find all references
    References {
        file: String,
        line: u32,
        col: u32,
    },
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
    Completion {
        file: String,
        line: u32,
        col: u32,
    },
    /// Get function signature help at a position
    SignatureHelp {
        file: String,
        line: u32,
        col: u32,
    },
    /// Get available code actions at a position (quick fixes, refactors)
    CodeAction {
        file: String,
        line: u32,
        col: u32,
    },
    /// Rename a symbol across the workspace
    Rename {
        file: String,
        line: u32,
        col: u32,
        new_name: String,
    },
    /// Get semantic tokens for a file
    SemanticTokens { file: String },
    /// Get inlay hints for a file or line range
    InlayHints {
        file: String,
        /// First line to include hints for (1-based, default: 1)
        #[arg(long, default_value = "1")]
        start_line: u32,
        /// Last line to include hints for (1-based, default: end of file)
        #[arg(long)]
        end_line: Option<u32>,
    },
    /// Combined hover + definition + references + diagnostics for AI context
    Context {
        file: String,
        /// Line number (1-based)
        line: u32,
        /// Column number (1-based)
        col: u32,
    },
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
        wait_timeout: std::time::Duration,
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
    timeout: Option<std::time::Duration>,
}

fn build_effective_config(cli: &Cli) -> EffectiveConfig {
    let cwd = std::env::current_dir().unwrap().to_string_lossy().into_owned();
    let search_start = cli.root.as_deref().unwrap_or(&cwd);

    let (config_dir, file_config) = config::find_config(search_start)
        .map(|(path, cfg)| {
            let dir = path.parent().unwrap().to_string_lossy().into_owned();
            (Some(dir), cfg)
        })
        .unwrap_or((None, config::FileConfig::default()));

    // CLI > config file `root` field > directory containing config file > CWD
    let root = cli
        .root
        .clone()
        .or_else(|| file_config.root.clone())
        .or(config_dir)
        .unwrap_or(cwd);
    // Canonicalize so the CLI and the daemon always hash the same string.
    // Without this, symlinked paths (common with git worktrees) produce a
    // different hash than the canonical path the daemon stores, causing the
    // CLI to fail to find a running daemon.
    let root = std::fs::canonicalize(&root)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or(root);

    let timeout = cli.timeout.or_else(|| {
        file_config
            .timeout
            .as_deref()
            .and_then(|s| parse_duration(s).ok())
    });

    EffectiveConfig {
        root,
        server: cli.server.clone().or(file_config.server),
        language_id: cli.language_id.clone().or(file_config.language_id),
        no_server_stdio_flag: cli.no_server_stdio_flag
            || file_config.no_server_stdio_flag.unwrap_or(false),
        build_tool: cli.build_tool.clone().or(file_config.build_tool),
        initialization_options: file_config
            .initialization_options
            .and_then(|v| serde_json::to_value(v).ok()),
        server_profile: cli.server_profile.clone().or(file_config.server_profile),
        timeout,
    }
}

fn main() {
    let cli = parse_cli();
    let effective = build_effective_config(&cli);
    let root = &effective.root;
    if let Some(name) = &effective.server_profile
        && let Err(e) = servers::select(Some(name), None)
    {
        eprintln!("Error: {e}");
        std::process::exit(2);
    }

    // ---- Session management commands (no LSP session needed) ---------------

    if let Command::Session { command } = &cli.command {
        match command {
            SessionCommand::Start { idle_timeout, wait, wait_file } => {
                // One daemon per workspace: one that runs, or is still starting, is
                // used rather than started again next to it.
                let started = match SessionInfo::load(root).filter(|i| i.is_alive()) {
                    Some(info) if info.initialized => {
                        eprintln!("lsp-client daemon already running for {root} (PID {})", info.pid);
                        Ok(())
                    }
                    Some(info) => {
                        eprintln!("lsp-client daemon is already starting for {root} (PID {}); waiting for it", info.pid);
                        wait_for_starting_daemon(root, effective.timeout).map(|_| eprintln!("lsp-client daemon started for {root}")).map_err(Into::into)
                    }
                    None => start_daemon(&effective, cli.verbose, *idle_timeout).map(|()| eprintln!("lsp-client daemon started for {root}")),
                };
                if let Err(e) = started {
                    eprintln!("Error: {e}");
                    std::process::exit(1);
                }
                if *wait
                    && let Some(info) = SessionInfo::load(root) {
                        let lang = effective
                            .language_id
                            .as_deref()
                            .unwrap_or(&info.language_id);
                        // The daemon keeps running either way; the exit code
                        // matches `session wait-ready` (2 = timed out,
                        // 3 = project import failed).
                        match wait_for_daemon_ready(
                            &info.socket,
                            wait_file.as_deref(),
                            lang,
                            cli.verbose,
                            effective.timeout,
                        ) {
                            Err(e) => {
                                eprintln!("Warning: wait-for-idle failed: {e}");
                                std::process::exit(2);
                            }
                            Ok(outcome) if !outcome.idle => {
                                outcome.print_notes();
                                eprintln!("Warning: server still busy (indexing not finished) for {root}");
                                std::process::exit(2);
                            }
                            Ok(outcome) if !outcome.import_failures.is_empty() => {
                                outcome.print_notes();
                                outcome.warn_import_failures();
                                std::process::exit(3);
                            }
                            Ok(outcome) => {
                                outcome.print_notes();
                                eprintln!("lsp-client daemon ready (indexing complete) for {root}");
                            }
                        }
                    }
                return;
            }
            SessionCommand::Status => {
                match SessionInfo::load(root) {
                    Some(info) if info.is_alive() && !info.initialized => {
                        let uptime =
                            format_uptime(unix_timestamp().saturating_sub(info.started_at));
                        if cli.json {
                            println!(
                                "{}",
                                serde_json::json!({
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
                        } else {
                            println!("status:      starting (the server has not answered initialize yet)");
                            println!("pid:         {}", info.pid);
                            if let Some(server) = info.server_pid {
                                println!("server pid:  {server}");
                            }
                            println!("server:      {}", info.server);
                            println!("language_id: {}", info.language_id);
                            println!("uptime:      {uptime}");
                            if let Some(stderr) = &info.server_stderr {
                                println!("stderr:      {stderr}");
                            }
                        }
                    }
                    Some(info) if info.is_alive() => {
                        let uptime =
                            format_uptime(unix_timestamp().saturating_sub(info.started_at));
                        let daemon = fetch_daemon_status(&info.socket);
                        if cli.json {
                            println!(
                                "{}",
                                serde_json::json!({
                                    "status":      "running",
                                    "pid":         info.pid,
                                    "socket":      info.socket,
                                    "server":      info.server,
                                    "language_id": info.language_id,
                                    "workspace":   info.workspace,
                                    "uptime":      uptime,
                                    "server_log":  info.server_log,
                                    "server_stderr": info.server_stderr,
                                    "import": daemon.as_ref().map(|d| serde_json::json!({
                                        "state":    d.import_state,
                                        "problems": d.import_problems,
                                    })),
                                    "profile":     info.profile,
                                    "version":     info.version,
                                    "build":       info.build,
                                })
                            );
                        } else {
                            println!("status:      running");
                            println!("pid:         {}", info.pid);
                            println!("socket:      {}", info.socket);
                            println!("server:      {}", info.server);
                            println!("language_id: {}", info.language_id);
                            println!("uptime:      {uptime}");
                            if !info.profile.is_empty() {
                                println!("profile:     {}", info.profile);
                            }
                            println!(
                                "version:     {}",
                                if info.version.is_empty() { "unknown (older than this feature)" } else { &info.version }
                            );
                            if let Some(w) = info.version_mismatch_warning() {
                                eprintln!("{w}");
                            }
                            if let Some(log) = &info.server_log {
                                println!("server log:  {log}");
                            } else if let Some(stderr) = &info.server_stderr {
                                println!("stderr:      {stderr}");
                            }
                            match &daemon {
                                Some(d) => {
                                    let label = match d.import_state.as_str() {
                                        "none" => "n/a (the server does not report project imports)",
                                        other => other,
                                    };
                                    println!("import:      {label}");
                                    for p in &d.import_problems {
                                        println!("             {p}");
                                    }
                                }
                                None => println!("import:      unknown (the daemon did not answer)"),
                            }
                        }
                    }
                    Some(info) => {
                        if cli.json {
                            println!(
                                "{}",
                                serde_json::json!({"status": "dead", "server_log": info.server_log})
                            );
                        } else {
                            eprintln!("status:      dead (stale session)");
                            if let Some(log) = &info.server_log {
                                eprintln!("server log:  {log}");
                            }
                        }
                        std::process::exit(1);
                    }
                    None => {
                        if cli.json {
                            println!("{}", serde_json::json!({"status": "not running"}));
                        } else {
                            eprintln!("status:      not running");
                        }
                        std::process::exit(1);
                    }
                }
                return;
            }
            SessionCommand::Stop => {
                match SessionInfo::load(root) {
                    // Still starting: there is no socket to ask it on, so stop the
                    // server (the daemon then fails its start and cleans up) and the
                    // daemon itself.
                    Some(info) if info.is_alive() && !info.initialized => {
                        eprintln!("Stopping lsp-client daemon (PID {}), which is still starting...", info.pid);
                        if let Some(server) = info.server_pid {
                            kill_process(server);
                        }
                        kill_process(info.pid);
                        let deadline =
                            std::time::Instant::now() + std::time::Duration::from_secs(10);
                        while info.is_alive() && std::time::Instant::now() < deadline {
                            std::thread::sleep(std::time::Duration::from_millis(200));
                        }
                        SessionInfo::delete(root);
                        eprintln!("Done.");
                    }
                    Some(info) if info.is_alive() => {
                        eprintln!("Stopping lsp-client daemon (PID {})...", info.pid);
                        // Ask the daemon to stop cleanly via its control message.
                        // Fall back to SIGTERM if we can't connect.
                        if send_stop_to_daemon(&info.socket, cli.verbose).is_err() {
                            let _ = std::process::Command::new("kill")
                                .arg(info.pid.to_string())
                                .status();
                        }
                        // Wait for session file to disappear (daemon cleaned up).
                        let deadline =
                            std::time::Instant::now() + std::time::Duration::from_secs(10);
                        while session_file::session_path(root).exists() {
                            if std::time::Instant::now() >= deadline {
                                break;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(200));
                        }
                        // If still there, remove it ourselves.
                        SessionInfo::delete(root);
                        eprintln!("Done.");
                    }
                    Some(_) => {
                        SessionInfo::delete(root);
                        eprintln!("Removed stale session for {root}.");
                    }
                    None => {
                        eprintln!("No active daemon session for {root}.");
                    }
                }
                return;
            }
            SessionCommand::DaemonRun { idle_timeout } => {
                let server_args: &[&str] =
                    if effective.no_server_stdio_flag { &[] } else { &["--stdio"] };
                let server = effective.server.as_deref().unwrap_or_else(|| {
                    eprintln!("Error: --server is required");
                    std::process::exit(1);
                });
                let language_id = effective.language_id.as_deref().unwrap_or_else(|| {
                    eprintln!("Error: --language-id is required");
                    std::process::exit(1);
                });
                if let Err(e) = daemon::run_daemon(
                    root,
                    server,
                    server_args,
                    *idle_timeout,
                    cli.verbose,
                    language_id,
                    daemon::DaemonOptions {
                        build_tool: effective.build_tool.clone(),
                        initialization_options: effective.initialization_options.clone(),
                        profile: effective.server_profile.clone(),
                    },
                ) {
                    eprintln!("daemon error: {e}");
                    // For `session start`, which does not see this stderr without --verbose.
                    let _ = std::fs::write(session_file::startup_error_path(root), e.to_string());
                    // A start that failed leaves neither its "starting" session file
                    // nor its server behind (the server may not exit by itself).
                    if let Some(info) = SessionInfo::load(root).filter(|i| i.pid == std::process::id()) {
                        if let Some(server) = info.server_pid {
                            kill_process(server);
                        }
                        SessionInfo::delete(root);
                    }
                    std::process::exit(1);
                }
                return;
            }
            SessionCommand::Log { lines } => {
                // The server's own log if it announced one; else its stderr, which
                // the daemon keeps after the server died, even once the daemon is gone.
                let info = SessionInfo::load(root);
                let log = info.as_ref().and_then(|i| i.server_log.clone()).or_else(|| {
                    info.as_ref().and_then(|i| i.server_stderr.clone()).or_else(|| {
                        let path = session_file::stderr_path(root);
                        path.exists().then(|| path.to_string_lossy().into_owned())
                    })
                });
                match log {
                    Some(path) => match tail_lines(&path, *lines) {
                        Ok(text) => print!("{text}"),
                        Err(e) => {
                            eprintln!("Cannot read the server log {path}: {e}");
                            std::process::exit(1);
                        }
                    },
                    None => {
                        eprintln!(
                            "No server log known for {root}: no daemon is running, and no server output was kept."
                        );
                        std::process::exit(1);
                    }
                }
                return;
            }
            SessionCommand::WaitReady { .. } => {} // handled below via LSP session
        }
    }

    // ---- Build transport ----------------------------------------------------

    // Load session info once — used for both auto-detect and language_id fallback.
    let session_info = SessionInfo::load(root);

    // `capabilities --server <bin>` means "query this specific server directly" —
    // bypass any running daemon so we don't return a different server's capabilities.
    let caps_direct =
        matches!(cli.command, Command::Capabilities) && effective.server.is_some();

    // Use daemon if:
    //   - explicitly requested (--daemon / deprecated --stdio)
    //   - a live daemon is already running for this root
    //   - a server binary is configured (auto-start)
    // …but not when we're doing a direct capabilities probe or --tcp is set.
    let use_daemon = !caps_direct
        && !cli.tcp
        && (cli.daemon
            || cli.stdio
            || session_info.as_ref().map(|i| i.is_alive()).unwrap_or(false)
            || effective.server.is_some());

    if use_daemon
        && let Some(info) = session_info.as_ref().filter(|i| i.is_alive())
        && let Some(warning) = info.version_mismatch_warning()
    {
        eprintln!("{warning}");
    }

    let transport = if use_daemon {
        connect_or_start_daemon(&effective, cli.verbose, 300)
    } else if caps_direct {
        // Spawn the server directly over stdio for capabilities introspection.
        let server_bin = effective.server.as_deref().unwrap_or_else(|| {
            eprintln!("Error: --server is required for capabilities probing");
            std::process::exit(1);
        });
        let args: &[&str] = if effective.no_server_stdio_flag { &[] } else { &["--stdio"] };
        Transport::stdio(server_bin, args)
    } else {
        // --tcp mode: connect directly over TCP, bypassing the daemon.
        // server_bin is optional — if provided and connection is refused, auto-starts the server.
        // The server is not running yet, so there is no `serverInfo` to pick its profile from:
        // the profile asked for, or else the server's binary name, says how to start it.
        let autostart = match effective.server.as_deref() {
            Some(bin) => servers::for_binary(effective.server_profile.as_deref(), bin)
                .map(|profile| Some(transport::AutoStart { bin, args: profile.tcp_start_args(&cli.host, cli.port) }))
                .map_err(Box::<dyn std::error::Error>::from),
            None => Ok(None),
        };
        autostart.and_then(|a| Transport::tcp_with_autostart(&cli.host, cli.port, a, cli.verbose))
    };

    let transport = match transport {
        Ok(t) => t,
        Err(e) => {
            eprintln!("Error: {e}");
            std::process::exit(1);
        }
    };

    if let Some(dur) = effective.timeout {
        transport.set_read_timeout(Some(dur));
    }

    // Resolve language ID: explicit flag > session file > error.
    // WaitReady does not open files, so it doesn't require a language ID.
    let effective_language_id: String = effective
        .language_id
        .clone()
        .or_else(|| {
            session_info
                .as_ref()
                .map(|i| i.language_id.clone())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| {
            if matches!(
                cli.command,
                Command::Session { command: SessionCommand::WaitReady { .. } }
            ) {
                String::new()
            } else {
                eprintln!(
                    "Error: --language-id is required (or start a daemon first with --language-id)"
                );
                std::process::exit(1);
            }
        });

    let mut session = LspSession::new(transport, cli.verbose, effective.timeout);
    session.set_initialization_options(effective.initialization_options.clone());

    // --wait-for-index: use a longer timeout in direct TCP mode; in daemon mode
    // we send lsp-client/waitIdle after did_open (below).
    let did_open_timeout = if cli.wait_for_index && !use_daemon {
        Some(std::time::Duration::from_secs(300))
    } else {
        effective.timeout
    };

    let result: Result<(), Box<dyn std::error::Error>> = (|| {
        // In daemon mode (not Capabilities): skip initialize — the daemon has
        // the cached result and re-sending it wastes a round trip.
        let init_resp = if use_daemon && !matches!(cli.command, Command::Capabilities) {
            serde_json::Value::Null
        } else {
            session.initialize(root)?
        };

        // What to tidy in the answers depends on the server: see `servers`.
        let profile = output_profile(effective.server_profile.as_deref(), use_daemon, root, &init_resp);

        // WaitReady: send lsp-client/waitIdle and exit.
        if let Command::Session { command: SessionCommand::WaitReady { wait_timeout } } =
            &cli.command
        {
            if use_daemon {
                let outcome = session.wait_idle_request(*wait_timeout)?;
                outcome.print_notes();
                if !outcome.idle {
                    eprintln!("Timed out waiting for server to become idle.");
                    std::process::exit(2);
                }
                if !outcome.import_failures.is_empty() {
                    outcome.warn_import_failures();
                    std::process::exit(3);
                }
            } else {
                session.wait_for_index(*wait_timeout);
                if matches!(session.last_idle_result, Some(IdleResult::TimedOut)) {
                    eprintln!("Timed out waiting for server to become idle.");
                    std::process::exit(2);
                }
            }
            return Ok(());
        }

        let needs_open = !matches!(
            cli.command,
            Command::Query { command: QueryCommand::WorkspaceSymbols { file: None, .. } }
                | Command::Capabilities
                | Command::Session { command: SessionCommand::WaitReady { .. } }
        );

        if needs_open {
            let file = match &cli.command {
                Command::Query { command } => match command {
                    QueryCommand::Hover { file, .. }
                    | QueryCommand::Definition { file, .. }
                    | QueryCommand::Implementation { file, .. }
                    | QueryCommand::TypeDefinition { file, .. }
                    | QueryCommand::IncomingCalls { file, .. }
                    | QueryCommand::OutgoingCalls { file, .. }
                    | QueryCommand::References { file, .. }
                    | QueryCommand::Symbols { file }
                    | QueryCommand::Diagnostics { file, .. }
                    | QueryCommand::Completion { file, .. }
                    | QueryCommand::SignatureHelp { file, .. }
                    | QueryCommand::CodeAction { file, .. }
                    | QueryCommand::Rename { file, .. }
                    | QueryCommand::SemanticTokens { file }
                    | QueryCommand::InlayHints { file, .. }
                    | QueryCommand::Context { file, .. } => file.clone(),
                    QueryCommand::WorkspaceSymbols { file: Some(f), .. } => f.clone(),
                    QueryCommand::WorkspaceSymbols { file: None, .. } => unreachable!(),
                },
                _ => unreachable!(),
            };
            let abs = abs_path(&file);
            // Temporarily override timeout for did_open if --wait-for-index is set.
            let saved_timeout = session.timeout;
            session.timeout = did_open_timeout;
            session.ensure_current(&abs, &effective_language_id)?;
            session.timeout = saved_timeout;
            // wait_for_idle (called inside did_open) sets transport timeout to
            // session.timeout; restore to the original configured value.
            if cli.wait_for_index && !use_daemon {
                session.transport.set_read_timeout(saved_timeout);
            }

            // In daemon mode with --wait-for-index: send waitIdle so the daemon
            // blocks until fully indexed before we query.
            if cli.wait_for_index && use_daemon {
                let wait_dur =
                    effective.timeout.unwrap_or(std::time::Duration::from_secs(300));
                let outcome = session.wait_idle_request(wait_dur)?;
                if !outcome.idle && cli.verbose {
                    eprintln!("[DEBUG] server still busy after {wait_dur:?}; querying anyway");
                }
                // Restore the configured timeout for subsequent queries.
                session.transport.set_read_timeout(effective.timeout);
            }
        }

        match &cli.command {
            Command::Query { command } => match command {
                QueryCommand::Hover { file, line, col } => {
                    let abs = abs_path(file);
                    let resp = session.hover(&abs, line - 1, col - 1)?;
                    if cli.json { print_json(&resp) } else { println!("{}", format_hover(&resp, &*profile)) }
                    explain_empty(cli.json, &resp, &abs, *line, *col);
                }
                QueryCommand::Definition { file, line, col } => {
                    let abs = abs_path(file);
                    let resp = session.definition(&abs, line - 1, col - 1)?;
                    if cli.json { print_json(&resp) } else { println!("{}", format_definition(&resp)) }
                    explain_empty(cli.json, &resp, &abs, *line, *col);
                }
                QueryCommand::Implementation { file, line, col } => {
                    let abs = abs_path(file);
                    let resp = session.implementation(&abs, line - 1, col - 1)?;
                    if cli.json { print_json(&resp) } else { println!("{}", format_locations(&resp, "No implementations found.")) }
                    explain_empty(cli.json, &resp, &abs, *line, *col);
                }
                QueryCommand::TypeDefinition { file, line, col } => {
                    let abs = abs_path(file);
                    let resp = session.type_definition(&abs, line - 1, col - 1)?;
                    if cli.json { print_json(&resp) } else { println!("{}", format_locations(&resp, "No type definition found.")) }
                    explain_empty(cli.json, &resp, &abs, *line, *col);
                }
                QueryCommand::IncomingCalls { file, line, col } => {
                    let abs = abs_path(file);
                    let resp = session.calls(&abs, line - 1, col - 1, crate::session::CallDirection::Incoming)?;
                    if cli.json { print_json(&resp) } else { println!("{}", format_calls(&resp, crate::session::CallDirection::Incoming)) }
                }
                QueryCommand::OutgoingCalls { file, line, col } => {
                    let abs = abs_path(file);
                    let resp = session.calls(&abs, line - 1, col - 1, crate::session::CallDirection::Outgoing)?;
                    if cli.json { print_json(&resp) } else { println!("{}", format_calls(&resp, crate::session::CallDirection::Outgoing)) }
                }
                QueryCommand::References { file, line, col } => {
                    let abs = abs_path(file);
                    let resp = session.references(&abs, line - 1, col - 1)?;
                    let is_empty =
                        resp["result"].as_array().map(|a| a.is_empty()).unwrap_or(true);
                    // If empty and we know the server was still indexing, signal that
                    // rather than silently returning nothing.
                    if is_empty
                        && !use_daemon
                        && matches!(session.last_idle_result, Some(IdleResult::TimedOut))
                    {
                        if cli.json {
                            println!(
                                "{}",
                                serde_json::json!({"ok": false, "error": "server not ready", "indexing": true})
                            );
                        } else {
                            eprintln!(
                                "server not ready: still indexing (use --wait-for-index to wait)"
                            );
                        }
                        std::process::exit(2);
                    }
                    if cli.json { print_json(&resp) } else { println!("{}", format_references(&resp)) }
                }
                QueryCommand::Symbols { file } => {
                    let abs = abs_path(file);
                    let resp = session.document_symbols(&abs)?;
                    if cli.json { print_json(&resp) } else { println!("{}", format_symbols(&resp)) }
                }
                QueryCommand::WorkspaceSymbols { query, retries, .. } => {
                    let mut resp = session.workspace_symbols(query)?;
                    for _ in 0..*retries {
                        let is_empty =
                            resp["result"].as_array().map(|a| a.is_empty()).unwrap_or(true);
                        if !is_empty {
                            break;
                        }
                        if cli.verbose {
                            eprintln!("[DEBUG] empty result, retrying...");
                        }
                        std::thread::sleep(std::time::Duration::from_secs(1));
                        resp = session.workspace_symbols(query)?;
                    }
                    if cli.json {
                        print_json(&resp)
                    } else {
                        println!("{}", format_workspace_symbols(&resp, &*profile))
                    }
                }
                QueryCommand::Diagnostics { file, all } => {
                    let abs = abs_path(file);
                    let resp = session.diagnostics(&abs)?;
                    if cli.json {
                        print_json(&resp)
                    } else {
                        let source = std::fs::read_to_string(&abs).ok();
                        println!("{}", format_diagnostics(&resp, source.as_deref(), *all, &*profile))
                    }
                    // What a known error means with this server (kotlin-lsp: missing
                    // generated sources). On stderr, so the answer is unchanged.
                    for note in profile.diagnostics_notes(&diagnostic_items(&resp)) {
                        eprintln!("Note: {note}");
                    }
                }
                QueryCommand::Completion { file, line, col } => {
                    let abs = abs_path(file);
                    let resp = session.completion(&abs, line - 1, col - 1)?;
                    if cli.json { print_json(&resp) } else { println!("{}", format_completion(&resp)) }
                }
                QueryCommand::SignatureHelp { file, line, col } => {
                    let abs = abs_path(file);
                    let resp = session.signature_help(&abs, line - 1, col - 1)?;
                    if cli.json {
                        print_json(&resp)
                    } else {
                        println!("{}", format_signature_help(&resp))
                    }
                }
                QueryCommand::CodeAction { file, line, col } => {
                    let abs = abs_path(file);
                    let resp = session.code_action(&abs, line - 1, col - 1)?;
                    if cli.json {
                        print_json(&resp)
                    } else {
                        println!("{}", format_code_actions(&resp))
                    }
                }
                QueryCommand::Rename { file, line, col, new_name } => {
                    let abs = abs_path(file);
                    let resp = session.rename(&abs, line - 1, col - 1, new_name)?;
                    if cli.json { print_json(&resp) } else { println!("{}", format_rename(&resp)) }
                }
                QueryCommand::SemanticTokens { file } => {
                    let abs = abs_path(file);
                    let resp = session.semantic_tokens(&abs)?;
                    if cli.json {
                        print_json(&resp)
                    } else {
                        // The token legend is in the server's capabilities.  In daemon
                        // mode `initialize` was skipped above, so ask the daemon for
                        // the cached answer.
                        let caps = if init_resp.is_null() {
                            session.initialize(root)?["result"]["capabilities"].clone()
                        } else {
                            init_resp["result"]["capabilities"].clone()
                        };
                        println!("{}", format_semantic_tokens(&resp, &caps))
                    }
                }
                QueryCommand::InlayHints { file, start_line, end_line } => {
                    let abs = abs_path(file);
                    let end = end_line.unwrap_or_else(|| {
                        std::fs::read_to_string(&abs)
                            .map(|s| s.lines().count() as u32)
                            .unwrap_or(u32::MAX / 2)
                    });
                    let resp = session.inlay_hints(&abs, start_line - 1, end)?;
                    if cli.json {
                        print_json(&resp)
                    } else {
                        println!("{}", format_inlay_hints(&resp))
                    }
                }
                QueryCommand::Context { file, line, col } => {
                    let abs = abs_path(file);
                    let line0 = line - 1;
                    let col0 = col - 1;
                    let hover = session.hover(&abs, line0, col0).unwrap_or(serde_json::Value::Null);
                    let def = session.definition(&abs, line0, col0).unwrap_or(serde_json::Value::Null);
                    let refs = session.references(&abs, line0, col0).unwrap_or(serde_json::Value::Null);
                    let diag = session.diagnostics(&abs).unwrap_or(serde_json::Value::Null);
                    if cli.json {
                        println!("{}", serde_json::json!({
                            "hover": hover,
                            "definition": def,
                            "references": refs,
                            "diagnostics": diag,
                        }));
                    } else {
                        let source = std::fs::read_to_string(&abs).ok();
                        print!("{}", format_context(&hover, &def, &refs, &diag, source.as_deref(), &*profile));
                    }
                }
            },
            Command::Capabilities => {
                let caps = &init_resp["result"]["capabilities"];
                if cli.json {
                    print_json(&init_resp)
                } else {
                    println!("{}", format_capabilities(caps))
                }
            }
            Command::Session { .. } => unreachable!(),
        }

        Ok(())
    })();

    // After a query against a daemon, say so if the project was not imported (or is
    // still being imported): an empty answer then does not mean there is nothing to
    // find.  On stderr, so the answer on stdout (and `--json`) is unchanged.
    if use_daemon && result.is_ok() && matches!(cli.command, Command::Query { .. }) {
        session.transport.set_read_timeout(Some(std::time::Duration::from_secs(5)));
        if let Some(status) = session.daemon_status() {
            for warning in status.query_warnings() {
                eprintln!("{warning}");
            }
        }
    }

    // In daemon mode: just drop the session (EOF → daemon loops back to accept).
    // In direct mode: send shutdown + exit cleanly.
    if !use_daemon {
        session.shutdown();
    }

    if let Err(e) = result {
        if cli.json {
            println!("{{\"ok\":false,\"error\":{}}}", serde_json::json!(e.to_string()));
        } else {
            eprintln!("LSP error: {e}");
        }
        std::process::exit(1);
    }
}

// ---------------------------------------------------------------------------
// Daemon helpers
// ---------------------------------------------------------------------------

/// Connect to an existing daemon for `root`, or auto-start one if none is
/// running.  Falls back to a direct stdio spawn if starting the daemon fails
/// (e.g., on non-Unix platforms).
#[cfg(unix)]
fn connect_or_start_daemon(
    effective: &EffectiveConfig,
    verbose: bool,
    idle_timeout: u64,
) -> transport::Result<Transport> {
    let root = &effective.root;
    // Try an existing live session first.
    if let Some(info) = SessionInfo::load(root) {
        if info.is_alive() && !info.initialized {
            if verbose {
                eprintln!("[DEBUG] waiting for the daemon that is starting (PID {})", info.pid);
            }
            let info = wait_for_starting_daemon(root, effective.timeout)?;
            return Transport::unix_socket(&info.socket);
        }
        if info.is_alive() {
            if verbose {
                eprintln!("[DEBUG] connecting to daemon at {}", info.socket);
            }
            return Transport::unix_socket(&info.socket);
        }
        // Stale entry — clean up and fall through to auto-start.
        if verbose {
            eprintln!("[DEBUG] removing stale daemon session");
        }
        SessionInfo::delete(root);
    }

    // Auto-start a new daemon and wait for it to signal readiness.
    if verbose {
        eprintln!("[DEBUG] auto-starting daemon for {root}");
    }
    start_daemon(effective, verbose, idle_timeout)
        .map_err(|e| format!("failed to start daemon: {e}"))?;

    match SessionInfo::load(root) {
        Some(info) => Transport::unix_socket(&info.socket),
        None => Err("daemon started but session file not found".into()),
    }
}

#[cfg(not(unix))]
fn connect_or_start_daemon(
    effective: &EffectiveConfig,
    _verbose: bool,
    _idle_timeout: u64,
) -> transport::Result<Transport> {
    let server = effective.server.as_deref().ok_or("--server is required")?;
    let args: &[&str] = if effective.no_server_stdio_flag { &[] } else { &["--stdio"] };
    Transport::stdio(server, args)
}

/// Spawn `lsp-client session daemon-run` as a background process and block
/// until the session file appears (daemon has finished initialising), or the
/// configured `--timeout` (at least 30 s) elapses.  JVM-based servers such as
/// kotlin-lsp can take longer than 30 s just to answer `initialize` on a large
/// Gradle/Android workspace.
fn start_daemon(
    effective: &EffectiveConfig,
    verbose: bool,
    idle_timeout: u64,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::process::Stdio;

    let server = effective
        .server
        .as_deref()
        .ok_or("--server is required to start a daemon")?;
    let language_id = effective
        .language_id
        .as_deref()
        .ok_or("--language-id is required to start a daemon")?;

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
    if verbose {
        cmd.arg("--verbose");
    }
    cmd.arg("session");
    cmd.arg("daemon-run");
    cmd.arg("--idle-timeout").arg(idle_timeout.to_string());

    // Daemon's stdin/stdout are irrelevant; stderr visible only in verbose mode.
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::null());
    cmd.stderr(if verbose { Stdio::inherit() } else { Stdio::null() });

    // A reason left by an earlier daemon that failed is not this one's.
    let startup_error = session_file::startup_error_path(&effective.root);
    let _ = std::fs::remove_file(&startup_error);
    let mut child = cmd.spawn()?;

    // Poll for the session file to appear — this means the daemon has
    // successfully initialised the LSP server and is ready to accept clients.
    let root = &effective.root;
    let max_wait = effective
        .timeout
        .unwrap_or_default()
        .max(std::time::Duration::from_secs(30));
    let deadline = std::time::Instant::now() + max_wait;
    loop {
        if SessionInfo::load(root).map(|i| i.initialized).unwrap_or(false) {
            return Ok(());
        }
        // A daemon that has exited (typically because the language server failed to
        // start) will never become ready: say so now rather than after `max_wait`,
        // which follows `--timeout` and can be minutes.
        if let Some(status) = child.try_wait()? {
            // The daemon's own reason, when it gave one: then there is no need to guess.
            let mut msg = match std::fs::read_to_string(&startup_error) {
                Ok(reason) if !reason.trim().is_empty() => {
                    let _ = std::fs::remove_file(&startup_error);
                    format!(
                        "the daemon could not start: {} (use '{} --verbose session start' to see the server's output)",
                        reason.trim(),
                        exe.display()
                    )
                }
                _ => format!(
                    "the daemon exited ({status}) before it was ready; the language server probably failed to start (check that '{server}' runs, or use '{} --verbose session start' to see its output)",
                    exe.display()
                ),
            };
            // Without --verbose the daemon kept the server's stderr: show its end.
            let stderr = session_file::stderr_path(root);
            if let Ok(text) = tail_lines(&stderr.to_string_lossy(), 20)
                && !text.trim().is_empty()
            {
                msg.push_str(&format!(
                    "\nThe server's last output (all of it: `lsp-client session log`, or {}):\n{}",
                    stderr.display(),
                    text.trim_end()
                ));
            }
            return Err(msg.into());
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!(
                "daemon did not become ready within {max_wait:?} (raise --timeout, or check '{} --verbose session start')",
                exe.display()
            )
            .into());
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

/// The server profile for tidying answers. With a daemon it is the one the daemon runs
/// with (stored in the session file); without one, it is chosen from the server's own
/// `initialize` answer, as the daemon does.
fn output_profile(
    requested: Option<&str>,
    use_daemon: bool,
    root: &str,
    init_resp: &serde_json::Value,
) -> Box<dyn servers::ServerProfile> {
    if use_daemon
        && let Some(info) = SessionInfo::load(root)
        && let Some(profile) = servers::by_name(&info.profile)
    {
        return profile;
    }
    let server_name = init_resp["result"]["serverInfo"]["name"].as_str();
    servers::select(requested, server_name).unwrap_or_else(|_| servers::generic())
}

/// The last `n` lines of the file at `path`, reading only its end.
fn tail_lines(path: &str, n: usize) -> std::io::Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    let window = 256 * 1024;
    file.seek(SeekFrom::Start(len.saturating_sub(window)))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<&str> = text.lines().collect();
    // If we started mid-file, the first line is probably cut off.
    if len > window && !lines.is_empty() {
        lines.remove(0);
    }
    let start = lines.len().saturating_sub(n);
    Ok(lines[start..].iter().map(|l| format!("{l}\n")).collect())
}

/// Ask the daemon at `socket` for its project import state, waiting a few
/// seconds at most (it answers between clients, so a busy daemon may not).
#[cfg(unix)]
fn fetch_daemon_status(socket: &str) -> Option<DaemonStatus> {
    let transport = Transport::unix_socket(socket).ok()?;
    transport.set_read_timeout(Some(std::time::Duration::from_secs(5)));
    LspSession::new(transport, false, None).daemon_status()
}

#[cfg(not(unix))]
fn fetch_daemon_status(_socket: &str) -> Option<DaemonStatus> {
    None
}

/// Connect to the daemon, optionally open a file to trigger indexing, then
/// send `lsp-client/waitIdle` to block until the server is fully idle.
#[cfg(unix)]
fn wait_for_daemon_ready(
    socket: &str,
    wait_file: Option<&str>,
    language_id: &str,
    verbose: bool,
    timeout: Option<std::time::Duration>,
) -> Result<WaitOutcome, Box<dyn std::error::Error>> {
    let max_wait = timeout.unwrap_or(std::time::Duration::from_secs(300));
    let transport = Transport::unix_socket(socket)?;
    transport.set_read_timeout(Some(max_wait));
    let mut session = LspSession::new(transport, verbose, timeout);
    // No initialize needed — daemon has the cached result.
    if let Some(f) = wait_file {
        let abs = abs_path(f);
        session.did_open(&abs, language_id)?;
    }
    session.wait_idle_request(max_wait)
}

#[cfg(not(unix))]
fn wait_for_daemon_ready(
    _socket: &str,
    _wait_file: Option<&str>,
    _language_id: &str,
    _verbose: bool,
    _timeout: Option<std::time::Duration>,
) -> Result<WaitOutcome, Box<dyn std::error::Error>> {
    Err("Unix sockets not available on this platform".into())
}

/// Connect to the daemon socket and send the internal `lsp-client/stop`
/// notification to ask it to shut down gracefully.
#[cfg(unix)]
fn send_stop_to_daemon(
    socket_path: &str,
    verbose: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::io::Write;
    use std::os::unix::net::UnixStream;

    let mut stream = UnixStream::connect(socket_path)?;
    // We bypass LspSession here and write a raw notification directly.
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "method":  "lsp-client/stop",
        "params":  {},
    })
    .to_string();
    write!(stream, "Content-Length: {}\r\n\r\n", body.len())?;
    stream.write_all(body.as_bytes())?;
    stream.flush()?;
    if verbose {
        eprintln!("[DEBUG] sent stop notification to daemon");
    }
    Ok(())
}

#[cfg(not(unix))]
fn send_stop_to_daemon(_: &str, _: bool) -> Result<(), Box<dyn std::error::Error>> {
    Err("Unix sockets not available on this platform".into())
}

/// Send SIGTERM to `pid`; it is fine if the process is already gone.
fn kill_process(pid: u32) {
    let _ = std::process::Command::new("kill")
        .arg(pid.to_string())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// Wait for the daemon that is starting for `root` (its session file says
/// `initialized: false`) to become ready, for at least 30 s or `timeout`, as
/// `start_daemon` waits for the daemon it starts. Its session info once it is.
fn wait_for_starting_daemon(
    root: &str,
    timeout: Option<std::time::Duration>,
) -> Result<SessionInfo, String> {
    let max_wait = timeout.unwrap_or_default().max(std::time::Duration::from_secs(30));
    let deadline = std::time::Instant::now() + max_wait;
    loop {
        match SessionInfo::load(root) {
            Some(info) if info.initialized => return Ok(info),
            Some(info) if info.is_alive() => {}
            _ => {
                return Err(format!(
                    "the daemon that was starting for {root} stopped before it was ready (`lsp-client session log` may say why)"
                ));
            }
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!(
                "the daemon for {root} is still starting after {max_wait:?} (raise --timeout, or check `lsp-client session status`)"
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

// ---------------------------------------------------------------------------
// Utilities
// ---------------------------------------------------------------------------

fn abs_path(file: &str) -> String {
    std::fs::canonicalize(file)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| file.to_owned())
}

fn parse_duration(s: &str) -> Result<std::time::Duration, String> {
    if let Some(n) = s.strip_suffix('s') {
        n.parse::<u64>().map(std::time::Duration::from_secs).map_err(|e| e.to_string())
    } else if let Some(n) = s.strip_suffix('m') {
        n.parse::<u64>()
            .map(|m| std::time::Duration::from_secs(m * 60))
            .map_err(|e| e.to_string())
    } else if let Some(n) = s.strip_suffix('h') {
        n.parse::<u64>()
            .map(|h| std::time::Duration::from_secs(h * 3600))
            .map_err(|e| e.to_string())
    } else {
        s.parse::<u64>()
            .map(std::time::Duration::from_secs)
            .map_err(|_| format!("invalid duration '{s}': use e.g. 10s, 2m, 1h"))
    }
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

fn print_json(resp: &serde_json::Value) {
    let out = serde_json::json!({
        "ok":     resp.get("error").is_none(),
        "result": resp.get("result"),
        "error":  resp.get("error"),
    });
    println!("{}", out);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_lines_returns_the_end_of_a_file() {
        let path = std::env::temp_dir().join(format!("lsp-client-tail-{}.log", std::process::id()));
        std::fs::write(&path, "one\ntwo\nthree\nfour\n").unwrap();
        let p = path.to_str().unwrap();
        assert_eq!(tail_lines(p, 2).unwrap(), "three\nfour\n");
        assert_eq!(tail_lines(p, 10).unwrap(), "one\ntwo\nthree\nfour\n");
        assert_eq!(tail_lines(p, 0).unwrap(), "");
        // A file bigger than the read window: the cut-off first line is dropped.
        let big: String = (0..40_000).map(|i| format!("line {i}\n")).collect();
        std::fs::write(&path, &big).unwrap();
        assert_eq!(tail_lines(p, 2).unwrap(), "line 39998\nline 39999\n");
        let _ = std::fs::remove_file(&path);
        assert!(tail_lines(p, 1).is_err());
    }
}
