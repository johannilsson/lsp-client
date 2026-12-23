//! Answers from a language server as text for people (and for `query context`).

use crate::protocol::{as_index, line_col, strings, uri_to_path};
use crate::servers::ServerProfile;
use crate::session::CallDirection;
use crate::text::{is_ident, replace_links};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fmt::Write as _;
use std::ops::Range;

/// The result in an answer; `None` if there is none.
fn result(resp: &Value) -> Option<&Value> {
    resp.get("result").filter(|v| !v.is_null())
}

/// The entries of a list; none if it is no list.
fn entries(list: &Value) -> &[Value] {
    list.as_array().map_or(&[], Vec::as_slice)
}

/// One line for each of `lines`, or `None` if there are none.
fn joined(lines: &[String]) -> Option<String> {
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// The string at `key`, wrapped in what sets it off from the text before it; nothing
/// if there is none, or it is empty.
fn suffix(item: &Value, key: &str, before: &str, after: &str) -> String {
    item[key].as_str().filter(|s| !s.is_empty()).map_or_default(|s| format!("{before}{s}{after}"))
}

/// The `detail` a server gives a symbol or a completion.
fn detail(item: &Value) -> String {
    suffix(item, "detail", " — ", "")
}

/// ` (a, b)`, or nothing if there is nothing to list.
fn in_parentheses<S: AsRef<str>>(parts: &[S]) -> String {
    if parts.is_empty() {
        return String::new();
    }
    let parts: Vec<&str> = parts.iter().map(AsRef::as_ref).collect();
    format!(" ({})", parts.join(", "))
}

/// Where a `Range` starts, as `line:col`.
fn start_of(range: &Value) -> String {
    line_col(&range["start"]).unwrap_or_else(|| "?:?".into())
}

/// `path:line:col`, or only the path of a location without a range, which a symbol
/// from `workspace/symbol` may have.
fn format_location(loc: &Value) -> String {
    let path = loc["uri"].as_str().map_or("?", uri_to_path);
    match line_col(&loc["range"]["start"]) {
        Some(start) => format!("{path}:{start}"),
        None => path.to_owned(),
    }
}

/// The locations as text, each once.
fn unique_locations(locations: &[Value]) -> Vec<String> {
    let mut seen = HashSet::new();
    locations.iter().map(format_location).filter(|l| seen.insert(l.clone())).collect()
}

fn symbol_kind(kind: u64) -> &'static str {
    match kind {
        1 => "File",
        2 => "Module",
        3 => "Namespace",
        4 => "Package",
        5 => "Class",
        6 => "Method",
        7 => "Property",
        8 => "Field",
        9 => "Constructor",
        10 => "Enum",
        11 => "Interface",
        12 => "Function",
        13 => "Variable",
        14 => "Constant",
        15 => "String",
        16 => "Number",
        17 => "Boolean",
        18 => "Array",
        19 => "Object",
        20 => "Key",
        21 => "Null",
        22 => "EnumMember",
        23 => "Struct",
        24 => "Event",
        25 => "Operator",
        26 => "TypeParameter",
        _ => "Unknown",
    }
}

/// What the server says about `key`, if it can do it: `true`, or its options.
fn provider<'a>(caps: &'a Value, key: &str) -> Option<&'a Value> {
    caps.get(key).filter(|v| !matches!(v, Value::Null | Value::Bool(false)))
}

/// `trigger: "., ("`, for a provider that starts by itself after some characters.
fn triggers(provider: &Value) -> Option<String> {
    let triggers: Vec<&str> = strings(&provider["triggerCharacters"]).collect();
    (!triggers.is_empty()).then(|| format!("trigger: \"{}\"", triggers.join(", ")))
}

/// The names of the options that are on in `provider`; each is an option's key and
/// the name to show for it.
fn enabled<'a>(options: &Value, names: &[(&str, &'a str)]) -> Vec<&'a str> {
    names.iter().filter(|(key, _)| provider(options, key).is_some()).map(|&(_, name)| name).collect()
}

