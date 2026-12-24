+++
title = "Daily notes and capture"
description = "One note a day, and ways to send a line or a link to it from anywhere."
weight = 7
+++

## Daily notes

`[daily]` in `brain.toml` names the folder of your daily notes, their file name format and a template, see [Configuration](@/docs/configuration.md#daily). `/ui/tree/today` opens today's note and creates it from the template when it is missing. A daily note page links the previous and next days that have notes and shows the month with a dot on each of those days. A day in the grid opens its first note, and that page lists every note of the day under the grid.

To see a second journal in the same calendar, add its folder to `extra_folders`. Its source can be read-only, while the source of `folder` needs `ui_writable = true` for capture. Its pages show the calendar too. Captures and new daily notes still go to `folder`. A viewer sees only the notes their access allows.

```toml
[daily]
folder = "vault/journal"
extra_folders = ["notes/journal"]
```

{% raw %}Templates are notes in a `templates/` folder of a writable source. They fill `{{date}}`, `{{time}}`, `{{title}}` and `{{today}}`.{% endraw %}

## Capture

Capture needs the owner's token. It appends a timestamped bullet to today's note, or with `--inbox` drops a note in the inbox, where the labeler files it. A link sent to the inbox gets the page's readable text.

```sh
brain capture "call the bank about the card"
brain capture --inbox --url https://example.com/post "read later"
```

The same call over HTTP is [`POST /api/v1/capture`](@/docs/http-api.md).

## Raycast

Save this as `brain-capture.sh` in your script commands folder and set `BRAIN_URL` and `BRAIN_TOKEN` in it. Or run `brain login` and call `brain capture "$1"` in place of `curl`.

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
  curl -fsS -X POST "$BRAIN_URL/api/v1/capture" \
    -H "authorization: Bearer $BRAIN_TOKEN" -H "content-type: application/json" -d @- >/dev/null &&
  echo "Captured"
```

## Apple Shortcut

For the iPhone, the share sheet and Siri:

1. Add "Ask for Input" with the prompt "Capture", or use the Shortcut Input from the share sheet.
2. Add "Get Contents of URL" with the URL `https://brain.example.ts.net/api/v1/capture` and the method POST.
3. Add the header `Authorization` with `Bearer <owner token>`, and set the request body to JSON with `text` set to the input and `target` set to `daily`. For a shared link, add `url` and set `target` to `inbox`.

## Bookmarklet

Open `/ui/capture` and drag the "Capture to brain" link to the bookmarks bar. It opens the capture form with the page's URL, title and selected text filled in, and Save sends it to today's note or the inbox.
