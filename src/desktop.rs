//! Sessions of the Claude desktop app on macOS.
//!
//! The app keeps one small JSON record per session. Only the few fields
//! below are read. The records carry much more (tool lists, system
//! reminders), and none of that is copied into the index.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// What the index keeps of one desktop record.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Desktop {
    /// The app's own session id, `local_…`.
    pub id: String,
    /// The Claude Code session id, which is the transcript's file name.
    pub cli_id: String,
    pub cwd: String,
    pub branch: String,
    pub title: String,
    pub archived: bool,
    /// Milliseconds since the epoch.
    pub created: i64,
    pub updated: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Raw {
    session_id: Option<String>,
    cli_session_id: Option<String>,
    cwd: Option<String>,
    branch: Option<String>,
    title: Option<String>,
    is_archived: Option<bool>,
    created_at: Option<f64>,
    last_activity_at: Option<f64>,
}

/// Where the app keeps its records, on the platforms that have it.
pub fn root() -> Option<PathBuf> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let home = PathBuf::from(std::env::var_os("HOME")?);
    Some(home.join("Library/Application Support/Claude/claude-code-sessions"))
}

/// Whether `name` is the file name of a session record.
pub fn is_record(name: &str) -> bool {
    name.starts_with("local_") && name.ends_with(".json")
}

/// Reads one record. Anything that is not a JSON object with a session id
/// and a Claude Code session id is skipped.
pub fn parse(raw: &[u8]) -> Option<Desktop> {
    let r: Raw = serde_json::from_slice(raw).ok()?;
    let id = r.session_id.filter(|s| !s.is_empty())?;
    let cli_id = r.cli_session_id.filter(|s| !s.is_empty())?;
    let created = r.created_at.unwrap_or(0.0) as i64;
    Some(Desktop {
        id,
        cli_id,
        cwd: r.cwd.unwrap_or_default(),
        branch: r.branch.unwrap_or_default(),
        title: r.title.unwrap_or_default(),
        archived: r.is_archived.unwrap_or(false),
        created,
        updated: r.last_activity_at.map_or(created, |t| t as i64),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_only_the_fields_it_needs() {
        let raw = br#"{"sessionId":"local_1","cliSessionId":"abc","cwd":"/acme/app",
            "title":"Fix the acme build","isArchived":true,"createdAt":1000,
            "lastActivityAt":5000,"enabledMcpTools":{"x":["y"]},"model":"m"}"#;
        let d = parse(raw).unwrap();
        assert_eq!(
            (d.id.as_str(), d.cli_id.as_str(), d.title.as_str()),
            ("local_1", "abc", "Fix the acme build")
        );
        assert!(d.archived);
        assert_eq!((d.created, d.updated), (1000, 5000));
        assert_eq!(d.branch, "");
    }

    #[test]
    fn skips_what_is_not_a_record() {
        assert!(parse(b"[1,2]").is_none());
        assert!(parse(b"not json").is_none());
        assert!(parse(br#"{"sessionId":"local_1"}"#).is_none());
        assert!(is_record("local_1.json"));
        assert!(!is_record("settings.json"));
    }
}
