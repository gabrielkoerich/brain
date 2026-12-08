# brain for the Mac

An optional menu bar app that puts what you write and say into brain. It is a client of the brain server: it reads the login `brain setup` saves and sends text over HTTP. It never opens the index.

It has the day journal and screen activity. Dictation and meetings are the next steps, listed in the tracking issue.

## Run it

You need a running brain and a login on this Mac (`brain setup`), and Xcode or its command line tools.

```sh
apps/mac/build.sh v0.0.1 ~/Applications/brain.app
open ~/Applications/brain.app
```

A third argument signs the app with an identity from your keychain, such as `"Developer ID Application: Name (TEAM)"`. Without it the app is signed ad hoc. The later steps need system permissions, and macOS keeps those across builds only for an app signed with the same identity.

## Release

`release.sh VERSION OUT_ZIP` builds the app, signs it with the Developer ID and the hardened runtime, has Apple notarize it, staples the ticket when `stapler` is there, and zips it. The release workflow runs it in its `build-app` job on the self-hosted Mac and adds `brain-mac-app.zip` to the GitHub release. A change under `apps/mac/` starts a release.

| Variable | What it is |
|---|---|
| `IDENTITY` | The signing identity. Default: the owner's Developer ID Application certificate |
| `P12`, `P12_PASSWORD` | The certificate as base64 and its password, for a runner with an empty keychain. Without them the identity must be in a keychain of the user |
| `NOTARY_KEY`, `NOTARY_KEY_ID`, `NOTARY_ISSUER_ID` | An App Store Connect API key for `notarytool` |
| `ALLOW_UNNOTARIZED` | `1` signs and zips with no notarization, for a local try. Gatekeeper refuses such an app on another Mac |

The workflow reads them from the repository secrets `MACOS_P12`, `MACOS_P12_PASSWORD`, `NOTARY_KEY`, `NOTARY_KEY_ID` and `NOTARY_ISSUER_ID`. Until those are set, `build-app` warns and the release goes out without the app.

## The day journal

At each time you set, a window opens with your template. Save appends the text to today's daily note, through `POST /api/v1/capture`. "In an hour" asks again later, and "Skip today" closes it. The menu's "Write about today" opens the same window at any time.

A time that passes while the Mac sleeps or the app is closed opens its window when the Mac is back, on the same day only. "In an hour" is forgotten when the app quits.

brain appends to a daily note only in a source marked `ui_writable`, and only for the owner's token. A server that refuses an entry gives its reason, and the menu shows it with a link to the entries it refused.

The server puts an entry in the note of the day it arrives, with its own UTC time. An entry written while the server was away lands in the note of the day it is delivered.

## Screen activity

Off until you turn it on in the menu. It keeps what was on screen as text, and no image.

- **Timeline.** When the window in front changes, one line is kept: the time, the app and the window title. Titles need the Accessibility permission. Without it the line has the app alone.
- **Text.** Four seconds after a change, and then at most once a minute while you keep working in the same window, one frame of that window is read with the system's text recognition. The frame is in memory only and is gone as soon as its text is read. This needs the Screen Recording permission and the Accessibility one: a frame is taken only of the window whose title was checked, so a window with no readable title is never read, and neither is another window of the same app, such as a private one behind it. With no key or mouse for two minutes no frame is read.
- **Never captured:** a window of an excluded app, a browser window whose title marks it private, any window while a password field has the keyboard, and everything while the app is paused. An excluded window leaves no line at all. The first list of excluded apps holds password managers, the system's password and keychain apps, System Settings and this app, and `exclusions` in `settings.json` replaces it.
- **Once an hour** the lines and texts of the hour become one markdown session. A window that stays open adds only the text no earlier frame of the hour showed. The session is cut at 60,000 characters.
- The resource rule applies to every frame, so none is read on battery, under memory pressure or on a hot Mac. The timeline lines are still kept then.

Where it goes: with a folder set in Settings, each hour is a file in `<folder>/Activity/`. With brain, each hour is pushed as a session of the `screen` agent, which the server must list:

```toml
[[session_agents]]
name = "screen"
scope = "personal"
```

The login also needs an `admin` grant, the one `brain collect` uses. The server writes the session's frontmatter itself, keeps it in the configured scope, never distills it, and leaves it out of a search that does not name the agent. Ask for it with `[agent:screen]` in a query.

A brain without that table, or a login without the grant, refuses every hour alike. The hours then wait on this Mac, the menu says how many, and they are dropped after seven days. Screen text is never moved to the refused folder, where it would stay for good. A waiting hour never holds a journal entry back.

Text recognition took 0.05 to 0.1 s for a small frame on an M4 Max, after a one-time warm-up of about 25 s the first time the system's model is used.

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
| The screen is kept as text from the system's recognition | A vision model on each frame, which costs seconds and memory and rewords what it reads | A screen with little text is kept as its app and title only |
| A frame on a change and then once a minute | A frame every few seconds | Text that was on screen for less than a minute between two frames can be missed |
| No image is stored | Keeping screenshots | Nothing to look at later, only the text |

## Measured

On an M4 Max, idle with the menu closed: 75 MB of memory and 0% CPU.

## Tests

```sh
cd apps/mac && swift test
```

Two tests run only when asked. `BRAIN_APP_RENDER=<folder>` draws each window to a PNG there. `BRAIN_APP_LIVE_URL` and `BRAIN_APP_LIVE_TOKEN` send one entry to that server and check that it lands once.
