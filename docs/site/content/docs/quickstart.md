+++
title = "Quickstart"
description = "Run brain on your Mac or Linux machine with three commands, or with Docker."
weight = 1
+++

## On your machine

On a Mac with Apple Silicon or a Linux machine (x86_64 or arm64):

```sh
curl -fsSL https://raw.githubusercontent.com/gabrielkoerich/brain/main/install.sh | sh
brain start
brain setup
```

`install.sh` puts the release binary in `~/.local/bin` after it checks its SHA-256. `brew install gabrielkoerich/tap/brain` does the same through Homebrew, and `cargo install --git https://github.com/gabrielkoerich/brain` builds it from source.

`brain start` runs the server in the background at `http://127.0.0.1:8787`, now and at each login, as a LaunchAgent on macOS or a systemd user unit on Linux. With no config it writes `~/.config/brain/brain.toml`, which keeps the vault and the index in `~/.local/share/brain`. A `brain.toml` in the current folder, `--config` or `BRAIN_CONFIG` wins over it. brain downloads its search models, about 1.2 GB, into the data folder the first time it needs them. `--listen 127.0.0.1:8788` picks another port when 8787 is taken. The log is `~/Library/Logs/brain.log` on macOS and `journalctl --user -u brain` on Linux.

`brain setup` creates a token for your agents, saves it as this machine's login and adds brain to every agent that is installed.

```sh
brain remember --name deploy-order --title "Deploy order" --body "Roll back the proxy first, then the app."
brain search "what do we roll back first"
```

To index a folder of notes you already have, add it as a source. brain reads the folder in place and never writes to it:

```sh
brain source add ~/notes
```

The web UI is at `http://127.0.0.1:8787/ui` and asks for a token, which `brain token add owner` prints. `brain stop` stops the server and removes it from login. The notes and the index stay.

## With Docker

You need Docker with Compose. You do not need a GPU, a proxy or any other service. brain listens on `127.0.0.1` only. Its index, vault, models and tokens live in one Docker volume, `brain-data`.

1. Clone the repository and start brain. The first build compiles brain, and the first start downloads the search models into the volume, about 1.2 GB. Wait for `listening on http://0.0.0.0:8787` in the logs, then press Ctrl-C to leave them.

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

3. Create a token. There is no `acl.toml` yet, so every token has full access and any name works. Keep the token: brain stores only its hash.

   ```sh
   export BRAIN_TOKEN=$(docker compose exec -T brain brain token add owner)
   ```

4. Add a note. The CLI in the container finds the running server and sends the note through it.

   ```sh
   docker compose exec brain brain remember --name deploy-order \
     --title "Deploy order" --body "Roll back the proxy first, then the app."
   ```

5. Search, over HTTP or with the CLI.

   ```sh
   curl -H "authorization: Bearer $BRAIN_TOKEN" "http://127.0.0.1:8787/api/search?q=rollback"
   docker compose exec brain brain search "what do we roll back first"
   ```

6. Open `http://127.0.0.1:8787/ui` and paste the token to log in to the web UI.

7. Connect an MCP client to `http://127.0.0.1:8787/mcp` with the header `Authorization: Bearer <token>`. For Claude Code:

   ```sh
   claude mcp add --transport http brain http://127.0.0.1:8787/mcp \
     --header "Authorization: Bearer $BRAIN_TOKEN"
   ```

