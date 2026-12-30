+++
title = "CLI reference"
description = "Each brain subcommand, in one line, with an example."
weight = 5
[extra]
short = "CLI"
+++

Every subcommand takes `-c, --config <file>`, which defaults to `BRAIN_CONFIG`, then `brain.toml` in the current folder, then `~/.config/brain/brain.toml`. `brain <command> --help` prints the full list of options.

On the server's host, `remember`, `edit`, `forget`, `handoff`, `rule approve`, `capture`, `search`, `get` and `context` go through the running server by themselves. From another machine they use `BRAIN_URL` and `BRAIN_TOKEN`, or the login that `brain setup` or `brain login` saves.

## Run the server

| Command | What it does | Example |
|---|---|---|
| `start` | Run `serve` in the background, now and at each login: a LaunchAgent on macOS, a systemd user unit on Linux. With no config it writes `~/.config/brain/brain.toml` with the vault and the index in `~/.local/share/brain`. It waits up to 30 s for the server to answer | `brain start --listen 127.0.0.1:8788` |
| `stop` | Stop the background server and remove it from login | `brain stop` |
| `source add` | Index a folder of markdown notes, read in place. It adds a `[[sources]]` table to `brain.toml` and restarts the server that `brain start` installed. The name defaults to the folder's name and the scope to `global`. `--name`, `--scope`, `--glob` and `--project` set the keys, and `--writable` sets `ui_writable`. For an Obsidian vault it also sets the link to each note, see [Obsidian](@/docs/obsidian.md) | `brain source add ~/notes --scope personal` |
| `source list` | List the sources in `brain.toml`: name, scope, who writes to it and path | `brain source list` |
| `source remove` | Take a source out of `brain.toml`, restart the server that `brain start` installed and delete the source's notes from the index. The files stay. It refuses the vault. Beside a server you started yourself, or a job that holds the index, it prints the command that deletes them | `brain source remove notes` |
| `serve` | Watch the sources and serve the HTTP API, MCP and the web UI. Listens on `127.0.0.1:8787` unless `--listen` says otherwise | `brain serve --listen 0.0.0.0:8787 --acl acl.toml` |
| `token add` | Print a new token for a client, replacing the one it has. `--expires 12h` or `30d` limits it | `brain token add agents --expires 30d` |
| `token list` | List each client's token: created, last used and expiry | `brain token list --json` |
| `token revoke` | Delete a client's token. A running server refuses it from the next request | `brain token revoke laptop` |
| `models fetch` | Download both search models into `FASTEMBED_CACHE_DIR` | `brain models fetch` |
| `models bench` | Time both models on the CPU, and on the GPU when the host has one | `brain models bench` |
| `login` | Save the server URL and a token, read from stdin, to the credentials file, with no check. With no token on stdin it saves the URL alone when the server takes this machine with none. `brain setup` does this and the rest | `brain login --url https://brain.example.com` |

## Read

| Command | What it does | Example |
|---|---|---|
| `search` | Find notes and sessions. Filters: `--scope`, `--project`, `--source`, `--type`, `--status`. `--boost-project` ranks one project higher, `--no-rerank` skips the reranker, `--trace` shows why each hit ranked. A note hit prints as `path:line` | `brain search "deploy order" --project shop --limit 5` |
| `get` | Print one note with its links and backlinks. `--section` prints one heading's section, `--lines 120-180` those lines of a note, `--turns 40-60` those turns of a session, at most 60 | `brain get index:12 --lines 120-180` |
| `context` | Print the always-rules, the profile, the project's memory index and its handoff | `brain context --project shop` |
| `handoff` | With no `--body`, print the project's handoff note with its `rev` and dates, and write nothing | `brain handoff --project shop` |

## Write

Writes are queued locally and sent in the background, so they never wait for the server. The command prints `queued, sending to brain in the background (<key>)`, which means the write is not on the server yet. `--wait` sends at once and prints the server's reply. Each takes `--agent`, `--session` and `--idempotency-key`, with defaults.

| Command | What it does | Example |
|---|---|---|
| `remember` | Add a note. A note with the same name supersedes the active one. Without `--name` it is named after its title or its first words. `--type learning --topic <t>` appends to a topic's learnings | `brain remember --name rollback-order --project shop --body "Roll back the proxy first."` |
| `edit` | Replace one section with `--section`, or the whole body without it or with `--force`. A section the note does not have goes to its end. Needs the `rev` from `get` | `brain edit index:12 --rev 3 --section Steps --body "1. Drain. 2. Deploy."` |
| `forget` | Mark a note superseded and record why | `brain forget index:12 --rev 4 --reason "The proxy is gone"` |
| `handoff` | Replace the project's handoff note with `--body` | `brain handoff --project shop --body "State, next steps, open questions."` |
| `capture` | Append a timestamped bullet to today's daily note, or with `--inbox` drop a note in the inbox. Needs the owner token | `brain capture --inbox --url https://example.com/post "read later"` |
| `rule approve` | Turn a proposed note into an always-rule | `brain rule approve index:12` |

## Agents and sessions

