+++
title = "Access"
description = "Tokens, grants, the web UI login and a login proxy."
weight = 4
+++

Every request to brain, except `/health`, carries a bearer token. A token belongs to one **client**, and the client's **grants** in `acl.toml` decide what the token may read and write. The one exception is a caller on a [trusted network](#no-token-on-a-trusted-network), which you turn on yourself.

## Simple mode

With no `acl.toml`, brain runs in simple mode: every valid token has the owner's access, and any client name works. A request with no token still gets `401`, unless it comes from a [trusted network](#no-token-on-a-trusted-network). The server says so at start, and `/health` reports `"access": "simple"`. Until `acl.toml` exists, a token made for an agent reads and writes everything, personal and finance notes too.

To give clients their own grants, create `acl.toml` next to the config. The running server reads it with no restart, and from then on a token whose client the file does not list opens nothing.

- Only a missing `acl.toml` at the default path starts simple mode. A file that exists is used as it is, so an empty file grants nothing and one that does not parse is an error.
- A path given with `--acl` must exist, else the server does not start.
- If `acl.toml` is deleted while the server runs, the server keeps the last grants it loaded. A restart with no file starts simple mode again.
- If `acl.toml` appears and does not parse, the server refuses every token until it does.

## No token on a trusted network

When every machine that reaches brain is yours, such as the devices of a tailnet, you can let them in with no token. List the networks in `brain.toml`:

```toml
[server]
trusted_networks = ["100.64.0.0/10"]
```

`100.64.0.0/10` is the range Tailscale gives its devices. A request to the API or MCP with no `Authorization` header, from an address inside a listed network, then has the owner's access. On such a machine `brain setup` asks for nothing: it finds the server, sees that it needs no token and saves the URL alone. `/health` tells a caller which case it is in, with `"token": "optional"` or `"token": "required"`.

- The list is empty by default, and then every request needs a token.
- It works only in simple mode. With an `acl.toml` the key does nothing, every caller needs a token, and the server says so at start. A grants file means you want named clients, and an address names none.
- A request that carries a token is checked as always. A wrong token gets `401` from a trusted network too.
- The caller's client name is `net:` and its address, such as `net:100.101.102.103`. It shows in `/api/whoami`, in the log and as the agent of a note it writes.
- The web UI keeps its own login. `/ui` still asks for a token, or for a login proxy.
- A network that is every address, `0.0.0.0/0` or `::/0`, fails the config load.
- At start the server prints the networks, and a warning for each one that is not a private range, for each one that holds loopback, and for a listed proxy whose address is inside one.

> **Warning.** Anything that can send a request from a trusted address is the owner: it reads personal and finance notes, writes, and purges. brain cannot tell your laptop from another machine on that network, so the network's own rules are the only guard. On a tailnet, that means its ACLs and who may join it. Do not list a network you share with others, such as an office LAN, a cloud VPC or a Docker bridge that other containers use.

What you accept with this key: a trusted caller is the full owner, and that includes `brain purge`. The web UI still needs a login. A login file with no token does not stop a token from being sent: when `BRAIN_TOKEN` is set in the environment, the CLI sends it to the URL in the file. In `hosts`, list full names that are served over HTTPS, such as `brain.example.com`. A short name like `brain` is one any network can answer under. A login that `brain setup` saved after you answered yes to a server nothing vouches for keeps pointing at that name, so whoever answers under it later gets your writes.

### Requests from a browser

A web page open in a browser on a trusted machine sends its requests from a trusted address. Without a token to hold it back, such a page could read your notes. So a trusted caller's request is taken with no token only when it cannot come from a page:

- It carries the header `x-brain-client`, with any value. The brain CLI, the hooks and the MCP bridge send it on every request that has no token. A page cannot add a header of its own to a cross-site request unless the server allows it in a preflight, and brain allows none. An image tag or a form sends a request without it.
- It carries no `Origin` header and no `Sec-Fetch-Site` header. Browsers add these, and brain's clients do not.
- Its `Host` header names this server. On a direct connection that means an IP address, `localhost`, or a name you list in `[server] hosts`. A page whose host name was pointed at brain's address (DNS rebinding) still sends its own name, which is none of these.

```toml
[server]
trusted_networks = ["100.64.0.0/10"]
hosts = ["brain", "brain.example.com"]
```

List in `hosts` every name your machines use for the server on a direct connection, such as its MagicDNS name. A request that fails one of these checks is not refused outright. It needs a token, as it would with no trusted network.

A call with no token from your own script needs the header too, because without it the script looks like a page:

```sh
curl -H "x-brain-client: curl" "https://brain.example.com/api/v1/whoami"
```

### Anything that forwards TCP

Something that forwards a connection without adding a header makes every caller look like the forwarder. That covers a port published by Docker Desktop, Docker's userland proxy, `ssh -R`, a TCP proxy and `tailscale serve --tcp`. brain sees the forwarder's address and nothing else, so that address must not be inside a trusted network. Loopback is the usual case: a server that trusts `127.0.0.0/8` gives the owner's access to every caller of a tunnel that ends on its host. The server warns at start when a trusted network holds loopback.

