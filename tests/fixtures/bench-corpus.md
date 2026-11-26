
## Where to run it

brain is meant to run on one machine that all your devices and agents reach. It listens on `127.0.0.1:8787` by default, and has no TLS of its own. To reach it from other machines, put it behind something that adds HTTPS and limits who can connect, such as a private network or a reverse proxy, and keep brain's own tokens on.

The repository's `examples/docker` folder runs brain beside a Tailscale container. brain shares that container's network and publishes no port, so only your devices on the tailnet reach it, over HTTPS from `tailscale serve`. The repository's README has the steps.

## The data folder

`data_dir` in `brain.toml` holds everything that is not the vault or a source.

| Path | What it is | Rebuilt by `brain reindex` |
|---|---|---|
| `index.db` | The index of `global` and `project` notes and of sessions, and the state that lives only in SQLite | The index yes, the SQLite-only state no |
| `personal.db` | The index of `personal` and `finance` notes | Yes |
| `raw/` | Collected agent sessions, redacted, one markdown file each | No, it is a source |
| `server.json` | The running server's address and a local token for the CLI on this host | Written at each start |
| `rates.json` | Optional exchange rates for calc blocks, which you refresh yourself | No |
| `eval.json`, `eval-history.jsonl` | The last eval report and the history of eval numbers | No |
| `search.log` | Only with `[search] log` set | No |

The state that lives only in SQLite is: `tokens`, `ledger` (the forget, decay, supersede and purge records), `events` (the change log behind `since`), `queries` (the search log for evals), `uses` (when a note was opened), `idempotency` (the stored result of each write key) and `scrubs`.

The search models go to `FASTEMBED_CACHE_DIR`. The Docker examples point it into the data folder.

On each machine that runs the CLI or an agent, brain also keeps a **state folder**: `BRAIN_STATE_DIR`, else `$XDG_STATE_HOME/brain`, else `~/.local/state/brain`. It holds the write spool, the code index `code.db` and logs. The credentials file `brain login` writes is `~/.config/brain/credentials`, and brain refuses it when others can read it.

## Back up

| What | How |
|---|---|
| The vault | brain commits it to git three minutes after a change. Push that repository somewhere else, such as a private remote |
| Your other sources | Back them up as you do today. brain only reads them |
| `index.db` | Holds the SQLite-only state. Copy it with `sqlite3 index.db ".backup /backups/index.db"`, which is safe while the server runs, or stream it with a tool such as Litestream |
| `personal.db` | Copy it the same way as `index.db` |
| `raw/` | Copy the folder. It holds every collected session |

Restoring a vault and sources without `index.db` loses the tokens, so every client needs a new one.

## Remove a note for good

`brain purge <id or path>` removes one note or one session: the file, its rows, its full-text entries, its vectors and its links, and it writes one ledger line with the id, the path and the client, never the content. It shows what goes and asks first, and `--yes` skips the question. A source that brain does not write is refused: delete the file there, and the next pass drops it. A purge cannot reach a backup, the vault's git history or what a client already read, and it says so at the end. To take the file out of the git history, stop brain and run [git-filter-repo](https://github.com/newren/git-filter-repo) with the command the purge prints, then force push each remote. A purged session also stays in the agent's own session file, which you delete on that machine.

## Upgrade

1. Copy `index.db` and `personal.db` aside.
2. Replace the binary or rebuild the image, then restart brain.

A new release can carry a database migration, which runs when brain opens the index. Migrations only go forward. An older binary refuses an index that a newer one migrated, with `index schema N is newer than this binary`. To roll back, stop brain, put the copies from step 1 back and start the older binary.

The search models record their name and dimension with each vector. When a release changes the model, brain ignores the old vectors and embeds again in the background, and search uses keywords for the passages that wait.

## Health

`GET /health` needs no token, so a monitor or a container health check can call it.

