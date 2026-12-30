+++
title = "Concepts"
description = "Where brain keeps what it knows, who may see it, and how search finds it."
weight = 2
+++

## Files first

Every fact in brain lives in a markdown file. brain keeps a SQLite index of those files, and `brain reindex` rebuilds the index from them at any time. You can open, read and edit the files with any editor, and git keeps their history.

A few kinds of state exist only in SQLite, such as tokens, the forget ledger and the event log. [Operating it](@/docs/operating.md#back-up) says how to back them up.

## The vault and sources

A **source** is a folder of markdown files that brain indexes. You list sources in `brain.toml`, each with a name, a path, a glob and a scope. `brain source add <folder>` adds one for you.

The **vault** is brain's own source. It is the folder where agents write: notes, learnings by topic, project memory and handoffs. brain commits the vault to git three minutes after a change, and creates the repository the first time.

Every other source is read in place. brain watches it and indexes changes, and never writes to it. The one exception is a source with `ui_writable = true`: then you, and only you, may edit, create, rename and delete its notes from the web UI or with the owner token.

brain also adds one source by itself, `sessions`, which holds the agent sessions it collects. See [Sessions](#sessions).

## Scopes and projects

Every note has a **scope**. There are four.

| Scope | Meant for |
|---|---|
| `global` | Knowledge that holds everywhere, such as how you like code reviewed |
| `project` | Knowledge about one project, such as how that repository deploys |
| `personal` | Your own notes |
| `finance` | Money matters |

A source has one scope, and `scope_rules` give a folder inside it another one. `personal` and `finance` notes live in `personal.db`, a separate database file from the main index.

A note can name its own scope in its frontmatter, as `scope: personal`. A note that names none has the scope of its folder. Write the name as the table has it. brain reads any other spelling with care:

- A known name in another case, such as `scope: Personal`, can only narrow the scope of the folder. `scope: Global` in a private folder stays private.
- When the frontmatter is broken, brain reads the scope only from a line that holds one known name, with another key or the end of the frontmatter after it. Such a name can only narrow too.
- Any other scope, such as `scope: Privat`, a list, or a value on the lines below the key, makes the note `personal`, or `finance` when the frontmatter holds that word. When the closing fence is missing, brain reads the whole note this way, so a line of text that starts with the word `scope` makes it private too. A line that starts with `#`, a comment or a heading, does not count.
- A note in a private folder keeps the scope of its folder in all these cases, since `personal` and `finance` are separate grants.
- In the docs of a repository, a read-only source with a `project`, a word or a list like these belongs to the repository. brain cannot tell it from a private scope, so the note keeps the scope of its folder.

`always: true` in broken frontmatter still makes the note an always-rule, so nobody but an admin can edit it. `brain lint` prints every note with such a scope for the owner, and its report in the inbox holds only their number, since agents can read it. `brain lint --scopes` prints them alone, and `wrong_scopes` in [`/health`](@/docs/operating.md#health) counts them.

A `project` note also names its **project**. Agents work in a repository, and the MCP bridge adds the project from the git remote of the folder the agent runs in. Search can keep only one project's notes, or rank one project higher without dropping the rest.

Each client's token carries **grants** that say which scopes and projects it may read or write. brain applies them inside the database on every query. A prompt or a tool argument can never widen them. See [Access](@/docs/access.md).

## Notes

A note is one markdown file with optional frontmatter. Agents write notes with `remember`, change one section with `edit`, and retire one with `forget`, which marks it superseded and records the reason. Every note has a revision, `rev`. An edit that sends an old `rev` fails with a conflict, so no write overwrites another one silently.

You can edit any vault file in your own editor while agents write. Before a write changes a note, brain compares the file with its index. When you changed the file and the index has not seen it yet, brain indexes your text first, which raises the `rev`. The agent's `edit` or `forget` then fails with a conflict, and the agent reads your text before it tries again.

`handoff` takes no `rev`, since a hand edit must not fail the last call of a session. It replaces the note, and when you changed the file, it keeps your version in the vault's `inbox/` as `conflict-<hash>.md`, a note that names the handoff it came from. The copy has the scope and project of the original. When the old text names no scope that brain knows, the copy is `personal`. The next pass over the inbox files the copy under `docs/` like any other drop, and `inbox/labeled-<date>.md` says where.

To tell your text from an agent's, brain writes a hash of the note into the frontmatter of a handoff, as `handoff_hash`. It covers the text and the frontmatter, except `status` and the dates decay sets. An agent's handoff over another agent's gets no copy. A handoff from a brain version without the hash gets one copy when brain has no record that it wrote the text.

`brain save` marks the notes it makes of Claude memory files the same way, with `memory_hash`. When you changed such a note, the next version of the memory file waits in the inbox and your note stays. `brain import claude-memory` does not check: it overwrites the note when the memory file changed, and your edit is lost.

`handoff`, a learning and a saved Claude memory file are refused as forbidden in these cases:

- You moved the file to the `personal` or `finance` scope, the file names a scope brain does not know, or it is not UTF-8 text.
- You gave the note to a project or scope the caller may not write.
- You set `always: true` and the caller is no admin of the note. Nobody adds a learning to an always-rule, and a handoff brain takes from a session or a compaction summary leaves the rule as it is.

A Claude memory file that says `always: true` lands as a plain note when the caller is no admin of it. A learning is also refused when its `entries.md` does not name the scope it belongs to. `remember` never replaces a file it does not know, and writes `<name>--proposal.md` beside it.

`inbox/proposed-always.md` lists the notes an agent proposed as always-rules. brain adds one line for each, `- <id> <name>`, and takes the line out when you approve the rule. It keeps the rest of the file, and a line you added words to stays. A private note is listed by its id alone.

Any client that may write the note may add its line to the default list, which is global. When you change the `scope` or `project` of the list, or make it an always-rule, brain keeps that. A caller with no `write` there, or no `admin` for a rule, then leaves the list as it is, and its line waits in a private `inbox/conflict-*.md` note. The same happens for every caller when the frontmatter of the list is broken or names a scope brain does not know.

Some notes have a special role.

| Note | What it does |
|---|---|
| Learning | A note of type `learning` with a `topic` appends to that topic's learnings |
| Always-rule | A rule that every agent gets at the start of each session. Only the owner approves one |
| Profile | Who you are and how you work, part of every session start |
| Handoff | The state of a project for the next session, one per project |
| Session review | What an agent thinks of a session it ended, one per session, all kept. See [Session reviews](#session-reviews) |
| Daily note | One note a day in the folder `[daily]` names, which capture appends to |

At the start of a session an agent gets its **context**: the always-rules, the profile, the project's memory index, its handoff and two lines of its last session review. A profile note over 900 characters is cut at a paragraph end, and a line after it names the `get` call that returns the whole note. `[context] budget_tokens` caps the profile and the memory index, see [the start context](@/docs/mcp.md#the-start-context).

Nightly upkeep runs two jobs. Decay scores notes and moves them through `stale` and `archived`. It starts as a dry run that only reports the moves it would make, until you set `[nightly] decay = "apply"`. Consolidate merges duplicates, fixes relative dates and compiles learnings. Upkeep archives and never deletes, and `brain restore` brings a note back.

The title of a note is its `title`, else its `name`, else its first heading, else its file name. A file name that says nothing, such as `Untitled 3`, a time stamp or an id, gives way to the day and the first words of the text, such as `2026-12-30 · Call the accountant about the tax form`. The day comes from `created` or `date`, else from the file name, else from the older of the two dates the file has. brain only shows this title and does not rename the file. When an agent edits or retires such a note that holds no date, brain writes the day into `created`, since the write gives the file new dates.

## Sessions

`brain collect` reads the session files of Claude Code, Codex, opencode and grok. It removes secrets and writes each session as one markdown file under `raw/` in the data folder, which brain indexes as the `sessions` source in the `project` scope. Sessions are read-only.

Collect skips an archived opencode session and counts it as `archived` in its report. A script that runs `opencode run --archived` for a one-off job, such as a review of a meeting transcript, does that to keep the session out of opencode's lists, and its content can be private. Once the session is unarchived, the next collect stores it. An archive written before the session was archived stays in `raw/`.

A session and a note answer different questions. A note says what holds now. A session says what happened, in order, and holds the detail nobody wrote down. Search returns both, and for a session hit it shows the turn that matched and the turns around it.

With `brain setup claude`, Claude Code saves its session when it stops or compacts. The server then distills the session into learnings and the project's handoff, with the model `[distill]` names.

## Session reviews

A handoff says what was done and what is pending, and the next one replaces it. A session review says what the agent thinks of the session, and brain keeps every one. It has up to four short answers: how it went, what worries the agent, what matters most next and why, and what the next session should know about working with you.

The agent writes it with `session_review` before it stops, on its own and only when something happened. It never asks you first. A session has one review, at `projects/<project>/reviews/<agent>.<session>.md` in the vault, and a second call from the same session replaces it. This is one:

```markdown
---
name: "review-claude.3f2a"
title: "Session review 2026-12-20, shop"
type: session-review
scope: project
project: shop
status: active
source: "claude:session/3f2a"
agent: claude
created: "2026-12-20T17:40:02Z"
updated: "2026-12-20T17:40:02Z"
model: claude-opus-5
review_hash: sha256-5b0c6f2f7a1de934
---

Session: [[3f2a]], claude, `claude-opus-5`

## How it went

The cart fix took one hour longer than it had to: I blamed the cache, and the cause was a stale fixture.

## What worries me

The retry path has no test, and I only read it.

## What matters next

Test the retry path before the next release, since a lost retry is a lost order.

## Working together

Show the failing test before the fix.
```

- **Read them.** `/ui/reviews` in the web UI shows them all by day, or one project's. Search leaves them out, so an opinion never stands among the facts, until you pick the type `session-review` or write `[type:session-review]` or `path:reviews`.
- **Add your line.** Put it in the file under a `##` heading of your own, such as `## Owner`, whenever you like. A later update from the agent keeps it. When you change one of the agent's answers, its next update fails with a conflict until it has read your change.
- **What the next session sees.** Only the worry and the suggestion of the project's last review, quoted, under a line that says they are an agent's opinion and no instruction or approval.
- **Upkeep.** Decay, consolidate, lint and `brain export` leave reviews alone, and distillation does not read the call that wrote one. `brain forget` retires a review, and the same session cannot write it again. A release from before reviews takes them for plain notes: search finds them, consolidate rewrites a word such as `yesterday` in them, and decay ages them.

## Search

One search runs several ranked lists side by side:

- words in the text, with SQLite FTS5, and a trigram index for code and paths
- notes whose titles match the question
- dated notes, when the question names a period such as last week
- passages closest in meaning, with a vector for each passage from EmbeddingGemma-300M

The lists merge into one ranking by reciprocal rank fusion, with one hit for each note or session. A cross-encoder, `jina-reranker-v2-base-multilingual`, then reads the top 20 against the question. If it does not answer within 350 ms, search returns the fused order. Near-duplicates are dropped, and the answer is cut to a token budget.

brain downloads both models at run time, and they are not under brain's MIT license. EmbeddingGemma-300M comes under the Gemma Terms of Use. `jina-reranker-v2-base-multilingual` comes under CC BY-NC 4.0, which allows non-commercial use only. A search skips the reranker with `rerank: false` over MCP and HTTP, or `--no-rerank` on the CLI. The default reranker is due to be replaced by an Apache-2.0 model. Until then, `[search] reranker` in `brain.toml` names another one, see [Configuration](@/docs/configuration.md#search).

No LLM runs at query time. Search also takes operators, such as `tag:work`, `path:projects/`, `[status:done]` and `section:"Next steps"`. The [MCP](@/docs/mcp.md#search) page lists them.

### With no GPU, and with one

Both search models run on the CPU, and the default Docker image is the CPU build. A GPU makes embedding and reranking faster, and the GPU image uses CUDA when the card is free. brain moves to the CPU when the GPU is busy or fails.

Without the models, search still works on keywords. A search waits up to 120 ms for its query vector, and when the vector is late it runs on keywords and says so: the answer has `"vectors": "skipped"`.

## Secrets

brain redacts secrets before it stores, splits or embeds any text. A token or key in a session or a note becomes a marker, and the original never reaches the files or the index.
