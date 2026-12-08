+++
title = "Evaluation"
description = "What brain eval measures and how to run LoCoMo."
weight = 12
+++

brain measures its own search with `brain eval`. A change to search, chunking or fusion is judged on three numbers together, since a gain in one has hidden a loss in another:

| Number | What it is |
|---|---|
| Score | How often the search finds what the question needs, and how often an agent answers right from what one search served |
| Tokens | The mean context tokens per answer, counted as the MCP `search` tool serves them |
| Speed | Search time at the median and the 95th percentile |

A change that adds tokens or time for a gain inside the judge's noise does not ship.

## Your own queries

`brain eval` with no subcommand runs a query file against your index. Each query lists the note paths it expects, and the file can set thresholds that fail the run.

```toml
[thresholds]
recall = 0.8
mrr = 0.7
p95_ms = 100.0

[[queries]]
query = "how do we roll back"
expect = ["vault/projects/shop/rollback-order.md"]
project = "shop"
```

```sh
brain eval --file eval/queries.toml
```

An empty `expect` means the query must return nothing.

## Whether the newest statement wins

The same file can hold `[[pairs]]`. A pair is an old statement, the new statement that replaced it, and a question only the new one answers. The run reports `newest first`: the share of questions whose first hit is the new statement.

```toml
[thresholds]
newest_first = 0.8

[[pairs]]
question = "which Postgres version does the staging database run"
old = "The staging database runs Postgres 14."
new = "The staging database runs Postgres 16."

[[pairs]]
question = "which port does the metrics exporter listen on"
old = "The metrics exporter listens on port 9100."
new = "The metrics exporter listens on port 9464."
kind = "session"
days = 90
```

| Field | What it is | Default |
|---|---|---|
| `question`, `old`, `new` | The question and the two statements | required |
| `kind` | `notes` puts the old statement in a note. `session` puts it in an agent session, which the new note corrects | `notes` |
| `days` | How many days before the new statement the old one was written. The new one is dated today, so the recency boost stays the same on every run | `30` |
| `superseded` | The old note has `status: superseded` and the new note names it in `supersedes`, as after a `remember` that replaced it. Only for `notes` | `false` |

The pairs never touch your index. `brain eval` writes them into a temporary index, loads both models, and removes the index when the run ends. The index holds only the pairs, so the number says how two versions of one fact rank against each other, and nothing about a large index where other notes compete. The search asks for every status, because the default search hides a superseded note and the pair would score with no contest.

```sh
brain eval --file tests/fixtures/newest.toml
```

```
newest first: 9/10 (0.900)  notes 5/6  session 4/4
  miss  "what is the default timeout of the fetch helper"  new at 2, old at 1
```

The run prints the share for all pairs and for each kind, then one line per question whose first hit is not the new statement. `--json` adds each pair's hits. A share below `newest_first` fails the run. Each run adds a `newest` line to the history that `/ui/eval` shows. A file with queries and pairs runs both. Beside a running server the queries go to the server and the pairs still run in the temporary index.

`tests/fixtures/newest.toml` is a sample set of ten pairs: six pairs of notes, one of them superseded, and four sessions that a note corrects. The output above is that set searched by keyword alone, as the test runs it. Its one miss is a note written a week after the one it corrects. Two notes with the same words tie on keywords, and a week of the recency boost is smaller than the gap between the first and second place of the tie.

## LoCoMo

LoCoMo is a public benchmark of 10 long conversations. The dataset is under CC BY-NC 4.0. `brain eval locomo` loads the conversations as agent sessions into a temporary index and scores whether the search finds the evidence. `brain eval judge` then has an agent answer each question from the hits and grades the answer.

The eval scores categories 1 to 4, 1,536 questions. Category 5 is adversarial and has no gold answer, so the eval leaves it out. An [audit](https://github.com/snap-research/locomo/issues/27) found 99 of 1,540 gold answers wrong, so 0.936 is the most a correct system can score on the judge.

The recall numbers count turns or sessions. `turn@5`, `turn@10`, `served@5` and `served@10` count evidence turns: the share of those turns a hit's chunk shows, or that the hit serves in its snippet and the turns around it. `session@10` counts evidence sessions: the share of those sessions among the top 10 hits' archives. `all@10` is the share of questions whose every evidence turn shows in the top 10.

1. Download `locomo10.json` from the [LoCoMo repository](https://github.com/snap-research/locomo). brain checks the file against a pinned sha256.

2. Score recall, and write the report with every question's hits:

   ```sh
   brain eval locomo locomo10.json --out locomo.json
   ```

3. Answer and grade from what the MCP `search` tool serves. `--command` is any agent command that takes the prompt as its last argument.

   ```sh
   brain eval judge locomo.json --all --served \
     --command "claude -p --no-session-persistence" --cache judge-cache
   ```

### Search loop

`--served` measures an agent that searches once. `--loop` measures what it gains when it may search again. The reader gets the served hits of the first search from the report. Each later call is one line: `SEARCH: <query>`, `GET: <id>` with an optional `turns=40-60` or `lines=3-5`, or `ANSWER: <answer>`. The searches and gets go to the running brain at `--url`, so the reader and the search can run on different machines. The token is `BRAIN_TOKEN`, else the credentials file.

```sh
brain eval locomo locomo10.json --index eval-index --out locomo.json
# on the machine that serves search, with vault and data_dir set to eval-index/vault and eval-index/data
brain --config eval.toml serve --listen 0.0.0.0:8787
brain eval judge locomo.json --all --loop --url http://gpu-box:8787 --steps 4 \
  --command "claude -p --no-session-persistence" --cache judge-cache
```

- The brain at `--url` must serve the index the report searched, since a `get` uses the hit ids of the report. Each search filters on the question's conversation, like the first.
- `--steps` caps the reader calls per question, the answer included, at 4 by default. A reader that uses every step without an answer counts as a refusal and as wrong.
- The reader sees each hit's id as `h1`, `h2` and on, and no score, so a rebuilt index with new ids still hits the reply cache.
- The table adds `steps` and `searches`, the means per question, and `wall_ms`, the mean time from the first reader call to the answer. `context_tokens` sums every search and get result the reader read, counted as the MCP tools serve them.
- A search or get that fails, or that runs past 10 s, ends the run with an error. A get the server refuses, such as a range past the end, goes back to the reader as its result.

Some options matter for numbers you want to compare:

- `--index <folder>` keeps the eval's index and reuses it, so a second run skips the ingest and the embedding.
- `--open` skips the sealed fifth of the questions, for tuning. `--sealed` runs only that fifth, for the number you report.
- `--cache` stores each reply by command and prompt, so later runs and other reports reuse it.
- `--base <report>` counts the questions a run found that an earlier one missed, and the reverse.

Each run first checks the machine's load and stops when it is busy, since a loaded machine gives slow and noisy numbers. `--wait-idle` waits for it, and `--force` runs anyway and marks the run as loaded.

`brain eval longmemeval` runs LongMemEval-S the same way, and `brain eval judge` grades its report too.

## Comparing runs

Judge numbers depend on the judge model, so compare a number only with one graded by the same model. Compare a change with a run of the code before it, on the same index and the same machine.
