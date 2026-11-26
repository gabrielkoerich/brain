+++
title = "Query blocks"
description = "Live lists of notes and tasks inside a note."
weight = 6
+++

A fenced block whose info string starts with `query` is a live list of notes or tasks. In any other editor and in git it stays a plain code block.

```query
from: tag:project path:work/
where: status != done and due <= today
sort: due asc
group: status
show: file, status, due
limit: 50
```

| Key | Value |
|---|---|
| `from` | `notes` (the default) or `tasks`, then the search operators `path:`, `file:`, `tag:` and `[key:value]`. A plain word or a chunk operator is an error |
| `where` | Comparisons with `=`, `!=`, `<`, `<=`, `>`, `>=` and `contains`, joined by `and`, `or`, `not` and parentheses. A field alone tests that it is set |
| `sort` | `field asc` or `field desc`, comma separated. Empty values sort last, and the path breaks ties |
| `group` | One field. Groups sort by their key, and an empty key comes last as `None` |
| `show` | Columns, comma separated. `file` by default, `task, due, file` for tasks |
| `limit` | 1 to 1000, 100 by default |

## Fields and values

- Fields are frontmatter keys, matched without case, plus `file.name`, `file.path`, `file.folder`, `file.title`, `file.mtime` and `file.tags`. A task row adds `task`, `done`, `due`, `tags` (inline), `heading` and `line`, and keeps the fields of its note.
- On the left of an operator a bare word is a field. On the right it is a value, so `status != done` compares with the text `done`. `this.<field>` is a field of the note that holds the block, `file.<field>` is a field on either side, and `today`, `today+7d` and `today-30d` are UTC dates. Quote a value that has spaces.
- Text compares without case, a number in text compares as a number, and a date compares with a datetime by its day. A list equals a value when one of its items does. A missing value equals only `null` or `empty`, is unequal to everything else, and fails every order comparison.
- `from: tasks` lists open tasks. A `where` that names `done` lists done tasks too.

## Where it runs

- The server runs the block on each view of the note and on each editor preview, under the viewer's grants like every other query. Personal notes appear only for a viewer with a personal grant.
- The rows render as one table per group. A file cell links to the note, and a value cell renders like the properties table. An invalid block shows its error above the code. A note embedded in another runs its blocks with itself as `this`.
- `where`, `sort` and `group` run over at most 20,000 rows per database. Past that the block fails and asks for a narrower `from`.
- Results are not stored, so a page with many blocks runs each one on every view. A task cell shows a disabled checkbox. Toggle the task on `/ui/tasks` or in its note.

## From an agent

The MCP tool `query` takes `text` and an optional `path`, runs the same engine, and returns `{from, columns, groups: [{key, rows: [{id, path, title, line?, hash?, done?, values}]}], total}`. An agent can test a block before it writes it into a note. `path` is the note that `this.` refers to.
