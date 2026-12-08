//! Sessions of the Claude desktop app on macOS.
//!
//! The app keeps one small JSON record per session. Only the few fields
//! below are read. The records carry much more (tool lists, system
//! reminders), and none of that is copied into the index.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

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

/// A timestamp in milliseconds that can be believed: after the epoch and
/// no more than a year ahead.
fn sane(ms: Option<f64>) -> Option<i64> {
    let limit = chrono::Utc::now().timestamp_millis() + 366 * 86_400_000;
    ms.filter(|t| *t > 0.0 && *t <= limit as f64)
        .map(|t| t as i64)
}

/// Reads one record. `mtime` (milliseconds) is the file's modification
/// time, used when the record has no believable timestamps. Anything that
/// is not a JSON object with a session id and a Claude Code session id is
/// skipped. Each field is read on its own: one of the wrong type is left
/// out and does not cost the record.
pub fn parse(raw: &[u8], mtime: i64) -> Option<Desktop> {
    let v: Value = serde_json::from_slice(raw).ok()?;
    let text = |key: &str| v[key].as_str().map(str::to_owned);
    let id = text("sessionId").filter(|s| !s.is_empty())?;
    let cli_id = text("cliSessionId").filter(|s| !s.is_empty())?;
    let created = sane(v["createdAt"].as_f64());
    let updated = sane(v["lastActivityAt"].as_f64());
    Some(Desktop {
        id,
        cli_id,
        cwd: text("cwd").unwrap_or_default(),
        branch: text("branch").unwrap_or_default(),
        title: text("title").unwrap_or_default(),
        archived: v["isArchived"].as_bool().unwrap_or(false),
        created: created.unwrap_or(mtime),
        updated: updated.or(created).unwrap_or(mtime),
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
        let d = parse(raw, 9).unwrap();
        assert_eq!(
            (d.id.as_str(), d.cli_id.as_str(), d.title.as_str()),
            ("local_1", "abc", "Fix the acme build")
        );
        assert!(d.archived);
        assert_eq!((d.created, d.updated), (1000, 5000));
        assert_eq!(d.branch, "");
    }

    #[test]
    fn a_wrong_typed_field_does_not_drop_the_record() {
        let raw = br#"{"sessionId":"local_1","cliSessionId":"abc","cwd":7,
            "title":["x"],"isArchived":"yes","branch":null,"createdAt":"soon"}"#;
        let d = parse(raw, 4242).unwrap();
        assert_eq!(
            (d.cwd.as_str(), d.title.as_str(), d.archived),
            ("", "", false)
        );
        assert_eq!((d.created, d.updated), (4242, 4242));
        // A wrong-typed id still skips the record.
        assert!(parse(br#"{"sessionId":1,"cliSessionId":"abc"}"#, 1).is_none());
    }

    #[test]
    fn timestamps_keep_milliseconds_and_reject_nonsense() {
        let ok = br#"{"sessionId":"l","cliSessionId":"c","createdAt":1700000000123,
            "lastActivityAt":1700000009456}"#;
        let d = parse(ok, 1).unwrap();
        assert_eq!(
            (d.created, d.updated),
            (1_700_000_000_123, 1_700_000_009_456)
        );
        let bad = br#"{"sessionId":"l","cliSessionId":"c","createdAt":1700000000123,
            "lastActivityAt":99999999999999999}"#;
        assert_eq!(parse(bad, 1).unwrap().updated, 1_700_000_000_123);
        let late = br#"{"sessionId":"l","cliSessionId":"c","createdAt":1700000000123,"lastActivityAt":-5}"#;
        assert_eq!(parse(late, 1).unwrap().updated, 1_700_000_000_123);
        let neg = br#"{"sessionId":"l","cliSessionId":"c","createdAt":-5,"lastActivityAt":0}"#;
        let d = parse(neg, 777).unwrap();
        assert_eq!((d.created, d.updated), (777, 777));
    }

    #[test]
    fn skips_what_is_not_a_record() {
        assert!(parse(b"[1,2]", 1).is_none());
        assert!(parse(b"not json", 1).is_none());
        assert!(parse(br#"{"sessionId":"local_1"}"#, 1).is_none());
        assert!(is_record("local_1.json"));
        assert!(!is_record("settings.json"));
    }
}
