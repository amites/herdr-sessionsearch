use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::config;
use crate::desktop::{self, Desktop};
use crate::parse::{self, Agent, Session};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS sessions(
  rowid INTEGER PRIMARY KEY,
  machine TEXT NOT NULL,
  agent TEXT NOT NULL,
  id TEXT NOT NULL,
  cwd TEXT NOT NULL,
  title TEXT NOT NULL,
  started INTEGER NOT NULL,
  updated INTEGER NOT NULL,
  turns INTEGER NOT NULL,
  indexed INTEGER NOT NULL,
  path TEXT,
  stamp TEXT,
  UNIQUE(machine, agent, id)
);
CREATE INDEX IF NOT EXISTS sessions_path ON sessions(path);
CREATE INDEX IF NOT EXISTS sessions_indexed ON sessions(indexed);
CREATE VIRTUAL TABLE IF NOT EXISTS messages USING fts5(
  text, role UNINDEXED, ts UNINDEXED, session UNINDEXED,
  tokenize = 'unicode61 remove_diacritics 2'
);
CREATE TABLE IF NOT EXISTS sources(name TEXT PRIMARY KEY, synced INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS desktop(
  machine TEXT NOT NULL,
  id TEXT NOT NULL,
  cli_id TEXT NOT NULL,
  cwd TEXT NOT NULL,
  branch TEXT NOT NULL,
  title TEXT NOT NULL,
  archived INTEGER NOT NULL,
  created INTEGER NOT NULL,
  updated INTEGER NOT NULL,
  indexed INTEGER NOT NULL,
  path TEXT,
  stamp TEXT,
  PRIMARY KEY(machine, id)
);
CREATE INDEX IF NOT EXISTS desktop_cli ON desktop(machine, cli_id);
CREATE INDEX IF NOT EXISTS desktop_indexed ON desktop(indexed);
CREATE TABLE IF NOT EXISTS summaries(
  machine TEXT NOT NULL,
  agent TEXT NOT NULL,
  id TEXT NOT NULL,
  summary TEXT NOT NULL,
  model TEXT NOT NULL,
  stamp TEXT NOT NULL,
  created INTEGER NOT NULL,
  indexed INTEGER NOT NULL,
  PRIMARY KEY(machine, agent, id)
);
CREATE INDEX IF NOT EXISTS summaries_indexed ON summaries(indexed);
";

/// The kinds of export line besides sessions, which an older version cannot
/// read, so they are only sent when asked for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct With {
    pub desktop: bool,
    pub summaries: bool,
}

impl With {
    pub const ALL: With = With {
        desktop: true,
        summaries: true,
    };

    /// Reads a list such as `desktop,summaries`.
    pub fn parse(list: &str) -> Result<With> {
        let mut with = With::default();
        for kind in list.split(',').filter(|k| !k.is_empty()) {
            match kind {
                "desktop" => with.desktop = true,
                "summaries" => with.summaries = true,
                other => anyhow::bail!("unknown kind {other} (expected desktop or summaries)"),
            }
        }
        Ok(with)
    }

    pub fn list(self) -> String {
        [(self.desktop, "desktop"), (self.summaries, "summaries")]
            .iter()
            .filter(|(on, _)| *on)
            .map(|(_, n)| *n)
            .collect::<Vec<_>>()
            .join(",")
    }
}

/// The newest schema version; see `migrate`.
const VERSION: i64 = 2;

/// Longest conversation text `Index::conversation` returns, in bytes.
const MAX_CONVERSATION: usize = 60_000;

/// A session as it travels between machines.
#[derive(Serialize, Deserialize)]
pub struct Record {
    pub machine: String,
    pub agent: Agent,
    pub indexed: i64,
    /// Where the transcript is on its machine.
    #[serde(default)]
    pub path: Option<String>,
    pub session: Session,
}

/// A desktop app record as it travels between machines.
#[derive(Serialize, Deserialize)]
pub struct DesktopRecord {
    pub machine: String,
    pub indexed: i64,
    pub desktop: Desktop,
}

/// A cached summary of a session.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Summary {
    pub summary: String,
    pub model: String,
    /// What the session looked like when it was summarized.
    pub stamp: String,
    /// Milliseconds since the epoch.
    pub created: i64,
}

/// A summary as it travels between machines.
#[derive(Serialize, Deserialize)]
pub struct SummaryRecord {
    /// The machine the summarized session belongs to.
    pub machine: String,
    pub agent: Agent,
    pub id: String,
    pub indexed: i64,
    #[serde(flatten)]
    pub summary: Summary,
}

/// One line of an export. Lines of sessions are the oldest kind; the
/// other two are told apart by their own fields.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub enum Item {
    Session(Record),
    Desktop(DesktopRecord),
    Summary(SummaryRecord),
}

impl Item {
    pub fn machine(&self) -> &str {
        match self {
            Item::Session(r) => &r.machine,
            Item::Desktop(r) => &r.machine,
            Item::Summary(r) => &r.machine,
        }
    }

    pub fn indexed(&self) -> i64 {
        match self {
            Item::Session(r) => r.indexed,
            Item::Desktop(r) => r.indexed,
            Item::Summary(r) => r.indexed,
        }
    }
}

/// The desktop app's side of a session.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DesktopInfo {
    pub id: String,
    pub title: String,
    pub archived: bool,
    /// False when the app's record names a transcript that is not indexed.
    pub transcript: bool,
}

#[derive(Clone)]
pub struct Hit {
    pub machine: String,
    pub agent: Agent,
    pub id: String,
    pub cwd: String,
    pub title: String,
    /// Seconds since the epoch.
    pub updated: i64,
    /// The later of the transcript's time and the desktop app's, in
    /// milliseconds.
    pub updated_ms: i64,
    pub messages: i64,
    /// The best matching text, with matches between `\x01` and `\x02`.
    pub snippet: Option<String>,
    /// The transcript on its machine; none for a desktop-only session.
    pub path: Option<String>,
    pub branch: String,
    pub desktop: Option<DesktopInfo>,
}

impl Hit {
    /// The session as the JSON commands print it. Times are milliseconds.
    /// `target` is the SSH target of its machine; it is left out for a
    /// session on this machine.
    pub fn json(&self, me: &str, target: Option<&str>) -> serde_json::Value {
        let transcript = self.desktop.as_ref().is_none_or(|d| d.transcript);
        serde_json::json!({
            "machine": self.machine,
            "local": self.machine == me,
            "target": target.filter(|_| self.machine != me),
            "agent": self.agent.as_str(),
            "id": self.id,
            "path": self.path,
            "cwd": self.cwd,
            "branch": self.branch,
            "title": self.title,
            "updated": self.updated_ms,
            "turns": transcript.then_some(self.messages),
            "snippet": self.snippet.as_ref().map(|s| s.replace(['\u{1}', '\u{2}'], "")),
            "desktop": self.desktop,
        })
    }
}

pub struct Index {
    db: Connection,
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let path = e.path();
        match e.file_type() {
            Ok(t) if t.is_dir() => walk(&path, out),
            Ok(t) if t.is_file() => out.push(path),
            _ => {}
        }
    }
}

/// Changes whenever the log is appended to or rewritten.
fn stamp(path: &Path) -> Option<String> {
    let m = std::fs::metadata(path).ok()?;
    let mtime = m
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis();
    Some(format!("{mtime}:{}", m.len()))
}

/// Turns what the user typed into an FTS5 query: every word must appear,
/// as a prefix. Returns `None` when there is nothing to match.
pub fn fts_query(words: &[&str]) -> Option<String> {
    let terms: Vec<String> = words
        .iter()
        .map(|w| w.replace('"', ""))
        .filter(|w| w.chars().any(char::is_alphanumeric))
        .map(|w| format!("\"{w}\"*"))
        .collect();
    (!terms.is_empty()).then(|| terms.join(" "))
}

