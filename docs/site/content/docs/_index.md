+++
title = "Documentation"
description = "How to run brain, connect your agents to it and keep it running."
sort_by = "weight"
template = "docs-section.html"
page_template = "docs-page.html"
+++

brain is a knowledge base that you and your coding agents share. Your agents read and write the same notes through MCP, a command line or HTTP, and you read and edit them in a web UI. It is one Rust binary, `brain`, that runs on one machine that your devices reach.

brain is open source under the MIT license. The embedding model and the reranker it downloads at run time are not part of it and keep their own licences, see [Concepts](@/docs/concepts.md#search).

## Where to start

- [Quickstart](@/docs/quickstart.md) runs brain on your own machine with three commands, or with Docker.
- [Concepts](@/docs/concepts.md) explains the vault, sources, scopes, notes and sessions, and what search does.
- [MCP](@/docs/mcp.md) connects Claude Code, Codex, opencode, pi, Grok and Cursor.

## Reference

| Page | What it covers |
|---|---|
| [Configuration](@/docs/configuration.md) | Every key of `brain.toml` and `acl.toml` |
| [Access](@/docs/access.md) | Tokens, grants, the web UI login and a login proxy |
| [CLI](@/docs/cli.md) | Each `brain` subcommand with an example |
| [MCP](@/docs/mcp.md) | Each tool an agent gets, with its arguments |
| [HTTP API](@/docs/http-api.md) | The routes a client calls, with `curl` examples |
| [Daily notes and capture](@/docs/capture.md) | Daily notes, and capture from the CLI, Raycast, a Shortcut or a bookmarklet |
| [Obsidian](@/docs/obsidian.md) | Index an Obsidian vault and open each hit in Obsidian |
| [Operating it](@/docs/operating.md) | The data folder, backups, upgrades, `/health` and what happens when the server is down |
| [Evaluation](@/docs/evaluation.md) | How brain measures its own search |
| [Design](@/docs/design.md) | Why brain is built the way it is |