To give your agents a token with fewer grants, copy `acl.toml.example` to `acl.toml` in this folder and run `docker compose exec brain brain token add agents`. The server reads the new file with no restart. See [Access](@/docs/access.md). With brain installed on the host, `brain setup` connects every installed agent through the bridge and adds the hooks that load and save sessions. See [Connect another machine](#connect-another-machine).

`docker compose down` stops brain and keeps the volume. `docker compose down -v` deletes the volume and everything in it.

Without the models, for example offline, brain still starts and search uses keywords only. A later start downloads them.

### With an NVIDIA GPU

On an amd64 host with an NVIDIA GPU and the NVIDIA Container Toolkit, add the GPU override. That image is about 3.5 GB larger. brain uses the CPU when the GPU is busy or missing.

```sh
docker compose -f compose.yml -f compose.gpu.yml up -d --build
```

### Build an image without Compose

From the repository root:

```sh
docker build --build-arg VARIANT=cpu -t brain:cpu .   # CPU only, amd64 and arm64
docker build -t brain:gpu .                           # CUDA on amd64, CPU on other architectures
```

### Use a published image

Each release pushes both images to GHCR, so you can pull one in place of a build: `ghcr.io/gabrielkoerich/brain:<version>` with CUDA and `ghcr.io/gabrielkoerich/brain:<version>-cpu` for the CPU only.

## From the binary

### From a release

| File | Machine |
|---|---|
| `brain-aarch64-apple-darwin` | macOS on Apple silicon |
| `brain-x86_64-unknown-linux-gnu` | Linux x86_64, glibc 2.39 or newer (Debian 13, Ubuntu 24.04) |
| `brain-aarch64-unknown-linux-gnu` | Linux arm64, glibc 2.39 or newer (Debian 13, Ubuntu 24.04) |

On Linux they also need `libstdc++6` and `libgomp1`. Alpine and other musl systems build from source.

Download one, check its SHA-256 and put it on your `PATH`:

```sh
curl -fsSLO https://github.com/gabrielkoerich/brain/releases/latest/download/brain-x86_64-unknown-linux-gnu
curl -fsSLO https://github.com/gabrielkoerich/brain/releases/latest/download/checksums.txt
sha256sum -c --ignore-missing checksums.txt
sudo install -m 755 brain-x86_64-unknown-linux-gnu /usr/local/bin/brain
```

`curl -fsSL https://raw.githubusercontent.com/gabrielkoerich/brain/main/install.sh | sh` installs the matching binary for macOS arm64, Linux x86_64 and Linux arm64.

Then continue at step 1 below with `brain models fetch` alone.

### From source

You need a Rust toolchain. The repository pins its version in `rust-toolchain.toml`.

1. Build and install brain, then fetch the search models once.

   ```sh
   cargo install --path .
   brain models fetch
   ```

2. Copy `brain.toml.example` to `brain.toml`. Set `vault`, `data_dir` and your sources. [Configuration](@/docs/configuration.md) lists every key.

3. Start the server. With no `acl.toml` next to the config, every token has full access.

   ```sh
   brain serve --config brain.toml
   ```

4. In another shell, create a token.

   ```sh
   brain token add owner
   ```

5. Open `http://127.0.0.1:8787/ui` and paste the token.

To give your agents fewer grants than you, copy `acl.toml.example` to `acl.toml` next to the config and run `brain token add agents`. See [Access](@/docs/access.md).

On the server's own host the CLI needs no URL and no token: while the server holds the index, the CLI sends its writes and searches through it. From another machine it uses the login `brain setup` saves, or `BRAIN_URL` and `BRAIN_TOKEN`:

```sh
brain search "how do we deploy" --project shop
BRAIN_URL=https://brain.example.com BRAIN_TOKEN=... brain search "deploy"
```

`--config` defaults to `BRAIN_CONFIG`, then `brain.toml`. The Docker image sets `BRAIN_CONFIG=/etc/brain/brain.toml`.

## Connect another machine

Install brain on the machine. The [release binary](#from-a-release) is enough: a client needs no models and no `brain.toml`. Then create a token for the machine on the server, and run setup on the machine:

```sh
brain token add laptop   # on the server, or: docker compose exec brain brain token add laptop
brain setup              # on the machine
```

`brain setup` finds the server, asks for the token without showing it, and checks that the server takes it. Then it saves the login to `~/.config/brain/credentials` and adds brain to every agent installed for your user. It prints one line per agent and the server it connected to:

```
claude: set up
codex: set up
opencode: not installed
pi: not installed
grok: not installed
cursor: not installed
connected to https://brain.example.com as laptop
```

When the server does not answer or refuses the token, setup says which, saves nothing and changes no agent config. A second run changes nothing.

On a trusted network `brain setup` asks for nothing. When the server lists the machine's network in `[server] trusted_networks`, such as a tailnet's `100.64.0.0/10`, setup needs no token: it saves the URL alone and connects as `net:` and the machine's address. You skip `brain token add`. [Access](@/docs/access.md#no-token-on-a-trusted-network) says how to turn it on and what it costs.

On a tailnet, setup finds the server by itself. It reads `tailscale status --json` and asks `/health` of `https://brain.<your-tailnet>.ts.net`, of `http://brain:8787`, and of each online device over HTTPS and on port 8787. It also tries `brain.` under each domain the tailnet serves (its split DNS and search domains), so a server behind a reverse proxy is found when it is named `brain`, such as `https://brain.example.com`.

With or without Tailscale, setup also tries each name in `/etc/hosts` whose first label is `brain`. A machine that does not take the tailnet's DNS finds the server through a line such as `100.101.102.103 brain.example.com`.

Setup connects with no question only to a name something vouches for: `https://brain.<domain>` under a domain your tailnet serves, or an HTTPS name from `/etc/hosts`. Your tailnet's administrator or root on the machine set that name, and the certificate proves the server holds it. Any device on a tailnet can be named `brain`, so for every other server it found, such as `https://brain.<your-tailnet>.ts.net`, a device's own name or any `http://` address, setup shows the URL and asks first. With no terminal it stops and names the URL: run it again with `--url <URL>` or `--yes`.

Off a tailnet, or when the server has another host name, name it. In a script, pipe the token:

```sh
brain setup --url https://brain.example.com
printf '%s' "$TOKEN" | brain setup --url https://brain.example.com
```

`brain setup claude` adds brain to one agent and checks nothing. See [MCP](@/docs/mcp.md).

## Next steps

- What setup adds to each agent, and the tools they get: [MCP](@/docs/mcp.md).
- Every key of a source, such as its scope: [Configuration](@/docs/configuration.md).
- Use brain with an Obsidian vault: [Obsidian](@/docs/obsidian.md).
- Run brain for all your devices on one server: [Operating it](@/docs/operating.md).
