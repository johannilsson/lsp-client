//! Tests with servers that are not rust-analyzer or kotlin-lsp.
//!
//! lsp-client works with any language server, so behaviour added for one server
//! must not change how the others are treated. These tests use a tiny fake server
//! (`tests/fixtures/fake_lsp.py`, needs python3) and a server that dies at startup.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

const BINARY: &str = env!("CARGO_BIN_EXE_lsp-client");

fn python3_available() -> bool {
    Command::new("python3").arg("--version").output().is_ok_and(|o| o.status.success())
}

fn fake_server() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_lsp.py")
}

/// A workspace directory that stops its daemon and deletes itself on drop.
struct Workspace(PathBuf);

impl Workspace {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("lsp-client-generic-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "hello\n").unwrap();
        Workspace(dir)
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_env(args, &[])
    }

    fn run_env(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        Command::new(BINARY)
            .args(["--root", self.0.to_str().unwrap()])
            .args(args)
            .envs(env.iter().copied())
            .output()
            .expect("failed to run lsp-client")
    }

    /// `session start --wait` with the fake server, and `extra` environment / flags.
    fn start_fake(&self, extra_args: &[&str], env: &[(&str, &str)]) -> Output {
        let server = fake_server();
        let mut args = vec!["--timeout", "60s", "--server", server.to_str().unwrap(), "--no-server-stdio-flag", "--language-id", "plain"];
        args.extend_from_slice(extra_args);
        args.extend_from_slice(&["session", "start", "--wait"]);
        self.run_env(&args, env)
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = self.run(&["session", "stop"]);
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn server_that_never_ends_a_progress_token_is_still_ready() {
    if !python3_available() {
        eprintln!("skipped: python3 not available");
        return;
    }
    let ws = Workspace::new("stuck-token");
    let server = fake_server();
    let started = Instant::now();
    // A long timeout: the wait must not use all of it just because a token stays open.
    let out = ws.run(&[
        "--timeout",
        "5m",
        "--server",
        server.to_str().unwrap(),
        "--no-server-stdio-flag",
        "--language-id",
        "plain",
        "session",
        "start",
        "--wait",
    ]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert!(started.elapsed() < Duration::from_secs(30), "took {:?}", started.elapsed());

    // Queries work, and say nothing about project imports: this server has none.
    let file = ws.0.join("a.txt");
    let hover = ws.run(&["query", "hover", file.to_str().unwrap(), "1", "1"]);
    assert!(String::from_utf8_lossy(&hover.stdout).contains("hover from the fake server"));
    assert!(!String::from_utf8_lossy(&hover.stderr).contains("Warning"), "stderr: {}", String::from_utf8_lossy(&hover.stderr));
    let status = ws.run(&["session", "status"]);
    assert!(String::from_utf8_lossy(&status.stdout).contains("import:      n/a"));
    assert!(String::from_utf8_lossy(&status.stdout).contains("profile:     generic"));
}

#[test]
fn server_that_exits_at_startup_fails_quickly_even_with_a_long_timeout() {
    let ws = Workspace::new("dead-server");
    let started = Instant::now();
    let out = ws.run(&["--timeout", "5m", "--server", "false", "--language-id", "plain", "session", "start", "--wait"]);
    assert_ne!(out.status.code(), Some(0));
    assert!(started.elapsed() < Duration::from_secs(30), "took {:?}", started.elapsed());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("exited"), "stderr: {err}");
}

const KOTLIN_NAME: &str = "IntelliJ Language Server by JetBrains";

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn status_stdout(ws: &Workspace) -> String {
    String::from_utf8_lossy(&ws.run(&["session", "status"]).stdout).into_owned()
}

#[test]
fn another_server_sending_kotlin_lsps_messages_is_not_treated_as_kotlin_lsp() {
    if !python3_available() {
        eprintln!("skipped: python3 not available");
        return;
    }
    // It reports a failed import in kotlin-lsp's own words, but it is not kotlin-lsp.
    let ws = Workspace::new("not-kotlin");
    let out = ws.start_fake(
        &[],
        &[("FAKE_LSP_INTELLIJ", "1"), ("FAKE_LSP_SERVER_NAME", "some-other-server"), ("FAKE_LSP_LOG_FILE", "/tmp/fake.log")],
    );
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));
    assert!(!stderr(&out).contains("import failed"), "stderr: {}", stderr(&out));
    let status = status_stdout(&ws);
    assert!(status.contains("profile:     generic"));
    // Its "Log file:" message is not taken at its word either.
    assert!(!status.contains("server log:"), "{status}");
}

