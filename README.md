# brain

A knowledge base that you and your coding agents share. Claude Code, Codex, opencode and pi read and write the same notes, through MCP, a CLI or HTTP. It is one Rust binary that runs on your Mac, a Linux machine or a home server.

## What it does

- Indexes your markdown notes in place. Agents never write to them, and you can edit them from the web UI when you mark the source `ui_writable`.
- Keeps what agents learn in a vault of markdown files: memory, learnings by topic, handoff notes.
- Collects agent sessions from Claude Code, Codex, opencode and grok, removes secrets, and makes them searchable.
- Takes documents dropped in an inbox (PDF, Word, PowerPoint, Excel, HTML), labels them from the notes they resemble, and files them.
- Gives every agent the rules it must follow at the start of each session.
- Archives notes that go stale and prunes them after 90 days. Git keeps every version, and `brain restore` brings one back.

## How it works

Markdown files are the source of truth. SQLite is an index that `brain reindex` rebuilds from them at any time.

Search combines keyword search (SQLite FTS5, with a trigram index for code and paths) and vector search (EmbeddingGemma-300M). Results are fused with RRF and reranked by a small multilingual model. Both models run locally on the CPU or GPU, and search still works without them.

Each client gets a token. With no `acl.toml` every token has full access, and an `acl.toml` gives each client its own grants. Personal and finance notes live in a separate database. Secrets are redacted before anything is stored or embedded.

## Quickstart

On a Mac with Apple Silicon or a Linux x86_64 machine:

```sh
curl -fsSL https://raw.githubusercontent.com/gabrielkoerich/brain/main/install.sh | sh
brain start
brain setup
```

`install.sh` puts the release binary in `~/.local/bin` after it checks its SHA-256. `brew install gabrielkoerich/tap/brain` does the same through Homebrew, and `cargo install --git https://github.com/gabrielkoerich/brain` builds it from source.

`brain start` runs the server in the background at `http://127.0.0.1:8787`, now and at each login, as a LaunchAgent on macOS or a systemd user unit on Linux. With no config it writes `~/.config/brain/brain.toml`, which keeps the vault and the index in `~/.local/share/brain`. brain downloads its search models, about 1.2 GB, into that folder the first time it needs them. If another program uses port 8787, run `brain start --listen 127.0.0.1:8788`.

`brain setup` creates a token for your agents and adds brain to every agent that is installed: Claude Code, Codex, opencode and pi.

Add a note and find it:

```sh
brain remember --name deploy-order --title "Deploy order" --body "Roll back the proxy first, then the app."
brain search "what do we roll back first"
```

The web UI is at http://127.0.0.1:8787/ui. It asks for a token, which `brain token add owner` prints. `brain stop` stops the server and removes it from login, and keeps your notes.

### With Docker

You need Docker with Compose. No GPU, no proxy and no other repository. brain listens on 127.0.0.1 only, and its index, vault, models and tokens live in one Docker volume, `brain-data`.

1. Clone the repository and start brain. The first build compiles brain, and the first start downloads the search models, about 1.2 GB, into the volume. Wait for `listening on http://0.0.0.0:8787` in the logs, then press Ctrl-C to leave them.

   ```sh
   git clone https://github.com/gabrielkoerich/brain.git brain
   cd brain/examples/docker/local
   docker compose up -d --build
   docker compose logs -f brain
   ```

2. Check that it answers. `/health` needs no token.

   ```sh
   curl http://127.0.0.1:8787/health
   ```

3. Create a token. There is no `acl.toml` yet, so every token has full access and any name works. Keep the token, brain stores only its hash.

   ```sh
   export BRAIN_TOKEN=$(docker compose exec -T brain brain token add owner)
   ```

4. Add a note. The CLI in the container finds the running server by itself and sends the note through it.

   ```sh
   docker compose exec brain brain remember --name deploy-order --title "Deploy order" --body "Roll back the proxy first, then the app."
   ```

5. Search, over HTTP or with the CLI.

   ```sh
   curl -H "authorization: Bearer $BRAIN_TOKEN" "http://127.0.0.1:8787/api/search?q=rollback"
   docker compose exec brain brain search "what do we roll back first"
   ```

6. Open http://127.0.0.1:8787/ui and paste the token.

