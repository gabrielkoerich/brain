# Contributing to brain

Rules for anyone changing brain, people and agents alike. brain is one knowledge base that every agent and its owner read and write. What it does is in [README.md](README.md), and the decisions behind it are on the [design](docs/site/content/docs/design.md) page.

## Invariants

Every change must keep these.

- Markdown files are the truth. The vault (`vault/`) and the external sources hold every fact. SQLite is a derived index, and `brain reindex` rebuilds it from the files with no loss. State that lives only in SQLite (`events`, `ledger`, `tokens`, `queries`) is listed in the backup section of [operating](docs/site/content/docs/operating.md), and a new DB-only table needs a line there.
- One writer task owns every SQLite write and every vault write. The one exception is `brain token add` and `brain token revoke` beside a running server, which insert or delete their one `tokens` row through a plain connection. A row and its FTS and vector rows commit in one transaction. A file write is tmp, then rename, then fsync.
- External sources (a notes folder, a blog, repo docs) are read-only, except sources marked `ui_writable`, which only the owner writes, from the UI or with an owner token through capture, `daily_append` and `note_create`. Nothing else in brain writes to them.
- Scope and ACL filters run in SQL on every query. The exception is a check on rows already in memory, such as the property types and link targets, which uses `Access::allows_row`, and a test keeps it equal to `Access::sql`. A prompt, a tool argument or a client never widens them. `personal` and `finance` live in `personal.db`, a separate file.
- Secrets are redacted before anything is stored, chunked or embedded.
- A write with a stale `rev` fails with a conflict. Nothing overwrites a note silently. Agents append or patch a section, and only the consolidator rewrites a note.
- Auto jobs archive, they never delete. Purge needs the owner token and is not exposed over MCP.
- A dead or missing index returns an error, never an empty result.
- A migration only goes forward. An older binary refuses a newer index, so the deploy restores the saved index when it rolls back. A new migration commits the previous release's fixture index with `just fixture-index <commit>`, and `tests/index_upgrade.rs` upgrades it.
- Search works with no LLM and no GPU. Embeddings and the reranker add to it, and their failure falls back to keyword search.
- Each vector records its model and dimension. Vectors from another model are ignored.
- Derived state updates incrementally. The writer applies each change to the index, the vector store and any cache it keeps. A full rebuild happens only at start, after a file replacement, or on a model or schema change.
- No global lock on the read path. A read takes a snapshot (an `Arc` clone) and never waits for a load, a write or another read.
- brain shares the GPU. While another job holds `[gpu] yield_lock` or fills the card, brain unloads its models and uses the CPU. With Ollama, brain uses only the model that is already loaded, one request at a time.

## Code

