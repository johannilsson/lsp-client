//! What every side of lsp-client needs to know of the language server protocol:
//! how a message is built, framed and read, and what we tell a server in
//! `initialize`.

use serde_json::{Value, json};
use std::io::{self, Write};
use std::path::Path;

pub fn request(id: u64, method: &str, params: Value) -> Value {
    let mut msg = json!({"jsonrpc": "2.0", "id": id, "method": method});
    msg["params"] = params;
    msg
}

pub fn notification(method: &str, params: Value) -> Value {
    let mut msg = json!({"jsonrpc": "2.0", "method": method});
    msg["params"] = params;
    msg
}

/// The answer to the request with the id `id`.
pub fn response(id: &Value, result: Value) -> Value {
    let mut msg = json!({"jsonrpc": "2.0", "id": id});
    msg["result"] = result;
    msg
}

/// Write `msg` with the header that says how long it is.
pub fn write_message(writer: &mut dyn Write, msg: &Value) -> io::Result<()> {
    let body = msg.to_string();
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(body.as_bytes())?;
    writer.flush()
}

/// The error in an answer, if it is one.
pub fn error(resp: &Value) -> Option<&Value> {
    resp.get("error").filter(|e| !e.is_null())
}

/// Why the server refused `initialize`, if its answer is an error rather than a
/// result: its message and code. A server that has not initialized cannot answer
/// anything, so this ends the session instead of being shown as an empty answer.
pub fn initialize_refusal(resp: &Value) -> Option<String> {
    let err = error(resp)?;
    let message = err["message"].as_str().unwrap_or("no message");
    let code = err["code"].as_i64().map_or_default(|code| format!(" (error {code})"));
    Some(format!("the language server refused to initialize: {message}{code}"))
}

/// The strings in a list that should hold only strings; none if it is no list.
pub fn strings(list: &Value) -> impl Iterator<Item = &str> {
    list.as_array().into_iter().flatten().filter_map(Value::as_str)
}

/// A number a server sent, as an index into something it also sent.
pub fn as_index(value: &Value) -> Option<usize> {
    value.as_u64().and_then(|n| usize::try_from(n).ok())
}

/// A protocol position (0-based) as people write it: `line:col`, 1-based.
/// `None` if the server left it out.
pub fn line_col(position: &Value) -> Option<String> {
    let line = position["line"].as_u64()?;
    let col = position["character"].as_u64()?;
    Some(format!("{}:{}", line + 1, col + 1))
}

/// What a `$/progress` value says it is doing; empty if it does not say.
pub fn progress_text(value: &Value) -> &str {
    value["title"].as_str().or_else(|| value["message"].as_str()).unwrap_or("")
}

/// `path` without symbolic links, or as it is if it cannot be resolved.
pub fn canonical(path: &str) -> String {
    let Ok(resolved) = std::fs::canonicalize(path) else {
        return path.to_owned();
    };
    let resolved = resolved.to_string_lossy();
    if cfg!(windows) { without_verbatim_prefix(&resolved) } else { resolved.into_owned() }
}

/// Windows resolves `C:\a` to `\\?\C:\a`, a form that a file URI does not have.
fn without_verbatim_prefix(path: &str) -> String {
    if let Some(share) = path.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{share}");
    }
    path.strip_prefix(r"\\?\").unwrap_or(path).to_owned()
}

pub fn file_uri(path: &str) -> String {
    let path = canonical(path);
    if cfg!(windows) { windows_file_uri(&path) } else { format!("file://{path}") }
}

/// `file:///C:/a` for `C:\a`, and `file://server/share` for `\\server\share`.
fn windows_file_uri(path: &str) -> String {
    let path = path.replace('\\', "/");
    path.strip_prefix("//").map_or_else(|| format!("file:///{path}"), |share| format!("file://{share}"))
}

pub fn uri_to_path(uri: &str) -> &str {
    if cfg!(windows) { windows_uri_to_path(uri) } else { uri.strip_prefix("file://").unwrap_or(uri) }
}