pub fn format_capabilities(caps: &Value) -> String {
    let mut lines = Vec::new();
    let mut row = |label: &str, value: &str| lines.push(format!("{label:<23}: {value}"));

    if let Some(sync) = caps.get("textDocumentSync") {
        let kind = match sync.as_u64().or_else(|| sync["change"].as_u64()) {
            Some(0) => "none",
            Some(1) => "full",
            Some(2) => "incremental",
            _ => "unknown",
        };
        row("textDocumentSync", kind);
    }
    for (label, key) in [
        ("hover", "hoverProvider"),
        ("completion", "completionProvider"),
        ("signatureHelp", "signatureHelpProvider"),
        ("definition", "definitionProvider"),
        ("implementation", "implementationProvider"),
        ("typeDefinition", "typeDefinitionProvider"),
        ("callHierarchy", "callHierarchyProvider"),
        ("typeHierarchy", "typeHierarchyProvider"),
        ("references", "referencesProvider"),
        ("documentSymbol", "documentSymbolProvider"),
        ("workspaceSymbol", "workspaceSymbolProvider"),
        ("codeAction", "codeActionProvider"),
        ("formatting", "documentFormattingProvider"),
        ("rename", "renameProvider"),
        ("semanticTokens", "semanticTokensProvider"),
        ("inlayHints", "inlayHintProvider"),
        ("diagnostics", "diagnosticProvider"),
        ("executeCommand", "executeCommandProvider"),
    ] {
        let Some(options) = provider(caps, key) else { continue };
        let details = match key {
            "completionProvider" => {
                let resolve = enabled(options, &[("resolveProvider", "resolve")]);
                in_parentheses(&triggers(options).into_iter().chain(resolve.into_iter().map(str::to_owned)).collect::<Vec<_>>())
            }
            "signatureHelpProvider" => in_parentheses(triggers(options).as_slice()),
            "codeActionProvider" => in_parentheses(&strings(&options["codeActionKinds"]).collect::<Vec<_>>()),
            "semanticTokensProvider" => in_parentheses(&enabled(options, &[("full", "full"), ("range", "range")])),
            "diagnosticProvider" => {
                in_parentheses(&enabled(options, &[("interFileDependencies", "inter-file"), ("workspaceDiagnostics", "workspace")]))
            }
            "executeCommandProvider" => {
                row(label, &strings(&options["commands"]).collect::<Vec<_>>().join(", "));
                continue;
            }
            _ => String::new(),
        };
        row(label, &format!("yes{details}"));
    }

    joined(&lines).unwrap_or_else(|| "No capabilities reported.".into())
}

/// Hover text. The profile may tidy it first; then links to an editor `command:` become
/// their text: they run a command in an editor, and no command line caller can follow them.
fn hover_text(resp: &Value, profile: &dyn ServerProfile) -> Option<String> {
    let contents = &result(resp)?["contents"];
    // A `MarkupContent` or `MarkedString`: text, alone or as the `value` of an object.
    let text = |c: &Value| c.as_str().or_else(|| c["value"].as_str()).map(str::to_owned);
    let markdown = match contents.as_array() {
        Some(parts) => {
            let parts: Vec<String> = parts.iter().map(|c| text(c).unwrap_or_else(|| "?".into())).collect();
            parts.join("\n---\n")
        }
        None => text(contents)?,
    };
    Some(replace_links(&profile.rewrite_hover(markdown), "command:", |text, _| Some(text.to_owned())))
}

pub fn format_hover(resp: &Value, profile: &dyn ServerProfile) -> String {
    hover_text(resp, profile).unwrap_or_else(|| "No hover information found.".into())
}

/// A `Location | Location[] | LocationLink[]` result as text.
fn locations_text(resp: &Value) -> Option<String> {
    let result = result(resp)?;
    let items = if result.is_object() { std::slice::from_ref(result) } else { entries(result) };
    // LocationLink → Location (targetUri + targetSelectionRange).
    let locations: Vec<Value> = items
        .iter()
        .map(|l| match l.get("targetUri") {
            Some(uri) => json!({"uri": uri, "range": l["targetSelectionRange"]}),
            None => l.clone(),
        })
        .collect();
    joined(&unique_locations(&locations))
}

/// Format a `Location | Location[] | LocationLink[]` result.
pub fn format_locations(resp: &Value, empty: &str) -> String {
    locations_text(resp).unwrap_or_else(|| empty.into())
}

fn format_call_item(item: &Value) -> String {
    let kind = symbol_kind(item["kind"].as_u64().unwrap_or(0));
    let name = item["name"].as_str().unwrap_or("?");
    let loc = format_location(&json!({"uri": item["uri"], "range": item["selectionRange"]}));
    format!("{kind} {name}{}  →  {loc}", detail(item))
}

