+++
title = "Design"
description = "Why brain is built the way it is, and what each choice costs."
weight = 13
+++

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
| A write with a stale `rev` fails with a conflict. Agents append, patch a section, or replace a body with the `rev` they read, and git keeps the old text | Last write wins, which drops a change without a trace | A client must read again and retry |
| A write compares the file with the hash in its row first, and indexes the file when they differ, so a hand edit raises the `rev` | Trusting the row until the watcher indexes the edit, which lets a write with a current `rev` replace it. A conflict with no indexing, which gives the client a `rev` it cannot retry with | One more file read and hash on each write |
| A handoff over a hand edit lands, and the inbox keeps the old text | A conflict, which fails the last call of a session with nobody left to read it | A copy to merge by hand |
| The frontmatter of a handoff and of a saved memory file holds a hash of the note brain wrote, frontmatter included, which tells a hand edit | The `rev` of the last write in `events`, which a reindex deletes and which decay moves past. It serves only for a note from before the hash. A new column, which a reindex also loses | A hash line in the frontmatter. After the upgrade, an old handoff that decay marked stale gets one copy it did not need |
| A scope brain does not know or cannot read makes the note `personal`, or `finance` when its frontmatter holds that word. A name in another case or in broken frontmatter only narrows the scope of the folder | A second parser that guesses at broken YAML. The scope of the folder, which serves a private note to every agent after one typing mistake. The last known scope, which lives only in the index and is gone after a reindex. Taking `Global` as `global`, which can open a note in a private folder | A typing mistake hides a shared note from agents until the owner mends it. `brain lint` and `/health` show it |
| A word that is no scope, or a scope that cannot be read, in the docs of a repository leaves the scope of the folder | `personal` there too, which would hide every doc of a repository that uses `scope:` for its own words, in files brain does not write | A mistake such as `scope: Privat`, or a private scope on the line below its key in broken YAML, does not make a repository's doc private. `brain lint` lists it |
| The reports of decay, consolidate and lint name a note only when it and every other note in the line are not private, and count the rest | A private report beside the global one, which shows `finance` notes to a client with `personal` only. A `personal` report, which hides the shared notes from agents | The names of private notes a nightly run changed are in no report, only in the `ledger` and `events` tables |
| A kept copy of a handoff whose text names no known scope is `personal` | The scope of the row, which is the folder's when the frontmatter is damaged and can be wider than the owner meant | Agents cannot read that copy |
| An upload loses the fields its client may not write when brain takes it, and waits in a hidden folder that says a client sent it | A mark file beside the upload, which a rename or a crash loses, and the file then counts as the owner's. The client's grants stored in SQLite, which needs a migration and state no file holds | brain writes the frontmatter again, so YAML comments are lost. A sync tool that skips hidden folders does not copy a waiting upload |
| A client's upload gets its topic and tags from `global` notes when the client may read the new note | Labels from all notes, which show the client the path and topic of a private note. No labels, which leaves most uploads in `unsorted` | A shared upload that is close only to private or project notes goes to `unsorted` |
| Search does not index the report of the inbox filing | A private report, which is no longer one file for every reader of the inbox page | Only the page and the file show it |
| An ingest pass drops a text it read before a write changed the row, and the writer reads that file again | Storing what the pass read, which puts old text back in the index and makes the next write see a hand edit that is not there | One more query on each indexed file |
| Every write carries an idempotency key, and a retry returns the first result | Trusting the network to deliver once, which a timeout and a retry break | A table of recent keys, pruned after 30 days |
| Clients save writes to a local spool and send them in the background | Sending first and spooling on failure, which made every write as slow as the server | A read can miss a write still in the spool |
| Upkeep archives, it never deletes | Deleting stale notes, which loses a fact that is rarely read but still true | The vault only grows |
| A session review is a tool of its own, in the optional group `reviews` | An argument of `handoff`, which an older server drops without an error, so the review is lost and the agent reads a success. A Claude Code `Stop` hook, which fires after every turn. A model that writes the review from the transcript, which invents an opinion | About 340 tokens in the tool list of every session. An agent can forget to write one |
| A review is one file per session, and a second call from the session replaces its text when nobody else changed it. The file holds a hash of the agent's text to tell | One diary file, where every session of a project meets the same `rev`. A `rev` on every update, which fails the last call of a session with nobody left to read the conflict | A hash line in the frontmatter |
| Secrets are redacted before anything is stored, split into passages or embedded | Redacting at read time, which leaves the secret in the files, the index and the vectors | A false positive hides text that was not a secret |
| `brain export` reads the files and works out each file's scope the way the index does, and leaves personal and finance out by default | Exporting through the HTTP API, which serves a session 60 turns at a time and has no bulk read | It runs on the host that holds the data, with `docker exec` on a container deploy |

## Search

| Decision | Rejected | Cost |
|---|---|---|
| Search works with no LLM and no GPU: keyword lists, vectors and a small reranker | An LLM at query time, which costs prompt tokens on every query and fails when the model is down | No query rewriting. A question that needs reasoning across notes relies on the agent |
| The vectors and the reranker add to search, and a search that waits too long for them answers without them | Waiting for the model, which makes one slow GPU call the time of every search | A late model gives a weaker ranking for that one search |
| Each vector records its model and dimension, and vectors of another model are ignored | One model setting for the whole index, which mixes vectors that cannot be compared after a change | A model change embeds everything again |
| Search leaves session reviews out unless the query names their type or folder | A lower rank for them, which needs a weight to tune and still spends result slots on opinions | An agent must know the type to find one |
| Scope and grant filters run in SQL on every query | Filtering the results after the search, where a bug in the filter leaks rows and a limit counts hidden ones | Every query carries the filter |
| A dead or missing index returns an error | An empty result, which an agent reads as "nothing is known" | A broken index stops answers until it is rebuilt |

## Running

| Decision | Rejected | Cost |
|---|---|---|
| One crate and one binary, with subcommands | Separate services for the indexer, the API and the jobs | Any change restarts the whole server |
| Derived state updates one change at a time. A full rebuild happens only at start, after a file replacement, or on a model or schema change | Rebuilding on each change, which is slow on a large index | More code paths that must keep the index, the vectors and the caches in step |
| A read takes a snapshot and never waits for a load, a write or another read | A lock that readers share with the writer, where one long load stalls every search | Memory for the snapshot a read holds |
| `brain source add` and `remove` edit `brain.toml` as text and restart the service, so the file stays the one list of sources | Sources kept in SQLite and changed on a live server, which `brain reindex` could not rebuild from the files | The server is away for a few seconds on each change. A server you started yourself with `brain serve` needs a restart by hand |
| A program outside brain pushes sessions only under a name `brain.toml` lists, and the server sets their scope | Taking any agent name a push carries, which would let a token with an `admin` grant write into any scope and feed the distiller | One more table to set before such a program works |
| A session push needs `write` on the scope and project the session file names, and on the stored session it changes. The notes made from it use the grants of the client that pushed it | An `admin` grant on that project, which would refuse a client with `admin` on one scope and `write` on the project. Distilling with every grant, which lets one project's client write to all of them | A push from a client that is not the owner parses the session once more. The server knows who pushed only while it runs. A session it stored before its last start is distilled for the session's own project alone, also after later pushes, so learnings for `global` and facts about you from it are lost |
| Agent session files are parsed permissively: an unknown field or line is skipped and counted | Strict parsing, which breaks on each agent release since the formats are undocumented | A changed format can drop detail without an error, so the skips are counted |
