# herdr-sessionsearch

A [Herdr](https://herdr.dev) popup that searches every Claude Code, Codex and
pi session on all your machines, and resumes the one you pick in a split
next to you, on the machine it belongs to.

```
 Search › forgejo actions                              412 sessions · heimdall ✓ · odin offline

 ▸ thor     claude    1d  ~/dev/Mono                    Forgejo Actions-fane på PR'er
            …the runner registers with Forgejo Actions and picks up…
   odin     codex     7d  ~/src/nixos                   CI for the nixos repo
            …PR points at `ts/ci/forgejo-actions`, where #164 landed…

 ↑↓ choose · enter resume in a split · m:NAME a:AGENT filter · esc close
```

- **Full-text search** of what you and the agents wrote (not tool output),
  with SQLite FTS5. Every word must match, as a prefix. `m:odin` and
  `a:codex` filter by machine and agent. An empty search lists the latest
  sessions.
- **Every machine**, clearly labelled. Each machine indexes its own logs and
  syncs over SSH, directly or through a hub. A machine that is asleep or
  offline is skipped, and its sessions stay searchable from the last pull.
- **Resume where it lives.** Enter splits the pane you came from and runs
  `claude --resume`, `codex resume` or `pi --session` in the session's
  directory. A session on another machine runs there over `ssh -t`, or, with
  `remote = "machine"`, in a new tab in that machine's Herdr. A session that
  is already open in a pane is focused instead.
- **Wakes sleeping machines** before resuming on them, with
  [herdr-sleep](https://github.com/MagnusBVillumsen/herdr-sleepmanagement)
  or any command you set.

Logs are read from `~/.claude/projects`, `~/.codex/sessions` and
`~/.pi/agent/sessions` (`CLAUDE_CONFIG_DIR`, `CODEX_HOME` and
`PI_CODING_AGENT_DIR` are honoured). Claude subagent logs are left out.

On macOS the Claude desktop app's sessions are read too, from
`~/Library/Application Support/Claude/claude-code-sessions` (see below).

## Install

Install it on every machine whose sessions you want to find, so the others
can pull from it.

As a Herdr plugin, which also keeps the index in sync (see below):

```sh
herdr plugin install MagnusBVillumsen/herdr-sessionsearch
```

The Nix package ships a ready plugin directory without a build step:
`herdr plugin link $(nix build --print-out-paths github:MagnusBVillumsen/herdr-sessionsearch)/share/herdr-sessionsearch/plugin`.

and bind a key in `~/.config/herdr/config.toml`:

```toml
[[keys.command]]
key = "prefix+s"
type = "plugin_action"
action = "herdr-sessionsearch.open"
description = "search sessions"
```

Or install the binary (`cargo install --path .` or the Nix flake) and open it
as a popup:

```toml
[[keys.command]]
key = "prefix+s"
type = "popup"
command = "herdr-sessionsearch"
width = 130
height = 34
```

## Machines and sync

With no config, each machine pulls from every enabled saved Herdr machine
(`herdr machine list`) when the popup opens. That works when the machines
you search from can reach the others.

When some machines sleep, use a **hub**: an always-on machine that keeps
everyone's sessions. Every other machine pushes its own sessions to the hub
and pulls the rest from it, so the hub needs no SSH access to them, and a
sleeping machine's sessions are there from its last push:

```toml
# ~/.config/herdr-sessionsearch/config.toml on every machine but the hub
hub = "heimdall"
```

The hub needs no config. As a Herdr plugin, a machine syncs when Herdr
starts and every time one of its agents stops working, so a finished session
reaches the hub right away; opening the popup syncs too. Without the plugin
(binary plus a `popup` keybinding), run `herdr-sessionsearch sync` from cron
or a timer instead. Only one sync runs at a time.

Sync is incremental: each push and pull sends only what was indexed since
the last one. A machine never imports its own sessions back; its logs are
the truth about them. Deleted sessions are dropped locally but not on the
machines that already pulled them.

All settings:

```toml
machine = "thor"            # this machine's name (default: short hostname)
hub = "heimdall"            # push here and pull from here
sources = ["odin"]          # pull from these instead (default: the hub, or
                            # else every saved Herdr machine)
wake = "herdr-sleep wake {machine}"  # default when herdr-sleep is installed
remote = "split"            # or "machine": open remote sessions in that machine's Herdr
remote_bin = "herdr-sessionsearch"   # the binary on other machines

[machines.loke]             # machines Herdr doesn't know, or overrides
target = "magnus@loke"      # SSH target
herdr = "loke"              # saved Herdr machine label, if it differs
wake = "wake-loke"          # wake command for this machine only
```

SSH runs with `BatchMode=yes`, so keys or an agent must be set up for it.

## Commands

| Command | |
|---|---|
| `herdr-sessionsearch` | the popup |
| `herdr-sessionsearch search [--json] [--limit N] WORDS` | print matches (50 by default) |
| `herdr-sessionsearch list --json [--limit N] [--machine M] [--agent A]` | the latest sessions as a JSON array (500 by default) |
| `herdr-sessionsearch summary get --json MACHINE AGENT ID` | the cached summary as JSON, or `null` |
| `herdr-sessionsearch summary put MACHINE AGENT ID [--model M]` | cache the summary text read from stdin |
| `herdr-sessionsearch summary text MACHINE AGENT ID` | the conversation as plain text, to be summarized |
| `herdr-sessionsearch index` | index this machine's logs |
| `herdr-sessionsearch sync` | index, push to the hub, pull from every source |
| `herdr-sessionsearch export [--since N] [--with desktop,summaries]` | JSON lines of sessions indexed after `N`, plus desktop records and summaries when asked for with `--with` (what sync calls over SSH) |
| `herdr-sessionsearch import` | read those JSON lines from stdin (what a push calls over SSH) |

The index lives in `$XDG_DATA_HOME/herdr-sessionsearch/index.db`. An index
made by an older version is upgraded when it is opened. That also reads
every log once more and syncs everything once more, so the other machines
get transcript paths and branches.

### Rolling out

An older version cannot read desktop record and summary lines. A pull asks
for them with `--with`, which an older version ignores, so pulling from an
older machine works and gets sessions only. A push sends everything, and an
older hub fails on it for good. Upgrade the hub first, then the other
machines. From this version on, `import` skips a line it does not know and
says how many on stderr, so later kinds of line will not break it.

## JSON

Options are read only before a `--`. Everything after it is taken literally,
so `search --json -- --limit` looks for the text `--limit`. This holds for
`search`, `list` and `summary`.

`list --json` and `search --json` print one array of sessions, newest first
for `list`, best match first for `search`. Errors go to stderr with a
non-zero exit code. `search` takes the same words as the popup, including
`m:` and `a:`.

```json
{
  "machine": "m5",
  "local": true,
  "target": null,
  "agent": "claude",
  "id": "0b1c…",
  "path": "/home/me/.claude/projects/-acme-app/0b1c….jsonl",
  "cwd": "/acme/app",
  "branch": "feat/widget",
  "title": "Fix the acme build",
  "updated": 1796248234319,
  "turns": 4,
  "snippet": "…matched text…",
  "desktop": {"id": "local_6f2…", "title": "Fix the acme build", "archived": false, "transcript": true}
}
```

- `machine` is the name from the config, `local` says it is this machine,
  `target` is the SSH target for another machine (the one resuming a session
  there uses: `[machines.NAME].target`, else the saved Herdr machine's
  target, else the machine name), and `null` for a local session.
  `agent` is `claude`, `codex` or `pi`. `id` is the agent's session id.
- `path` is the transcript on its own machine, or `null` for a desktop-only
  session. `branch` is `""` when unknown.
- `updated` is in milliseconds since the epoch: the later of the
  transcript's last message and the desktop app's last activity.
- `title` is the desktop app's title when there is one, else the agent's own
  title, else the first prompt.
- `turns` counts the messages indexed, or is `null` for a desktop-only
  session. `snippet` is the matching text without markers, and `null` unless
  searching with words.
- `desktop` is `null` unless the session is also in the Claude desktop app.

`list --json` and `search --json` include desktop-only sessions, which the
popup does not show because they cannot be resumed.

### Desktop app sessions

The macOS Claude desktop app writes one JSON file per session,
`local_*.json`, under `claude-code-sessions/<account>/<org>`. Each `index`
or `sync` reads the files whose size or modification time changed and keeps
only these fields: `sessionId`, `cliSessionId`, `cwd`, `branch`, `title`,
`isArchived`, `createdAt` and `lastActivityAt`. The rest of a file, such as
tool lists and system reminders, is never stored. A file that is not a JSON
object, or has no `cliSessionId`, is skipped. A field of the wrong type is left
out; a timestamp that is negative or more than a year ahead is replaced by
`createdAt`, then the file's modification time. If two files have the same
`sessionId`, the one with the latest activity wins, then the greater path.

A record whose `cliSessionId` is an indexed Claude session adds a `desktop`
object to that session. A record whose transcript is not indexed is listed
as a session of its own with `path: null`, `id` set to the `cliSessionId`
and `desktop.transcript: false`. It is found by its title only. A session
that has a transcript is found by the desktop title too. Desktop
records sync between machines like sessions do.

To open a session in the desktop app, run
`open "claude://code/continue?session=<desktop.id>"`. The app takes the
`local_…` id in the `session` parameter, or `last`. It ignores the link when
its entry-point setting is off.

### Summaries

A summary is cached per session: machine, agent and id. `summary text`
prints the user and agent messages, without tool output, capped at about
60 KB by keeping the start and the end. `summary put` stores the text read
from stdin with the model name and the session's current stamp (its
last-updated time and message count). `summary get --json` prints
`{"summary", "model", "stamp", "created"}`, with `created` in milliseconds,
or `null` when there is none or the session has changed since, because the
summary is then out of date. `summary put` exits non-zero for a session that
is not indexed, and for empty text, which it does not store.

Summaries sync like sessions, and the newest `created` wins. A push sends
every summary written on this machine, whichever machine its session is on.

## License

MIT or Apache-2.0, at your option.