/// Format the result of `LspSession::calls`.
pub fn format_calls(resp: &Value, dir: CallDirection) -> String {
    if let Some(msg) = resp["error"]["message"].as_str() {
        return format!("Error: {msg}");
    }
    let mut lines = Vec::new();
    for root in entries(&resp["result"]) {
        lines.push(format_call_item(&root["item"]));
        let calls = entries(&root["calls"]);
        if calls.is_empty() {
            lines.push(match dir {
                CallDirection::Incoming => "  (no callers found)".into(),
                CallDirection::Outgoing => "  (no calls found)".into(),
            });
        }
        for call in calls {
            let (arrow, other) = match dir {
                CallDirection::Incoming => ("←", &call["from"]),
                CallDirection::Outgoing => ("→", &call["to"]),
            };
            let n = entries(&call["fromRanges"]).len();
            let times = if n > 1 { format!(" ({n} call sites)") } else { String::new() };
            lines.push(format!("  {arrow} {}{times}", format_call_item(other)));
        }
    }
    joined(&lines).unwrap_or_else(|| "No function at this position.".into())
}

pub fn format_references(resp: &Value) -> String {
    joined(&unique_locations(entries(&resp["result"]))).unwrap_or_else(|| "No references found.".into())
}

pub fn format_symbols(resp: &Value) -> String {
    let mut lines = Vec::new();
    walk_symbols(entries(&resp["result"]), 0, &mut lines);
    joined(&lines).unwrap_or_else(|| "No symbols found.".into())
}

fn walk_symbols(symbols: &[Value], indent: usize, lines: &mut Vec<String>) {
    for s in symbols {
        let kind = symbol_kind(s["kind"].as_u64().unwrap_or(0));
        let name = s["name"].as_str().unwrap_or("?");
        // A `DocumentSymbol` has a range; a `SymbolInformation` has a location.
        let range = s.get("range").unwrap_or(&s["location"]["range"]);
        let line = range["start"]["line"].as_u64().map_or_else(|| "?".into(), |n| (n + 1).to_string());
        lines.push(format!("{}{kind} {name}{} (line {line})", "  ".repeat(indent), detail(s)));
        walk_symbols(entries(&s["children"]), indent + 1, lines);
    }
}

/// Workspace symbols, each declaration once, and only those the profile wants shown.
pub fn format_workspace_symbols(resp: &Value, profile: &dyn ServerProfile) -> String {
    // A server can list the same declaration more than once, e.g. once per source set
    // that contains it. Show each (name, kind, location) once.
    let mut seen = HashSet::new();
    let lines: Vec<String> = entries(&resp["result"])
        .iter()
        .filter(|s| profile.keep_workspace_symbol(s))
        .filter(|s| seen.insert([&s["name"], &s["kind"], &s["location"]].map(Value::to_string)))
        .map(|s| {
            let kind = symbol_kind(s["kind"].as_u64().unwrap_or(0));
            let name = s["name"].as_str().unwrap_or("?");
            let container = suffix(s, "containerName", " in ", "");
            format!("{kind} {name}{container}  →  {}", format_location(&s["location"]))
        })
        .collect();
    joined(&lines).unwrap_or_else(|| "No symbols found.".into())
}

/// The diagnostics in a `textDocument/diagnostic` (or published) answer.
pub fn diagnostic_items(resp: &Value) -> Vec<&Value> {
    let result = &resp["result"];
    let items = if result.is_array() { result } else { &result["items"] };
    entries(items).iter().collect()
}

/// Which of a file's diagnostics to show.
pub enum Shown<'a> {
    /// Everything the server reported.
    All,
    /// Those the profile keeps (kotlin-lsp's leaves out `FunctionName` warnings on
    /// `@Composable` functions, which Compose names in `UpperCase` on purpose).
    /// `source` is the text of the file, if it could be read, to help it decide.
    ByProfile { profile: &'a dyn ServerProfile, source: Option<&'a str> },
}

fn diagnostics_text(resp: &Value, shown: &Shown) -> Option<String> {
    let lines: Vec<String> = diagnostic_items(resp)
        .into_iter()
        .filter(|d| match shown {
            Shown::All => true,
            Shown::ByProfile { profile, source } => profile.keep_diagnostic(d, *source),
        })
        .map(|d| {
            let sev = match d["severity"].as_u64() {
                Some(1) => "ERROR",
                Some(2) => "WARN",
                Some(4) => "HINT",
                _ => "INFO",
            };
            let msg = d["message"].as_str().unwrap_or("");
            format!("[{sev}] line {} — {msg}", start_of(&d["range"]))
        })
        .collect();
    joined(&lines)
}

