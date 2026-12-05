+++
title = "Evaluation"
description = "What brain eval measures and how to run LoCoMo."
weight = 11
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

Some options matter for numbers you want to compare:

- `--index <folder>` keeps the eval's index and reuses it, so a second run skips the ingest and the embedding.
- `--open` skips the sealed fifth of the questions, for tuning. `--sealed` runs only that fifth, for the number you report.
- `--cache` stores each reply by command and prompt, so later runs and other reports reuse it.
- `--base <report>` counts the questions a run found that an earlier one missed, and the reverse.

Each run first checks the machine's load and stops when it is busy, since a loaded machine gives slow and noisy numbers. `--wait-idle` waits for it, and `--force` runs anyway and marks the run as loaded.

`brain eval longmemeval` runs LongMemEval-S the same way, and `brain eval judge` grades its report too.

## Comparing runs

Judge numbers depend on the judge model, so compare a number only with one graded by the same model. Compare a change with a run of the code before it, on the same index and the same machine.
