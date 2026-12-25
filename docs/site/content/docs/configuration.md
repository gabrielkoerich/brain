+++
title = "Configuration"
description = "Every key of brain.toml and acl.toml."
weight = 3
+++

brain reads two files. `brain.toml` says where the files are and how the server behaves. `acl.toml` says what each client may do. The repository has a commented example of each, `brain.toml.example` and `acl.toml.example`.

brain finds `brain.toml` from `--config`, then `BRAIN_CONFIG`, then `brain.toml` in the current folder. `brain serve` reads `acl.toml` next to the config unless you pass `--acl`. With no `acl.toml` there, every token has full access, see [Access](@/docs/access.md#simple-mode). An unknown key in either file is an error, so a typo fails at start instead of being ignored.

## brain.toml

### Top level

| Key | Default | What it does |
|---|---|---|
| `vault` | required | The vault folder, where agents write. brain creates it and commits it to git |
| `data_dir` | required | The data folder: the index, `personal.db`, collected sessions and server state. See [Operating it](@/docs/operating.md#the-data-folder) |
| `repos` | unset | A folder of checkouts named by project. Decay searches them for broken references. Not in the example |

### `[[sources]]`

One table per source. The example has the vault as a source and two more read-only sources, commented out. `brain source add <folder>` writes a table for you and `brain source remove <name>` takes one out, see [CLI](@/docs/cli.md#run-the-server). Both leave every other line and comment of the file as it is. Set `scope_rules` by hand, and `url_template` too, except for an [Obsidian vault](@/docs/obsidian.md).

| Key | Default | What it does |
|---|---|---|
| `name` | required | A unique name, used in search filters and note ids |
| `path` | required | The folder to index |
| `glob` | required | The files to index: `**/*.md` for every note, `*.md` for the top folder only, `<folder>/**` for every file in one folder, not only `.md`, or the path of one file |
| `scope` | required | `global`, `project`, `personal` or `finance` |
| `read_only` | required | `true` for a source brain must never write. Set `false` for the vault |
| `ui_writable` | `false` | The owner may edit, create, rename and delete its notes from the web UI and with the owner token |
| `url_template` | unset | A link to the note elsewhere, such as `https://notes.example.com/{path}`. Search hits carry it as `url`. `{path}` is the note's path as written, `{url_path}` is the path percent-encoded with its `/` kept, and `{url_value}` encodes the `/` too, for a query value |
| `project` | unset | The project of every note in the source. Not in the example |
| `[[sources.scope_rules]]` | none | A `glob` and a `scope`. The first rule that matches a file gives it that scope, such as `money/**` to `finance` |

### `[audio]`

Audio files dropped in the vault's `inbox/` are transcribed with ffmpeg and whisper.cpp. Without a `model` the files stay in the inbox.

| Key | Default | What it does |
|---|---|---|
| `whisper` | `whisper-cli` | The whisper.cpp program |
| `model` | unset | The whisper.cpp model file |
| `language` | `auto` | A whisper.cpp language code, or `auto` to detect one |
| `ffmpeg` | `ffmpeg` | The ffmpeg program. Not in the example |
| `threads` | whisper.cpp's own | Threads for whisper.cpp. Not in the example |
| `timeout_seconds` | `1800` | How long one transcription may run. Must be above zero. Not in the example |

### `[upload]`

| Key | Default | What it does |
|---|---|---|
| `max_bytes` | `104857600` (100 MiB) | The largest file `POST /api/inbox` accepts |

### `[daily]`

Daily notes, which capture appends to and `/ui/tree/today` opens.

| Key | Default | What it does |
|---|---|---|
| `folder` | `notes/journal` | `<source>/<folder>`. The notes directly inside it are the daily notes |
| `extra_folders` | `[]` | More `<source>/<folder>` entries whose dated notes the calendar also shows, such as `["notes/journal"]`. They use the same `format`. Capture, `daily_append`, `task_add` and `/ui/tree/today` use only `folder`. `brain export` leaves out the notes of both |
| `format` | `YYYY-MM-DD-*.md` | The file name. It must hold `YYYY`, `MM` and `DD`, at most one `*`, no `/`, and end in `.md`. A new note fills `*` with `daily` |
| `template` | unset | `<source>/<path>` of the note a new daily note starts from |

{% raw %}Templates fill `{{date}}`, `{{time}}`, `{{title}}` and `{{today}}`.{% endraw %}

### `[nightly]`

What `brain serve` runs once a day. Each job is `off`, `dry-run` or `apply`. A dry run writes its report and changes no note. A run with nothing to report writes no file, see [upkeep](@/docs/cli.md#upkeep).

| Key | Default | What it does |
|---|---|---|
| `hour` | `3` | The UTC hour after which the day's run starts |
| `decay` | `dry-run` | Score notes and move them through stale and archived |
| `consolidate` | `apply` | Promote shared rules, merge duplicates, fix relative dates, cap indexes and compile learnings |

### `[decay]`

| Key | Default | What it does |
|---|---|---|
| `exempt_folders` | `[]` | Folder names whose notes never go stale by age, matched at any depth, such as `["learnings", "journal"]` |

### `[gpu]`

Only matters on a host with an NVIDIA GPU and the CUDA image.

| Key | Default | What it does |
|---|---|---|
| `vram_mb` | `3072` | The most GPU memory the embedder and the reranker hold together |
| `embed_batch` | `8` | Windows per embedder batch on CUDA, capped to what fits. The CPU always uses 8 |
| `yield_lock` | unset | A file that other GPU jobs hold with `flock` while they run. brain embeds on the CPU until the file has been free for 60 s |

### `[search]`

| Key | Default | What it does |
|---|---|---|
| `slow_ms` | `1000` | A search slower than this writes one warning line to stderr and counts in `/health` |
| `log` | unset | A file in the data folder for the slow-search lines, and for every search trace with `BRAIN_DEBUG=2`. Off when unset |
| `log_max_mb` | `50` | The log moves to `<log>.1` once it passes this size |
| `warm_embedder` | `false` | Load the embedder at start, so the first searches after a restart have a query vector |
| `reranker` | `jinaai/jina-reranker-v2-base-multilingual` | The reranker search loads: a hub repo `owner/name` or a model folder, with an optional `:file`. Commented out in the example |

The search log holds queries and paths. Treat it like the index.

The default reranker is under CC BY-NC 4.0, which allows non-commercial use only. To use another one, set `reranker`:

```toml
[search]
reranker = "onnx-community/bge-reranker-v2-m3-ONNX"
```

brain loads `onnx/model_fp16.onnx` on CUDA and `onnx/model_quantized.onnx` on the CPU, with the tokenizer files at the root of the repo or the folder. A `:file` suffix picks another ONNX file for both, such as `/srv/models/reranker:onnx/model.onnx`. brain downloads a hub model the first time it loads it. A model whose weights sit in a separate `_data` file must be a folder on disk.

A value in neither form fails the config load. A model that does not load leaves search without a reranker, and `/health` shows `off (load failed)` or `off (cuda failed)` as `rerank`. The window and the scoring were set for the default model, and brain does not adjust them for another one, so measure a model before you rely on it.

### `[ui]`

| Key | Default | What it does |
|---|---|---|
| `remote_user_proxies` | empty | The login proxies whose `Remote-User` header `/ui` trusts, as addresses or CIDR ranges. brain also takes the client address from their `X-Forwarded-For` for `[server] trusted_networks`. Read the warning in [Access](@/docs/access.md#a-login-proxy) first |

### `[server]`

| Key | Default | What it does |
|---|---|---|
| `trusted_networks` | empty | Networks whose callers need no token on the API and MCP and get the owner's access, as addresses or CIDR ranges, such as `100.64.0.0/10` for a tailnet. Works only with no `acl.toml`. Behind a reverse proxy, also list the proxy in `[ui] remote_user_proxies`. Read the warnings in [Access](@/docs/access.md#no-token-on-a-trusted-network) first. `0.0.0.0/0` and `::/0` fail the load. Commented out in the example |
| `hosts` | empty | The host names of this server, such as `brain.example.com`. A trusted caller's request must name one of them, an IP address or `localhost` in `Host`, which stops a web page that reached brain under another name. Required when `trusted_networks` is set and a proxy is listed in `[ui] remote_user_proxies`: the load fails without it, and the proxy's forwarded host must be one of the names. See [Requests from a browser](@/docs/access.md#requests-from-a-browser). Commented out in the example |

### `[mcp]`

Which optional tool groups the MCP server lists. The core tools are always on. See [MCP](@/docs/mcp.md#stability).

| Key | Default | What it does |
|---|---|---|
| `tools` | every group | The groups to turn on: `tasks`, `query`, `owner`, `code` and `reviews`. `[]` lists the core tools alone. An unknown name fails the load |

| Group | Tools |
|---|---|
| `tasks` | `tasks`, `task_add`, `task_done` |
| `query` | `query` |
| `owner` | `daily_append`, `note_create`, listed to the owner's token only |
| `code` | `code_map`, `code_where`, `code_refs`, `code_related`, which the bridge answers |
| `reviews` | `session_review` |

A tool of a group that is off is not listed, and a call to it answers `tool not found`. A release from before the `reviews` group refuses a config that names it, so take the name out before a rollback.

### `[context]`

What a session gets at its start. See [MCP](@/docs/mcp.md#the-start-context).

| Key | Default | What it does |
|---|---|---|
| `budget_tokens` | unset | The tokens the profile notes and the entries of the memory index share. The newest entries print whole until the budget is spent, each older one prints as one short line, and one last line counts what does not fit. Always-rules, the handoff and recent sessions keep their own caps outside it. Unset prints the profile and the index whole. Commented out in the example |

### `[[session_agents]]`

brain collects the sessions of four agents itself. A table here lets one more program push sessions of its own through `POST /api/sessions`, under its name. Not in the example.

| Key | Default | What it does |
|---|---|---|
| `name` | required | The agent name a push carries, and its folder under `raw/`. Lower case letters, digits, `-` and `_`. A name brain uses itself, such as `claude`, is an error |
| `scope` | required | The scope of every session it pushes |
| `search` | `false` | Whether its sessions take part in a search that does not name the agent |

The server writes the whole frontmatter of such a session: name, title (the first heading of the text), `type: session`, the configured scope, the agent and the start time. Frontmatter the program sends is dropped, and the index takes the scope of the agent's folder from this table, so the program cannot choose another scope. The text is redacted and indexed like any other session, and it is never distilled into learnings or a handoff.

The program sends each session whole: a push with `append` gets 400, and so does a push under a name that is not listed.

With `search` off, the agent's sessions stay out of search, of the jump box in the web UI, of a note's similar list and of the changes list. A query brings them in by naming the agent: `[agent:screen]`, or `path:sessions/screen/`. A config with no such agent adds nothing to a search's SQL.

A wiki link in such a session is kept as text and makes no link, so a note that was on screen gets no backlink from it.

### `[extract]`

How brain reads files dropped in the inbox.

| Key | Default | What it does |
|---|---|---|
| `ollama_url` | `http://localhost:11434` | The Ollama server for image captions |
| `caption_model` | `qwen3-vl:4b-instruct` | The Ollama vision model that describes an image |
| `pdf_extractor` | `pdftotext` | `docling` to use Docling for PDFs. Anything else uses `pdftotext`. Not in the example |

### `[distill]`

The model that turns a saved session into learnings and a handoff.

| Key | Default | What it does |
|---|---|---|
| `provider` | `openai` | `openai` for any OpenAI-compatible API, such as Ollama. `anthropic` or `anthropic-batch` for the Anthropic API |
| `model` | `qwen3-vl:4b-instruct` | The model name at the provider |
| `base_url` | `http://localhost:11434` | The API's base URL |
| `prompt_tokens` | `4000` | The size of one prompt. Must be above zero |
| `idle_secs` | `600` | A pushed session waits this long with no new push before the server distills it |

brain reads the API key from `OPENAI_API_KEY` or `ANTHROPIC_API_KEY`.

### `[properties]`

Frontmatter property types that win over the ones brain infers from your notes, such as `rating = "number"`. A type is one of `text`, `list`, `number`, `checkbox`, `date`, `datetime` and `tags`.

## acl.toml

`acl.toml` holds one table per client. A client is a name, and `brain token add <client>` gives it a token. The server reads the file again within a second of a change, so a new grant needs no restart.

```toml
# One client with every grant
[client.owner]
grants = [{ scope = "*", perm = "admin" }]

# Coding agents: read global notes, write project notes
[client.agents]
grants = [
  { scope = "global", perm = "read" },
  { scope = "project", project = "*", perm = "write" },
]
```

| Key | What it does |
|---|---|
| `[client.<name>]` | One client. The name is what `brain token add` takes |
| `grants` | A list of grants. A client may do what any of its grants allows |
| `scope` | One scope or a list: `global`, `project`, `personal`, `finance`. `*` is every scope and stands alone |
| `project` | One project name. Unset or `*` is every project |
| `perm` | `read`, `write` or `admin`. Write includes read, and admin includes both |

[Access](@/docs/access.md) explains what each permission opens.