pub fn format_diagnostics(resp: &Value, shown: &Shown) -> String {
    diagnostics_text(resp, shown).unwrap_or_else(|| "No diagnostics.".into())
}

/// The label of a signature's parameter, which may be given as where it is in the label
/// of the signature. Empty if there is none.
fn parameter_label<'a>(param: &'a Value, signature: &'a str) -> &'a str {
    match &param["label"] {
        Value::String(label) => label,
        Value::Array(offsets) => match offsets.iter().map(as_index).collect::<Vec<_>>()[..] {
            [Some(start), Some(end)] => signature.get(start..end).unwrap_or("?"),
            _ => "?",
        },
        _ => "",
    }
}

pub fn format_signature_help(resp: &Value) -> String {
    let result = &resp["result"];
    let active_sig = as_index(&result["activeSignature"]).unwrap_or(0);
    let mut lines = Vec::new();
    for (i, sig) in entries(&result["signatures"]).iter().enumerate() {
        let label = sig["label"].as_str().unwrap_or("?");
        let marker = if i == active_sig { "▶ " } else { "  " };
        lines.push(format!("{marker}{label}"));
        if i == active_sig {
            let active = as_index(&result["activeParameter"]).or_else(|| as_index(&sig["activeParameter"])).unwrap_or(0);
            let param = entries(&sig["parameters"]).get(active).map_or("", |p| parameter_label(p, label));
            if !param.is_empty() {
                lines.push(format!("  active param: {param}"));
            }
        }
        let doc = &sig["documentation"];
        if let Some(text) = doc["value"].as_str().or_else(|| doc.as_str()).filter(|t| !t.is_empty()) {
            lines.push(format!("  {text}"));
        }
    }
    joined(&lines).unwrap_or_else(|| "No signature help found.".into())
}

pub fn format_code_actions(resp: &Value) -> String {
    let lines: Vec<String> = entries(&resp["result"])
        .iter()
        .map(|a| {
            let title = a["title"].as_str().or_else(|| a["command"]["title"].as_str()).unwrap_or("?");
            format!("{title}{}", suffix(a, "kind", " [", "]"))
        })
        .collect();
    joined(&lines).unwrap_or_else(|| "No code actions available.".into())
}

/// The edits of a rename, as `path:line:col  old → new` for each changed name.
/// Servers may send minimal edits (kotlin-lsp 271 renames `result` to `total` by
/// deleting `resul` and inserting `otal`), so the edits are applied to the file
/// on disk and each changed span is widened to the whole identifier around it.
pub fn format_rename(resp: &Value) -> String {
    format_rename_with(resp, |path| std::fs::read_to_string(path).ok())
}

fn format_rename_with(resp: &Value, read: impl Fn(&str) -> Option<String>) -> String {
    let Some(result) = result(resp) else {
        return "No rename result.".into();
    };
    let edit_lines = |uri: Option<&str>, edits: &Value| {
        let path = uri.map_or("?", uri_to_path);
        rename_lines(path, read(path).as_deref(), entries(edits))
    };
    // documentChanges (preferred) or changes map
    let lines: Vec<String> = if let Some(changes) = result["documentChanges"].as_array() {
        changes.iter().flat_map(|c| edit_lines(c["textDocument"]["uri"].as_str(), &c["edits"])).collect()
    } else {
        let changes = result["changes"].as_object().into_iter().flatten();
        changes.flat_map(|(uri, edits)| edit_lines(Some(uri), edits)).collect()
    };
    joined(&lines).unwrap_or_else(|| "No changes.".into())
}

/// A text edit within one line of a file: 0-based line, and characters on it.
struct LineEdit<'a> {
    line: usize,
    chars: Range<usize>,
    new_text: &'a str,
}

