+++
title = "HTTP API"
description = "The routes a client calls, with a curl example each."
weight = 10
+++

## Versions

The API lives under `/api/v1`, and this page lists its routes. Every route there is also served under `/api` with the same handler, for clients built before the prefix, and the CLI, the hooks and the spool still call `/api`. Neither prefix redirects to the other.

The routes on this page are stable from v1: their paths, methods, required parameters and the meaning of their fields do not change. A release may add optional parameters and fields. A change that breaks them gets a new prefix. The routes for brain's own CLI and the admin routes below are served under both prefixes too, but they are not part of the stable API and can change between releases. `/health` and the web UI's own routes under `/ui/api` have no version.

## Auth and errors

Every route except `/health` needs `Authorization: Bearer <token>`, and every answer runs under that token's grants. A caller on a [trusted network](@/docs/access.md#no-token-on-a-trusted-network) may leave the header out. It then sends `x-brain-client` with any value, such as `curl -H "x-brain-client: curl"`, because a web page cannot add that header to a cross-site request, so brain can tell a program from a page in a browser on the same machine. The examples assume:

```sh
export BRAIN_URL=http://127.0.0.1:8787
export BRAIN_TOKEN=...   # from brain token add
```

Errors come back as JSON with a status code:

| Status | Meaning |
|---|---|
| `400` | A bad query or body |
| `401` | No token, or a token brain does not know, that expired or that was revoked |
| `403` | The token's grants do not allow it |
| `404` | No such note |
| `409` | A conflict: the `rev` you sent is stale, or a task line changed |
| `5xx` | The server failed. A dead or missing index is an error, never an empty answer |

## Health

### `GET /health`

The server's state, with no token. `status` is `ok` or `degraded`. [Operating it](@/docs/operating.md#health) lists the fields.

`token` is the one field that depends on who asks. It is `optional` when the caller's address is on a trusted network and the request carries `x-brain-client`, so its requests need no `Authorization` header, and `required` for everyone else, a browser included. A client reads it to know whether to ask its user for a token.

```sh
curl "$BRAIN_URL/health"
```

### `GET /api/v1/whoami`

The client the token belongs to. A caller on a trusted network with no token gets `net:` and its address, such as `net:100.101.102.103`.

```sh
curl -H "authorization: Bearer $BRAIN_TOKEN" "$BRAIN_URL/api/v1/whoami"
```

## Read

### `GET /api/v1/search`

Search notes and sessions. It answers `hits`, `reranked`, and `vectors: "skipped"` when the search ran on keywords only.