/// `C:/a` for `file:///C:/a`, and `//server/share` for `file://server/share`.
fn windows_uri_to_path(uri: &str) -> &str {
    uri.strip_prefix("file:///").or_else(|| uri.strip_prefix("file:")).unwrap_or(uri)
}

/// The parameters of `initialize` for the workspace at `root`. `options` is sent as
/// `initializationOptions` (`[initialization_options]` in the config file).
pub fn initialize_params(root: &str, options: Option<Value>) -> Value {
    let root_uri = file_uri(root);
    // Empty for `/`, which has no name.
    let name = Path::new(root).file_name().map_or_default(|n| n.to_string_lossy().into_owned());
    let mut params = json!({
        "processId": std::process::id(),
        "rootUri": root_uri,
        "capabilities": {
            "textDocument": {
                "hover": {"contentFormat": ["plaintext", "markdown"]},
                "completion": {"completionItem": {"snippetSupport": false}},
                "definition": {},
                "implementation": {},
                "typeDefinition": {},
                "callHierarchy": {},
                "references": {},
                "documentSymbol": {},
                "diagnostic": {},
                "formatting": {},
                "signatureHelp": {
                    "signatureInformation": {"parameterInformation": {"labelOffsetSupport": true}},
                },
                "codeAction": {
                    "codeActionLiteralSupport": {"codeActionKind": {"valueSet": ["quickfix", "source.organizeImports"]}},
                },
                "rename": {},
                "semanticTokens": {
                    "requests": {"full": true, "range": true},
                    "tokenTypes": [],
                    "tokenModifiers": [],
                    "formats": ["relative"],
                },
                "inlayHint": {},
            },
            "workspace": {"symbol": {}},
            // Without this, servers (e.g. rust-analyzer) send no $/progress,
            // and nobody can tell when indexing has finished.
            "window": {"workDoneProgress": true},
        },
        "workspaceFolders": [{"uri": root_uri, "name": name}],
    });
    if let Some(options) = options {
        params["initializationOptions"] = options;
    }
    params
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_are_shown_counting_from_one() {
        assert_eq!(line_col(&json!({"line": 0, "character": 4})).as_deref(), Some("1:5"));
        assert_eq!(line_col(&Value::Null), None);
    }

    #[test]
    fn options_are_sent_only_when_there_are_any() {
        assert_eq!(initialize_params("/", None).get("initializationOptions"), None);
        let options = json!({"indexDir": "/tmp/idx"});
        assert_eq!(initialize_params("/", Some(options.clone()))["initializationOptions"], options);
    }

    #[test]
    fn an_error_answer_to_initialize_is_a_refusal_with_its_reason() {
        let refused = json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32803, "message": "Ought to always succeed"}});
        assert_eq!(
            initialize_refusal(&refused).as_deref(),
            Some("the language server refused to initialize: Ought to always succeed (error -32803)")
        );
        assert_eq!(initialize_refusal(&json!({"error": {}})).as_deref(), Some("the language server refused to initialize: no message"));
        assert_eq!(initialize_refusal(&json!({"id": 1, "result": {"capabilities": {}}})), None);
        assert_eq!(initialize_refusal(&json!({"id": 1, "result": {}, "error": null})), None);
    }

    #[test]
    fn windows_paths_become_file_uris_and_back() {
        for (resolved, uri, path) in [
            (r"\\?\C:\my project\a.rs", "file:///C:/my project/a.rs", "C:/my project/a.rs"),
            (r"C:\a.rs", "file:///C:/a.rs", "C:/a.rs"),
            (r"\\?\UNC\server\share\a.rs", "file://server/share/a.rs", "//server/share/a.rs"),
        ] {
            assert_eq!(windows_file_uri(&without_verbatim_prefix(resolved)), uri);
            assert_eq!(windows_uri_to_path(uri), path);
        }
        // Not a file: shown as it is.
        assert_eq!(windows_uri_to_path("jar:///C:/lib.jar!/A.class"), "jar:///C:/lib.jar!/A.class");
    }
}
