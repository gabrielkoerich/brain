# brain for the Mac

An optional menu bar app that puts what you write and say into brain. It is a client of the brain server: it reads the login `brain setup` saves and sends text over HTTP. It never opens the index.

This first version has the day journal. Dictation, meetings and screen activity are the next steps, listed in the tracking issue.

## Run it

You need a running brain and a login on this Mac (`brain setup`), and Xcode or its command line tools.

```sh
apps/mac/build.sh v0.0.1 ~/Applications/brain.app
open ~/Applications/brain.app
```

A third argument signs the app with an identity from your keychain, such as `"Developer ID Application: Name (TEAM)"`. Without it the app is signed ad hoc. The later steps need system permissions, and macOS keeps those across builds only for an app signed with the same identity.

## The day journal

At each time you set, a window opens with your template. Save appends the text to today's daily note, through `POST /api/v1/capture`. "In an hour" asks again later, and "Skip today" closes it. The menu's "Write about today" opens the same window at any time.

A time that passes while the Mac sleeps or the app is closed opens its window when the Mac is back, on the same day only. "In an hour" is forgotten when the app quits.

brain appends to a daily note only in a source marked `ui_writable`, and only for the owner's token. A server that refuses an entry gives its reason, and the menu shows it with a link to the entries it refused.

The server puts an entry in the note of the day it arrives, with its own UTC time. An entry written while the server was away lands in the note of the day it is delivered.

## Without brain

Set a folder in Settings and the app writes there in place of brain: each entry is a bullet in `<folder>/<YYYY-MM-DD>.md`, named by the local date the entry was written. The write is coordinated with other apps that have the file open, and an entry already in the file is not written again. A folder of an Obsidian vault works. In the code a destination is a `Sink`, one protocol with two methods, and brain and the folder are its two implementations.

## Rules

- An entry is written to disk before it is sent, in `~/Library/Application Support/brain-app/outbox`. It leaves that folder when the destination has it, so a quit or a server that is away loses nothing.
- The app follows the rule of brain's own spool. Only an answer that carries brain's header stores or refuses an entry. Any other answer, such as a proxy's login page or a redirect, keeps the entry in the queue, and so does a 401 or a 429, which are about the login and the rate. A login with no token sends the client header the server asks for on a trusted network.
- One flush runs at a time, so a timer and a Save never send the same entry twice.
- A job that loads a model asks the resource rule first: it waits while the CPU load per core is above the limit, memory is under pressure, the Mac is hot, low power mode is on, or the Mac runs on battery. This version has no such job yet, the rule is in place for the next steps.
- Pause stops the scheduled journal windows.

## Decisions

| Decision | Rejected | Cost |
|---|---|---|
| Native Swift and AppKit | A web view app, which holds more memory | A second language in the repository and a macOS CI job |
| A client over HTTP | Opening `index.db` from the app | The app needs a brain server to deliver, so it queues |
| A Swift package and a build script | An Xcode project | The windows are built in code |
| The journal entry goes to the daily note | A note type of its own | A long entry is one block in the daily note |
| The app keeps its schedules | Schedules on the server | Each Mac has its own |
| One sink at a time | Sending each entry to brain and to a folder | An owner who wants both runs brain and indexes the folder |

## Measured

On an M4 Max, idle with the menu closed: 75 MB of memory and 0% CPU.

## Tests

```sh
cd apps/mac && swift test
```

Two tests run only when asked. `BRAIN_APP_RENDER=<folder>` draws each window to a PNG there. `BRAIN_APP_LIVE_URL` and `BRAIN_APP_LIVE_TOKEN` send one entry to that server and check that it lands once.