| Command | What it does | Example |
|---|---|---|
| `setup` | Connect this machine: find the server on the tailnet or take `--url`, read the token from stdin or the terminal unless the server asks this machine for none, check that the server takes it, save the login and add brain to every installed agent. On the server's own host it needs no token: it creates one for the client `agents` and saves it. It asks before it uses a found server whose name the tailnet does not vouch for, and `--yes` answers that for a script | `brain setup` |
| `setup <agent>` | Add brain to one agent's MCP config: `claude`, `codex`, `opencode`, `pi`, `grok` or `cursor`. For Claude Code it also adds the session hooks. It saves no login and checks nothing | `brain setup claude` |
| `mcp` | Bridge stdio MCP to the server, adding the current project. The agent's config runs this | `brain mcp --url https://brain.example.com` |
| `collect` | Parse Claude Code, Codex, opencode and grok sessions and write redacted archives to `raw/`. `--install` runs it on a timer with launchd, on macOS | `brain collect --agent claude --limit 20` |
| `save` | Send the spooled writes and sessions. With `--session`, push that session too and ask the server to distill it. `--hook` runs it as a Claude Code hook | `brain save` |
| `distill` | Turn collected sessions into learnings. `--reduce` deduplicates them and appends them to the learnings topics | `brain distill --limit 10` |
| `export` | Write agent sessions and notes as chat JSONL (`train.jsonl`, `valid.jsonl`) for a LoRA fine-tune. It reads the files, so it runs beside a server. Personal and finance rows, `session_agents` streams, daily notes and superseded or archived notes stay out, thinking is dropped, each tool call becomes an assistant message with `tool_calls` followed by a `tool` message with its clipped output, and every message is redacted again. The newest docs, 5% by default, go to `valid.jsonl` | `brain export ./training --max-bytes 16000` |
| `import claude-memory` | Copy Claude Code memory files into the vault. It overwrites the note of a memory file that changed, also when you edited the note | `brain import claude-memory` |

## The code index

`brain code` keeps a local index of the repositories agents work in, in `code.db` in the state folder. The MCP bridge answers the `code_*` tools from it.

| Command | What it does | Example |
|---|---|---|
| `code index` | Index the worktree that holds a folder, parsing only new files | `brain code index .` |
| `code map` | Print the repo map: the best ranked definitions under their files, cut to a token budget | `brain code map --query "token expiry" --budget 1024` |
| `code where` | Print where a symbol is defined | `brain code where parse_duration` |
| `code refs` | Print the lines that use a symbol, matched by name | `brain code refs parse_duration` |
| `code related` | Print the files a file uses and the files that use it | `brain code related src/token.rs` |
| `code find` | Print the definitions and references of a name in the current worktree | `brain code find Config` |

## Upkeep

The server runs decay and consolidate each night, see [`[nightly]`](@/docs/configuration.md#nightly). These commands run them by hand. Beside a running server they go through it.

`decay`, `consolidate` and `lint` write what they found to `inbox/<command>-<date>.md` in the vault. A run with nothing to report writes no file and prints `no report`. On a server, `jobs` in [`/health`](@/docs/operating.md#health) and the Status page show when each last ran since the server started. Such a run leaves an earlier report from the same date as it is. The report is a global note, so it only counts the lines that name a `personal` or `finance` note, or one that may be private since brain could not index its last change. The command prints every line for the owner. The nightly run prints none, so run `brain decay --dry-run` or `brain consolidate --dry-run` to see the private notes the next run would change.

| Command | What it does | Example |
|---|---|---|
| `decay` | Score notes and move them through stale and archived. `--dry-run` only writes the report, if there are moves | `brain decay --dry-run` |
| `consolidate` | Promote shared rules, merge duplicates, fix relative dates, cap indexes and compile learnings | `brain consolidate --dry-run` |
| `lint` | Find contradictions, stale claims, orphan notes and wrong scopes, and check the always-rules caps. `--scopes` lists only the notes with a [wrong scope](@/docs/concepts.md#scopes-and-projects). It reads the files alone, so it runs beside a server of another release | `brain lint --scopes` |
| `restore` | Put an archived or pruned note back to active | `brain restore index:12` |
| `relink` | Read the links of every note again and write them, with no chunking or embedding | `brain relink` |
| `forget-source` | Delete the indexed notes of a source that is empty or gone on purpose | `brain forget-source blog` |
| `purge` | Remove one note or session for good: its file, its rows, its full-text entries and its vectors. It shows what goes and asks on the terminal. `--yes` skips the question. It refuses a source brain does not write | `brain purge index:12` |

## Index maintenance

These two need the index to themselves. Stop the server first: they refuse to run while it holds the writer lock.

| Command | What it does | Example |
|---|---|---|
| `ingest` | Walk every source and update the index | `brain ingest` |
| `reindex` | Drop both databases and rebuild them from the files. Refuses while a source with indexed notes is missing, unless `--force` | `brain reindex` |

## Measure

| Command | What it does | Example |
|---|---|---|
| `eval` | Measure search quality and speed. Without a subcommand it runs a query file. See [Evaluation](@/docs/evaluation.md) | `brain eval --file eval/queries.toml` |
| `eval locomo` | Score recall on the LoCoMo conversations, loaded as agent sessions into a temporary index | `brain eval locomo locomo10.json --out locomo.json` |
| `eval longmemeval` | Score recall on LongMemEval-S, each question's haystack loaded as agent sessions | `brain eval longmemeval longmemeval_s --out lme.json` |
| `eval judge` | Answer each question of a report from its hits with an agent, and grade the answers. `--loop` lets the agent search again or `get` a range first | `brain eval judge locomo.json --command "claude -p" --all --served` |