#[test]
fn a_server_that_calls_itself_kotlin_lsp_gets_the_kotlin_lsp_profile() {
    if !python3_available() {
        eprintln!("skipped: python3 not available");
        return;
    }
    let ws = Workspace::new("is-kotlin");
    let out =
        ws.start_fake(&[], &[("FAKE_LSP_INTELLIJ", "1"), ("FAKE_LSP_SERVER_NAME", KOTLIN_NAME), ("FAKE_LSP_LOG_FILE", "/tmp/fake.log")]);
    assert_eq!(out.status.code(), Some(3), "stderr: {}", stderr(&out));
    // The log file was announced before `initialize` was answered, so this also
    // checks that what arrives before the profile is known reaches it.
    assert!(stderr(&out).contains("Gradle sync failed") && stderr(&out).contains("server log: /tmp/fake.log"), "stderr: {}", stderr(&out));
    let status = status_stdout(&ws);
    assert!(status.contains("profile:     kotlin-lsp") && status.contains("server log:  /tmp/fake.log"), "{status}");
}

#[test]
fn the_import_state_follows_an_import_after_the_first() {
    if !python3_available() {
        eprintln!("skipped: python3 not available");
        return;
    }
    let ws = Workspace::new("reload");
    let file = ws.0.join("a.txt");
    std::fs::write(&file, "hello\nhello\n").unwrap();
    let hover = |line: &str| ws.run(&["query", "hover", file.to_str().unwrap(), line, "1"]);
    let out = ws.start_fake(&[], &[("FAKE_LSP_INTELLIJ", "1"), ("FAKE_LSP_SERVER_NAME", KOTLIN_NAME), ("FAKE_LSP_RELOAD", "1")]);
    assert_eq!(out.status.code(), Some(3), "stderr: {}", stderr(&out));

    // The server imports again: an answer it gives meanwhile comes with a warning.
    let during = hover("1");
    assert!(stderr(&during).contains("import is still running"), "stderr: {}", stderr(&during));
    let status = status_stdout(&ws);
    assert!(status.contains("import:      running") && status.contains("the import before this one: project import failed"), "{status}");
    let wait = ws.run(&["session", "wait-ready", "--wait-timeout", "3s"]);
    assert_eq!(wait.status.code(), Some(2), "stderr: {}", stderr(&wait));

    // It worked this time, so the first import's failure is gone too.
    let after = hover("2");
    assert!(after.status.success() && !stderr(&after).contains("Warning"), "stderr: {}", stderr(&after));
    assert!(status_stdout(&ws).contains("import:      ok"), "{}", status_stdout(&ws));
    let wait = ws.run(&["session", "wait-ready"]);
    assert_eq!(wait.status.code(), Some(0), "stderr: {}", stderr(&wait));
}

#[test]
fn the_profile_can_be_forced_off_or_on() {
    if !python3_available() {
        eprintln!("skipped: python3 not available");
        return;
    }
    // Calls itself kotlin-lsp, but the profile is turned off.
    let off = Workspace::new("forced-off");
    let out = off.start_fake(&["--server-profile", "generic"], &[("FAKE_LSP_INTELLIJ", "1"), ("FAKE_LSP_SERVER_NAME", KOTLIN_NAME)]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));
    assert!(status_stdout(&off).contains("profile:     generic"));

    // Does not say what it is, but the profile is asked for by name.
    let on = Workspace::new("forced-on");
    let out = on.start_fake(&["--server-profile", "kotlin-lsp"], &[("FAKE_LSP_INTELLIJ", "1")]);
    assert_eq!(out.status.code(), Some(3), "stderr: {}", stderr(&out));
    assert!(status_stdout(&on).contains("profile:     kotlin-lsp"));
}

