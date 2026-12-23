use crate::protocol::{self, file_uri, strings};
use crate::servers::ImportState;
use crate::transport::{Result, Transport};
use crate::verbosity::Verbosity;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant, SystemTime};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum IdleResult {
    /// All $/progress tokens resolved cleanly.
    AllComplete,
    /// Deadline reached; tokens may still be pending.
    TimedOut,
    /// Server went quiet without any progress tokens being registered.
    ServerSilent,
}

/// Answer to `lsp-client/waitIdle`.
pub struct WaitOutcome {
    /// The server became idle before the deadline.
    pub idle: bool,
    /// Folders whose project import (e.g. kotlin-lsp's Gradle sync) failed:
    /// queries in them will return little or nothing.
    pub import_failures: Vec<String>,
    /// Things worth knowing that are not failures (e.g. `--build-tool` was
    /// given, but the server never asked).
    pub notes: Vec<String>,
}

impl WaitOutcome {
    pub fn print_notes(&self) {
        for n in &self.notes {
            eprintln!("Note: {n}");
        }
    }

    /// Print a warning to stderr if the project import failed.
    pub fn warn_import_failures(&self) {
        for f in &self.import_failures {
            eprintln!("Warning: {f}");
        }
    }
}

/// A place in a file as people give it: line and column count from 1.
#[derive(clap::Args)]
pub struct Place {
    pub file: String,
    /// Line number (1-based)
    #[arg(value_parser = clap::value_parser!(u32).range(1..))]
    pub line: u32,
    /// Column number (1-based)
    #[arg(value_parser = clap::value_parser!(u32).range(1..))]
    pub col: u32,
}

impl Place {
    /// The place as the protocol gives it, counting from 0.
    fn position(&self) -> Value {
        json!({"line": self.line - 1, "character": self.col - 1})
    }

    /// The parameters every query about a position starts from.
    fn params(&self) -> Value {
        json!({"textDocument": {"uri": file_uri(&self.file)}, "position": self.position()})
    }
}

/// The parameters of a query about a whole file.
fn file_params(file: &str) -> Value {
    json!({"textDocument": {"uri": file_uri(file)}})
}

/// A document the server has open.
struct OpenDocument {
    version: u32,
    /// When the file was last changed, as of when it was sent; `None` if that could
    /// not be read.
    modified: Option<SystemTime>,
}

fn modified(file: &str) -> Option<SystemTime> {
    std::fs::metadata(file).and_then(|m| m.modified()).ok()
}

fn read_file(file: &str) -> Result<String> {
    Ok(std::fs::read_to_string(file).map_err(|e| format!("cannot read {file}: {e}"))?)
}

pub struct LspSession {
    pub transport: Transport,
    next_id: u64,
    verbosity: Verbosity,
    pub timeout: Option<Duration>,
    /// Result of the most recent `wait_for_idle` call (None in daemon mode).
    pub last_idle_result: Option<IdleResult>,
    /// The documents that have been opened, by URI.
    opened: HashMap<String, OpenDocument>,
    /// Sent as `initializationOptions` by `initialize` (`[initialization_options]` in the config file).
    init_options: Option<Value>,
}

/// Direction of a call hierarchy query.
#[derive(Clone, Copy, PartialEq)]
pub enum CallDirection {
    Incoming,
    Outgoing,
}

impl LspSession {
    pub fn new(transport: Transport, verbosity: Verbosity, timeout: Option<Duration>) -> Self {
        Self { transport, next_id: 1, verbosity, timeout, last_idle_result: None, opened: HashMap::new(), init_options: None }
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;

        if self.verbosity.is_verbose() {
            eprintln!("[DEBUG] >>> {method} (id={id})");
        }

        self.transport.send(&protocol::request(id, method, params))?;

        loop {
            let response = self.transport.reader.read_message()?;

            // Server-initiated request: has both "method" and "id" — ack it
            if response.get("method").is_some() && response.get("id").is_some() {
                if self.verbosity.is_verbose() {
                    eprintln!("[DEBUG] <<< server request: {} (id={})", response["method"], response["id"]);
                }
                self.transport.send(&protocol::response(&response["id"], Value::Null))?;
                continue;
            }

            // Notification: has "method" but no "id" — skip
            if response.get("method").is_some() {
                if self.verbosity.is_verbose() {
                    eprintln!("[DEBUG] <<< notification: {}", response["method"]);
                }
                continue;
            }

            // Our response
            if response.get("id") == Some(&json!(id)) {
                return Ok(response);
            }
        }
    }

    fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        Ok(self.transport.send(&protocol::notification(method, params))?)
    }

    /// Ask the daemon for its project import state.  `None` if the daemon does
    /// not answer (older version, or busy past the read timeout).
    pub fn import_state(&mut self) -> Option<ImportState> {
        let resp = self.request("lsp-client/status", json!({})).ok()?;
        if protocol::error(&resp).is_some() {
            return None;
        }
        ImportState::from_json(&resp["result"]["import"])
    }

    /// Options to send as `initializationOptions` in `initialize`.
    pub fn set_initialization_options(&mut self, options: Option<Value>) {
        self.init_options = options;
    }

    pub fn initialize(&mut self, root: &str) -> Result<Value> {
        let resp = self.request("initialize", protocol::initialize_params(root, self.init_options.clone()))?;
        if let Some(refusal) = protocol::initialize_refusal(&resp) {
            return Err(refusal.into());
        }
        self.notify("initialized", json!({}))?;
        Ok(resp)
    }

    pub fn did_open(&mut self, file_path: &str, language_id: &str) -> Result<()> {
        let text = read_file(file_path)?;
        let uri = file_uri(file_path);
        let document = OpenDocument { version: 1, modified: modified(file_path) };
        self.notify(
            "textDocument/didOpen",
            json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": language_id,
                    "version": document.version,
                    "text": text,
                }
            }),
        )?;
        self.opened.insert(uri, document);
        // Wait for server to finish indexing before we query.
        // Only possible in TCP mode — Unix socket (daemon mode) handles this server-side.
        self.wait_for_index(self.timeout.unwrap_or(Duration::from_secs(60)));
        Ok(())
    }

    /// Send a full-document `textDocument/didChange` for `file_path`.
    /// The URI must have been previously opened with `did_open`.
    pub fn did_change(&mut self, file_path: &str) -> Result<()> {
        let uri = file_uri(file_path);
        let Some(document) = self.opened.get_mut(&uri) else {
            return Ok(()); // file was never opened; caller should use did_open
        };
        let text = read_file(file_path)?;
        document.version += 1;
        document.modified = modified(file_path);
        let new_version = document.version;
        self.notify(
            "textDocument/didChange",
            json!({
                "textDocument": {"uri": uri, "version": new_version},
                "contentChanges": [{"text": text}],
            }),
        )
    }

    /// Ensure the server has the current content of `file_path`.
    /// Opens the file if not yet seen; sends `didChange` if the file has been
    /// modified on disk since it was last sent.
    pub fn ensure_current(&mut self, file_path: &str, language_id: &str) -> Result<()> {
        let uri = file_uri(file_path);
        let Some(document) = self.opened.get(&uri) else {
            return self.did_open(file_path, language_id);
        };
        if modified(file_path) > document.modified {
            if self.verbosity.is_verbose() {
                eprintln!("[DEBUG] file modified since last open, sending didChange: {file_path}");
            }
            self.did_change(file_path)?;
        }
        Ok(())
    }

    /// Explicitly wait for the server to finish indexing.  In daemon mode this
    /// is a no-op (the daemon waits server-side); in direct TCP mode it drains
    /// $/progress notifications for up to `max_wait`.
    pub fn wait_for_index(&mut self, max_wait: Duration) {
        if self.transport.waits_for_idle_here() {
            let result = self.wait_for_idle(max_wait);
            self.last_idle_result = Some(result);
        }
    }

    /// Send a `lsp-client/waitIdle` request to the daemon and block until it
    /// responds (i.e., until the underlying LSP server is idle).  Only
    /// meaningful in daemon mode; in direct TCP mode prefer `wait_for_index`.
    /// Ask the daemon to block until the server is idle, for at most `max_wait`.
    pub fn wait_idle_request(&mut self, max_wait: Duration) -> Result<WaitOutcome> {
        // Leave the socket read timeout a little longer than the daemon's own
        // deadline so we receive its "timeout" answer rather than an I/O error.
        self.transport.set_read_timeout(Some(max_wait + Duration::from_secs(10)));
        let resp = self.request("lsp-client/waitIdle", json!({"timeoutMs": u64::try_from(max_wait.as_millis()).unwrap_or(u64::MAX)}))?;
        let result = &resp["result"];
        // Older daemons answer with a bare string.
        let status = result["status"].as_str().or_else(|| result.as_str()).unwrap_or("idle");
        Ok(WaitOutcome {
            idle: status != "timeout",
            import_failures: strings(&result["importFailures"]).map(str::to_owned).collect(),
            notes: strings(&result["notes"]).map(str::to_owned).collect(),
        })
    }

    /// Read and discard incoming messages until the server goes quiet and all
    /// $/progress tokens have completed, or until `max_wait` elapses.
    ///
    /// This is necessary because servers like kotlin-lsp index asynchronously
    /// after didOpen and return empty results if queried before indexing finishes.
    fn wait_for_idle(&mut self, max_wait: Duration) -> IdleResult {
        let mut pending: HashSet<Value> = HashSet::new();
        let deadline = Instant::now() + max_wait;
        let mut last_activity = Instant::now();
        let mut any_tokens = false;

        // Use a short read timeout so we can detect when the server goes quiet.
        self.transport.set_read_timeout(Some(Duration::from_millis(500)));

        let outcome = loop {
            if Instant::now() >= deadline {
                break IdleResult::TimedOut;
            }

            match self.transport.reader.try_read_message() {
                Ok(Some(msg)) => {
                    last_activity = Instant::now();
                    let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");

                    // Ack any server-initiated requests (e.g. window/workDoneProgress/create)
                    if method == "window/workDoneProgress/create" {
                        any_tokens = true;
                        if let Some(token) = msg["params"].get("token") {
                            pending.insert(token.clone());
                        }
                        if let Some(id) = msg.get("id") {
                            let _ = self.transport.send(&protocol::response(id, Value::Null));
                        }
                        if self.verbosity.is_verbose() {
                            eprintln!("[DEBUG] <<< progress token registered");
                        }
                        continue;
                    }

                    // Track $/progress begin/end
                    if method == "$/progress" {
                        let token = &msg["params"]["token"];
                        let kind = msg["params"]["value"]["kind"].as_str().unwrap_or("");
                        match kind {
                            "begin" => {
                                any_tokens = true;
                                pending.insert(token.clone());
                            }
                            "end" => {
                                pending.remove(token);
                            }
                            _ => {}
                        }
                        if self.verbosity.is_verbose() {
                            let title = protocol::progress_text(&msg["params"]["value"]);
                            eprintln!("[DEBUG] <<< $/progress {kind} {title} (pending: {})", pending.len());
                        }
                        // If all tokens resolved, we're done
                        if pending.is_empty() && any_tokens {
                            break IdleResult::AllComplete;
                        }
                        continue;
                    }

                    if self.verbosity.is_verbose() && !method.is_empty() {
                        eprintln!("[DEBUG] <<< notification: {method}");
                    }
                }
                // Timeout — no message arrived within 500ms
                Ok(None) | Err(_) => {
                    // Break if server is quiet with no outstanding tokens, OR if tokens
                    // exist but the server has gone silent (server forgot to send "end").
                    if pending.is_empty() || last_activity.elapsed() >= Duration::from_secs(2) {
                        break if any_tokens { IdleResult::AllComplete } else { IdleResult::ServerSilent };
                    }
                }
            }
        };

        // Restore the configured read timeout
        self.transport.set_read_timeout(self.timeout.or(Some(Duration::from_secs(60))));
        outcome
    }

    pub fn hover(&mut self, at: &Place) -> Result<Value> {
        self.request("textDocument/hover", at.params())
    }

    pub fn definition(&mut self, at: &Place) -> Result<Value> {
        self.request("textDocument/definition", at.params())
    }

    pub fn implementation(&mut self, at: &Place) -> Result<Value> {
        self.request("textDocument/implementation", at.params())
    }

    pub fn type_definition(&mut self, at: &Place) -> Result<Value> {
        self.request("textDocument/typeDefinition", at.params())
    }

    /// Call hierarchy in one step: `prepareCallHierarchy` at the position,
    /// then incoming or outgoing calls for each item it returns.  The result
    /// is `{"result": [{"item": <CallHierarchyItem>, "calls": [...]}, ...]}`.
    pub fn calls(&mut self, at: &Place, dir: CallDirection) -> Result<Value> {
        let prepared = self.request("textDocument/prepareCallHierarchy", at.params())?;
        if let Some(err) = protocol::error(&prepared) {
            return Ok(json!({"error": err}));
        }
        let method = match dir {
            CallDirection::Incoming => "callHierarchy/incomingCalls",
            CallDirection::Outgoing => "callHierarchy/outgoingCalls",
        };
        let mut out = Vec::new();
        // `null` when there is no function at the position.
        for item in prepared["result"].as_array().into_iter().flatten() {
            let resp = self.request(method, json!({"item": item}))?;
            if let Some(err) = protocol::error(&resp) {
                return Ok(json!({"error": err}));
            }
            out.push(json!({"item": item, "calls": resp["result"]}));
        }
        Ok(json!({"result": out}))
    }

    pub fn references(&mut self, at: &Place) -> Result<Value> {
        let mut params = at.params();
        params["context"] = json!({"includeDeclaration": true});
        self.request("textDocument/references", params)
    }

    pub fn document_symbols(&mut self, file_path: &str) -> Result<Value> {
        self.request("textDocument/documentSymbol", file_params(file_path))
    }

    pub fn workspace_symbols(&mut self, query: &str) -> Result<Value> {
        self.request("workspace/symbol", json!({"query": query}))
    }

    pub fn diagnostics(&mut self, file_path: &str) -> Result<Value> {
        self.request("textDocument/diagnostic", file_params(file_path))
    }

    pub fn completion(&mut self, at: &Place) -> Result<Value> {
        self.request("textDocument/completion", at.params())
    }

    pub fn signature_help(&mut self, at: &Place) -> Result<Value> {
        self.request("textDocument/signatureHelp", at.params())
    }

    pub fn code_action(&mut self, at: &Place) -> Result<Value> {
        // Use a zero-width range at the given position
        let mut params = file_params(&at.file);
        params["range"] = json!({"start": at.position(), "end": at.position()});
        params["context"] = json!({"diagnostics": []});
        self.request("textDocument/codeAction", params)
    }

    pub fn rename(&mut self, at: &Place, new_name: &str) -> Result<Value> {
        let mut params = at.params();
        params["newName"] = json!(new_name);
        self.request("textDocument/rename", params)
    }

    pub fn semantic_tokens(&mut self, file_path: &str) -> Result<Value> {
        self.request("textDocument/semanticTokens/full", file_params(file_path))
    }

    /// `first` and `last` are 1-based lines.
    pub fn inlay_hints(&mut self, file_path: &str, first: u32, last: u32) -> Result<Value> {
        let mut params = file_params(file_path);
        // Up to the start of the line after the last.
        params["range"] = json!({
            "start": {"line": first - 1, "character": 0},
            "end":   {"line": last,      "character": 0},
        });
        self.request("textDocument/inlayHint", params)
    }

    pub fn shutdown(mut self) {
        let _ = self.request("shutdown", json!({}));
        let _ = self.notify("exit", json!({}));
    }
}