impl Index {
    pub fn open() -> Result<Self> {
        let dir = config::dir("XDG_DATA_HOME", ".local/share").join("herdr-sessionsearch");
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        Self::at(&dir.join("index.db"))
    }

    pub fn at(path: &Path) -> Result<Self> {
        let db = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        db.busy_timeout(std::time::Duration::from_secs(10))?;
        db.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")?;
        db.execute_batch(SCHEMA)?;
        migrate(&db)?;
        Ok(Index { db })
    }

    /// Indexes new and changed session logs and desktop app records on this
    /// machine and forgets deleted ones. Returns how many changed.
    pub fn scan(&mut self, me: &str) -> Result<usize> {
        Ok(self.scan_logs(me)? + self.scan_desktop(me, desktop::root().as_deref())?)
    }

    /// Reads the desktop app's records under `root`, skipping files that
    /// have not changed since the last scan.
    pub fn scan_desktop(&mut self, me: &str, root: Option<&Path>) -> Result<usize> {
        let Some(root) = root else { return Ok(0) };
        let known: HashMap<String, String> = {
            let mut q = self.db.prepare(
                "SELECT path, stamp FROM desktop WHERE machine = ?1 AND path IS NOT NULL",
            )?;
            q.query_map([me], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?
        };
        let mut files = Vec::new();
        walk(root, &mut files);
        let files: Vec<(PathBuf, String)> = files
            .into_iter()
            .filter(|p| {
                p.file_name()
                    .is_some_and(|n| desktop::is_record(&n.to_string_lossy()))
            })
            .filter_map(|p| stamp(&p).map(|st| (p, st)))
            .collect();
        let seen: HashSet<String> = files
            .iter()
            .map(|(p, _)| p.to_string_lossy().into_owned())
            .collect();
        let mut changed = 0;
        // Take the write lock up front: a deferred transaction that reads
        // first fails at once if another connection writes meanwhile.
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Forget deleted files first, so a copy of the same session in
        // another folder can take over in this scan.
        for path in known.keys().filter(|p| !seen.contains(*p)) {
            let cli: Vec<String> = {
                let mut q =
                    tx.prepare("SELECT cli_id FROM desktop WHERE machine = ?1 AND path = ?2")?;
                q.query_map(params![me, path], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()?
            };
            tx.execute(
                "DELETE FROM desktop WHERE machine = ?1 AND path = ?2",
                params![me, path],
            )?;
            for c in cli {
                index_desktop_title(&tx, me, &c)?;
            }
            changed += 1;
        }
        for (path, st) in &files {
            let key = path.to_string_lossy().into_owned();
            if known.get(&key) == Some(st) {
                continue;
            }
            let mtime = std::fs::metadata(path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_millis() as i64);
            let Some(d) = std::fs::read(path)
                .ok()
                .and_then(|raw| desktop::parse(&raw, mtime))
            else {
                continue;
            };
            if store_desktop(&tx, me, &d, Some(&key), Some(st))? {
                changed += 1;
            }
        }
        tx.commit()?;
        Ok(changed)
    }

    fn scan_logs(&mut self, me: &str) -> Result<usize> {
        let known: Vec<(String, String)> = {
            let mut q = self.db.prepare(
                "SELECT path, stamp FROM sessions WHERE machine = ?1 AND path IS NOT NULL",
            )?;
            q.query_map([me], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?
        };
        let known: std::collections::HashMap<String, String> = known.into_iter().collect();
        let mut seen = HashSet::new();
        let mut changed = 0;
        // Take the write lock up front: a deferred transaction that reads
        // first fails at once if another connection writes meanwhile.
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for agent in Agent::ALL {
            let mut files = Vec::new();
            walk(&agent.root(), &mut files);
            for path in files.into_iter().filter(|p| agent.is_log(p)) {
                let key = path.to_string_lossy().into_owned();
                let Some(st) = stamp(&path) else { continue };
                seen.insert(key.clone());
                if known.get(&key) == Some(&st) {
                    continue;
                }
                let Ok(log) = std::fs::read_to_string(&path) else {
                    continue;
                };
                let Some(s) = parse::parse(agent, &path, &log) else {
                    continue;
                };
                let origin = Origin {
                    path: Some(&key),
                    stamp: Some(&st),
                    local: true,
                };
                store_in(&tx, me, agent, &s, origin)?;
                changed += 1;
            }
        }
        for path in known.keys().filter(|p| !seen.contains(*p)) {
            tx.execute(
                "DELETE FROM messages WHERE session IN (SELECT rowid FROM sessions WHERE machine = ?1 AND path = ?2)",
                params![me, path],
            )?;
            tx.execute(
                "DELETE FROM sessions WHERE machine = ?1 AND path = ?2",
                params![me, path],
            )?;
            changed += 1;
        }
        tx.commit()?;
        Ok(changed)
    }

    /// Everything indexed at or after `since`: sessions with their
    /// messages, then, when asked for, desktop app records and summaries.
    pub fn export(
        &self,
        since: i64,
        with: With,
        mut emit: impl FnMut(Item) -> Result<()>,
    ) -> Result<()> {
        let mut q = self.db.prepare(
            "SELECT rowid, machine, agent, id, cwd, title, started, updated, indexed, path, branch
             FROM sessions WHERE indexed >= ?1 ORDER BY indexed",
        )?;
        let mut msgs = self.db.prepare(
            "SELECT role, ts, text FROM messages WHERE session = ?1 AND role NOT IN ('title', 'desktop') ORDER BY rowid",
        )?;
        let mut rows = q.query([since])?;
        while let Some(r) = rows.next()? {
            let rowid: i64 = r.get(0)?;
            let agent: String = r.get(2)?;
            let Some(agent) = Agent::from_str(&agent) else {
                continue;
            };
            let messages = msgs
                .query_map([rowid], |m| {
                    Ok(parse::Message {
                        role: m.get(0)?,
                        ts: m.get(1)?,
                        text: m.get(2)?,
                    })
                })?
                .collect::<rusqlite::Result<_>>()?;
            emit(Item::Session(Record {
                machine: r.get(1)?,
                agent,
                indexed: r.get(8)?,
                path: r.get(9)?,
                session: Session {
                    id: r.get(3)?,
                    cwd: r.get(4)?,
                    branch: r.get(10)?,
                    title: r.get(5)?,
                    started: r.get(6)?,
                    updated: r.get(7)?,
                    messages,
                },
            }))?;
        }
        let mut q = self.db.prepare(
            "SELECT machine, id, cli_id, cwd, branch, title, archived, created, updated, indexed
             FROM desktop WHERE ?2 AND indexed >= ?1 ORDER BY indexed",
        )?;
        let mut rows = q.query(params![since, with.desktop])?;
        while let Some(r) = rows.next()? {
            emit(Item::Desktop(DesktopRecord {
                machine: r.get(0)?,
                indexed: r.get(9)?,
                desktop: Desktop {
                    id: r.get(1)?,
                    cli_id: r.get(2)?,
                    cwd: r.get(3)?,
                    branch: r.get(4)?,
                    title: r.get(5)?,
                    archived: r.get::<_, i64>(6)? != 0,
                    created: r.get(7)?,
                    updated: r.get(8)?,
                },
            }))?;
        }
        let mut q = self.db.prepare(
            "SELECT machine, agent, id, summary, model, stamp, created, indexed
             FROM summaries WHERE ?2 AND indexed >= ?1 ORDER BY indexed",
        )?;
        let mut rows = q.query(params![since, with.summaries])?;
        while let Some(r) = rows.next()? {
            let agent: String = r.get(1)?;
            let Some(agent) = Agent::from_str(&agent) else {
                continue;
            };
            emit(Item::Summary(SummaryRecord {
                machine: r.get(0)?,
                agent,
                id: r.get(2)?,
                indexed: r.get(7)?,
                summary: Summary {
                    summary: r.get(3)?,
                    model: r.get(4)?,
                    stamp: r.get(5)?,
                    created: r.get(6)?,
                },
            }))?;
        }
        Ok(())
    }

    /// Stores what another machine sent. Sessions and desktop records of
    /// `me` are skipped: this machine's own files are the truth about them.
    /// A summary is kept when it is newer than the one stored.
    pub fn import(
        &mut self,
        me: &str,
        items: impl Iterator<Item = Result<Item>>,
    ) -> Result<(usize, i64)> {
        // Read every item before the transaction opens, so a slow stream
        // (an export over ssh) doesn't hold the write lock.
        let items = items.collect::<Result<Vec<_>>>()?;
        // Take the write lock up front: a deferred transaction that reads
        // first fails at once if another connection writes meanwhile.
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (mut n, mut last) = (0, 0);
        for item in items {
            last = last.max(item.indexed());
            let stored = match item {
                Item::Session(r) if r.machine != me => {
                    let origin = Origin {
                        path: r.path.as_deref(),
                        stamp: None,
                        local: false,
                    };
                    store_in(&tx, &r.machine, r.agent, &r.session, origin)?
                }
                Item::Desktop(r) if r.machine != me => {
                    store_desktop(&tx, &r.machine, &r.desktop, None, None)?
                }
                Item::Summary(r) => store_summary(&tx, &r.machine, r.agent, &r.id, &r.summary)?,
                _ => false,
            };
            if stored {
                n += 1;
            }
        }
        tx.commit()?;
        Ok((n, last))
    }

    pub fn synced(&self, source: &str) -> Result<i64> {
        Ok(self
            .db
            .query_row(
                "SELECT synced FROM sources WHERE name = ?1",
                [source],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0))
    }

    pub fn set_synced(&self, source: &str, at: i64) -> Result<()> {
        self.db.execute(
            "INSERT INTO sources(name, synced) VALUES (?1, ?2)
             ON CONFLICT(name) DO UPDATE SET synced = max(synced, excluded.synced)",
            params![source, at],
        )?;
        Ok(())
    }

    /// Sessions matching `words`, best first, or the latest ones when
    /// nothing is typed. `machine:x` and `agent:x` words filter.
    pub fn search(&self, input: &str, limit: usize) -> Result<Vec<Hit>> {
        self.find(input, limit, false)
    }

    /// Like `search`. With `desktop_only`, desktop app sessions whose
    /// transcript is not indexed are included; they match on their title.
    pub fn find(&self, input: &str, limit: usize, desktop_only: bool) -> Result<Vec<Hit>> {
        let mut machine = None;
        let mut agent = None;
        let mut words = Vec::new();
        for w in input.split_whitespace() {
            match w.split_once(':') {
                Some(("m" | "machine", v)) if !v.is_empty() => machine = Some(v),
                Some(("a" | "agent", v)) if !v.is_empty() => agent = Some(v),
                _ => words.push(w),
            }
        }
        let filter =
            "(?2 IS NULL OR s.machine LIKE ?2 || '%') AND (?3 IS NULL OR s.agent LIKE ?3 || '%')";
        let row = |r: &rusqlite::Row| -> rusqlite::Result<Hit> {
            let agent: String = r.get(1)?;
            Ok(Hit {
                machine: r.get(0)?,
                agent: Agent::from_str(&agent).unwrap_or(Agent::Claude),
                id: r.get(2)?,
                cwd: r.get(3)?,
                title: r.get(4)?,
                updated: r.get(5)?,
                updated_ms: r.get::<_, i64>(5)? * 1000,
                messages: r.get(6)?,
                snippet: r.get(7)?,
                path: r.get(8)?,
                branch: r.get(9)?,
                desktop: None,
            })
        };
        let query = fts_query(&words);
        let mut hits = Vec::new();
        if let Some(q) = &query {
            // FTS5 auxiliary functions do not work with GROUP BY, so take
            // the best messages and keep the first one per session.
            let sql = format!(
                "SELECT s.machine, s.agent, s.id, s.cwd, s.title, s.updated, s.turns,
                        snippet(messages, 0, char(1), char(2), '…', 16), s.path, s.branch
                 FROM messages JOIN sessions s ON s.rowid = messages.session
                 WHERE messages MATCH ?1 AND {filter}
                 ORDER BY bm25(messages) LIMIT ?4"
            );
            let mut st = self.db.prepare(&sql)?;
            let mut seen = HashSet::new();
            for r in st.query_map(params![q, machine, agent, (limit * 20) as i64], row)? {
                let h = r?;
                if seen.insert((h.machine.clone(), h.agent, h.id.clone())) {
                    hits.push(h);
                    if hits.len() == limit {
                        break;
                    }
                }
            }
        } else {
            let sql = format!(
                "SELECT s.machine, s.agent, s.id, s.cwd, s.title, s.updated, s.turns, NULL,
                        s.path, s.branch
                 FROM sessions s WHERE ?1 IS NULL AND {filter} ORDER BY s.updated DESC LIMIT ?4"
            );
            let mut st = self.db.prepare(&sql)?;
            hits = st
                .query_map(params![None::<String>, machine, agent, limit as i64], row)?
                .filter_map(|r| r.ok())
                .collect();
        }
        self.attach_desktop(&mut hits)?;
        if desktop_only {
            hits.extend(self.desktop_only(&words, query.is_some(), machine, agent)?);
        }
        if query.is_none() {
            hits.sort_by_key(|h| std::cmp::Reverse(h.updated_ms));
        }
        hits.truncate(limit);
        Ok(hits)
    }

    /// The newest desktop record of each Claude Code session.
    fn desktop_records(&self) -> Result<HashMap<(String, String), Desktop>> {
        let mut q = self.db.prepare(
            "SELECT machine, id, cli_id, cwd, branch, title, archived, created, updated
             FROM desktop ORDER BY updated",
        )?;
        let rows = q.query_map([], |r| {
            Ok((
                (r.get(0)?, r.get(2)?),
                Desktop {
                    id: r.get(1)?,
                    cli_id: r.get(2)?,
                    cwd: r.get(3)?,
                    branch: r.get(4)?,
                    title: r.get(5)?,
                    archived: r.get::<_, i64>(6)? != 0,
                    created: r.get(7)?,
                    updated: r.get(8)?,
                },
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Adds the desktop app's title and ids to the Claude sessions it shows.
    fn attach_desktop(&self, hits: &mut [Hit]) -> Result<()> {
        let records = self.desktop_records()?;
        for h in hits.iter_mut().filter(|h| h.agent == Agent::Claude) {
            let Some(d) = records.get(&(h.machine.clone(), h.id.clone())) else {
                continue;
            };
            if !d.title.is_empty() {
                h.title = d.title.clone();
            }
            if h.branch.is_empty() {
                h.branch = d.branch.clone();
            }
            h.updated_ms = h.updated_ms.max(d.updated);
            h.updated = h.updated_ms / 1000;
            h.desktop = Some(DesktopInfo {
                id: d.id.clone(),
                title: d.title.clone(),
                archived: d.archived,
                transcript: true,
            });
        }
        Ok(())
    }

    /// Desktop app sessions with no indexed transcript whose title has
    /// every one of `words`. All of them when `matching` is false.
    fn desktop_only(
        &self,
        words: &[&str],
        matching: bool,
        machine: Option<&str>,
        agent: Option<&str>,
    ) -> Result<Vec<Hit>> {
        let mut q = self.db.prepare(
            "SELECT d.machine, d.id, d.cli_id, d.cwd, d.branch, d.title, d.archived, d.updated
             FROM desktop d
             WHERE NOT EXISTS (SELECT 1 FROM sessions s
                               WHERE s.machine = d.machine AND s.agent = 'claude' AND s.id = d.cli_id)
               AND (?1 IS NULL OR d.machine LIKE ?1 || '%')
               AND (?2 IS NULL OR 'claude' LIKE ?2 || '%')
             ORDER BY d.updated DESC",
        )?;
        let words: Vec<String> = words
            .iter()
            .filter(|w| w.chars().any(char::is_alphanumeric))
            .map(|w| w.to_lowercase())
            .collect();
        let mut seen = HashSet::new();
        let mut hits = Vec::new();
        let rows = q.query_map(params![machine, agent], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, i64>(6)? != 0,
                r.get::<_, i64>(7)?,
            ))
        })?;
        for r in rows {
            let (machine, did, cli_id, cwd, branch, title, archived, updated) = r?;
            let lower = title.to_lowercase();
            if (matching && !words.iter().all(|w| lower.contains(w)))
                || !seen.insert((machine.clone(), cli_id.clone()))
            {
                continue;
            }
            hits.push(Hit {
                machine,
                agent: Agent::Claude,
                id: cli_id,
                cwd,
                updated: updated / 1000,
                updated_ms: updated,
                messages: 0,
                snippet: matching.then(|| title.clone()),
                path: None,
                branch,
                desktop: Some(DesktopInfo {
                    id: did,
                    title: title.clone(),
                    archived,
                    transcript: false,
                }),
                title,
            });
        }
        Ok(hits)
    }

    pub fn count(&self) -> Result<i64> {
        Ok(self
            .db
            .query_row("SELECT count(*) FROM sessions", [], |r| r.get(0))?)
    }

    /// What the session looks like now. A summary made at another stamp is
    /// out of date. Derived from the indexed data, so every machine agrees.
    /// None for a session that is not indexed.
    pub fn stamp_of(&self, machine: &str, agent: Agent, id: &str) -> Result<Option<String>> {
        let session = self
            .db
            .query_row(
                "SELECT updated, turns FROM sessions WHERE machine = ?1 AND agent = ?2 AND id = ?3",
                params![machine, agent.as_str(), id],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )
            .optional()?;
        if let Some((updated, turns)) = session {
            return Ok(Some(format!("{updated}:{turns}")));
        }
        if agent != Agent::Claude {
            return Ok(None);
        }
        let desktop = self.db.query_row(
            "SELECT max(updated) FROM desktop WHERE machine = ?1 AND cli_id = ?2",
            params![machine, id],
            |r| r.get::<_, Option<i64>>(0),
        )?;
        Ok(desktop.map(|ms| format!("{}:0", ms / 1000)))
    }

    /// The cached summary, unless the session changed since it was made.
    pub fn summary(&self, machine: &str, agent: Agent, id: &str) -> Result<Option<Summary>> {
        let Some(stamp) = self.stamp_of(machine, agent, id)? else {
            return Ok(None);
        };
        let found = self
            .db
            .query_row(
                "SELECT summary, model, stamp, created FROM summaries
                 WHERE machine = ?1 AND agent = ?2 AND id = ?3",
                params![machine, agent.as_str(), id],
                |r| {
                    Ok(Summary {
                        summary: r.get(0)?,
                        model: r.get(1)?,
                        stamp: r.get(2)?,
                        created: r.get(3)?,
                    })
                },
            )
            .optional()?;
        Ok(found.filter(|s| s.stamp == stamp))
    }

    /// Caches a summary of the session as it is now.
    pub fn put_summary(
        &self,
        machine: &str,
        agent: Agent,
        id: &str,
        text: &str,
        model: &str,
    ) -> Result<()> {
        if text.trim().is_empty() {
            anyhow::bail!("the summary is empty");
        }
        let stamp = self
            .stamp_of(machine, agent, id)?
            .with_context(|| format!("no such session: {machine} {} {id}", agent.as_str()))?;
        // A summary put right after another must still win over it.
        let newest: Option<i64> = self
            .db
            .query_row(
                "SELECT created FROM summaries WHERE machine = ?1 AND agent = ?2 AND id = ?3",
                params![machine, agent.as_str(), id],
                |r| r.get(0),
            )
            .optional()?;
        let summary = Summary {
            summary: text.to_owned(),
            model: model.to_owned(),
            stamp,
            created: chrono::Utc::now()
                .timestamp_millis()
                .max(newest.map_or(0, |c| c + 1)),
        };
        store_summary(&self.db, machine, agent, id, &summary)?;
        Ok(())
    }

    /// What was said in the session, as plain text for a summarizer. Long
    /// conversations keep their start and their end.
    pub fn conversation(&self, machine: &str, agent: Agent, id: &str) -> Result<String> {
        let rowid: Option<(i64, String)> = self
            .db
            .query_row(
                "SELECT rowid, title FROM sessions WHERE machine = ?1 AND agent = ?2 AND id = ?3",
                params![machine, agent.as_str(), id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((rowid, _)) = rowid else {
            // A desktop-only session has nothing but its title.
            let title: Option<String> = self
                .db
                .query_row(
                    "SELECT title FROM desktop WHERE machine = ?1 AND cli_id = ?2
                     ORDER BY updated DESC LIMIT 1",
                    params![machine, id],
                    |r| r.get(0),
                )
                .optional()?
                .filter(|_| agent == Agent::Claude);
            return title
                .map(|t| format!("Title: {t}\n"))
                .with_context(|| format!("no such session: {machine} {} {id}", agent.as_str()));
        };
        let mut q = self.db.prepare(
            "SELECT role, text FROM messages WHERE session = ?1 AND role NOT IN ('title', 'desktop')
             ORDER BY rowid",
        )?;
        let parts: Vec<String> = q
            .query_map([rowid], |r| {
                let role: String = r.get(0)?;
                let text: String = r.get(1)?;
                let who = match role.as_str() {
                    "user" => "User",
                    "assistant" => "Assistant",
                    other => other,
                };
                Ok(format!("{who}: {text}"))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(cap(&parts.join("\n\n"), MAX_CONVERSATION))
    }
}

/// Keeps the start and the end of `text` when it is longer than `max`
/// bytes.
fn cap(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let half = max / 2;
    let mut head = half;
    while !text.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = text.len() - half;
    while !text.is_char_boundary(tail) {
        tail += 1;
    }
    format!(
        "{}\n\n[... the middle of the conversation is left out ...]\n\n{}",
        &text[..head],
        &text[tail..]
    )
}

/// Brings an index made by an older version up to date.
fn migrate(db: &Connection) -> Result<()> {
    let version = |db: &Connection| db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0));
    if version(db)? >= VERSION {
        return Ok(());
    }
    db.execute_batch("BEGIN IMMEDIATE")?;
    let result = (|| -> Result<()> {
        let from = version(db)?;
        if from >= VERSION {
            return Ok(());
        }
        if from < 1 {
            let has_branch = db
                .prepare("SELECT 1 FROM pragma_table_info('sessions') WHERE name = 'branch'")?
                .exists([])?;
            if !has_branch {
                db.execute_batch(
                    "ALTER TABLE sessions ADD COLUMN branch TEXT NOT NULL DEFAULT ''",
                )?;
            }
            // Read every log again for the branch, and pull and push
            // everything again for the transcript paths of other machines.
            db.execute_batch(
                "UPDATE sessions SET stamp = '' WHERE path IS NOT NULL;
                 UPDATE sources SET synced = 0;",
            )?;
        }
        if from < 2 {
            // Read the desktop records again, with the stricter timestamps,
            // and make the titles of the sessions they belong to searchable.
            db.execute_batch("UPDATE desktop SET stamp = '' WHERE path IS NOT NULL")?;
            let pairs: Vec<(String, String)> = {
                let mut q = db.prepare("SELECT DISTINCT machine, cli_id FROM desktop")?;
                q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<rusqlite::Result<_>>()?
            };
            for (machine, cli_id) in pairs {
                index_desktop_title(db, &machine, &cli_id)?;
            }
        }
        db.execute_batch(&format!("PRAGMA user_version = {VERSION}"))?;
        Ok(())
    })();
    match result {
        Ok(()) => db.execute_batch("COMMIT")?,
        Err(e) => {
            let _ = db.execute_batch("ROLLBACK");
            return Err(e);
        }
    }
    Ok(())
}

/// Where a stored session came from.
struct Origin<'a> {
    /// The transcript, on the machine it belongs to.
    path: Option<&'a str>,
    /// Changes when the transcript does; only for this machine's own.
    stamp: Option<&'a str>,
    /// Read from this machine's logs rather than imported.
    local: bool,
}

/// Stores a session, replacing an older copy. Returns false when the
/// stored copy is newer.
fn store_in(
    db: &Connection,
    machine: &str,
    agent: Agent,
    s: &Session,
    origin: Origin,
) -> Result<bool> {
    let old: Option<(i64, i64)> = db
        .query_row(
            "SELECT rowid, updated FROM sessions WHERE machine = ?1 AND agent = ?2 AND id = ?3",
            params![machine, agent.as_str(), s.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((rowid, updated)) = old {
        if !origin.local && updated >= s.updated {
            return Ok(false);
        }
        db.execute("DELETE FROM messages WHERE session = ?1", [rowid])?;
        db.execute("DELETE FROM sessions WHERE rowid = ?1", [rowid])?;
    }
    db.execute(
        "INSERT INTO sessions(machine, agent, id, cwd, title, started, updated, turns, indexed, path, stamp, branch)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            machine,
            agent.as_str(),
            s.id,
            s.cwd,
            s.title,
            s.started,
            s.updated,
            s.messages.len() as i64,
            now(),
            origin.path,
            origin.stamp,
            s.branch
        ],
    )?;
    let rowid = db.last_insert_rowid();
    let mut insert =
        db.prepare_cached("INSERT INTO messages(text, role, ts, session) VALUES (?1, ?2, ?3, ?4)")?;
    insert.execute(params![s.title, "title", s.started, rowid])?;
    for m in &s.messages {
        insert.execute(params![m.text, m.role, m.ts, rowid])?;
    }
    if agent == Agent::Claude {
        index_desktop_title(db, machine, &s.id)?;
    }
    Ok(true)
}

/// Makes the desktop app's title of a Claude session searchable, or takes
/// it out again when the app no longer has one. Only the newest record of
/// the session counts.
fn index_desktop_title(db: &Connection, machine: &str, cli_id: &str) -> Result<()> {
    let session: Option<i64> = db
        .query_row(
            "SELECT rowid FROM sessions WHERE machine = ?1 AND agent = 'claude' AND id = ?2",
            params![machine, cli_id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(rowid) = session else { return Ok(()) };
    db.execute(
        "DELETE FROM messages WHERE session = ?1 AND role = 'desktop'",
        [rowid],
    )?;
    let title: Option<(String, i64)> = db
        .query_row(
            "SELECT title, created FROM desktop WHERE machine = ?1 AND cli_id = ?2
             ORDER BY updated DESC, id LIMIT 1",
            params![machine, cli_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((title, created)) = title.filter(|(t, _)| !t.is_empty()) {
        db.execute(
            "INSERT INTO messages(text, role, ts, session) VALUES (?1, 'desktop', ?2, ?3)",
            params![title, created / 1000, rowid],
        )?;
    }
    Ok(())
}

/// Stores a desktop app record. Returns false when it lost: an imported
/// record loses to a newer stored one, and when two files of this machine
/// have the same session id, the one with the newest activity (then the
/// greatest path) wins, so the choice does not change from scan to scan.
fn store_desktop(
    db: &Connection,
    machine: &str,
    d: &Desktop,
    path: Option<&str>,
    stamp: Option<&str>,
) -> Result<bool> {
    let old: Option<(i64, Option<String>, String)> = db
        .query_row(
            "SELECT updated, path, cli_id FROM desktop WHERE machine = ?1 AND id = ?2",
            params![machine, d.id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    if let Some((updated, old_path, _)) = &old {
        match (path, old_path) {
            (None, _) if *updated >= d.updated => return Ok(false),
            (Some(p), Some(o)) if p != o && (d.updated, p) < (*updated, o.as_str()) => {
                return Ok(false);
            }
            _ => {}
        }
    }
    db.execute(
        "INSERT OR REPLACE INTO desktop
           (machine, id, cli_id, cwd, branch, title, archived, created, updated, indexed, path, stamp)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            machine,
            d.id,
            d.cli_id,
            d.cwd,
            d.branch,
            d.title,
            d.archived,
            d.created,
            d.updated,
            now(),
            path,
            stamp
        ],
    )?;
    index_desktop_title(db, machine, &d.cli_id)?;
    if let Some((_, _, old_cli)) = old.filter(|(_, _, c)| *c != d.cli_id) {
        index_desktop_title(db, machine, &old_cli)?;
    }
    Ok(true)
}

/// Stores a summary unless the stored one is newer. Returns whether it
/// was stored.
fn store_summary(
    db: &Connection,
    machine: &str,
    agent: Agent,
    id: &str,
    s: &Summary,
) -> Result<bool> {
    let old: Option<i64> = db
        .query_row(
            "SELECT created FROM summaries WHERE machine = ?1 AND agent = ?2 AND id = ?3",
            params![machine, agent.as_str(), id],
            |r| r.get(0),
        )
        .optional()?;
    if old.is_some_and(|c| c >= s.created) {
        return Ok(false);
    }
    db.execute(
        "INSERT OR REPLACE INTO summaries(machine, agent, id, summary, model, stamp, created, indexed)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            machine,
            agent.as_str(),
            id,
            s.summary,
            s.model,
            s.stamp,
            s.created,
            now()
        ],
    )?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::Message;

    fn session(id: &str, text: &str, updated: i64) -> Session {
        Session {
            id: id.into(),
            cwd: "/r".into(),
            branch: String::new(),
            title: format!("about {id}"),
            started: 1,
            updated,
            messages: vec![Message {
                role: "user".into(),
                ts: 1,
                text: text.into(),
            }],
        }
    }

    #[test]
    fn import_lets_another_connection_write_while_items_stream_in() {
        // A sync pulls and pushes at once: the push records its mark on its
        // own connection while the pull is still reading the remote export.
        let dir = std::env::temp_dir().join(format!("hss-test-concurrent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("i.db");
        let mut ix = Index::at(&file).unwrap();
        let other = Index::at(&file).unwrap();
        other.db.busy_timeout(std::time::Duration::ZERO).unwrap();
        let rec = |id: &str| {
            Ok(Item::Session(Record {
                machine: "odin".into(),
                agent: Agent::Codex,
                indexed: 5,
                path: None,
                session: session(id, "streamed", 10),
            }))
        };
        let mut pushed = None;
        let items = vec![rec("a"), rec("b")]
            .into_iter()
            .enumerate()
            .map(|(i, r)| {
                if i == 1 {
                    pushed = Some(other.set_synced("push:hub", 7));
                }
                r
            });
        let (n, _) = ix.import("thor", items).unwrap();
        assert_eq!(n, 2);
        pushed.unwrap().unwrap();
        assert_eq!(ix.synced("push:hub").unwrap(), 7);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn imports_searches_and_keeps_newer_copies() {
        let dir = std::env::temp_dir().join(format!("hss-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut ix = Index::at(&dir.join("i.db")).unwrap();
        let rec = |m: &str, s: Session| {
            Ok(Item::Session(Record {
                machine: m.into(),
                agent: Agent::Codex,
                indexed: 5,
                path: None,
                session: s,
            }))
        };
        let (n, last) = ix
            .import(
                "thor",
                vec![
                    rec("odin", session("a", "the Ødegaard migration", 10)),
                    rec("thor", session("b", "skipped: mine", 10)),
                ]
                .into_iter(),
            )
            .unwrap();
        assert_eq!((n, last), (1, 5));
        let (n, _) = ix
            .import(
                "thor",
                vec![rec("odin", session("a", "stale", 9))].into_iter(),
            )
            .unwrap();
        assert_eq!(n, 0);

        let hits = ix.search("ØDEG migr", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].snippet.as_deref().unwrap().contains('\u{1}'));
        assert_eq!(ix.search("m:thor migration", 10).unwrap().len(), 0);
        assert_eq!(ix.search("", 10).unwrap().len(), 1);

        let mut out = Vec::new();
        ix.export(0, With::default(), |r| {
            out.push(r);
            Ok(())
        })
        .unwrap();
        let Item::Session(first) = &out[0] else {
            panic!("expected a session");
        };
        assert_eq!(first.session.messages.len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn fts_query_quotes_words() {
        assert_eq!(
            fts_query(&["foo", "a\"b", "--"]).as_deref(),
            Some("\"foo\"* \"ab\"*")
        );
        assert_eq!(fts_query(&[]), None);
    }

    /// A new index in its own temp dir, which the test removes.
    fn temp_index(name: &str) -> (Index, PathBuf) {
        let dir = std::env::temp_dir().join(format!("hss-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        (Index::at(&dir.join("i.db")).unwrap(), dir)
    }

    fn put_session(ix: &mut Index, machine: &str, s: Session) {
        let origin = Origin {
            path: Some("/acme/log.jsonl"),
            stamp: None,
            local: true,
        };
        let tx = ix.db.transaction().unwrap();
        store_in(&tx, machine, Agent::Claude, &s, origin).unwrap();
        tx.commit().unwrap();
    }

    fn record(dir: &Path, name: &str, body: &str) {
        let place = dir.join("acct/org");
        std::fs::create_dir_all(&place).unwrap();
        std::fs::write(place.join(name), body).unwrap();
    }

    fn desktop_json(id: &str, cli: &str, title: &str, archived: bool) -> String {
        format!(
            r#"{{"sessionId":"{id}","cliSessionId":"{cli}","cwd":"/acme/app","title":"{title}",
            "isArchived":{archived},"createdAt":1000000,"lastActivityAt":2000000,
            "enabledMcpTools":{{"acme":["secret-tool"]}},"systemReminder":"private"}}"#
        )
    }

    #[test]
    fn json_has_the_contract_fields() {
        let (mut ix, dir) = temp_index("json");
        let mut s = session("c1", "acme widget", 100);
        s.branch = "feat/acme".into();
        put_session(&mut ix, "thor", s);
        let hits = ix.find("widget", 10, true).unwrap();
        let v = hits[0].json("thor", None);
        let keys: Vec<_> = v.as_object().unwrap().keys().cloned().collect();
        let mut want = [
            "machine", "local", "target", "agent", "id", "path", "cwd", "branch", "title",
            "updated", "turns", "snippet", "desktop",
        ];
        want.sort_unstable();
        let mut keys = keys;
        keys.sort();
        assert_eq!(keys, want);
        assert_eq!(v["local"], true);
        assert_eq!(v["agent"], "claude");
        assert_eq!(v["updated"], 100_000);
        assert_eq!(v["turns"], 1);
        assert_eq!(v["branch"], "feat/acme");
        assert_eq!(v["path"], "/acme/log.jsonl");
        assert!(v["desktop"].is_null());
        // The match markers are not part of the JSON.
        assert!(!v["snippet"].as_str().unwrap().contains('\u{1}'));
        assert_eq!(hits[0].json("odin", None)["local"], false);
        // Only a session on another machine has an SSH target.
        assert!(v["target"].is_null());
        assert!(hits[0].json("thor", Some("me@thor"))["target"].is_null());
        assert_eq!(hits[0].json("odin", Some("me@thor"))["target"], "me@thor");
        // A plain listing has no snippet.
        assert!(ix.find("", 10, true).unwrap()[0].json("thor", None)["snippet"].is_null());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn desktop_records_enrich_sessions_and_stand_alone() {
        let (mut ix, dir) = temp_index("desktop");
        put_session(&mut ix, "thor", session("c1", "acme widget", 100));
        let root = dir.join("app");
        record(
            &root,
            "local_a.json",
            &desktop_json("local_a", "c1", "Acme widget fix", false),
        );
        record(
            &root,
            "local_b.json",
            &desktop_json("local_b", "gone", "Acme invoice tidy", true),
        );
        record(&root, "local_c.json", "[1,2,3]");
        record(
            &root,
            "notes.json",
            &desktop_json("local_d", "x", "ignored", false),
        );
        assert_eq!(ix.scan_desktop("thor", Some(&root)).unwrap(), 2);

        let hits = ix.find("", 10, true).unwrap();
        assert_eq!(hits.len(), 2);
        let enriched = hits
            .iter()
            .find(|h| h.id == "c1")
            .unwrap()
            .json("thor", None);
        assert_eq!(enriched["title"], "Acme widget fix");
        assert_eq!(enriched["desktop"]["id"], "local_a");
        assert_eq!(enriched["desktop"]["transcript"], true);
        assert_eq!(enriched["desktop"]["archived"], false);
        assert_eq!(enriched["turns"], 1);

        let only = hits
            .iter()
            .find(|h| h.id == "gone")
            .unwrap()
            .json("thor", None);
        assert_eq!(only["agent"], "claude");
        assert!(only["path"].is_null());
        assert!(only["turns"].is_null());
        assert_eq!(only["updated"], 2_000_000);
        assert_eq!(only["desktop"]["transcript"], false);
        assert_eq!(only["desktop"]["archived"], true);

        // A desktop-only session is found by its title, and only when asked.
        assert_eq!(ix.find("invoice", 10, true).unwrap().len(), 1);
        assert_eq!(ix.find("invoice", 10, false).unwrap().len(), 0);
        assert_eq!(ix.find("invoice nonsense", 10, true).unwrap().len(), 0);
        assert_eq!(ix.find("a:codex", 10, true).unwrap().len(), 0);
        assert_eq!(ix.find("m:odin", 10, true).unwrap().len(), 0);
        assert_eq!(ix.find("", 10, false).unwrap().len(), 1);

        // Nothing but the chosen fields is stored.
        let stored: String = ix
            .db
            .query_row(
                "SELECT group_concat(cwd || title || branch) FROM desktop",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!stored.contains("secret-tool") && !stored.contains("private"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn desktop_scan_skips_unchanged_files_and_forgets_deleted_ones() {
        let (mut ix, dir) = temp_index("rescan");
        let root = dir.join("app");
        record(
            &root,
            "local_a.json",
            &desktop_json("local_a", "c1", "Acme one", false),
        );
        assert_eq!(ix.scan_desktop("thor", Some(&root)).unwrap(), 1);
        assert_eq!(ix.scan_desktop("thor", Some(&root)).unwrap(), 0);
        record(
            &root,
            "local_a.json",
            &desktop_json("local_a", "c1", "Acme one, renamed", false),
        );
        assert_eq!(ix.scan_desktop("thor", Some(&root)).unwrap(), 1);
        assert_eq!(ix.find("renamed", 10, true).unwrap().len(), 1);
        std::fs::remove_file(root.join("acct/org/local_a.json")).unwrap();
        assert_eq!(ix.scan_desktop("thor", Some(&root)).unwrap(), 1);
        assert!(ix.find("", 10, true).unwrap().is_empty());
        assert_eq!(ix.scan_desktop("thor", None).unwrap(), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn summaries_go_stale_when_the_session_changes() {
        let (mut ix, dir) = temp_index("stale");
        put_session(&mut ix, "thor", session("c1", "acme widget", 100));
        assert!(ix.summary("thor", Agent::Claude, "c1").unwrap().is_none());
        ix.put_summary("thor", Agent::Claude, "c1", "Fixed the widget", "sonnet")
            .unwrap();
        let s = ix.summary("thor", Agent::Claude, "c1").unwrap().unwrap();
        assert_eq!(
            (s.summary.as_str(), s.model.as_str()),
            ("Fixed the widget", "sonnet")
        );
        assert_eq!(s.stamp, "100:1");

        // A newer put replaces it, even within the same millisecond.
        ix.put_summary("thor", Agent::Claude, "c1", "Second", "sonnet")
            .unwrap();
        assert_eq!(
            ix.summary("thor", Agent::Claude, "c1")
                .unwrap()
                .unwrap()
                .summary,
            "Second"
        );

        put_session(
            &mut ix,
            "thor",
            session("c1", "acme widget, then more", 200),
        );
        assert!(ix.summary("thor", Agent::Claude, "c1").unwrap().is_none());
        assert!(
            ix.put_summary("thor", Agent::Claude, "nope", "x", "m")
                .is_err()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn conversation_text_has_messages_only_and_is_capped() {
        let (mut ix, dir) = temp_index("text");
        let mut s = session("c1", "first question", 100);
        s.messages.push(Message {
            role: "assistant".into(),
            ts: 2,
            text: "the answer".into(),
        });
        put_session(&mut ix, "thor", s);
        let text = ix.conversation("thor", Agent::Claude, "c1").unwrap();
        assert_eq!(text, "User: first question\n\nAssistant: the answer");
        assert!(ix.conversation("thor", Agent::Claude, "nope").is_err());

        let long = "é".repeat(100_000);
        let capped = cap(&long, 60_000);
        assert!(capped.len() < 60_100);
        assert!(capped.contains("left out") && capped.starts_with('é') && capped.ends_with('é'));
        assert_eq!(cap("short", 60_000), "short");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn export_and_import_carry_desktop_records_and_summaries() {
        let (mut a, dir_a) = temp_index("from");
        let (mut b, dir_b) = temp_index("to");
        put_session(&mut a, "odin", session("c1", "acme widget", 100));
        let root = dir_a.join("app");
        record(
            &root,
            "local_a.json",
            &desktop_json("local_a", "c1", "Acme widget fix", false),
        );
        record(
            &root,
            "local_b.json",
            &desktop_json("local_b", "gone", "Acme invoice tidy", true),
        );
        a.scan_desktop("odin", Some(&root)).unwrap();
        a.put_summary("odin", Agent::Claude, "c1", "Fixed it", "sonnet")
            .unwrap();

        // The lines survive a trip through JSON text, as over ssh.
        let mut lines = Vec::new();
        a.export(0, With::ALL, |item| {
            lines.push(serde_json::to_string(&item)?);
            Ok(())
        })
        .unwrap();
        assert_eq!(lines.len(), 4);
        let text = lines.join("\n");
        let skipped = std::cell::Cell::new(0);
        let (n, last) = b
            .import("thor", crate::sync::records(text.as_bytes(), &skipped))
            .unwrap();
        assert_eq!(n, 4);
        assert!(last > 0);

        let hits = b.find("", 10, true).unwrap();
        assert_eq!(hits.len(), 2);
        let c1 = hits
            .iter()
            .find(|h| h.id == "c1")
            .unwrap()
            .json("thor", None);
        assert_eq!(c1["local"], false);
        assert_eq!(c1["path"], "/acme/log.jsonl");
        assert_eq!(c1["desktop"]["id"], "local_a");
        let gone = hits.iter().find(|h| h.id == "gone").unwrap();
        assert!(gone.desktop.as_ref().unwrap().archived);
        let s = b.summary("odin", Agent::Claude, "c1").unwrap().unwrap();
        assert_eq!(s.summary, "Fixed it");

        // The same lines again change nothing; an older summary loses and
        // a newer one wins.
        let (n, _) = b
            .import("thor", crate::sync::records(text.as_bytes(), &skipped))
            .unwrap();
        assert_eq!(n, 0);
        let line = |created: i64, summary: &str| {
            Ok(Item::Summary(SummaryRecord {
                machine: "odin".into(),
                agent: Agent::Claude,
                id: "c1".into(),
                indexed: 9,
                summary: Summary {
                    summary: summary.into(),
                    model: "m".into(),
                    stamp: s.stamp.clone(),
                    created,
                },
            }))
        };
        b.import("thor", vec![line(s.created - 1, "older")].into_iter())
            .unwrap();
        assert_eq!(
            b.summary("odin", Agent::Claude, "c1")
                .unwrap()
                .unwrap()
                .summary,
            "Fixed it"
        );
        b.import("thor", vec![line(s.created + 1, "newer")].into_iter())
            .unwrap();
        assert_eq!(
            b.summary("odin", Agent::Claude, "c1")
                .unwrap()
                .unwrap()
                .summary,
            "newer"
        );

        // A summary of a desktop-only session works too.
        b.put_summary("odin", Agent::Claude, "gone", "Tidied invoices", "m")
            .unwrap();
        assert!(b.summary("odin", Agent::Claude, "gone").unwrap().is_some());
        std::fs::remove_dir_all(&dir_a).unwrap();
        std::fs::remove_dir_all(&dir_b).unwrap();
    }

    #[test]
    fn an_index_from_before_these_columns_is_migrated() {
        let dir = std::env::temp_dir().join(format!("hss-old-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("i.db");
        {
            let db = Connection::open(&file).unwrap();
            db.execute_batch(
                "CREATE TABLE sessions(rowid INTEGER PRIMARY KEY, machine TEXT NOT NULL,
                   agent TEXT NOT NULL, id TEXT NOT NULL, cwd TEXT NOT NULL, title TEXT NOT NULL,
                   started INTEGER NOT NULL, updated INTEGER NOT NULL, turns INTEGER NOT NULL,
                   indexed INTEGER NOT NULL, path TEXT, stamp TEXT, UNIQUE(machine, agent, id));
                 CREATE TABLE sources(name TEXT PRIMARY KEY, synced INTEGER NOT NULL);
                 INSERT INTO sessions VALUES(1,'thor','claude','c1','/r','old',1,2,1,3,'/p','5:5');
                 INSERT INTO sources VALUES('odin', 77);",
            )
            .unwrap();
        }
        let ix = Index::at(&file).unwrap();
        let hits = ix.find("", 10, true).unwrap();
        assert_eq!((hits.len(), hits[0].branch.as_str()), (1, ""));
        assert_eq!(ix.synced("odin").unwrap(), 0);
        // Opening it again leaves what was reset alone.
        ix.set_synced("odin", 5).unwrap();
        drop(ix);
        assert_eq!(Index::at(&file).unwrap().synced("odin").unwrap(), 5);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn export_lines(ix: &Index, with: With) -> Vec<serde_json::Value> {
        let mut lines = Vec::new();
        ix.export(0, with, |item| {
            lines.push(serde_json::to_value(&item)?);
            Ok(())
        })
        .unwrap();
        lines
    }

    #[test]
    fn export_sends_only_sessions_unless_asked() {
        let (mut ix, dir) = temp_index("with");
        put_session(&mut ix, "odin", session("c1", "acme widget", 100));
        let root = dir.join("app");
        record(
            &root,
            "local_a.json",
            &desktop_json("local_a", "c1", "Acme", false),
        );
        ix.scan_desktop("odin", Some(&root)).unwrap();
        ix.put_summary("odin", Agent::Claude, "c1", "Done", "m")
            .unwrap();
        let old = export_lines(&ix, With::default());
        assert_eq!(old.len(), 1);
        assert!(old[0].get("session").is_some());
        assert_eq!(export_lines(&ix, With::parse("desktop").unwrap()).len(), 2);
        assert_eq!(
            export_lines(&ix, With::parse("desktop,summaries").unwrap()).len(),
            3
        );
        assert!(With::parse("bogus").is_err());
        assert_eq!(With::ALL.list(), "desktop,summaries");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn import_skips_lines_of_unknown_kinds() {
        let (mut ix, dir) = temp_index("skip");
        let (mut other, dir2) = temp_index("skip-src");
        put_session(&mut other, "odin", session("c1", "acme widget", 100));
        let good = export_lines(&other, With::default())[0].to_string();
        let text = format!("{{\"machine\":\"odin\",\"future\":{{}}}}\nnot json\n\n{good}\n[1]\n");
        let skipped = std::cell::Cell::new(0);
        let (n, _) = ix
            .import("thor", crate::sync::records(text.as_bytes(), &skipped))
            .unwrap();
        assert_eq!((n, skipped.get()), (1, 3));
        assert_eq!(ix.find("widget", 10, false).unwrap().len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(&dir2).unwrap();
    }

    #[test]
    fn an_empty_summary_is_refused_and_stores_nothing() {
        let (mut ix, dir) = temp_index("empty");
        put_session(&mut ix, "thor", session("c1", "acme widget", 100));
        assert!(
            ix.put_summary("thor", Agent::Claude, "c1", " \n\t", "m")
                .is_err()
        );
        assert!(
            ix.put_summary("thor", Agent::Claude, "c1", "", "m")
                .is_err()
        );
        assert!(
            export_lines(&ix, With::ALL)
                .iter()
                .all(|l| l.get("summary").is_none())
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_desktop_title_is_searchable_and_activity_keeps_summaries_fresh() {
        let (mut ix, dir) = temp_index("title");
        put_session(&mut ix, "thor", session("c1", "acme widget", 100));
        ix.put_summary("thor", Agent::Claude, "c1", "Done", "m")
            .unwrap();
        let root = dir.join("app");
        record(
            &root,
            "local_a.json",
            &desktop_json("local_a", "c1", "Quarterly zebra report", false),
        );
        ix.scan_desktop("thor", Some(&root)).unwrap();

        let hits = ix.find("zebra", 10, false).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "c1");
        // The later of the transcript and the desktop activity.
        assert_eq!(hits[0].json("thor", None)["updated"], 2_000_000);
        // Desktop activity does not change the transcript, so the summary holds.
        assert!(ix.summary("thor", Agent::Claude, "c1").unwrap().is_some());
        // The title is not part of the conversation text, nor of old exports.
        assert!(
            !ix.conversation("thor", Agent::Claude, "c1")
                .unwrap()
                .contains("zebra")
        );
        assert!(
            !export_lines(&ix, With::default())[0]
                .to_string()
                .contains("zebra")
        );

        // It survives the transcript being indexed again, and goes with the record.
        put_session(&mut ix, "thor", session("c1", "acme widget grows", 300));
        assert_eq!(ix.find("zebra", 10, false).unwrap().len(), 1);
        std::fs::remove_file(root.join("acct/org/local_a.json")).unwrap();
        ix.scan_desktop("thor", Some(&root)).unwrap();
        assert!(ix.find("zebra", 10, false).unwrap().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_session_id_in_two_folders_picks_one_file_and_keeps_it() {
        let (mut ix, dir) = temp_index("dup");
        let root = dir.join("app");
        let write = |org: &str, title: &str, at: i64| {
            let place = root.join(org);
            std::fs::create_dir_all(&place).unwrap();
            let body =
                desktop_json("local_a", "c1", title, false).replace("2000000", &at.to_string());
            std::fs::write(place.join("local_a.json"), body).unwrap();
        };
        write("org1", "Older copy", 3_000_000);
        write("org2", "Newest copy", 4_000_000);
        ix.scan_desktop("thor", Some(&root)).unwrap();
        let title = |ix: &Index| ix.find("", 10, true).unwrap()[0].title.clone();
        assert_eq!(title(&ix), "Newest copy");
        // Scanning again changes nothing, whichever file is read first.
        for _ in 0..3 {
            assert_eq!(ix.scan_desktop("thor", Some(&root)).unwrap(), 0);
            assert_eq!(title(&ix), "Newest copy");
        }
        // The same activity time is decided by the path.
        write("org1", "Tie one", 4_000_000);
        ix.scan_desktop("thor", Some(&root)).unwrap();
        assert_eq!(title(&ix), "Newest copy");
        // When the winner goes, the other takes over.
        std::fs::remove_file(root.join("org2/local_a.json")).unwrap();
        ix.scan_desktop("thor", Some(&root)).unwrap();
        assert_eq!(title(&ix), "Tie one");
        assert_eq!(ix.find("", 10, true).unwrap().len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_index_from_the_first_desktop_version_is_repaired() {
        let (mut ix, dir) = temp_index("v1");
        put_session(&mut ix, "thor", session("c1", "acme widget", 100));
        let root = dir.join("app");
        record(
            &root,
            "local_a.json",
            &desktop_json("local_a", "c1", "Desk title", false),
        );
        ix.scan_desktop("thor", Some(&root)).unwrap();
        // Make it look like version 1 left it: no title rows, a bad time.
        ix.db
            .execute_batch(
                "DELETE FROM messages WHERE role = 'desktop';
                 UPDATE desktop SET updated = -5;
                 PRAGMA user_version = 1;",
            )
            .unwrap();
        assert!(ix.find("Desk", 10, false).unwrap().is_empty());
        drop(ix);
        let mut ix = Index::at(&dir.join("i.db")).unwrap();
        assert_eq!(ix.find("Desk", 10, false).unwrap().len(), 1);
        assert_eq!(ix.find("Desk title", 10, false).unwrap().len(), 1);
        // The record is read again, so the bad time is replaced.
        assert_eq!(ix.scan_desktop("thor", Some(&root)).unwrap(), 1);
        assert_eq!(ix.find("", 10, true).unwrap()[0].updated_ms, 2_000_000);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_imported_desktop_title_is_searchable_in_either_order() {
        let (mut src, dir) = temp_index("order-src");
        put_session(&mut src, "odin", session("c1", "acme widget", 100));
        let root = dir.join("app");
        record(
            &root,
            "local_a.json",
            &desktop_json("local_a", "c1", "Desk title", false),
        );
        src.scan_desktop("odin", Some(&root)).unwrap();
        let mut sessions = Vec::new();
        let mut desktop = Vec::new();
        src.export(0, With::ALL, |item| {
            match item {
                Item::Session(_) => sessions.push(item),
                _ => desktop.push(item),
            }
            Ok(())
        })
        .unwrap();
        let (mut first, d1) = temp_index("order-a");
        first
            .import(
                "thor",
                desktop.drain(..).map(Ok).chain(sessions.drain(..).map(Ok)),
            )
            .unwrap();
        assert_eq!(first.find("Desk title", 10, false).unwrap().len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(&d1).unwrap();

        // The record arriving after the transcript.
        let (mut src, dir) = temp_index("order-src2");
        put_session(&mut src, "odin", session("c1", "acme widget", 100));
        let root = dir.join("app");
        record(
            &root,
            "local_a.json",
            &desktop_json("local_a", "c1", "Desk title", false),
        );
        src.scan_desktop("odin", Some(&root)).unwrap();
        let mut items = Vec::new();
        src.export(0, With::ALL, |i| {
            items.push(i);
            Ok(())
        })
        .unwrap();
        let (mut second, d2) = temp_index("order-b");
        second.import("thor", items.into_iter().map(Ok)).unwrap();
        assert_eq!(second.find("Desk", 10, false).unwrap().len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(&d2).unwrap();
    }
}