#[test]
fn an_unknown_profile_name_is_rejected_before_anything_starts() {
    let ws = Workspace::new("bad-profile");
    let out = ws.run(&["--server-profile", "bogus", "session", "status"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("unknown server profile 'bogus'"), "stderr: {}", stderr(&out));
}

/// A TCP port nothing is listening on.
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

#[test]
fn tcp_mode_does_not_start_a_server_it_does_not_know_how_to_start() {
    // `--tcp --server X` starts X when nothing is listening, which needs to know the
    // flags that make X listen on a port. Only kotlin-lsp's are known; for anything
    // else lsp-client must say so, not pass it kotlin-lsp's flags.
    let ws = Workspace::new("tcp-unknown");
    let port = free_port().to_string();
    let file = ws.0.join("a.txt");
    let started = Instant::now();
    let out = ws.run(&[
        "--tcp",
        "--port",
        &port,
        "--server",
        "python3",
        "--language-id",
        "plain",
        "query",
        "hover",
        file.to_str().unwrap(),
        "1",
        "1",
    ]);
    assert_ne!(out.status.code(), Some(0));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("does not know which flags") && err.contains("'python3'"), "stderr: {err}");
    assert!(!err.contains("kotlin-lsp"), "stderr: {err}");
    // It gave up at once; it did not start python3 and wait for it for 30 s.
    assert!(started.elapsed() < Duration::from_secs(15), "took {:?}", started.elapsed());
}

#[test]
fn tcp_mode_with_no_server_to_start_says_so() {
    let ws = Workspace::new("tcp-none");
    let port = free_port().to_string();
    let file = ws.0.join("a.txt");
    let out = ws.run(&["--tcp", "--port", &port, "--language-id", "plain", "query", "hover", file.to_str().unwrap(), "1", "1"]);
    assert_ne!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stderr).contains("No server listening"), "stderr: {}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn an_unknown_profile_name_stops_tcp_mode_too() {
    let ws = Workspace::new("tcp-bad-profile");
    let port = free_port().to_string();
    let file = ws.0.join("a.txt");
    let out = ws.run(&[
        "--tcp",
        "--port",
        &port,
        "--server",
        "python3",
        "--server-profile",
        "bogus",
        "--language-id",
        "plain",
        "query",
        "hover",
        file.to_str().unwrap(),
        "1",
        "1",
    ]);
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn a_daemon_from_another_build_of_the_same_version_is_reported() {
    if !python3_available() {
        eprintln!("skipped: python3 not available");
        return;
    }
    let ws = Workspace::new("other-build");
    let out = ws.start_fake(&[], &[]);
    assert!(out.status.success(), "start failed: {}", stderr(&out));

    // The binary that started the daemon sees no mismatch.
    let same = ws.run(&["session", "status"]);
    assert!(!stderr(&same).contains("different build"), "{}", stderr(&same));

    // A copy with a newer modification time stands in for a rebuild of the same version.
    // The time is set here because `fs::copy` keeps the original's on macOS.
    let copy = std::env::temp_dir().join(format!("lsp-client-copy-{}", std::process::id()));
    std::fs::copy(BINARY, &copy).unwrap();
    std::fs::File::open(&copy).unwrap().set_modified(std::time::SystemTime::now()).unwrap();
    let other = Command::new(&copy).args(["--root", ws.0.to_str().unwrap(), "session", "status"]).output().unwrap();
    let _ = std::fs::remove_file(&copy);
    assert!(stderr(&other).contains("different build of lsp-client") && stderr(&other).contains("session stop"), "{}", stderr(&other));
}

