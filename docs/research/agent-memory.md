# Agent memory: reading notes

Two references on agent memory, read on 2026-12-04, and what each suggests for brain. Nothing here is built or measured yet. Every proposal that touches search still has to pass the three-number rule in [evaluation](../site/content/docs/evaluation.md).

## References

### The bitter lesson for agent memory

Arjun Kumar, Hatchery, 2 Dec 2026. <https://hatchery.build/blog/the-bitter-lesson-for-agent-memory>

The claim: an agent that runs FTS5 search and read-only SQL over its own raw, immutable event log beats or matches specialised memory systems. Nothing is extracted or consolidated at write time. Extraction compresses before the question is known, so it drops detail a later question needs. Search over the log defers that compression to query time.

The setup gives the agent four tools over past sessions: list sessions by date, FTS5 search with ranked snippets, read a verbatim window of turns, and read-only SQL.

| Result | Number |
|---|---|
| DolphinBench, raw logs | 85.7% at $4.73 |
| DolphinBench, Mem0 | 70.7% at $96.21 |
| LongMemEval V1, raw logs | 94.6% (S), 92.2% (M) |
| LongMemEval V2, raw logs | 79.8%, behind AgentRunbook-C at 81.2%, which greps raw transcripts |
| Gain from the weakest to the strongest model, BEAM-100K to BEAM-10M | +6.4 to +13.8 points |
| A wiki written between tasks, on Sonnet 5.5 and Haiku 5.5 | +0.227 and +0.134 mean reward |
| The same wiki on Opus 5.5 and GPT-6.1 Terra | -0.011 and -0.004 |

The proposed design is three tiers of derived views over the log:

- L0, a hot cache: facts needed often, each linked to the events it came from and invalidated when a new event contradicts it. Sized by access frequency.
- L1, an index: pointers with high "information scent" into the log, such as snippets and episode summaries.
- L2, the event log: lossless, the source of truth.

Caveats:

- Hatchery sells memory evaluation, and the log library tested (Tardigrade) is theirs.
- Prompts were tuned on 20 BEAM questions.
- The post reports cost and not latency. On DolphinBench the strongest model costs $36.38 against $2.47 for the weakest, for 6.6 points.
- It says itself that searching the log on every query is impractical when latency matters.
- The three-tier design is proposed, not implemented or measured.

### Cost scales with change, not corpus size

Takahashi, Wild and Uraki, arXiv 2608.16621, 17 Aug 2026, accepted at IES 2026. <https://arxiv.org/abs/2608.16621>

The claim: compile a corpus's meaning once at ingest into a low-rank "semantic substrate" (the top-k axes of a truncated SVD over the document vectors) and maintain it as the corpus changes. The usual objection is upkeep cost. The paper argues that upkeep cost follows the amount of change, not the corpus size.

| Result | Number |
|---|---|
| Incremental update against a full re-SVD, per update at 9,000 documents | 8.4 ms against 283 ms, 33.7 times cheaper |
| The same over 50 updates | 0.42 s against 10.0 s, 23.8 times cheaper |
| Drift from the full recomputation | below 1e-11 degrees, recall@10 = 1.0 |
| Model change: fit an orthogonal Procrustes rotation on anchors embedded under both models | 0.95 mean cosine to truly re-embedded vectors, with about 10% of the corpus re-embedded |

It also gives a break-even rule. Compiling pays once the number of reads passes `(N·c_c + W·c_m) / (c_q − c_r)`: the ingest and upkeep cost, divided by what each read saves. A corpus that is small, changes often or is read rarely never reaches it.

Caveats:

- Everything is a synthetic pilot: 256 dimensions, rank 32, generated vectors. No real corpus and no real embedding model.
- The "model change" is a random rotation plus noise, which is exactly what Procrustes recovers. Two real embedding models do not differ by a rotation, and the paper lists this as a limitation.
- It measures cost and subspace agreement, not answer quality.
- The authors call the speedups best-case bounds.

### How the two fit together

They pull in opposite directions. The first says defer the work to query time. The second says do it at ingest. The break-even rule settles it: precompute what is read often and stays stable, and leave the rest to query-time search. That is also the first article's L0 cache, "sized by access frequency".

## Where brain stands

