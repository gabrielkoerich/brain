+++
title = "Obsidian"
description = "Index an Obsidian vault, so your agents search it and each hit opens in Obsidian."
weight = 8
+++

An Obsidian vault is a folder of markdown files, so brain indexes it as a [source](@/docs/concepts.md#the-vault-and-sources). brain reads the vault in place. Obsidian keeps working on the same files, and its sync and plugins see no change.

## Set it up

brain must run on the machine that holds the vault. With brain [installed and started](@/docs/quickstart.md):

```sh
brain source add ~/Documents/MyVault --scope personal
brain setup
```

`source add` writes the vault to `brain.toml` and restarts the server, which starts to index it. `brain setup` adds brain to every agent that is installed, see [MCP](@/docs/mcp.md). After that an agent finds your notes with the `search` tool, and `brain search` does the same from a terminal.

`--scope personal` keeps the vault's notes in `personal.db`, apart from the notes agents write. Without it the scope is `global`, see [scopes](@/docs/concepts.md#scopes-and-projects).

## What brain takes from the vault

When the folder has a `.obsidian` folder, `source add` does two more things.

- It sets `url_template` to `obsidian://open?vault=<name>&file={url_value}`, so each search hit carries a link that opens the note in Obsidian. The link works on a machine that has the vault under the same name.
- With `--writable`, it reads `.obsidian/daily-notes.json` and writes the folder, the date format and the template to [`[daily]`](@/docs/configuration.md#daily). Then [capture](@/docs/capture.md) appends to the daily notes in that folder. It does this only when `brain.toml` has no `[daily]` table yet and the source's glob takes in that folder.

`--writable` sets `ui_writable`: you, and only you, may edit the vault's notes from the web UI and with the owner token. No other token writes to the vault.

`[daily]` holds a date format made of `YYYY`, `MM` and `DD` with `-`, `_`, `.` or spaces between them, and a folder below the top of the vault. For any other daily notes setting, `source add` says why it left `[daily]` as it is.

## What works

| In Obsidian | In brain |
|---|---|
| Wikilinks, embeds and aliases | Indexed as links. `get` and the web UI show a note's links and backlinks |
| Tags and properties | Search filters, as `tag:work` and `[status:done]` |
| Tasks | The `tasks` tools and `task-todo:` in search |
| Search operators | `path:`, `file:`, `tag:`, `section:` and `[key:value]` work in `search`, see [MCP](@/docs/mcp.md#search) |
{% raw %}| Templates | The daily note template fills `{{date}}`, `{{time}}` and `{{title}}` |{% endraw %}

## Limits

- brain names a daily note by the UTC date and Obsidian by your local date. Late in the day, west of UTC, capture writes to the note Obsidian opens tomorrow. The times brain writes are UTC too.
{% raw %}- A template mark with a format, such as `{{date:YYYY}}`, is not filled.{% endraw %}
- brain indexes `.md` files only. Canvas and base files are not indexed.
- Files in `.obsidian` and in any other folder whose name starts with a dot are never indexed.
- A vault on another machine than the server is not visible to it.
- `source remove` takes the vault out of `brain.toml` and leaves `[daily]`. Remove that table by hand when it names the vault.