impl<'a> LineEdit<'a> {
    /// `None` for an edit that spans lines, or that does not fit the file, whose lines
    /// are `src`.
    fn new(edit: &'a Value, src: &[Vec<char>]) -> Option<Self> {
        let (start, end) = (&edit["range"]["start"], &edit["range"]["end"]);
        let line = as_index(&start["line"])?;
        let chars = as_index(&start["character"])?..as_index(&end["character"])?;
        let new_text = edit["newText"].as_str().unwrap_or("");
        let is_one_line = as_index(&end["line"])? == line && !new_text.contains('\n');
        let fits = chars.start <= chars.end && chars.end <= src.get(line)?.len();
        (is_one_line && fits).then_some(LineEdit { line, chars, new_text })
    }
}

/// A part of a line that edits change, widened to the identifiers around them.
struct ChangedSpan {
    line: usize,
    chars: Range<usize>,
    /// What replaces the part of the span before `applied`.
    new: String,
    applied: usize,
}

impl ChangedSpan {
    /// The span around the character `at` of `line`, with nothing changed yet.
    fn around(at: usize, line: usize, src: &[char]) -> Self {
        let start = src[..at].iter().rposition(|c| !is_ident(*c)).map_or(0, |i| i + 1);
        ChangedSpan { line, chars: start..start, new: String::new(), applied: start }
    }

    /// Apply the next edit on the line, which starts within the span or at its end.
    fn apply(&mut self, edit: &LineEdit, src: &[char]) {
        self.new.extend(&src[self.applied..edit.chars.start.max(self.applied)]);
        self.new.push_str(edit.new_text);
        self.applied = self.applied.max(edit.chars.end);
        let after = &src[edit.chars.end..];
        let end = edit.chars.end + after.iter().take_while(|c| is_ident(**c)).count();
        self.chars.end = self.chars.end.max(end);
    }
}

/// The output lines for one file's edits. An edit that spans lines, or one that
/// does not fit the file (or no file), is shown as its range and new text.
fn rename_lines(path: &str, text: Option<&str>, edits: &[Value]) -> Vec<String> {
    let src: Vec<Vec<char>> = text.map_or_default(|t| t.lines().map(|l| l.chars().collect()).collect());
    let mut on_one_line = Vec::new();
    let mut out = Vec::new();
    for edit in edits {
        if let Some(edit) = LineEdit::new(edit, &src) {
            on_one_line.push(edit);
        } else {
            let end = line_col(&edit["range"]["end"]).unwrap_or_else(|| "?:?".into());
            let new_text = edit["newText"].as_str().unwrap_or("");
            out.push(format!("{path}:{}-{end}  →  {new_text}", start_of(&edit["range"])));
        }
    }
    on_one_line.sort_by_key(|e| [e.line, e.chars.start, e.chars.end]);

    // Edits whose spans touch are one change.
    let mut spans: Vec<ChangedSpan> = Vec::new();
    for edit in &on_one_line {
        let line = &src[edit.line];
        match spans.last_mut() {
            Some(span) if span.line == edit.line && edit.chars.start <= span.chars.end => span.apply(edit, line),
            _ => {
                let mut span = ChangedSpan::around(edit.chars.start, edit.line, line);
                span.apply(edit, line);
                spans.push(span);
            }
        }
    }
    out.extend(spans.into_iter().map(|ChangedSpan { line, chars, new, applied }| {
        let old: String = src[line][chars.clone()].iter().collect();
        let rest: String = src[line][applied..chars.end].iter().collect();
        format!("{path}:{}:{}  {old} → {new}{rest}", line + 1, chars.start + 1)
    }));
    out
}

// Fallback legend, used only when the server's initialize response carries
// none (the order kotlin-lsp 262.x declared).  The server's own legend from
// `semanticTokensProvider.legend` takes precedence.
const TOKEN_TYPES: &[&str] = &[
    "namespace",
    "class",
    "enum",
    "interface",
    "struct",
    "typeParameter",
    "type",
    "parameter",
    "variable",
    "property",
    "enumMember",
    "event",
    "function",
    "method",
    "macro",
    "keyword",
    "modifier",
    "comment",
    "string",
    "number",
    "regexp",
    "operator",
    "decorator",
];
const TOKEN_MODIFIERS: &[&str] = &[
    "declaration",
    "definition",
    "readonly",
    "static",
    "deprecated",
    "abstract",
    "async",
    "modification",
    "documentation",
    "defaultLibrary",
];

