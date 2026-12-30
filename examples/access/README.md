# Access examples

brain needs no access file. With no `acl.toml` next to the config, every valid token reads and writes everything. That is the default, in the Docker image too, and it is the right setup for one person and their agents.

An `acl.toml` is for the cases below. Copy one file to `acl.toml` next to `brain.toml`. The server reads it within a second, with no restart. Once the file exists, a token whose client it does not list opens nothing.

| Setup | File | Use it when |
|---|---|---|
| No rules | none | You want memory that works. Every agent reads and writes everything |
| Named clients, full access | [`everything.toml`](everything.toml) | Every client should do everything, and you want to revoke one token without touching the others |
| Agents kept out of private notes | [`private-notes.toml`](private-notes.toml) | Agents work on shared and project notes, and must not read your personal and finance notes |
| One agent, one project | [`one-project.toml`](one-project.toml) | An agent you trust with a single repository |

## What a narrow grant costs

An agent with less than `admin` cannot save its own sessions: pushing a session and asking for its handoff need an `admin` grant, with `write` on the project of the session. Its memory files of type `user` are also refused, since those are shared notes and it may only read them. A separate collector with an `admin` token then has to push the sessions, as in `private-notes.toml`.

If that is more than you want to run, use no file.

## Tokens

A client is a name. `brain token add <client>` prints its token once, and `brain token revoke <client>` ends it. With no `acl.toml` any name works.