7. Connect an MCP client to `http://127.0.0.1:8787/mcp` with the header `Authorization: Bearer <token>`. For Claude Code:

   ```sh
   claude mcp add --transport http brain http://127.0.0.1:8787/mcp --header "Authorization: Bearer $BRAIN_TOKEN"
   ```

   To give agents a token with fewer grants, copy `acl.toml.example` to `acl.toml` in this folder and run `docker compose exec brain brain token add agents`. The server reads the new file with no restart, and from then on a token whose client it does not list opens nothing. See [Access](docs/site/content/docs/access.md). With brain installed on the host (see [Use](#use)), `brain setup` connects every installed agent and adds the hooks that load and save sessions.

`docker compose down` stops brain and keeps the volume. `docker compose down -v` deletes it. Without the models, for example offline, brain still starts and search uses keywords only. A later start downloads them.

On a host with an NVIDIA GPU and the NVIDIA Container Toolkit (amd64 only), add the GPU override. That image is about 3.5 GB larger, and brain uses the CPU when the GPU is busy or missing:

```sh
docker compose -f compose.yml -f compose.gpu.yml up -d --build
```

To build an image without Compose, from the repository root:

```sh
docker build --build-arg VARIANT=cpu -t brain:cpu .   # CPU only, amd64 and arm64, no CUDA libraries
docker build -t brain:gpu .                           # the default: CUDA on amd64, CPU on other architectures
```

## Use

Install the client from a release. The binary is for x86_64 Linux with glibc 2.39 or newer, such as Debian 13 and Ubuntu 24.04, and needs `libstdc++6` and `libgomp1`:

```sh
curl -fsSLO https://github.com/gabrielkoerich/brain/releases/latest/download/brain-x86_64-unknown-linux-gnu
curl -fsSLO https://github.com/gabrielkoerich/brain/releases/latest/download/checksums.txt
sha256sum -c --ignore-missing checksums.txt
sudo install -m 755 brain-x86_64-unknown-linux-gnu /usr/local/bin/brain
```

`curl -fsSL https://raw.githubusercontent.com/gabrielkoerich/brain/main/install.sh | sh` installs the right binary for a Mac (arm64) or Linux (x86_64).

Each release also pushes the server image to GHCR: `ghcr.io/gabrielkoerich/brain:<version>` with CUDA and `ghcr.io/gabrielkoerich/brain:<version>-cpu` for the CPU only.

Or build it from source. Then fetch the search models once:

```sh
cargo install --path .
brain models fetch
```

To index your own folders, copy `brain.toml.example` to `brain.toml` and set your sources. `brain start` uses a `brain.toml` in the current folder before the one in `~/.config/brain`. Or run the server in the foreground, then create a token:

```sh
brain serve --config brain.toml
brain token add owner
```

With no `acl.toml` next to the config, every token has full access. That is the default, and one person with their agents needs nothing more. To give clients their own grants, copy `acl.toml.example` to `acl.toml` there. The server reads it with no restart. [`examples/access`](examples/access) has a file for each common setup and says what each one costs.

Open the web UI at `http://127.0.0.1:8787/ui`. It asks for a token. Paste the one `brain token add` printed. The browser keeps it in a cookie for 30 days, and Log out in the left column clears it.

A client has one token, and `brain token add` prints it once. Adding again replaces it. These commands work beside a running server, and the server sees each change on the next request:

```sh
brain token add laptop --expires 30d   # stops working after 30 days (units m, h, d, w)
brain token list                       # client, created, last used (to the day), expires
brain token list --json
brain token revoke laptop              # the next request with it gets 401
```

Search and write from the CLI, locally or against the server (set `BRAIN_URL` and `BRAIN_TOKEN`, or run `brain login`). On the server's own host the CLI needs neither: when the server holds the index, `remember`, `edit`, `forget`, `handoff`, `rule approve`, `capture`, `search`, `get` and `context` go through it with the address and the local token it writes to `server.json` in the data folder. `--config` defaults to `BRAIN_CONFIG`, then `brain.toml`, and the Docker image sets `BRAIN_CONFIG=/etc/brain/brain.toml`:

```sh
brain search "how do we deploy" --project myproject
BRAIN_URL=https://brain.example.com BRAIN_TOKEN=... brain search "deploy"
brain remember --type learning --topic deploy --project myproject --name rollback-order --body "Roll back the proxy first."
brain handoff --project myproject --body "State, next steps, open questions."
```

Remove a note or a session for good, owner only. It shows what goes, asks, and ends with what it cannot reach: backups, the vault's git history and what a client already read. No MCP tool purges:

```sh
brain purge index:12          # or a path such as vault/global/x.md, or a session id
brain purge index:12 --yes    # no question, for a script
```

Connect another machine and its agents. Install brain there, create a token for it on the server, then run setup on the machine:

```sh
brain token add laptop   # on the server, prints the token once
brain setup              # on the machine
```

`brain setup` finds the server, asks for the token without showing it, checks that the server takes it, saves the login and adds brain to every installed agent. It prints one line per agent and the server it connected to. When the server does not answer or refuses the token, it says which, saves nothing and changes no agent config.

On a trusted network `brain setup` asks for nothing. With no `acl.toml`, list your network under `[server] trusted_networks` in the server's `brain.toml`, such as `["100.64.0.0/10"]` for a tailnet. A caller from it then needs no token and has the owner's access, so setup saves the URL alone and you skip `brain token add`. Anything that can send from that network is the owner, and behind a reverse proxy the proxy must be listed in `[ui] remote_user_proxies`: read [`docs/site/content/docs/access.md`](docs/site/content/docs/access.md) first.

On a tailnet, setup finds the server by itself. It reads `tailscale status --json` and asks `/health` of `https://brain.<your-tailnet>.ts.net`, of `http://brain:8787`, and of each online device over HTTPS and on port 8787. It also tries `brain.` under each domain the tailnet serves (its split DNS and search domains), so a server behind a reverse proxy is found when it is named `brain`, such as `https://brain.example.com`. With or without Tailscale, it also tries each name in `/etc/hosts` whose first label is `brain`, so a machine that does not take the tailnet's DNS finds the server through a line such as `100.101.102.103 brain.example.com`. Setup connects with no question only to `https://brain.<domain>` under a domain the tailnet serves, or to an HTTPS name from `/etc/hosts`: the tailnet's administrator or root on the machine set that name, and the certificate proves the server holds it. Any device on a tailnet can be named `brain`, so for every other server it found (`https://brain.<your-tailnet>.ts.net`, a device's own name, any `http://` address) setup shows the URL and asks, and with no terminal it stops until you pass `--url <URL>` or `--yes`. Anywhere else, name the server, and in a script pipe the token:

```sh
brain setup --url https://brain.example.com
printf '%s' "$TOKEN" | brain setup --url https://brain.example.com
```

For each agent, setup adds the MCP server to its config, and for Claude Code a hook that loads the session context and hooks that save the session in the background when it stops or compacts. The server distills a saved session into learnings and the project's handoff. It also installs the brain skill into the agent's skills folder. `brain setup claude` does this for one agent, with no login and no check.

Agents then get the core tools `search`, `get`, `related`, `context`, `remember`, `edit`, `forget`, `handoff` and `since`, which are stable from v1. The optional groups `tasks`, `query`, `owner` and `code` are on by default, and `[mcp] tools` in `brain.toml` turns them off. Only the owner's token sees `daily_append` and `note_create`.

Send agent sessions to the server on a timer:

```sh
brain collect --install
```

## Query blocks

A ```` ```query ```` block in a note renders a live table of notes or tasks, computed on each view under the viewer's grants:

```query
from: tag:project path:work/
where: status != done and due <= today
sort: due asc
group: status
show: file, status, due
```

[Query blocks](https://brain.gabrielkoerich.com/docs/query-blocks/) lists the keys and fields. The MCP tool `query` runs a block and returns its rows as JSON.

## Daily notes and quick capture

`[daily]` in `brain.toml` names the folder of your daily notes, their file name format and a template, see `brain.toml.example`. `/ui/tree/today` opens today's note and creates it from the template when it is missing. A daily note page links the previous and next notes and shows the month with a dot on each day that has a note. Templates are notes in a `templates/` folder of a writable source. They fill `{{date}}`, `{{time}}`, `{{title}}` and `{{today}}`.

Capture needs the owner's token. It appends a timestamped bullet to today's note, or with `--inbox` drops a note in the inbox, where the labeler files it. A link sent to the inbox gets the page's readable text.

```sh
brain capture "call the bank about the card"
brain capture --inbox --url https://example.com/post "read later"
```

Raycast: save this as `brain-capture.sh` in your script commands folder and set `BRAIN_URL` and `BRAIN_TOKEN` in it, or run `brain login` and call `brain capture "$1"` instead of `curl`.

```sh
#!/bin/bash
# @raycast.schemaVersion 1
# @raycast.title Capture to brain
# @raycast.mode silent
# @raycast.packageName brain
# @raycast.argument1 { "type": "text", "placeholder": "Text" }
BRAIN_URL="https://brain.example.ts.net"
BRAIN_TOKEN="your-owner-token"
jq -n --arg text "$1" '{text: $text, target: "daily"}' |
  curl -fsS -X POST "$BRAIN_URL/api/capture" \
    -H "authorization: Bearer $BRAIN_TOKEN" -H "content-type: application/json" -d @- >/dev/null &&
  echo "Captured"
```

Apple Shortcut, for the iPhone, the share sheet and Siri:

1. Add "Ask for Input" with the prompt "Capture", or use the Shortcut Input from the share sheet.
2. Add "Get Contents of URL" with the URL `https://brain.example.ts.net/api/capture` and the method POST.
3. Add the header `Authorization` with `Bearer <owner token>`, and set the request body to JSON with `text` set to the input and `target` set to `daily`. For a shared link, add `url` and set `target` to `inbox`.

Bookmarklet: open `/ui/capture` and drag the "Capture to brain" link to the bookmarks bar. It opens the capture form with the page's URL, title and selected text filled in, and Save sends it to today's note or the inbox.

## Running as a Docker container on your server or VPS

brain is meant to run on one machine that all your devices and agents reach. The simplest safe way is to put it on your tailnet: a Tailscale container sits next to brain and brain shares its network, so it publishes no port and the server answers nothing from the internet. Only your devices on the tailnet reach it, at `https://brain.<your-tailnet>.ts.net`, with HTTPS from `tailscale serve`. A request still needs one of brain's tokens, and every token has full access until you add an `acl.toml`.

[`examples/docker`](examples/docker) has the files: `compose.yml` with both containers, `serve.json` for HTTPS, `.env.example` and a `brain.toml` with the container's paths. It builds the default image, with CUDA on amd64. On a host with no GPU, set `build: { context: ../.., args: { VARIANT: cpu } }` in `compose.yml` for the smaller CPU image. From that folder:

```sh
cp .env.example .env              # set TS_AUTHKEY, BRAIN_DATA and BRAIN_NOTES
set -a; . ./.env; set +a
mkdir -p "$BRAIN_DATA/data/vault" && sudo chown -R 1000:1000 "$BRAIN_DATA"
docker compose run --rm brain models fetch
docker compose up -d
docker compose exec brain brain token add owner
```

Calc blocks convert currencies when `rates.json` sits in the data dir (`$BRAIN_DATA/data/rates.json` here). It is Frankfurter's `https://api.frankfurter.dev/v1/latest?base=USD` response. brain reads it and never fetches it, so refresh it with a timer. Without it, a conversion shows `rates not available`.

On your laptop and on each machine that runs agents, install brain and run `brain setup`: it finds `https://brain.<your-tailnet>.ts.net` on the tailnet, asks whether to use it, since any device of a tailnet can take that name, and asks for a token. Open `https://brain.<your-tailnet>.ts.net/ui` and paste a token to log in to the web UI. A login proxy in front can set `Remote-User` instead, once its address is listed in `[ui] remote_user_proxies` in `brain.toml`. brain ignores the header from anyone else.

[Design](https://brain.gabrielkoerich.com/docs/design/) explains how brain is built and why.

## License

MIT, see [LICENSE](LICENSE). The embedding model and the reranker are not part of brain. brain downloads them at run time, and each comes under its own licence: EmbeddingGemma-300M under the Gemma Terms of Use, and the default reranker, `jina-reranker-v2-base-multilingual`, under CC BY-NC 4.0, which allows non-commercial use only. The bundled Schibsted Grotesk font is under the SIL Open Font License 1.1, and the LongMemEval judge prompts in `tests/fixtures/judge/` keep their MIT licence, in `LICENSE-LongMemEval.txt` beside them.