| Field | What it says |
|---|---|
| `ok`, `status` | `status` is `ok`, or `degraded` when a job is failing or a check found a problem |
| `indexing` | `true` until the first pass over the files ends after a start |
| `embedding` | `true` while passages wait for a vector |
| `docs`, `chunks` | Notes and passages in `index.db` |
| `vector_share` | The share of passages that have a vector of the current model |
| `rerank` | `cuda`, `cpu`, `skipped (gpu busy)`, `off (cuda failed)` or `off (load failed)` |
| `rerank_model` | The reranker in use, as `[search] reranker` names it |
| `jobs` | Each background job: its last success, its last error and whether it runs now |
| `searches` | Counts, such as searches slower than `[search] slow_ms` |
| `access` | `simple` when the server runs with no `acl.toml`, so every valid token has full access, else `acl`. See [Access](@/docs/access.md#simple-mode) |
| `token` | `optional` when the caller who asks is on a [trusted network](@/docs/access.md#no-token-on-a-trusted-network) and needs no token, else `required` |

A dead or missing index makes `/health` answer an error, never `ok`.

## When the server is down

Agents never lose a write because the server is down.

- `brain remember`, `edit`, `forget` and `handoff` save the write to the spool in the state folder and return. A background sender delivers the spool in order, and retries with a longer wait each time.
- The MCP bridge does the same for every write tool, and answers the agent at once with `queued, sending to brain in the background (<key>)`. While the server did not answer, a write that was sent first prints `queued locally, brain is unreachable, it is sent when brain is back (<key>)`. A write the server later refuses moves to `spool/rejected/writes/` with a `.reason` file beside it, and the bridge tells the agent on its next tool call.
- The Claude Code hooks push sessions through the same spool.
- A spooled edit whose `rev` went stale meanwhile does not overwrite anything. brain parks its body in the vault's `inbox/` as `conflict-<hash>.md`, for you to merge, and the bridge tells the agent on its next tool call.
- Reads fail while the server is down, with a message that says so.

`brain collect --status` prints how many writes wait and the oldest one's time. `brain save` sends the spool now.

Each row is one decision, the alternative it replaced and what it costs. Every change to brain keeps these.

## Storage

| Decision | Rejected | Cost |
|---|---|---|
| Markdown files are the truth, and SQLite is an index that `brain reindex` rebuilds from them | A database as the store, where you read and fix a note only through brain | Two copies to keep in step. The few tables that live only in SQLite need their own backup |
| One writer task owns every SQLite write and every vault write | Several writers trusting SQLite's locks, where a long CLI write made the server's writes fail as locked | One slow write delays the writes behind it. `ingest` and `reindex` need the server stopped |
| A note, its full-text rows and its vector rows commit in one transaction. A file write goes to a temporary file, then a rename, then an fsync | Writing in place, which a crash leaves half written | An extra file and a sync on each write |
| `personal` and `finance` notes live in `personal.db`, a separate file | One database with a scope column for everything | Two files to open, back up and migrate |
| A migration only goes forward, and an older binary refuses a newer index | Down migrations, which are rarely tested and lose data when they are wrong | A rollback needs the index you saved before the upgrade |

## Writes

| Decision | Rejected | Cost |
|---|---|---|
| A write with a stale `rev` fails with a conflict. Agents append or patch a section, and only the consolidator rewrites a note | Last write wins, which drops a change without a trace | A client must read again and retry |
| Every write carries an idempotency key, and a retry returns the first result | Trusting the network to deliver once, which a timeout and a retry break | A table of recent keys, pruned after 30 days |
| Clients save writes to a local spool and send them in the background | Sending first and spooling on failure, which made every write as slow as the server | A read can miss a write still in the spool |
| Upkeep archives, it never deletes | Deleting stale notes, which loses a fact that is rarely read but still true | The vault only grows |
| Secrets are redacted before anything is stored, split into passages or embedded | Redacting at read time, which leaves the secret in the files, the index and the vectors | A false positive hides text that was not a secret |

## Search

| Decision | Rejected | Cost |
|---|---|---|
| Search works with no LLM and no GPU: keyword lists, vectors and a small reranker | An LLM at query time, which costs prompt tokens on every query and fails when the model is down | No query rewriting. A question that needs reasoning across notes relies on the agent |
| The vectors and the reranker add to search, and a search that waits too long for them answers without them | Waiting for the model, which makes one slow GPU call the time of every search | A late model gives a weaker ranking for that one search |
| Each vector records its model and dimension, and vectors of another model are ignored | One model setting for the whole index, which mixes vectors that cannot be compared after a change | A model change embeds everything again |
| Scope and grant filters run in SQL on every query | Filtering the results after the search, where a bug in the filter leaks rows and a limit counts hidden ones | Every query carries the filter |
| A dead or missing index returns an error | An empty result, which an agent reads as "nothing is known" | A broken index stops answers until it is rebuilt |

## Running

| Decision | Rejected | Cost |
|---|---|---|
| One crate and one binary, with subcommands | Separate services for the indexer, the API and the jobs | Any change restarts the whole server |
| Derived state updates one change at a time. A full rebuild happens only at start, after a file replacement, or on a model or schema change | Rebuilding on each change, which is slow on a large index | More code paths that must keep the index, the vectors and the caches in step |
| A read takes a snapshot and never waits for a load, a write or another read | A lock that readers share with the writer, where one long load stalls every search | Memory for the snapshot a read holds |
| Agent session files are parsed permissively: an unknown field or line is skipped and counted | Strict parsing, which breaks on each agent release since the formats are undocumented | A changed format can drop detail without an error, so the skips are counted |
