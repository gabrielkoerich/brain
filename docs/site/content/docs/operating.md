+++
title = "Operating it"
description = "The data folder, backups, upgrades, health checks and what happens when the server is down."
weight = 11
+++

## Where to run it

brain is meant to run on one machine that all your devices and agents reach. It listens on `127.0.0.1:8787` by default, and has no TLS of its own. To reach it from other machines, put it behind something that adds HTTPS and limits who can connect, such as a private network or a reverse proxy, and keep brain's own tokens on.

The repository's `examples/docker` folder runs brain beside a Tailscale container. brain shares that container's network and publishes no port, so only your devices on the tailnet reach it, over HTTPS from `tailscale serve`. A request still needs one of brain's tokens.

The folder holds `compose.yml` with both containers, `serve.json` for HTTPS, `.env.example` and a `brain.toml` with the container's paths. From that folder:

```sh
cp .env.example .env              # set TS_AUTHKEY, BRAIN_DATA and BRAIN_NOTES
set -a; . ./.env; set +a
mkdir -p "$BRAIN_DATA/data/vault" && sudo chown -R 1000:1000 "$BRAIN_DATA"
docker compose run --rm brain models fetch
docker compose up -d
docker compose exec brain brain token add owner
```

It builds the default image, with CUDA on amd64. On a host with no GPU, set `build: { context: ../.., args: { VARIANT: cpu } }` in `compose.yml` for the smaller CPU image.

Then install brain on each machine that runs agents and run `brain setup` there. It finds `https://brain.<your-tailnet>.ts.net` and asks for a token, see [Connect another machine](@/docs/quickstart.md#connect-another-machine). The web UI is at `https://brain.<your-tailnet>.ts.net/ui`.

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
2. Run `brain lint --scopes` with the new binary, on the host that holds the notes. It lists the notes whose scope the new release reads in another way than the frontmatter spells it, and it changes nothing. Mend the ones that agents must keep reading.
3. Replace the binary or rebuild the image, then restart brain.

A new release can carry a database migration, which runs when brain opens the index. Migrations only go forward. An older binary refuses an index that a newer one migrated, with `index schema N is newer than this binary`. To roll back, stop brain, put the copies from step 1 back and start the older binary. An older binary also refuses to start with a `brain.toml` key it does not know, such as `extra_folders`, so take out the keys you added for the newer release first.

The search models record their name and dimension with each vector. When a release changes the model, brain ignores the old vectors and embeds again in the background, and search uses keywords for the passages that wait.

An index from before passages stored their place in the file gets it once, after the upgrade: brain finds each note passage's text in its file, so its search hits carry `line`. A passage whose file changed since it was indexed gets its place when the note is indexed again. The `offsets` job in `/health` shows the fill, and a row in `scrubs` marks it done.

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
| `wrong_scopes` | Notes whose frontmatter names a scope brain does not take as it is, or hides an always-rule. `brain lint` lists them. Docs of a repository do not count |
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
- A spooled edit whose `rev` went stale meanwhile, also by an edit you made by hand, does not overwrite anything. brain parks its body in the vault's `inbox/` as `conflict-<hash>.md`, for you to merge, and the bridge tells the agent on its next tool call.
- Reads fail while the server is down, with a message that says so.

`brain collect --status` prints how many writes wait and the oldest one's time. `brain save` sends the spool now.
