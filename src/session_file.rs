use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Metadata stored on disk so that subsequent CLI invocations can find a
/// running daemon without the user supplying connection details each time.
///
/// What is an `Option` can be missing from the file, because an older lsp-client
/// wrote it before the field existed, or for the reason the field gives.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionInfo {
    pub workspace: String,
    pub server: String,
    pub language_id: Option<String>,
    pub pid: u32,
    pub socket: String,
    pub started_at: u64, // Unix timestamp seconds
    pub initialized: bool,
    /// The server's own log file, if it announced one (kotlin-lsp does).
    pub server_log: Option<String>,
    /// Where the daemon writes the server's stderr (see [`stderr_path`]); `None`
    /// when it is not captured (`--verbose` shows it on the terminal instead).
    pub server_stderr: Option<String>,
    /// Name of the server profile in use (see `servers`).
    pub profile: Option<String>,
    /// lsp-client version that started the daemon.
    pub version: Option<String>,
    /// Identifies the build of the binary that started the daemon (see
    /// [`build_id`], which cannot always tell).
    pub build: Option<String>,
}

/// Identifies this build of lsp-client: the modification time of the running
/// executable. The version number stays the same across rebuilds and
/// `cargo install` from a newer checkout; the executable's time does not.
/// `None` if it cannot be read.
pub fn build_id() -> Option<String> {
    let modified = std::env::current_exe().and_then(std::fs::metadata).and_then(|m| m.modified()).ok()?;
    let age = modified.duration_since(std::time::SystemTime::UNIX_EPOCH).ok()?;
    Some(format!("{}.{:09}", age.as_secs(), age.subsec_nanos()))
}

/// Stable, deterministic hash of a workspace path used as the session filename.
/// We roll our own so we don't need a crypto dependency — collision resistance
/// across different paths on the same machine is all we need.
fn workspace_hash(path: &str) -> String {
    let mut h: u64 = 5381;
    for b in path.bytes() {
        h = h.wrapping_mul(31).wrapping_add(u64::from(b));
    }
    format!("{h:016x}")
}

fn sessions_dir() -> PathBuf {
    let cache = std::env::var("XDG_CACHE_HOME").map_or_else(
        |_| {
            let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
            PathBuf::from(home).join(".cache")
        },
        PathBuf::from,
    );
    cache.join("lsp-client").join("sessions")
}

pub fn session_path(workspace: &str) -> PathBuf {
    sessions_dir().join(format!("{}.json", workspace_hash(workspace)))
}

/// Where the daemon for `workspace` writes its language server's stderr, next to
/// the session file. Known from the workspace alone, so `session start` can read
/// it when the daemon died before it wrote the session file.
pub fn stderr_path(workspace: &str) -> PathBuf {
    sessions_dir().join(format!("{}.stderr", workspace_hash(workspace)))
}

/// Where the daemon for `workspace` leaves the reason it could not start, for
/// `session start` to show: without --verbose the daemon's own stderr is not kept.
pub fn startup_error_path(workspace: &str) -> PathBuf {
    sessions_dir().join(format!("{}.error", workspace_hash(workspace)))
}

impl SessionInfo {
    pub fn load(workspace: &str) -> Option<Self> {
        let text = std::fs::read_to_string(session_path(workspace)).ok()?;
        serde_json::from_str(&text).ok()
    }

    pub fn save(&self) -> std::io::Result<()> {
        let path = session_path(&self.workspace);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, serde_json::to_string(self)?)
    }

    pub fn delete(workspace: &str) {
        let _ = std::fs::remove_file(session_path(workspace));
    }

    /// A warning if the daemon was started by a different lsp-client build than
    /// this one: it may not understand newer requests, and would answer them
    /// with an error that is easy to miss.
    pub fn version_mismatch_warning(&self) -> Option<String> {
        self.mismatch_warning(env!("CARGO_PKG_VERSION"), build_id().as_deref())
    }

    fn mismatch_warning(&self, ours: &str, our_build: Option<&str>) -> Option<String> {
        let fix = "run `lsp-client session stop` so the next command starts a matching one.";
        if self.version.as_deref() != Some(ours) {
            let theirs = self.version.as_deref().unwrap_or("an older version");
            return Some(format!("Warning: the daemon was started by lsp-client {theirs}, this is {ours}: {fix}"));
        }
        // Same version number: compare builds, unless either side cannot tell.
        let is_other_build = self.build.as_deref().zip(our_build).is_some_and(|(theirs, ours)| theirs != ours);
        is_other_build.then(|| format!("Warning: the daemon was started by a different build of lsp-client {ours}: {fix}"))
    }

    /// Returns true if the daemon process is still running.
    pub fn is_alive(&self) -> bool {
        std::process::Command::new("kill")
            .args(["-0", &self.pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
}

pub fn unix_timestamp() -> u64 {
    use std::time::SystemTime;
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(version: &str) -> SessionInfo {
        SessionInfo {
            workspace: "/w".into(),
            server: "s".into(),
            language_id: Some("x".into()),
            pid: 1,
            socket: "/s".into(),
            started_at: 0,
            initialized: true,
            server_log: None,
            server_stderr: None,
            profile: None,
            version: Some(version.into()),
            build: Some("100.000000000".into()),
        }
    }

    #[test]
    fn same_version_and_build_does_not_warn() {
        assert!(info("1.0.0").mismatch_warning("1.0.0", Some("100.000000000")).is_none());
    }

    #[test]
    fn other_or_missing_version_warns() {
        let w = info("0.0.1").mismatch_warning("1.0.0", Some("100.000000000")).unwrap();
        assert!(w.contains("0.0.1") && w.contains("this is 1.0.0") && w.contains("session stop"));
        let old = SessionInfo { version: None, ..info("") };
        assert!(old.mismatch_warning("1.0.0", Some("100.000000000")).unwrap().contains("an older version"));
    }

    #[test]
    fn same_version_from_another_build_warns() {
        let w = info("1.0.0").mismatch_warning("1.0.0", Some("200.000000000")).unwrap();
        assert!(w.contains("different build of lsp-client 1.0.0"), "{w}");
    }

    #[test]
    fn an_unknown_build_on_either_side_does_not_warn() {
        assert!(info("1.0.0").mismatch_warning("1.0.0", None).is_none());
        let old = SessionInfo { build: None, ..info("1.0.0") };
        assert!(old.mismatch_warning("1.0.0", Some("200.000000000")).is_none());
    }

    #[test]
    fn a_file_from_the_first_version_can_still_be_read() {
        let text = r#"{"workspace":"/w","server":"s","pid":1,"socket":"/s","started_at":5,"initialized":true}"#;
        let info: SessionInfo = serde_json::from_str(text).unwrap();
        assert_eq!((info.started_at, info.version, info.language_id), (5, None, None));
    }

    #[test]
    fn this_build_has_an_id() {
        assert!(build_id().is_some());
    }
}