#[test]
fn positions_can_be_given_as_file_line_col_or_with_symbol() {
    if !python3_available() {
        eprintln!("skipped: python3 not available");
        return;
    }
    let ws = Workspace::new("position-forms");
    std::fs::write(ws.0.join("a.txt"), "hello hello\n").unwrap();
    let out = ws.start_fake(&[], &[]);
    assert!(out.status.success(), "start failed: {}", stderr(&out));
    let file = ws.0.join("a.txt");
    let file = file.to_str().unwrap();

    let joined = ws.run(&["query", "hover", &format!("{file}:1:1")]);
    assert!(joined.status.success(), "{}", stderr(&joined));
    assert!(String::from_utf8_lossy(&joined.stdout).contains("hover from the fake server"));

    // The name is on the line twice: the first is used, and the note says so.
    let by_name = ws.run(&["query", "hover", &format!("{file}:1"), "--symbol", "hello"]);
    assert!(by_name.status.success(), "{}", stderr(&by_name));
    assert!(String::from_utf8_lossy(&by_name.stdout).contains("hover from the fake server"));
    assert!(stderr(&by_name).contains("2 times; using the first, at 1:1"), "{}", stderr(&by_name));

    let missing = ws.run(&["query", "hover", file, "1", "--symbol", "nope"]);
    assert_eq!(missing.status.code(), Some(2));
    assert!(stderr(&missing).contains("`nope` is not on line 1"), "{}", stderr(&missing));
}