### Behind a reverse proxy

brain decides by the client's address. With no proxy, that is the TCP peer of the connection. Behind a reverse proxy the TCP peer is the proxy, for every caller, so brain must take the client from the proxy's `X-Forwarded-For`. It does that only for a proxy you list in `[ui] remote_user_proxies`:

```toml
[ui]
remote_user_proxies = ["100.64.0.10"]

[server]
trusted_networks = ["100.64.0.0/10"]
hosts = ["brain.example.com"]
```

- With a proxy listed and a trusted network set, `hosts` is required, and the config load fails without it. A proxy with a catch-all route or a default backend forwards a request for any host name, and brain must know which names are its own.
- When the TCP peer is a listed proxy, the client is the last address in `X-Forwarded-For` that is not itself a listed proxy. A proxy appends the address it took the request from, so the last entry is the one your proxy saw. brain never reads the first entry, which the client can write.
- When the header is missing, empty or holds something that is not an address, the request needs a token.
- When the TCP peer is not a listed proxy, brain never reads the header. A request from such a peer that carries a header proxies add needs a token, even from a trusted address, because it came through a proxy brain was not told about. Those headers are `X-Forwarded-For`, `Forwarded`, `X-Forwarded-Host`, `X-Forwarded-Proto`, `X-Real-IP`, `Via`, `CF-Connecting-IP` and `True-Client-IP`. The server logs a warning that names the peer.
- Through a listed proxy, the host name brain checks is the one in `X-Forwarded-Host`, or `Host` when the proxy sends none. Every name there must be one of `[server] hosts`.

> **Warning.** List the proxy before you trust a network it sits in. If the proxy's own address is inside a trusted network and the proxy sent no forwarding header, every request through it, from anywhere, would be the owner. brain refuses the forwarded requests it can see, but do not rely on that: list the proxy.

> **Warning.** The proxy must set `X-Forwarded-For` itself. Check that it appends the address of the connection it accepted, or replaces the header with it, and never passes a client's own header on as the whole value. Traefik does this by default: it replaces the header from an untrusted source and appends to it for a source in `forwardedHeaders.trustedIPs`. Leave `forwardedHeaders.insecure` off. With nginx, set `proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for`. A listed proxy may also set `Remote-User` for `/ui`, so make it drop that header from its clients, see [A login proxy](#a-login-proxy).

> **Warning.** The proxy must set `X-Forwarded-Host` itself too, to the host name of the request it accepted, and never pass a client's own value on. Traefik sets it. nginx passes a client's value through by default, so set `proxy_set_header X-Forwarded-Host $host;`.

## Tokens

A client has one token. `brain token add` prints it once, and brain stores only its hash. Adding a token again replaces the old one.

```sh
brain token add agents                 # a token that never expires
brain token add laptop --expires 30d   # stops working after 30 days
brain token list                       # client, created, last used (to the day), expires
brain token list --json
brain token revoke laptop              # the next request with it gets 401
```

`--expires` takes a number and a unit: `m` for minutes, `h` for hours, `d` for days or `w` for weeks.

These commands work beside a running server, and the server sees each change on the next request. Once `acl.toml` exists, the client name must be in it, else the token opens nothing.

On the server's own host the CLI needs no token. The server writes its address and a local token to `server.json` in the data folder, and the CLI uses them.

## Grants

