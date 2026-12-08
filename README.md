# brain

[![linux](https://github.com/gabrielkoerich/brain/actions/workflows/linux.yml/badge.svg)](https://github.com/gabrielkoerich/brain/actions/workflows/linux.yml) [![release](https://img.shields.io/github/v/release/gabrielkoerich/brain)](https://github.com/gabrielkoerich/brain/releases/latest) [![license](https://img.shields.io/github/license/gabrielkoerich/brain)](LICENSE) [![docs](https://img.shields.io/badge/docs-brain.gabrielkoerich.com-blue)](https://brain.gabrielkoerich.com/docs/)

A knowledge base that you and your coding agents share. Your agents read and write the same notes through MCP, a CLI or HTTP, and you read and edit them in a web UI. It is one Rust binary that runs on your Mac or a Linux machine.

## Install and run

On a Mac with Apple Silicon or a Linux machine (x86_64 or arm64):

```sh
curl -fsSL https://raw.githubusercontent.com/gabrielkoerich/brain/main/install.sh | sh
brain start
brain setup
```

- `install.sh` puts the release binary in `~/.local/bin`. `brew install gabrielkoerich/tap/brain` works too.
- `brain start` runs the server in the background at `http://127.0.0.1:8787`, now and at each login.
- `brain setup` adds brain to every coding agent that is installed.

Add a note and find it:

```sh
brain remember --name deploy-order --title "Deploy order" --body "Roll back the proxy first, then the app."
brain search "what do we roll back first"
```

Index a folder of notes you already have. brain reads it in place:

```sh
brain source add ~/notes
```

The web UI is at http://127.0.0.1:8787/ui. It asks for a token, which `brain token add owner` prints. `brain stop` stops the server and keeps your notes.

## What it does

- Indexes your markdown notes in place. Agents never write to them.
- Keeps what agents learn in a vault of markdown files: memory, learnings by topic, handoff notes.
- Collects agent sessions, removes secrets, and makes them searchable.
- Files documents dropped in an inbox: PDF, Word, PowerPoint, Excel, HTML.
- Gives every agent its rules at the start of each session.
- Archives notes that go stale. Git keeps every version.

## How it works

Markdown files are the source of truth. SQLite is an index that `brain reindex` rebuilds from them at any time.

Search combines keywords and vectors, then reranks the best hits. Both models run on your machine, and search still works without them.

Each client gets a token. Secrets are removed before anything is stored.

## Docs

| To do this | Read |
|---|---|
| Run with Docker, install by hand, connect another machine | [Quickstart](https://brain.gabrielkoerich.com/docs/quickstart/) |
| Run brain on a server for all your devices, back it up, upgrade it | [Operating it](https://brain.gabrielkoerich.com/docs/operating/) |
| Index your own folders | [Configuration](https://brain.gabrielkoerich.com/docs/configuration/) |
| Give each client its own access | [Access](https://brain.gabrielkoerich.com/docs/access/) |
| See what each agent gets | [MCP](https://brain.gabrielkoerich.com/docs/mcp/) |
| Use the command line or HTTP | [CLI](https://brain.gabrielkoerich.com/docs/cli/), [HTTP API](https://brain.gabrielkoerich.com/docs/http-api/) |
| Put live lists in a note | [Query blocks](https://brain.gabrielkoerich.com/docs/query-blocks/) |
| Capture from Raycast, a Shortcut or the browser | [Daily notes and capture](https://brain.gabrielkoerich.com/docs/capture/) |
| Understand the design | [Concepts](https://brain.gabrielkoerich.com/docs/concepts/), [Design](https://brain.gabrielkoerich.com/docs/design/) |

## License

MIT, see [LICENSE](LICENSE). brain downloads its two search models at run time, and each has its own licence. The default reranker, `jina-reranker-v2-base-multilingual`, is under CC BY-NC 4.0, which allows non-commercial use only. [Concepts](https://brain.gabrielkoerich.com/docs/concepts/#search) has the details. The bundled Schibsted Grotesk font is under the SIL Open Font License 1.1, and the LongMemEval judge prompts in `tests/fixtures/judge/` keep their MIT licence, in `LICENSE-LongMemEval.txt` beside them.
