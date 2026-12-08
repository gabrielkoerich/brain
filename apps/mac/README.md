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
- **Text.** Four seconds after a change, and then at most once a minute while you keep working in the same window, one frame of that window is read with the system's text recognition. Two frames are never less than ten seconds apart, so a window you switch to right after a frame gets its own a few seconds later. A window whose title keeps changing counts as a new window each time, and then gets a frame as often as that gap allows. With no key or mouse for two minutes none is read. The frame is in memory only and is gone as soon as its text is read. A sheet or dialog over the window is left out of it.
- **Both permissions are needed for any text**: Screen Recording for the frame, and Accessibility for the title, since a frame is taken only of the window whose title was checked. macOS may ask you to restart the app after you allow Screen Recording, and recent versions show an indicator and ask again from time to time.
- **Once an hour** the lines and texts become one markdown session. Each window adds only the text it had not shown before, in a fenced block, so no line of it is read as a heading, a link or a tag. The session is cut at 60,000 characters, and a frame that does not fit is cut to what fits.
- **Turning it off, or quitting**, hands over what was captured so far, the hour in progress too, and deletes what the destination has no place for. The store on this Mac is then empty.
- The resource rule applies to every frame, so none is read on battery, under memory pressure or on a hot Mac. The timeline lines are still kept then.

### What is never captured

- A window of an excluded app. The built-in list holds password managers (by a word of their bundle id, which also takes an id with a team prefix), the system's password, keychain, login and screen saver windows, System Settings and this app. An app with no bundle id is excluded.
- A browser window whose title says it is private, in English, Portuguese, Spanish, German, French and Italian.
- Any window while a password field has the keyboard, while the screen is locked or another user's session is on the display, and everything while the app is paused.
- A window with no readable title, and any window of the app other than the one in front. The one in front is found by its size and position as Accessibility gives them, or by its exact title. A title inside another window's title is no match, and when two windows fit, none is read.

An excluded window leaves no line at all. `exclusions` in `settings.json` adds to the built-in lists with `bundles`, `bundleWords` and `titleWords`. It never replaces them.

### What is captured, and you should know

- **A private window whose title does not say so.** Which browsers mark it has not been checked on a real screen yet. If you use private windows in a browser that does not, add that browser to `exclusions`.
- **Anything on screen in a normal window**: a banking site, a visible password, a `.env` file, a terminal with a token.
- Common secret shapes are taken out of the text before it is stored: tokens of GitHub, Slack, AWS and the `sk-` kind, JWTs, private key blocks, long hex strings, and the value after `password:`, `token=` and the like. It knows shapes and no context, so a secret of another shape gets through. The brain server redacts again with its own rules. A folder has no server behind it.

### Where it goes

Each stretch of capture has an id with this Mac's name, the hour and the time it began, so two Macs, or two stretches of one hour, never replace each other.

With a folder set in Settings, each stretch is a file in `<folder>/Activity/`. With brain, it is pushed as a session of the `screen` agent, which the server must list:

```toml
[[session_agents]]
name = "screen"
scope = "personal"
```

The login also needs an `admin` grant, the one `brain collect` uses. The server writes the session's frontmatter itself, keeps it in the configured scope, never distills it, and leaves it out of a search that does not name the agent. Ask for it with `[agent:screen]` in a query.

A brain without that table, or a login without the grant, refuses every stretch alike. They then wait on this Mac, the menu says how many and why, and they are dropped after seven days. A stretch the server refuses for its own sake, such as one that is too large, is deleted. Screen text is never moved to the refused folder, where it would stay for good, and a waiting stretch never holds a journal entry back.

The files that hold screen text on this Mac, the hourly store and the queue, are readable by you alone and are left out of backups.

Text recognition took 0.05 to 0.1 s for a small frame on an M4 Max, after a one-time warm-up of about 25 s the first time the system's model is used. Memory and CPU over a work day are not measured yet.

## Without brain

Set a folder in Settings and the app writes there in place of brain: each entry is a bullet in `<folder>/<YYYY-MM-DD>.md`, named by the local date the entry was written. The write is coordinated with other apps that have the file open, and an entry already in the file is not written again. A folder of an Obsidian vault works. In the code a destination is a `Sink`, one protocol with two methods, and brain and the folder are its two implementations.

## Rules

- An entry is written to disk before it is sent, in `~/Library/Application Support/brain-app/outbox`. It leaves that folder when the destination has it, so a quit or a server that is away loses nothing.
- The app follows the rule of brain's own spool. Only an answer that carries brain's header stores or refuses an entry. Any other answer, such as a proxy's login page or a redirect, keeps the entry in the queue, and so does a 401 or a 429, which are about the login and the rate. A login with no token sends the client header the server asks for on a trusted network.
- One flush runs at a time, so a timer and a Save never send the same entry twice.
- The resource rule says when costly work may run: it waits while the CPU load per core is above the limit, memory is under pressure, the Mac is hot, low power mode is on, or the Mac runs on battery. Every frame of screen activity asks it, and the model jobs of the next steps will.
- Pause stops the scheduled journal windows and all screen capture.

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

On an M4 Max, idle with the menu closed and screen activity off: 75 MB of memory and 0% CPU. With screen activity on it is not measured yet.

## Tests

```sh
cd apps/mac && swift test
```

Two tests run only when asked. `BRAIN_APP_RENDER=<folder>` draws each window to a PNG there. `BRAIN_APP_LIVE_URL` and `BRAIN_APP_LIVE_TOKEN` send one entry to that server and check that it lands once.