- Rust, edition 2024, one crate with one binary, `brain`. Subcommands, not extra binaries.
- The optional macOS app in `apps/mac/` is the one exception: a Swift package that is a client of the server over HTTP and never opens the index. Its rules and decisions are in [apps/mac/README.md](apps/mac/README.md), and the `mac` workflow builds and tests it when its files change.
- `clap` with derive, `anyhow`, `serde`, `rusqlite` with the `bundled` feature, `tokio` and `axum` for the server, `tracing`. Add a dependency only when a few lines cannot do the job.
- Clippy and rustc lints live in `Cargo.toml` `[lints]`, with their settings in `clippy.toml`. Fix a lint rather than silence it. Silence one only with `#[expect(lint, reason = "...")]` on the narrowest item, never `#[allow]`.
- Imports go at the top of each module: `mod`, then `use`, then everything else. Code names an item through a `use`, never through a path like `crate::db::Writer` or `std::fs::read`, and a function body holds no `use`. Clippy's `absolute_paths` and `arbitrary_source_item_ordering` enforce the first two, and the `use_in_fn` dylint lint (`cargo dylint --all`) enforces the third.
- Each fix or feature leaves one test that fails without it. Tests use `tempfile` and a real SQLite file.
- A latency test blocks the dependency far past its bound, for 30 s (`BLOCKED`), and asserts the call returns within `NO_WAIT` (5 s), both in `brain::testing`. It never asserts raw speed, because a busy machine fails a tight bound at random.
- A test never blocks forever. Every wait has a timeout, and a background thread a test starts stops when the test panics: stop it from a guard that signals on drop, and treat a disconnected stop channel as stop. A test that hangs turns into a 30-minute timeout with no output, instead of a failure you can read.
- Some tests stand for production failures, and a change that breaks one brings the failure back. `tests/resilience.rs` kills a server 20 times at seeded random points and checks `PRAGMA integrity_check` and both FTS5 tables, runs `decay`, `consolidate`, `lint`, `restore`, `eval`, `forget-source` and `relink` beside a server and expects them to go through it, and `ingest` and `reindex` to refuse the writer lock, stops a server with SIGTERM mid-consolidate and expects it to exit in under 5 s on a whole index, expects maintenance beside a local lock holder to refuse even with `BRAIN_URL` set, and corrupts the FTS index to check that ingest fails loudly in `/health` and `brain reindex` rebuilds it. `every_read_answers_within_the_no_wait_bound_while_the_writer_is_busy` in `src/serve/http/tests/api.rs` times every read path against a writer that blocks for `BLOCKED` per embed batch. `writes_through_a_server_restart_land_once_and_never_wait` in `tests/mcp_bridge.rs` stops and restarts a server under the bridge and the CLI. `a_stuck_repo_search_never_holds_the_writer_and_ends_at_its_deadline` in `src/upkeep/decay/tests.rs` runs decay against an `rg` that sleeps 60 s and times a write beside it. `tests/index_matches_disk.rs` drives a full pass, a folder event, a session append, roots that go empty and a restart, and after each one requires every source to hold exactly one row per file on disk, the rule an earlier startup pass broke when it deleted session rows. `tests/docker.rs` deploys the previous release and this tree on one volume and rolls back. It runs with `BRAIN_TEST_DOCKER=1` where `docker info` works, and each docker command has a deadline, since its two release builds outlast the 5 minute `cargo test` budget. It compares `BRAIN_TEST_DOCKER_PREVIOUS` (the commit you run in production), else the newest `v*` tag, else `origin/main`, stepping back to a parent when that is this tree. Run it before a deploy that adds a migration.
- Keep the bundled SQLite current. A test fails below 3.54.0. Update `libsqlite3-sys` when SQLite publishes a security release.
- Parse agent session files permissively. Their formats are undocumented and change between releases, so an unknown field or line is skipped and counted, never fatal.
- A change to search, chunking or fusion is measured before it merges, on LoCoMo and on your own query sets (`brain eval --file`), since a gain on one set has hidden a loss on another. A PR reports three numbers against main: score (LoCoMo recall and answer accuracy from `brain eval judge --all --served` with one shared `--cache`, and recall@10 and MRR on the query files), tokens (the mean context tokens per answer from the same run, which counts what the MCP `search` tool serves) and speed (search p50 and p95 on the machine that serves search, with the reranker on). A gain in one number that costs another states the trade. A change that adds latency or tokens for a gain inside the judge's noise does not ship. See [evaluation](docs/site/content/docs/evaluation.md).
- Keep the docs site true to the code. A change that alters a documented behavior or decision updates its page in the same PR.

## Tests and commits

- The `linux` workflow on GitHub Actions checks every pull request in four jobs. `linux` runs `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo nextest run --profile ci` and `cargo test --doc`. `dylint` runs the `use_in_fn` lint with `cargo dylint --all -- --all-targets`. `gitleaks` scans the files for secrets. `site` runs `zola build` and `zola check` in `docs/site`.
- Run the same commands before you push.
- Work in small steps, one change per commit. Delete scratch files before you commit.
- Never edit `.github/workflows/` to get a pass.