/// `query hover` on `line` of `file`, started in the background.
fn spawn_hover(ws: &Workspace, file: &Path, line: u32) -> std::process::Child {
    Command::new(BINARY)
        .args(["--root", ws.0.to_str().unwrap(), "query", "hover", file.to_str().unwrap(), &line.to_string(), "1"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("failed to run lsp-client")
}

#[test]
fn session_status_answers_while_another_client_runs_a_slow_query() {
    if !python3_available() {
        eprintln!("skipped: python3 not available");
        return;
    }
    let ws = Workspace::new("status-while-busy");
    let out = ws.start_fake(&[], &[("FAKE_LSP_HOVER_DELAY", "6")]);
    assert!(out.status.success(), "start failed: {}", stderr(&out));

    let file = ws.0.join("a.txt");
    let started = Instant::now();
    let hover = spawn_hover(&ws, &file, 1);
    std::thread::sleep(Duration::from_millis(500));

    let asked = Instant::now();
    let status = ws.run(&["session", "status"]);
    let took = asked.elapsed();
    assert!(status.status.success(), "{}", stderr(&status));
    assert!(String::from_utf8_lossy(&status.stdout).contains("import:      n/a"), "{}", String::from_utf8_lossy(&status.stdout));
    assert!(took < Duration::from_secs(3), "status waited for the query: {took:?}");

    let hover = hover.wait_with_output().unwrap();
    assert!(started.elapsed() >= Duration::from_secs(6), "the hover was not slow, so this proved nothing");
    assert!(String::from_utf8_lossy(&hover.stdout).contains("at line 1"), "{}", stderr(&hover));
}

#[test]
fn parallel_queries_each_get_their_own_answer() {
    if !python3_available() {
        eprintln!("skipped: python3 not available");
        return;
    }
    let ws = Workspace::new("parallel-queries");
    std::fs::write(ws.0.join("a.txt"), "one\ntwo\nthree\n").unwrap();
    let out = ws.start_fake(&[], &[("FAKE_LSP_HOVER_DELAY", "1")]);
    assert!(out.status.success(), "start failed: {}", stderr(&out));

    let file = ws.0.join("a.txt");
    let children: Vec<_> = (1..=3).map(|line| (line, spawn_hover(&ws, &file, line))).collect();
    for (line, child) in children {
        let o = child.wait_with_output().unwrap();
        let stdout = String::from_utf8_lossy(&o.stdout);
        assert!(o.status.success(), "hover {line}: {}", stderr(&o));
        assert!(
            stdout.contains(&format!("at line {line}\n")) || stdout.trim_end().ends_with(&format!("at line {line}")),
            "hover {line} got: {stdout}"
        );
    }
}

#[test]
fn a_server_that_fails_at_startup_leaves_its_error_readable() {
    let ws = Workspace::new("startup-error");
    let script = ws.0.join("broken-server.sh");
    std::fs::write(&script, "#!/bin/sh\necho 'broken-server: no JDK found' >&2\nexit 1\n").unwrap();
    std::process::Command::new("chmod").arg("+x").arg(&script).status().unwrap();

    let out = ws.run(&[
        "--timeout",
        "60s",
        "--server",
        script.to_str().unwrap(),
        "--no-server-stdio-flag",
        "--language-id",
        "plain",
        "session",
        "start",
        "--wait",
    ]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("broken-server: no JDK found"), "start: {}", stderr(&out));

    // Still there once the daemon is gone.
    let log = ws.run(&["session", "log"]);
    assert!(String::from_utf8_lossy(&log.stdout).contains("broken-server: no JDK found"), "log: {}", stderr(&log));
}

#[test]
fn a_running_server_s_stderr_is_shown_and_removed_on_stop() {
    if !python3_available() {
        eprintln!("skipped: python3 not available");
        return;
    }
    let ws = Workspace::new("stderr-file");
    let out = ws.start_fake(&[], &[("FAKE_LSP_STDERR", "fake server says hello on stderr")]);
    assert!(out.status.success(), "start failed: {}", stderr(&out));

    let status = status_stdout(&ws);
    let path =
        status.lines().find_map(|l| l.strip_prefix("stderr:")).unwrap_or_else(|| panic!("no stderr: line in\n{status}")).trim().to_owned();
    let log = ws.run(&["session", "log"]);
    assert!(String::from_utf8_lossy(&log.stdout).contains("fake server says hello on stderr"), "log: {}", stderr(&log));

    let stop = ws.run(&["session", "stop"]);
    assert!(stop.status.success(), "{}", stderr(&stop));
    // The daemon removes the file just after the session file; give it a moment.
    let deadline = Instant::now() + Duration::from_secs(5);
    while Path::new(&path).exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(!Path::new(&path).exists(), "{path} was left after session stop");
}

#[test]
fn a_kotlin_lsp_import_failure_names_its_cause_and_an_unused_build_tool() {
    if !python3_available() {
        eprintln!("skipped: python3 not available");
        return;
    }
    let ws = Workspace::new("kotlin-cause");
    let log = ws.0.join("server.log");
    std::fs::write(
        &log,
        "2026-11-21 11:00:01,000 [ 2000]   INFO - #i - Importing with Gradle\n\
         2026-11-21 11:00:05,000 [ 6000]   WARN - #a - Compose Preview failed for ':app' (variant 'release'): Unit tests are disabled\n\
         2026-11-21 11:00:05,200 [ 6200]   INFO - #i - Gradle sync failed\n",
    )
    .unwrap();
    // The fake reports a failed import and never asks which build tool to use.
    let out = ws.start_fake(
        &["--build-tool", "maven"],
        &[("FAKE_LSP_INTELLIJ", "1"), ("FAKE_LSP_SERVER_NAME", KOTLIN_NAME), ("FAKE_LSP_LOG_FILE", log.to_str().unwrap())],
    );
    assert_eq!(out.status.code(), Some(3), "stderr: {}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("(cause, from the server log: Compose Preview failed for ':app'"), "stderr: {err}");
    assert!(err.contains("--build-tool maven was not used"), "stderr: {err}");
}

/// `session start` (without --wait) with the fake server, run in the background.
fn spawn_start_fake(ws: &Workspace, env: &[(&str, &str)]) -> std::process::Child {
    let server = fake_server();
    Command::new(BINARY)
        .args(["--root", ws.0.to_str().unwrap(), "--timeout", "60s", "--server", server.to_str().unwrap()])
        .args(["--no-server-stdio-flag", "--language-id", "plain", "session", "start"])
        .envs(env.iter().copied())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("failed to run lsp-client")
}

/// `session status --json`, once it says "starting" (within 10 s).
fn wait_until_starting(ws: &Workspace) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let out = ws.run(&["--json", "session", "status"]);
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
        if v["status"] == "starting" {
            return v;
        }
        assert!(Instant::now() < deadline, "never saw the daemon starting: {v}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn process_alive(pid: u64) -> bool {
    Command::new("kill").args(["-0", &pid.to_string()]).output().unwrap().status.success()
}

#[test]
fn a_daemon_that_is_still_starting_can_be_seen_and_stopped() {
    if !python3_available() {
        eprintln!("skipped: python3 not available");
        return;
    }
    let ws = Workspace::new("starting-stop");
    // The server takes a minute to answer `initialize`, as a first kotlin-lsp import can.
    let start = spawn_start_fake(&ws, &[("FAKE_LSP_INIT_DELAY", "60")]);
    let status = wait_until_starting(&ws);
    let (daemon, server) = (status["pid"].as_u64().unwrap(), status["server_pid"].as_u64().unwrap());
    let text = String::from_utf8_lossy(&ws.run(&["session", "status"]).stdout).into_owned();
    assert!(text.contains("status:      starting") && text.contains(&format!("pid:         {daemon}")), "{text}");

    // Before #53: "No active daemon session".
    let stop = ws.run(&["session", "stop"]);
    assert!(stderr(&stop).contains("still starting") && stderr(&stop).contains("Done."), "stop: {}", stderr(&stop));
    assert!(!process_alive(daemon), "the daemon (pid {daemon}) is still running");
    assert!(!process_alive(server), "the server (pid {server}) is still running");
    let after = ws.run(&["session", "status"]);
    assert!(stderr(&after).contains("not running"), "status: {}", stderr(&after));

    // The `session start` that was waiting fails rather than waiting out its timeout.
    let started = Instant::now();
    let out = start.wait_with_output().unwrap();
    assert!(!out.status.success());
    assert!(started.elapsed() < Duration::from_secs(10), "took {:?}", started.elapsed());
}

#[test]
fn a_second_start_waits_for_the_daemon_that_is_starting() {
    if !python3_available() {
        eprintln!("skipped: python3 not available");
        return;
    }
    let ws = Workspace::new("starting-twice");
    let first = spawn_start_fake(&ws, &[("FAKE_LSP_INIT_DELAY", "3")]);
    let daemon = wait_until_starting(&ws)["pid"].as_u64().unwrap();

    // Not a second daemon next to the first: the second start waits for it.
    let second = ws.start_fake(&[], &[]);
    assert!(second.status.success(), "second start: {}", stderr(&second));
    let err = stderr(&second);
    assert!(err.contains("already starting") && err.contains(&format!("(PID {daemon})")), "second start: {err}");
    let status = ws.run(&["--json", "session", "status"]);
    let v: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!((v["status"].as_str(), v["pid"].as_u64()), (Some("running"), Some(daemon)), "{v}");
    assert!(first.wait_with_output().unwrap().status.success());

    // And once it runs, a start says so instead of starting another.
    let third = ws.start_fake(&[], &[]);
    let err = stderr(&third);
    assert!(err.contains("already running") && err.contains(&format!("(PID {daemon})")), "third start: {err}");
}

#[test]
fn a_server_that_refuses_initialize_fails_the_start_and_is_stopped() {
    if !python3_available() {
        eprintln!("skipped: python3 not available");
        return;
    }
    let ws = Workspace::new("init-error");
    let pid_file = ws.0.join("server.pid");
    let out = ws
        .start_fake(&[], &[("FAKE_LSP_INIT_ERROR", "Could not start the file watcher"), ("FAKE_LSP_PID_FILE", pid_file.to_str().unwrap())]);
    // Not "ready (indexing complete)": the server never initialized (#51).
    assert_eq!(out.status.code(), Some(1), "stderr: {}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("refused to initialize: Could not start the file watcher (error -32803)"), "stderr: {err}");
    assert!(!err.contains("ready"), "stderr: {err}");
    let status = ws.run(&["session", "status"]);
    assert!(stderr(&status).contains("not running"), "status: {}", stderr(&status));

    // The server, which would have kept running, was stopped with the daemon.
    let pid = std::fs::read_to_string(&pid_file).unwrap();
    let alive = Command::new("kill").args(["-0", pid.trim()]).output().unwrap().status.success();
    assert!(!alive, "the server (pid {}) is still running", pid.trim());
}