| Parameter | What it does |
|---|---|
| `q` | Required. The query, with the operators of the [search tool](@/docs/mcp.md#search) |
| `scope`, `project`, `source`, `type`, `status` | Keep only matching notes. `status` is `active`, `stale`, `archived`, `superseded` or `any` |
| `boost_project` | Rank this project higher without hiding the others |
| `limit` | Number of hits, 10 by default |
| `rerank` | `false` skips the reranker |
| `detail` | `full` shows the turns around every session hit |
| `trace` | `true` adds why each hit ranked. Owner only |

Each hit has `id`, `path`, `title`, `type`, `scope`, `project`, `status`, `heading`, `snippet`, `score`, `url` and `date`. A note hit also has `line`, the line of the file where its chunk starts, as the [search tool](@/docs/mcp.md#search) describes. A session hit has `evidence` and no `line`.

```sh
curl -G -H "authorization: Bearer $BRAIN_TOKEN" "$BRAIN_URL/api/v1/search" \
  --data-urlencode "q=deploy order" --data-urlencode "project=shop" --data-urlencode "limit=5"
```

### `GET /api/v1/docs/{id}`

One note with its body, `rev` and links. `section` returns one heading's section or one `^block`. `lines`, such as `120-180`, returns those lines of a note's file, the line numbers a search hit reports. `turns`, such as `40-60`, returns those turns of a session, numbered as a search hit numbers them, at most 60 per read. A ranged answer sets `lines` or `turns` to the range it holds and `total` to the doc's count. A range that starts past the end answers `400` with the valid range, a range that ends past it stops at the end, and `lines` on a session or `turns` on a note answers `400`. Pass one of the three.

```sh
curl -H "authorization: Bearer $BRAIN_TOKEN" "$BRAIN_URL/api/v1/docs/index:12?section=Steps"
curl -H "authorization: Bearer $BRAIN_TOKEN" "$BRAIN_URL/api/v1/docs/index:12?lines=120-180"
curl -H "authorization: Bearer $BRAIN_TOKEN" "$BRAIN_URL/api/v1/docs/index:40?turns=40-60"
```

### `GET /api/v1/context`

The session context of a project: always-rules, the profile, the memory index, the handoff and two lines of the last session review. `project` is required.

```sh
curl -H "authorization: Bearer $BRAIN_TOKEN" "$BRAIN_URL/api/v1/context?project=shop"
```

### `GET /api/v1/handoff`

A project's handoff note, in the shape of `GET /api/v1/docs/{id}`, or `null` when the project has none. `project` is required.

```sh
curl -H "authorization: Bearer $BRAIN_TOKEN" "$BRAIN_URL/api/v1/handoff?project=shop"
```

## Write

Each write body carries `agent`, `session` and `idempotency_key`. A second request with the same key returns the first result and writes nothing. Each answers the note it wrote: `id`, `path`, `rev`, `status`, `scope`, `project` and the ids it `superseded`.

### `POST /api/v1/remember`

Write a new note. A note with the same `name` supersedes the active one. `name`, `type`, `title`, `project` and `topic` are optional. Without a `name` the file is named after the title, else the day and the first words, and it never supersedes a note by name. A `name` that is no slug becomes one, such as `Deploy order` to `deploy-order`, with a hash at its end when a character was lost.

```sh
curl -H "authorization: Bearer $BRAIN_TOKEN" -H "content-type: application/json" \
  "$BRAIN_URL/api/v1/remember" -d '{
    "name": "rollback-order", "title": "Rollback order",
    "body": "Roll back the proxy first, then the app.",
    "type": "learning", "scope": "project", "project": "shop",
    "agent": "deploy-bot", "session": "2026-11-13-a", "idempotency_key": "rollback-order-1"
  }'
```

### `POST /api/v1/edit`

Replace one section, or the whole body without `section` or with `"force": true`. A section the note does not have goes to its end. `rev` comes from `GET /api/v1/docs/{id}`, and a stale one answers `409`.

```sh
curl -H "authorization: Bearer $BRAIN_TOKEN" -H "content-type: application/json" \
  "$BRAIN_URL/api/v1/edit" -d '{
    "id": "index:12", "rev": 3, "section": "Steps", "body": "1. Drain.\n2. Deploy.",
    "agent": "deploy-bot", "session": "2026-11-13-a", "idempotency_key": "edit-steps-1"
  }'
```

### `POST /api/v1/forget`

Mark a note superseded and record the reason in the ledger.

```sh
curl -H "authorization: Bearer $BRAIN_TOKEN" -H "content-type: application/json" \
  "$BRAIN_URL/api/v1/forget" -d '{
    "id": "index:12", "rev": 4, "reason": "The proxy is gone",
    "agent": "deploy-bot", "session": "2026-11-13-a", "idempotency_key": "forget-12"
  }'
```

### `POST /api/v1/handoff`

Replace a project's handoff note.

```sh
curl -H "authorization: Bearer $BRAIN_TOKEN" -H "content-type: application/json" \
  "$BRAIN_URL/api/v1/handoff" -d '{
    "project": "shop", "body": "State, next steps, open questions.",
    "agent": "deploy-bot", "session": "2026-11-13-a", "idempotency_key": "handoff-1"
  }'
```

### `POST /api/v1/capture`

Append a timestamped bullet to today's daily note, or with `"target": "inbox"` drop a note in the inbox. A link sent to the inbox gets the page's readable text. `url`, `title`, `selection` and `idempotency_key` are optional. Owner only.

```sh
curl -H "authorization: Bearer $BRAIN_TOKEN" -H "content-type: application/json" \
  "$BRAIN_URL/api/v1/capture" -d '{"text": "call the bank about the card", "target": "daily"}'
```

### `POST /api/v1/inbox`

Upload a file to the inbox, where brain extracts its text and files it. The body is the file and `x-filename` is its percent-encoded name. It needs `write` on `global`, and `[upload] max_bytes` caps the size. The client's grants limit [what the note may say](@/docs/access.md#uploads-to-the-inbox).

```sh
curl -H "authorization: Bearer $BRAIN_TOKEN" -H "x-filename: report.pdf" \
  --data-binary @report.pdf "$BRAIN_URL/api/v1/inbox"
```

## MCP

`/mcp` serves MCP over streamable HTTP with the same bearer token. See [MCP](@/docs/mcp.md).

## Routes for brain's own CLI

The CLI and the hooks call these under `/api`, and each is served under `/api/v1` too. Their bodies follow the CLI and can change between releases, so a client of its own should not depend on them.

| Route | Called by |
|---|---|
| `GET` and `POST /api/sessions` | `brain collect` and `brain save`, to list and push sessions, and a program listed under [`[[session_agents]]`](@/docs/configuration.md#session-agents). Needs an `admin` grant, and a push also needs [`write` on the session](@/docs/access.md#pushing-sessions) |
| `POST /api/distill` | `brain save --session`, to ask for a distill. Needs an `admin` grant, and `write` on the session |
| `POST /api/memory` | `brain save`, to land a Claude Code memory file |
| `GET /api/session-activity` | The session hooks |
| `POST /api/rules/approve` | `brain rule approve` |
| `POST /api/admin/decay`, `consolidate`, `lint`, `restore`, `forget-source`, `relink`, `eval` | The upkeep commands, beside a running server. Owner only. `path` in the answer of `decay`, `consolidate` and `lint` is the report file, or `""` when the run had nothing to report and wrote none |
| `POST /api/admin/purge` | `brain purge`. The body is `{"target": "index:12"}`, which answers what would go. Add `"confirm"` with the id or path that answer named, and `"rev"`, to purge. Owner only, any other token gets 403 |

The web UI lives under `/ui`, and its own routes under `/ui/api` are for the UI's pages. They are not part of the API and have no `/api/v1` twin.