A grant names scopes, a project and a permission. [Configuration](@/docs/configuration.md#acl-toml) has the syntax.

| Permission | What it allows in its scopes and projects |
|---|---|
| `read` | Search, get, related notes, context, tasks, query blocks and recent changes |
| `write` | Everything `read` allows, and remember, edit, forget, handoff and task writes |
| `admin` | Everything `write` allows, and always-rules: create, approve and edit them. A client with any `admin` grant may also [push sessions](#pushing-sessions) it has `write` on |

A client may do what any of its grants allows. brain applies the grants inside the database on every query, so a search never sees a row the token may not read. A tool argument, such as `scope` or `project` in a search, can narrow the results but never widen them.

A grant with `personal` or `finance` opens `personal.db`. A token without one never opens that file.

### The owner

The **owner** is a client with `admin` on every scope and every project: `{ scope = "*", perm = "admin" }`. Some actions need exactly that.

- Capture to today's note or the inbox, and the MCP tools `daily_append` and `note_create`
- Writes to a `ui_writable` source
- The search trace (`trace=true`)
- The upkeep jobs that the CLI runs through the server: decay, consolidate, lint, restore, relink, forget-source and eval
- `brain purge` and `POST /api/admin/purge`, which remove a note or a session for good. No MCP tool purges

### A token for your agents

Give agents their own client with fewer grants. The example `agents` client reads global notes and writes project notes:

```toml
[client.agents]
grants = [
  { scope = "global", perm = "read" },
  { scope = "project", project = "*", perm = "write" },
]
```

To keep one agent inside one repository, name the project: `{ scope = "project", project = "shop", perm = "write" }`.

### Pushing sessions

`brain collect` and `brain save` push sessions to the server and ask it to distill them. The token needs an `admin` grant on something, and `write` on the scope and project of the session. The same holds for a stored session that a push replaces, grows, ignores or asks to distill. `{ scope = "*", perm = "admin" }` is the simple choice for a collector, since one machine holds sessions of many projects.

The scope and the project come from the frontmatter of the session, read as the index reads it. A session that names no project needs a grant with no `project` or with `project = "*"`. `brain collect` sends no text for a session in a temporary folder, only its id to skip, and any client that may push can send that. A folder that is no repository gives its name as the project.

A grant like `{ scope = "project", project = "shop", perm = "admin" }` pushes the sessions of `shop` and no others. brain writes the learnings of a pushed session with the grants of the client that pushed it, so facts about you, which go to `personal`, are left out for a client with no `write` on `personal`. When several clients push one session, only what all of them may write is written. The server keeps that in memory. A session it stored before its last start gets only the notes of the session's own project, whoever pushes it next. A refused push of a queued session moves to `spool/rejected/` on the client, where the file stays.

A request outside a client's grants gets `403`, and the server logs it on one line with the client and the method and route, or the MCP tool: `auth: 403 client=agents POST /api/sessions`, `auth: 403 client=agents mcp remember`. The line never holds the token, the query, the body or a tool argument. A valid token whose client has no grant at all, such as one `acl.toml` does not list, gets `401` on the API and MCP.

### Uploads to the inbox

`POST /api/v1/inbox` and the upload on `/ui/inbox` need `write` on `global`. The filing runs later as brain, so the grants the client has at the upload decide what the note may say:

- `always: true` stays only for a client with `admin` on the scope and project the note names. brain removes it from any other upload.
- A note that names a `global` or `project` place the client may not write is filed as `personal`. A `project` the client may not write is removed, whatever the scope of the note. `personal` and `finance` stay, since they only narrow who reads the note.
- `agent`, `labeled_by`, `metadata`, `pinned`, `status` and `supersedes` are removed, and `source` too unless it is an `http://` or `https://` link. `updated` is the day of the filing. `created` is the day the note or a file name such as `202405011015.md` gives, or the day of the filing when there is none or it is in the future. Other fields stay.
- `name`, and the types that `brain consolidate` merges (`user`, `feedback`, `project` and `reference`), stay only where the client may write. The types `handoff`, `learning-entry`, `session` and `session-review` are always removed. brain picks a type from the text for a note that lost its own.
- A note with broken frontmatter, or one whose frontmatter would read differently once filed, is filed as a private note with all of its text as the body.
- Frontmatter that brain finds in the text of another file, such as a Word document, sets no field. It can only make the note `finance` instead of `personal`.
- brain picks the topic and tags from `global` notes. It uses all notes only when the client reads no private note and the new note is private.

An upload waits in `inbox/.uploads`, or in `inbox/.uploads-reader` when the client can read some private notes. An owner's upload, and a file you put in the inbox folder by hand, are filed as they are. If you move a file out of the hidden folder into `inbox/`, brain files it as yours.

Only the owner sees the names of the files that wait on `/ui/inbox`. Search does not index `inbox/labeled-<date>.md`, and the page shows a client only the lines whose scope it may read. A name that is taken gets a `-2` suffix, so the answer to an upload, or the `source` of the filed note, tells the client that a file of that name is there. A file of a type brain cannot read waits in its folder until the owner removes it.

## The web UI login

Open `/ui` and paste a token. brain checks it as it checks a bearer token and keeps it in a cookie for 30 days. **Log out**, in the account menu at the right of the top bar, clears the cookie. Revoking the token ends every login made with it.

The cookie is `HttpOnly` and `SameSite=Strict`, limited to `/ui`, and marked `Secure` when the browser reached brain over HTTPS. Five failed logins from one address in a minute get `429` until the minute ends.

A write from the UI must come from a page on the same host: its `Origin` or `Referer` must match `Host`. So a reverse proxy that rewrites `Host` makes every login answer `403`. Pass `Host` through unchanged, or list the proxy in `[ui] remote_user_proxies` so brain reads its `X-Forwarded-Host`.

## A login proxy

A login proxy in front of brain, such as an SSO gateway, can log the user in by setting the `Remote-User` header to a client name from `acl.toml`. brain trusts the header only from the addresses you list:

```toml
[ui]
remote_user_proxies = ["192.0.2.10"]
```

In simple mode any name in the header gets the owner's access, since only a listed proxy can set it. brain also takes `X-Forwarded-Host` and `X-Forwarded-Proto` from those addresses. With the list empty, brain drops `Remote-User` from every request. With the list set, a `Remote-User` from any other address gets `401`.

> **Warning.** brain checks the TCP peer address, not a forwarded one. Anything else that can connect from a listed address or range can log in as any client, including the owner. List the proxy's own address alone, not a whole network, and make sure nothing else shares it.

`Remote-User` works only for `/ui`. The API and MCP need a bearer token, or a caller on a [trusted network](#no-token-on-a-trusted-network).