pub fn format_semantic_tokens(resp: &Value, caps: &Value) -> String {
    let legend = &caps["semanticTokensProvider"]["legend"];
    let from_legend = |key: &str, fallback: &[&'static str]| -> Vec<String> {
        match legend[key].as_array() {
            Some(a) => a.iter().map(|v| v.as_str().unwrap_or("unknown").to_string()).collect(),
            None => fallback.iter().map(ToString::to_string).collect(),
        }
    };
    let token_types = from_legend("tokenTypes", TOKEN_TYPES);
    let token_modifiers = from_legend("tokenModifiers", TOKEN_MODIFIERS);

    let nums: Vec<u64> = entries(&resp["result"]["data"]).iter().filter_map(Value::as_u64).collect();
    let (tokens, leftover) = nums.as_chunks::<5>();
    if !leftover.is_empty() {
        return format!("Unexpected token data length: {}", nums.len());
    }

    let mut lines = Vec::new();
    // Each token gives its place relative to the one before it.
    let (mut line, mut start) = (0, 0);
    for &[delta_line, delta_start, length, token_type, modifiers] in tokens {
        line += delta_line;
        start = if delta_line > 0 { delta_start } else { start + delta_start };
        let type_name = usize::try_from(token_type).ok().and_then(|t| token_types.get(t)).map_or("unknown", String::as_str);
        // Bit n of the number stands for modifier n.
        let modifiers: Vec<&String> =
            token_modifiers.iter().take(64).enumerate().filter(|(n, _)| modifiers & (1 << n) != 0).map(|(_, m)| m).collect();
        lines.push(format!("line {}:{} len={length} — {type_name}{}", line + 1, start + 1, in_parentheses(&modifiers)));
    }
    joined(&lines).unwrap_or_else(|| "No semantic tokens.".into())
}

pub fn format_inlay_hints(resp: &Value) -> String {
    let lines: Vec<String> = entries(&resp["result"])
        .iter()
        .map(|h| {
            let place = line_col(&h["position"]).unwrap_or_else(|| "?:?".into());
            let label = match &h["label"] {
                Value::String(s) => s.clone(),
                Value::Array(parts) => parts.iter().filter_map(|p| p["value"].as_str()).collect(),
                _ => "?".into(),
            };
            let kind = match h["kind"].as_u64() {
                Some(1) => " [type]",
                Some(2) => " [param]",
                _ => "",
            };
            format!("line {place}{kind}  {label}")
        })
        .collect();
    joined(&lines).unwrap_or_else(|| "No inlay hints.".into())
}

fn completion_kind(kind: u64) -> Option<&'static str> {
    Some(match kind {
        1 => "Text",
        2 => "Method",
        3 => "Function",
        4 => "Constructor",
        5 => "Field",
        6 => "Variable",
        7 => "Class",
        8 => "Interface",
        9 => "Module",
        10 => "Property",
        13 => "Enum",
        14 => "Keyword",
        15 => "Snippet",
        25 => "TypeParam",
        _ => return None,
    })
}

/// The answers `query context` puts together.
pub struct ContextAnswers {
    pub hover: Value,
    pub definition: Value,
    pub references: Value,
    pub diagnostics: Value,
}

pub fn format_context(answers: &ContextAnswers, source: Option<&str>, profile: &dyn ServerProfile) -> String {
    let references = unique_locations(entries(&answers.references["result"]));
    let sections = [
        ("## Hover".to_owned(), hover_text(&answers.hover, profile)),
        ("## Definition".to_owned(), locations_text(&answers.definition)),
        (format!("## References ({})", references.len()), first_of(&references, 12)),
        ("## Diagnostics".to_owned(), diagnostics_text(&answers.diagnostics, &Shown::ByProfile { profile, source })),
    ];
    let shown: Vec<String> = sections.into_iter().filter_map(|(title, text)| Some(format!("{title}\n{}\n", text?))).collect();
    let text = if shown.is_empty() { "No information available.\n".to_owned() } else { shown.join("\n") };
    format!("{text}---\n")
}

/// The first `max` of `lines`, and how many more there are. `None` if there are none.
fn first_of(lines: &[String], max: usize) -> Option<String> {
    let mut text = joined(&lines[..lines.len().min(max)])?;
    if lines.len() > max {
        let _ = write!(text, "\n... and {} more", lines.len() - max);
    }
    Some(text)
}