| Idea | brain today |
|---|---|
| A lossless log as the truth (L2) | `brain collect` writes every session to `raw/`, a source that is never rewritten. Secrets are redacted first, so it is lossless except for those |
| Search with no model in the way | FTS5 and a trigram index are the base. Vectors and the reranker add to it and time out |
| Scent on a hit (L1) | A session hit shows the turn that matched and the turns around it. `since` lists sessions by time |
| A cache of what holds now (L0) | Notes, learnings and the handoff. Session start loads the rules, the profile, the memory index and the handoff |
| Cache entries point at their events | A distilled learning ends with `Sources: [[session]]`, and the handoff records its `source` session |
| Upkeep cost follows change | Derived state updates one change at a time. This is already an invariant |
| An embedding model change | Every vector records its model, other models' vectors are ignored, and a change embeds everything again |

So the storage side matches the first article. The gaps are on the read side and in what brain measures.

## Proposals

Ordered by what to do first. Each names what would show it worked.

### 1. Measure a search loop in the judge

`brain eval judge` has two reader modes: answer from the served hits, or see compact hits, open up to two and answer. Neither lets the reader search again. The article's gains come from that loop.

Add a mode where the reader may call `search` and `get` until it answers, up to a step limit. Report the same three numbers plus the mean steps per answer: accuracy, tokens served across all calls, and wall time. If the loop gains nothing over the two-step mode on LoCoMo and LongMemEval-S, proposals 2 and 3 lose most of their case.

### 2. Read a window of turns from a session

Opening a session hit returns the whole session. A long session costs many tokens to read for one fact, and the article's `sessions_read` takes a turn range for that reason.

Give `get` a turn range for sessions, such as `turns: "40-60"`, or a count of turns around a hit. Measure it in the loop mode of proposal 1: tokens per answer should fall with accuracy held.

### 3. Structured questions over sessions

The article's agent uses SQL for questions that search answers badly: how many sessions touched a topic, which was the last one, what happened between two dates.

Raw SQL over MCP is out. It would pass around the scope and grant filters, which must run in SQL on every query and which no tool argument may widen. The `query` tool is the fit place: check whether a `from:` can select sessions with their date, agent, project and turn count, and add it if not. Counting and ordering then run under the caller's grants.

### 4. Point a learning at its turns

A learning cites its sessions, not the turns. An agent that doubts a learning must open a whole session to check it.

Have distill record the turn, or the nearest heading, beside each source, in the `[[path#section]]` form `get` already takes. That is one hop from the cached fact to its evidence, which is the article's L0 to L2 link. It also lets the consolidator check a learning against the log before it merges or supersedes it.

### 5. Test what distillation earns

The article finds a consolidated wiki helps weaker models and does nothing for the strongest. brain distills every saved session with a model call.

Run the judge on your own query sets twice, once with learnings in the index and once with only sessions and hand-written notes. LoCoMo cannot show this as it stands, since its conversations are loaded as sessions with no distill step. A real answer needs an eval that distills them first, at the price of those model calls. If learnings add nothing for the models your agents use, distill can run less often or only feed the handoff.

### 6. Size the session context by what is read

The context an agent gets at session start is brain's L0. The article sizes that tier by access frequency. brain records queries in the `queries` table. Check whether the memory index in `context` uses what agents search for and open, and if not, try ranking it by that. Measure the share of sessions that need no search for facts the context could have held.

### 7. Use the break-even rule before adding an ingest-time step

Before a new job that precomputes something (a summary per session, an entity table, a graph), estimate its side of the rule: the model calls per changed file, against how often the result is read and what each read saves. Distill and consolidate are the two such jobs today, and proposal 5 is this rule applied to distill.

## Not proposed

- **A low-rank substrate over the vectors.** brain's vector store already updates per change, and a projection is one more lossy step with one more thing to keep in step. If vector memory or scan time becomes a problem, try truncating the EmbeddingGemma vectors first, since the model is trained for it, and measure that under the three-number rule.
- **A Procrustes bridge on a model change.** The evidence is a synthetic rotation, and it would break the rule that vectors from another model are ignored. Search already falls back to keywords while a re-embed runs. If a re-embed ever takes long enough to hurt, the cheap experiment is: embed a tenth of the chunks under both models, fit the rotation, and compare recall@10 on the query files against the real re-embed.
- **An LLM inside the server at query time.** The article's loop runs in the agent, which brain already relies on. The server keeps answering with no LLM and no GPU.
- **Dropping notes for logs alone.** A note says what holds now and can be corrected by hand. The article keeps this tier as L0, and its numbers for weaker models favour it.
