+++
title = "MCP"
description = "Connect Claude Code, Codex, opencode, pi, Grok and Cursor to brain, and the tools they get."
weight = 9
+++

brain serves MCP over HTTP at `/mcp`. An agent can talk to it there, or through `brain mcp`, a local bridge that `brain setup` installs.

## Connect an agent

### With `brain setup`

Install brain on the agent's machine and run setup:

```sh
brain setup
```

It finds the server on a tailnet or takes `--url`, reads the token unless the machine is on a [trusted network](@/docs/access.md#no-token-on-a-trusted-network), checks that the server takes it, saves the login to `~/.config/brain/credentials` and adds brain to every installed agent. [Connect another machine](@/docs/quickstart.md#connect-another-machine) has the steps and the output. `BRAIN_URL` and `BRAIN_TOKEN` win over the file when they are set.

An agent counts as installed when the folder that holds its config exists (`~/.claude`, `~/.codex`, `~/.config/opencode`, `~/.pi/agent`, `~/.grok`, `~/.cursor`), or when `claude`, `codex`, `opencode`, `grok` or `cursor` is on the `PATH`.

To add one agent, also one that is not installed yet, name it. This form saves no login and does not check the server, so log in first:

```sh
brain login --url https://brain.example.com   # reads the token from stdin
brain setup claude
```

Setup adds an entry and leaves any entry already there as it is, so a second run changes nothing.

| Agent | What `brain setup` adds |
|---|---|
| `claude` | The MCP server in `~/.claude.json`. Hooks in `~/.claude/settings.json`: `SessionStart` loads the context, `Stop` and `PreCompact` save the session. The brain skill |
| `codex` | The MCP server in `~/.codex/config.toml`, a `SessionStart` hook, two lines in `~/.codex/AGENTS.md` and the brain skill |
| `opencode` | The MCP server in `opencode.json`, a plugin that adds the context and the repo map at session start, two lines in its `AGENTS.md` and the brain skill |
| `pi` | The MCP server in `~/.pi/agent/mcp.json`, an extension for the repo map, two lines in its `AGENTS.md` and the brain skill |
| `grok` | The MCP server in `~/.grok/config.toml`, one line in `~/.grok/rules/brain.md` and the brain skill. Grok adds no hook output to a session, so it gets no context and no repo map at the start |
| `cursor` | The MCP server in `~/.cursor/mcp.json` and the brain skill. Cursor keeps user rules in its settings, so setup adds no line |

The MCP entry runs `brain mcp`, the bridge. It does nine things a direct connection does not:

- It adds the project to each call, from the git remote of the folder the agent runs in. `--project` sets it by hand.
- It queues each write locally and answers at once with `queued, sending to brain in the background (<key>). A refusal is reported on your next call`, then sends the writes in order in the background. Queued means the write is not on the server yet, and a read confirms it. A write made while the server is down lands when it is back. A read fails while the server is down.
- It checks a write's required arguments against the tool's schema before it answers. A call that lacks one gets a tool error at once, such as `handoff needs project, nothing was saved`, and nothing is saved. A `handoff` whose `body` is empty or only spaces gets one too.
- It tells the agent when the server refused a write it had already answered, for example for a note that does not exist or a missing grant. The next tool reply of the same session carries one more text part with the tool, the note and the reason, once: `brain refused an earlier write of this session, it is not saved: edit index:12: not found: ...`.
- It tells the agent the same way when an edit met a newer `rev`. The server does not apply such an edit and parks its body in the inbox, and the next tool reply says so once: `brain did not apply an earlier edit of this session, the note changed after the rev you read: edit index:12. Its body is parked in inbox/conflict-<hash>.md for the owner to merge. Get the note again and edit it with the new rev`.
- It checks a `session_review` before it queues it, since that is often the last call of a session and a refusal on the next call would reach nobody. An answer over 400 characters, or a server whose tool list has no `session_review`, gets a tool error at once and nothing is queued. With no saved tool list the server refuses the queued call once, and the text stays in `spool/rejected/writes/` on the client.
- It answers `server/discover` at once with method not found, so the agent goes on to `initialize`. Claude Code and Codex send that probe first, Claude Code waits 3 s for it, and a stalled server would hold the `initialize` behind it. The server answers `server/discover` itself, but the bridge's local answers only cover the `initialize` lifecycle, so an agent behind the bridge always uses it.
- It answers `initialize` within 2 s, so a server that accepts the connection and then stalls cannot outlast the agent's startup timeout. Past 2 s the bridge answers it, and `tools/list` from the last list the server sent. When the server's list comes later and differs from the one the agent got, the bridge saves it and sends `notifications/tools/list_changed`. A `tools/list` with no saved list and a tool call wait up to 30 s. Until the server answers `initialize`, each call carries the older of the agent's protocol version and the one the server chose last time, or no version header if the server never answered, since the server refuses a version it does not know. An `initialize` never carries the header. A call the server refuses with a 400 while it names a version, as after a rollback to an older release, is sent again without it, so a queued write is not rejected for its header.
- It answers the `code_*` tools from the local code index, while the server has the `code` group on. Set `BRAIN_CODE_MAP=off` to turn them off on one machine, or `tools` to keep the tools without the map at session start.

With the Claude Code hooks, a session that stops or compacts is pushed to the server, which distills it into learnings and the project's handoff. The hook starts the save in the background and returns at once.

After a compaction, Claude Code runs `SessionStart` again with `source` set to `compact`. The hook adds one line that names the session id and says to search it with `source: "sessions"`:

```text
This session's full transcript is in brain as <session_id>. Search it with source: "sessions".
```

A startup, resume or clear start gets no such line.

A session's project comes from the directory it ran in, which each transcript records. In a worktree it is the folder after `worktrees` or `.worktrees`, or the repo that holds `.claude/worktrees`. Anywhere else it is the git repo of that directory, named by its main checkout, or outside git the directory's own name. brain saves no session from a temp folder, the home, a hidden folder or a folder that holds repos. Nothing needs configuring.

When a pushed Claude session holds a compaction summary that is newer than the project's handoff, the server replaces the handoff with that summary, with no model call. Its first line is `# Handoff from a compacted session`, its agent is `compaction`, its `source` is the session and its `updated` is the summary time. Its last line points at Recent sessions for the turns after the summary, which are newer. A handoff an agent wrote after the summary stays, and an agent can still replace this one with `handoff`.

### Over HTTP

Any MCP client that speaks streamable HTTP can connect to `/mcp` with a bearer token. For Claude Code:

```sh
claude mcp add --transport http brain https://brain.example.com/mcp \
  --header "Authorization: Bearer $BRAIN_TOKEN"
```

A direct connection gets the same tools without the `code_*` ones. It does not spool writes or add the project.

## Registry listing

brain's entry in the [official MCP registry](https://registry.modelcontextprotocol.io) is `io.github.gabrielkoerich/brain`, and `server.json` at the repo root holds it, in the registry's schema of 2025-12-11. It names one `oci` package, the server image `ghcr.io/gabrielkoerich/brain`, which a client runs with Docker and reaches at `http://127.0.0.1:8787/mcp` with a bearer token. `docker exec <container> brain token add owner` prints the token.

The registry accepts an image only when its `io.modelcontextprotocol.server.name` label holds the same name, and the `Dockerfile` sets it. The committed file holds version `0.0.0`, and each release writes its version and image tag into it before it builds the image. The last job of the release workflow, `publish-mcp`, writes the same version and tag and publishes the file with `mcp-publisher`, logged in with the run's GitHub OIDC token. It runs after the release exists, so a refused entry fails that job alone. `tests/mcp_registry.rs` validates the file against a copy of the schema in `tests/fixtures/mcp-registry` and fails when the label and the name differ. A schema change means a new copy of the schema there.

## Stability

The core tools are stable from v1: `search`, `get`, `related`, `context`, `remember`, `edit`, `forget`, `handoff` and `since`. Their names, their required arguments and the meaning of their fields do not change. A release may add optional arguments and fields. Every server lists them, under the token's grants.

The other tools come in optional groups, which may change between releases. `[mcp] tools` in `brain.toml` turns each group on, and all are on when the key is absent. See [Configuration](@/docs/configuration.md#mcp).

| Group | Tools | Listed to |
|---|---|---|
| `tasks` | `tasks`, `task_add`, `task_done` | Every token |
| `query` | `query` | Every token |
| `owner` | `daily_append`, `note_create` | The owner's token only, since they fail for any other |
| `code` | `code_map`, `code_where`, `code_refs`, `code_related` | Clients of the bridge |
| `reviews` | `session_review` | Every token |

A tool of a group that is off is not listed, and a call to it answers `tool not found`. The server names its groups in the `_meta` of `initialize` and `tools/list`, under `brain/groups`.

## Tools

Every tool runs under the token's grants.

Write tools take an optional `idempotency_key`: a retry with the same key returns the first result and writes nothing again. The bridge adds a key to each write by itself.

### search

Search notes and past agent sessions. Each hit has an id, a title, a date and a snippet. A note hit has `line`, the line of its file where the matching chunk starts, so you can cite `path:line`. The hit has no `line` when the file changed since it was indexed, or when a secret was redacted above the chunk. A session hit has no `line`: it shows the turn that matched, and the first hits add the turns around it. A sub-agent's hit names the session that started it in `parent`, and `reruns` counts the sessions with the same title that the search folded into the hit.

| Argument | What it does |
|---|---|
| `query` | Required. Words to search for, with operators |
| `project` | Keep only notes of this project |
| `source` | Keep only notes from this source, such as `vault` |
| `scope` | Keep only this scope: `global`, `project`, `personal` or `finance` |
| `type` | Keep only this note type |
| `boost_project` | Rank this project's notes higher without dropping the others |
| `limit` | Number of hits, 10 by default |
| `rerank` | `false` skips the reranker for this call |
| `detail` | `full` shows the turns around every session hit, not only the first three. It serves about twice the tokens. `brief` is the default |

Operators narrow a query, and an operator alone is a valid query:

| Operator | Matches |
|---|---|
| `path:projects/` | Notes under a path |
| `file:name` | Notes by file name |
| `tag:work`, `#work/sub` | Notes with a tag |
| `[key]`, `[key:value]` | Notes with a frontmatter property |
| `line:(a b)` | Words on one line |
| `section:"Next steps"` | Words under one heading |
| `task:`, `task-todo:`, `task-done:` | Task lines |
| `"a phrase"` | The phrase |
| `-word`, `-tag:draft` | Leaves out a word or an operator |
| `a OR b` | Either word |

### Reading

| Tool | What it does | Arguments |
|---|---|---|
| `get` | A note by id with its body, `rev` and links. `cite` is the `[[path#section]]` link to paste | `id` (required), and one of `section`: a heading or a `^block` id, `lines`: lines of a note such as `120-180`, `turns`: turns of a session such as `40-60`, at most 60. A range uses the line and turn numbers a search hit reports, and the answer names the range served and the `total` |
| `related` | A note's linked notes and its most similar notes | `id` (required), `project`, `source`, `limit` (8 by default) |
| `context` | The session context: always-rules, the profile, the project's memory index and its handoff | `project`, `source` |
| `handoff` | One project's handoff note, when called with no `body`. See [Writing](#writing) | `project` (required) |
| `since` | Notes written and agent sessions saved since a time, oldest first. A session is one row with kind `session` at its last update. When more changed than `limit`, the newest are kept and a second text says how many older ones were left out | `since` (required, UTC, such as `2026-10-29T08:00:00Z`), `project`, `source`, `limit` (50 by default, at most 500) |

### The start context

`context`, the `SessionStart` hook and `brain context` return the same text: the always-rules, the profile, the project's memory index, its handoff, the worry and the suggestion of its last [session review](@/docs/concepts.md#session-reviews), and its recent sessions. When the agent names its session, as the hooks of Claude Code and Codex and the opencode plugin do, and the token may write to the project, the text also gives the session id and asks for a `session_review`. A profile note over 900 characters is cut at a paragraph end, and a line after it names the `get` call that returns the whole note.

With `[context] budget_tokens` set, the profile notes and the entries of the memory index share that many tokens. An entry is a profile note or a line of the index that links a note. The entries are ranked by the newest of the note's `updated` date and the last time it was used, by a `get` or a restore. When the short line of every entry fits, the newest print whole as far as the short lines of the older ones leave room. Else the newest print whole until the budget is spent. Each older one prints as a short line with the note's title, its date and its id, such as ``- Deploy order (2026-11-02, `get index:12`)``. The short line means the note exists and was not read into the context: call `get` with the id when it matters. When the short lines do not fit either, one last line says how many entries were left out and names the `get` call that lists them. A line of the index that links no note always prints and counts against the budget. The budget uses no model, so it adds no wait to a session start.

### Writing

| Tool | What it does | Arguments |
|---|---|---|
| `remember` | Write a new note to the vault | `body` (required), `name` (the file name slug, made from the title or the first words when absent), `title`, `type` (such as `feedback`, `learning` or `reference`), `scope` (`project` when `project` is set, else `global`), `project`, `topic` (with type `learning`, append to this topic's learnings), `propose_always` (ask the owner to make it an always-rule), `session` |
| `edit` | Replace one section of a note | `id`, `rev` (from `get`, a stale one fails with a conflict) and `body`, all required. `section` (the heading, the whole body when absent, and one the note does not have goes to its end), `force`, `session` |
| `forget` | Mark a note superseded and record why in the ledger | `id`, `rev` and `reason`, all required. `session` |
| `handoff` | With `body`, replace the project's handoff note. Without `body`, write nothing and return the current handoff as `get` does, with its `rev`, its `updated` date and the agent in its frontmatter, or `no handoff for project <name>` | `project` (required), `body`, `session` |

### Group `tasks`

| Tool | What it does | Arguments |
|---|---|---|
| `tasks` | Open tasks across notes, grouped as overdue, today, upcoming and no date, each with the path, line and hash `task_done` needs | `project`, `tag`, `path`, `done` (also list done tasks) |
| `task_add` | Append a `- [ ]` task to a vault note, or to today's daily note for the owner | `target` (required, a note path or `daily`), `text` (required, one line), `due` (such as `2026-11-05`) |
| `task_done` | Mark a task done | `path`, `line` and `hash` from `tasks`, all required. A changed line fails with a conflict |

`task_add` creates `vault/projects/<project>/todo.md` when it is missing, where `vault` is the name of the vault source. The new note has the scope `project`, or `personal` or `finance` when the config gives its folder that scope, and the token needs a write grant for that scope and project. The note is `pinned`, so decay leaves it alone. A project folder that the disk holds in other letter case or as a symlink is refused. Any other missing note is refused with `not found`, so a typo does not create a note, and the refusal names the todo path to use. A token without the grant gets `forbidden` for a project's todo, whether the note exists or not.

### Group `query`

| Tool | What it does | Arguments |
|---|---|---|
| `query` | Run a query block and return its columns and rows as JSON | `text` (required, the block), `path` (the note the block would sit in) |

A query block has one key per line: `from`, `where`, `sort`, `group`, `show` and `limit`. In a note it sits in a fence with the language `query`, and the web UI renders it as a live table under the viewer's grants. This block lists the notes tagged `project` under `work/` that are not done and are due by today, grouped by status:

```text
from: tag:project path:work/
where: status != done and due <= today
sort: due asc
group: status
show: file, status, due
```

### Group `owner`

The tool list shows these to the owner's token only. A call from another token gets `forbidden`.

| Tool | What it does | Arguments |
|---|---|---|
| `daily_append` | Append to a daily note, created from the daily template when missing. Owner only | `text` (required), `date` (`YYYY-MM-DD`, today in UTC when absent) |
| `note_create` | Create a note in a UI-writable source from a template, with frontmatter properties. Owner only | `path` (required, `<source>/<path>.md`), `template` (`<source>/templates/<name>.md`), `props` (such as `{"tags": ["idea"]}`) |

### Group `reviews`

| Tool | What it does | Arguments |
|---|---|---|
| `session_review` | Leave the review of this session, or replace the one it left before. See [Session reviews](@/docs/concepts.md#session-reviews) | `project`, `session`, `agent`, `model` and `went`, all required. `worries`, `next`, `together`, `rev` (only after a conflict) |

Each answer is one paragraph of at most 400 characters. An agent whose session start names no session id makes one up, and its review then links no session.

### Group `code`, from the bridge only

The bridge answers these from the code index on the agent's machine. Each answer ends with `index: complete`, `index: partial N/M files` or `index: stale since <sha>`. When it is partial or stale, check with grep.

| Tool | What it does | Arguments |
|---|---|---|
| `code_map` | A map of the session's repository: the files and definitions that matter most, ranked by how the code uses them, cut to a token budget | `focus_files`, `query`, `budget` (1024 tokens by default) |
| `code_where` | Where a symbol is defined: up to 20 rows of `path:line kind signature` | `symbol` (required) |
| `code_refs` | The lines that use a symbol, matched by name | `symbol` (required), `limit` (50 by default) |
| `code_related` | The files a file uses and the files that use it, one hop | `file` (required, relative to the repo root) |