pub fn format_completion(resp: &Value) -> String {
    let result = &resp["result"];
    let items = if result.is_array() { result } else { &result["items"] };
    let lines: Vec<String> = entries(items)
        .iter()
        .map(|item| {
            let label = item["label"].as_str().unwrap_or("?");
            let kind = item["kind"].as_u64().and_then(completion_kind).map_or_default(|k| format!("[{k}] "));
            format!("{kind}{label}{}", detail(item))
        })
        .collect();
    first_of(&lines, 30).unwrap_or_else(|| "No completions.".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::servers;
    use serde_json::json;

    fn edit(line: u64, start: u64, end: u64, new_text: &str) -> Value {
        json!({"range": {"start": {"line": line, "character": start}, "end": {"line": line, "character": end}}, "newText": new_text})
    }

    fn rename(edits: &[Value], src: &str) -> String {
        let resp = json!({"result": {"documentChanges": [{"textDocument": {"uri": "file:///p/A.kt", "version": 1}, "edits": edits}]}});
        format_rename_with(&resp, |path| (path == "/p/A.kt").then(|| src.to_owned()))
    }

    const RENAME_SRC: &str = "fun f() {\n    val result = 1\n    println(result + result)\n}\n";

    #[test]
    fn a_minimal_insert_is_shown_as_the_whole_new_name() {
        // kotlin-lsp 271 renames `result` to `resultX` by inserting `X` after it.
        let out = rename(&[edit(1, 14, 14, "X"), edit(2, 18, 18, "X"), edit(2, 27, 27, "X")], RENAME_SRC);
        assert_eq!(out, "/p/A.kt:2:9  result → resultX\n/p/A.kt:3:13  result → resultX\n/p/A.kt:3:22  result → resultX");
    }

    #[test]
    fn a_delete_and_an_insert_in_one_name_are_shown_as_one_change() {
        // kotlin-lsp 271 renames `result` to `total` by deleting `resul`, keeping
        // the `t` and inserting `otal` after it; here in reverse order, too.
        let out = rename(&[edit(1, 8, 13, ""), edit(1, 14, 14, "otal")], RENAME_SRC);
        assert_eq!(out, "/p/A.kt:2:9  result → total");
        let out = rename(&[edit(2, 27, 27, "otal"), edit(2, 18, 18, "otal"), edit(2, 21, 26, ""), edit(2, 12, 17, "")], RENAME_SRC);
        assert_eq!(out, "/p/A.kt:3:13  result → total\n/p/A.kt:3:22  result → total");
    }

    #[test]
    fn a_whole_name_edit_and_the_changes_map_are_shown_the_same_way() {
        let resp = json!({"result": {"changes": {"file:///p/A.kt": [edit(1, 8, 14, "total")]}}});
        let out = format_rename_with(&resp, |_| Some(RENAME_SRC.to_owned()));
        assert_eq!(out, "/p/A.kt:2:9  result → total");
    }

    #[test]
    fn without_the_file_an_edit_is_shown_as_its_range() {
        let resp = json!({"result": {"changes": {"file:///p/Gone.kt": [edit(1, 14, 14, "X")]}}});
        assert_eq!(format_rename_with(&resp, |_| None), "/p/Gone.kt:2:15-2:15  →  X");
        assert_eq!(format_rename_with(&json!({"result": null}), |_| None), "No rename result.");
    }

    #[test]
    fn command_links_become_their_text_and_normal_links_stay() {
        let md = "[run](command:foo?x) and [docs](https://example.com)";
        assert_eq!(format_hover(&hover(md), &*servers::generic()), "run and [docs](https://example.com)");
    }

    fn hover(md: &str) -> Value {
        json!({"result": {"contents": {"kind": "markdown", "value": md}}})
    }

    #[test]
    fn hover_links_follow_the_profile_then_the_generic_clean_up() {
        let md = "From [`a.B`](command:jetbrains.navigateToLocation?%5B%22file%3A%2F%2F%2Fx%2FB.java%22%2C5%2C19%5D), [run](command:foo)";
        // kotlin-lsp: its place links become a place; the other link becomes its text.
        let kotlin = servers::by_name("kotlin-lsp").unwrap();
        assert_eq!(format_hover(&hover(md), &*kotlin), "From `a.B` (/x/B.java:6:20), run");
        // Another server: every command link is just its text.
        assert_eq!(format_hover(&hover(md), &*servers::generic()), "From `a.B`, run");
    }

    fn symbol(uri: &str) -> Value {
        json!({"name": "f", "kind": 12, "containerName": "p",
            "location": {"uri": uri, "range": {"start": {"line": 0, "character": 4}, "end": {"line": 0, "character": 5}}}})
    }

    #[test]
    fn workspace_symbols_are_shown_once_and_the_profile_can_drop_some() {
        let own_jar = "jar:///p/app/build/intermediates/x/classes.jar!/AKt.class";
        let resp = json!({"result": [symbol("file:///a.kt"), symbol("file:///a.kt"), symbol(own_jar)]});
        // Identical entries collapse; a profile that doesn't know the jar keeps it.
        assert_eq!(format_workspace_symbols(&resp, &*servers::generic()).lines().count(), 2);
        // kotlin-lsp's profile drops the project's own compiled jar.
        let out = format_workspace_symbols(&resp, &*servers::by_name("kotlin-lsp").unwrap());
        assert_eq!(out.lines().count(), 1, "{out}");
    }

    fn function_name_warning() -> Value {
        json!({"code": "FunctionName", "severity": 2,
               "message": "Function name 'Foo' should start with a lowercase letter",
               "range": {"start": {"line": 1, "character": 4}, "end": {"line": 1, "character": 7}}})
    }

    fn diagnostics(items: &[Value]) -> Value {
        json!({"result": {"items": items}})
    }

    fn by_profile<'a>(profile: &'a dyn ServerProfile, src: &'a str) -> Shown<'a> {
        Shown::ByProfile { profile, source: Some(src) }
    }

    #[test]
    fn diagnostics_go_through_the_profile_and_all_shows_everything() {
        let src = "@Composable\nfun Foo() {}\n";
        let resp = diagnostics(&[function_name_warning()]);
        let kotlin = servers::by_name("kotlin-lsp").unwrap();
        assert_eq!(format_diagnostics(&resp, &by_profile(&*kotlin, src)), "No diagnostics.");
        assert!(format_diagnostics(&resp, &Shown::All).contains("Foo"));
        // Another server's diagnostics are shown whatever the source says.
        assert!(format_diagnostics(&resp, &by_profile(&*servers::generic(), src)).contains("Foo"));
    }

    #[test]
    fn a_kept_diagnostic_next_to_a_hidden_one_is_still_listed() {
        let src = "@Composable\nfun Foo() {}\n";
        let other = json!({"code": "SomethingElse", "severity": 2, "message": "unused",
                           "range": {"start": {"line": 1, "character": 4}, "end": {"line": 1, "character": 7}}});
        let resp = diagnostics(&[function_name_warning(), other]);
        let out = format_diagnostics(&resp, &by_profile(&*servers::by_name("kotlin-lsp").unwrap(), src));
        assert_eq!(out.lines().count(), 1, "{out}");
        assert!(out.contains("unused"));
    }

    #[test]
    fn a_missing_place_is_not_shown_as_the_first_line() {
        // `workspace/symbol` may give a location without a range.
        assert_eq!(format_location(&json!({"uri": "file:///a.rs"})), "/a.rs");
        let resp = diagnostics(&[json!({"severity": 1, "message": "m"})]);
        assert_eq!(format_diagnostics(&resp, &Shown::All), "[ERROR] line ?:? — m");
    }

    #[test]
    fn a_definition_can_be_a_location_or_a_list_of_locations_or_links() {
        let range = json!({"start": {"line": 1, "character": 2}, "end": {"line": 1, "character": 3}});
        let location = json!({"uri": "file:///a.rs", "range": range});
        let link = json!({"targetUri": "file:///a.rs", "targetRange": range, "targetSelectionRange": range});
        for result in [location.clone(), json!([location, location]), json!([link])] {
            assert_eq!(format_locations(&json!({"result": result}), "none"), "/a.rs:2:3");
        }
        for result in [Value::Null, json!([])] {
            assert_eq!(format_locations(&json!({"result": result}), "none"), "none");
        }
    }

    #[test]
    fn a_long_list_ends_with_how_many_more_there_are() {
        let lines = |n: usize| (0..n).map(|i| i.to_string()).collect::<Vec<_>>();
        assert_eq!(first_of(&lines(0), 2), None);
        assert_eq!(first_of(&lines(2), 2).as_deref(), Some("0\n1"));
        assert_eq!(first_of(&lines(5), 2).as_deref(), Some("0\n1\n... and 3 more"));
    }
}
