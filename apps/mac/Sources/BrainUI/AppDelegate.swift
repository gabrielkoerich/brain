import AppKit
import BrainKit

@MainActor
public final class AppDelegate: NSObject, NSApplicationDelegate, NSMenuDelegate {
    /// When the journal schedules were last looked at, kept across a quit so a time missed meanwhile is caught up
    private static let checkedKey = "journalChecked"
    /// Screen text no destination took in this long is dropped
    private static let activityDays = 7.0

    private let folder = Settings.folder()
    private lazy var outbox = Outbox(folder: folder.appendingPathComponent("outbox"))
    private let courier = Courier()
    private var settings = Settings()
    /// The line the menu shows about the destination
    private var status = "checking brain"
    /// Why hours of screen activity wait, as the destination said it
    private var activityWaits: String?
    private var statusItem: NSStatusItem!
    private var healthTimer: Timer?
    private var journalTimer: Timer?
    private var laterTimer: Timer?
    private var journal: JournalPanel?
    private var settingsWindow: SettingsWindow?
    private lazy var watcher = ActivityWatcher(
        store: ActivityStore(folder: folder.appendingPathComponent("activity")),
        settings: { [weak self] in self?.settings ?? Settings() },
        deliver: { [weak self] entry in self?.keepActivity(entry) ?? false }
    )

    override public init() {
        super.init()
    }

    public func applicationDidFinishLaunching(_ notification: Notification) {
        settings = Settings.load(from: folder)

        statusItem = NSStatusBar.system.statusItem(withLength: NSStatusItem.variableLength)
        statusItem.button?.image = NSImage(systemSymbolName: "brain", accessibilityDescription: "brain")
        if statusItem.button?.image == nil {
            statusItem.button?.title = "brain"
        }
        let menu = NSMenu()
        menu.delegate = self
        statusItem.menu = menu

        healthTimer = Timer.scheduledTimer(withTimeInterval: 60, repeats: true) { [weak self] _ in
            Task { @MainActor in await self?.refresh() }
        }
        // A timer set before a sleep, a clock change or a new time zone points at the wrong moment
        NSWorkspace.shared.notificationCenter.addObserver(
            self, selector: #selector(planJournal), name: NSWorkspace.didWakeNotification, object: nil
        )
        for name in [NSNotification.Name.NSSystemClockDidChange, .NSSystemTimeZoneDidChange] {
            NotificationCenter.default.addObserver(self, selector: #selector(planJournal), name: name, object: nil)
        }
        planJournal()
        syncWatcher()
        watcher.handOverLeftovers()
        Task { await refresh() }
    }

    /// Capture ends with the app, and what it held is queued so no screen text stays behind in its store
    public func applicationWillTerminate(_ notification: Notification) {
        watcher.stop()
    }

    /// Asks the sink how it is and sends what waits. The login is read again each time, so a new `brain setup` is picked up
    private func refresh() async {
        // The drops run whatever the destination says, also when there is none
        outbox.drop(.activity, olderThan: Date().addingTimeInterval(-Self.activityDays * 86_400))
        watcher.expire()
        do {
            // The sink is read again for each round, so a round after a change of settings goes to the new one
            while let round = await courier.run(outbox: outbox, sink: try settings.sink()) {
                status = round.status
                activityWaits = round.waiting[.activity]
                if !round.again {
                    break
                }
            }
        } catch {
            status = "brain: \(error)"
        }
    }

    // MARK: Menu

    public func menuNeedsUpdate(_ menu: NSMenu) {
        menu.removeAllItems()
        menu.addItem(info(status))
        let pending = outbox.pending()
        let waiting = pending.filter { $0.kind == .journal }.count
        if waiting > 0 {
            menu.addItem(info("\(waiting) waiting to be sent"))
        }
        let refused = outbox.refused()
        if let last = refused.last {
            menu.addItem(info("\(refused.count) refused: \(last.refusal ?? "no reason given")"))
            menu.addItem(item("Show refused entries", #selector(showRefused)))
        }
        menu.addItem(.separator())

        menu.addItem(item("Write about today…", #selector(writeNow), key: "j"))
        if settings.paused {
            menu.addItem(info("Paused"))
        } else if let next = nextJournal(settings.schedules, after: Date()) {
            let formatter = DateFormatter()
            formatter.doesRelativeDateFormatting = true
            formatter.dateStyle = .short
            formatter.timeStyle = .short
            menu.addItem(info("Next journal: \(formatter.string(from: next.at))"))
        }
        menu.addItem(.separator())

        let activity = item("Screen activity", #selector(toggleActivity))
        activity.state = settings.activity ? .on : .off
        menu.addItem(activity)
        if settings.activity {
            if !Screen.canReadTitles {
                menu.addItem(item("Allow Accessibility: without it no screen text is read…", #selector(openAccessibility)))
            }
            if !Screen.canReadFrames {
                menu.addItem(item("Allow Screen Recording for the screen's text…", #selector(openScreenRecording)))
            }
            if Screen.secureInput {
                menu.addItem(info("A password field has the keyboard, so nothing is captured"))
            }
            let hours = pending.filter { $0.kind == .activity }.count
            if hours > 0 {
                menu.addItem(info("\(hours) stretches of screen activity wait to be sent"))
                if let activityWaits {
                    menu.addItem(info(activityWaits))
                }
            }
        }
        menu.addItem(.separator())

        let pause = item(settings.paused ? "Resume" : "Pause", #selector(togglePause))
        menu.addItem(pause)
        menu.addItem(item("Settings…", #selector(openSettings), key: ","))
        menu.addItem(.separator())
        menu.addItem(NSMenuItem(title: "Quit brain", action: #selector(NSApplication.terminate(_:)), keyEquivalent: "q"))
    }

    private func info(_ title: String) -> NSMenuItem {
        let item = NSMenuItem(title: title, action: nil, keyEquivalent: "")
        item.isEnabled = false
        return item
    }

    private func item(_ title: String, _ action: Selector, key: String = "") -> NSMenuItem {
        let item = NSMenuItem(title: title, action: action, keyEquivalent: key)
        item.target = self
        return item
    }

    @objc private func showRefused() {
        NSWorkspace.shared.open(outbox.refusedFolder)
    }

    // MARK: Screen activity

    /// The one place that starts and stops capture, so the watcher always follows the setting the menu shows
    private func syncWatcher() {
        if settings.activity {
            watcher.start()
        } else {
            watcher.stop()
        }
    }

    /// Off by default. Turning it on shows the system's permission prompts
    @objc private func toggleActivity() {
        settings.activity.toggle()
        try? settings.save(to: folder)
        if settings.activity {
            Screen.askForAccess()
        }
        syncWatcher()
    }

    @objc private func openAccessibility() {
        Screen.openSettings("Privacy_Accessibility")
    }

    @objc private func openScreenRecording() {
        Screen.openSettings("Privacy_ScreenCapture")
    }

    /// Queues one stretch of capture when the sink has a place for it. False leaves it with the watcher
    private func keepActivity(_ entry: Entry) -> Bool {
        guard (try? settings.sink())?.takes(.activity) == true, (try? outbox.add(entry)) != nil else {
            return false
        }
        Task { await refresh() }
        return true
    }

    @objc private func togglePause() {
        settings.paused.toggle()
        try? settings.save(to: folder)
        planAfresh()
    }

    // MARK: Journal

    /// Opens the window for a time of today that passed unseen, then sets the timer for the next one
    @objc private func planJournal() {
        journalTimer?.invalidate()
        journalTimer = nil
        let now = Date()
        let defaults = UserDefaults.standard
        let since = defaults.object(forKey: Self.checkedKey) as? Date ?? now
        defaults.set(now, forKey: Self.checkedKey)
        guard !settings.paused else {
            return
        }

        if let missed = missedJournal(settings.schedules, since: since, now: now) {
            openJournal(template: missed.template)
        }
        guard let next = nextJournal(settings.schedules, after: now) else {
            return
        }
        let timer = Timer(fire: next.at, interval: 0, repeats: false) { [weak self] _ in
            Task { @MainActor in self?.planJournal() }
        }
        // A fire up to a minute late is fine, and it lets the system group it with other wake-ups
        timer.tolerance = 30
        RunLoop.main.add(timer, forMode: .common)
        journalTimer = timer
    }

    /// After the owner changed the schedules or resumed, only times from now on count. A time that
    /// passed before the change would otherwise open its window on Save
    private func planAfresh() {
        UserDefaults.standard.set(Date(), forKey: Self.checkedKey)
        planJournal()
    }

    @objc private func writeNow() {
        openJournal(template: settings.schedules.first?.template ?? Schedule.defaultTemplate)
    }

    private func openJournal(template: String) {
        // An entry the owner is still writing stays, a second window would cover it
        if let journal, journal.isVisible {
            journal.show()
            return
        }
        let panel = JournalPanel(template: template, opened: Date())
        panel.onSave = { [weak self] text in self?.keep(text) ?? false }
        panel.onLater = { [weak self] in
            self?.laterTimer?.invalidate()
            self?.laterTimer = Timer.scheduledTimer(withTimeInterval: 3600, repeats: false) { _ in
                Task { @MainActor in
                    // A pause in that hour also stops this window
                    if self?.settings.paused == false {
                        self?.openJournal(template: template)
                    }
                }
            }
        }
        journal = panel
        panel.show()
    }

    /// The entry goes to disk first, so it survives a quit, and to the destination when it answers.
    /// False when it could not be written, and the window then keeps the text
    private func keep(_ text: String) -> Bool {
        do {
            try outbox.add(Entry(text: text))
        } catch {
            let alert = NSAlert(error: error)
            alert.messageText = "The entry was not saved. Its text is still in the window"
            alert.runModal()
            return false
        }
        // The owner wrote today's entry, so "In an hour" has nothing left to ask
        laterTimer?.invalidate()
        laterTimer = nil
        Task { await refresh() }
        return true
    }

    // MARK: Settings

    @objc private func openSettings() {
        if settingsWindow == nil {
            let window = SettingsWindow()
            window.onSave = { [weak self] edit in
                guard let self else {
                    return
                }
                // Only what the window edits is taken from it. Pause and screen activity belong to the
                // menu, and a window opened before they changed must not put the old values back
                edit.apply(to: &self.settings)
                try? self.settings.save(to: self.folder)
                self.planAfresh()
                self.syncWatcher()
                Task { await self.refresh() }
            }
            settingsWindow = window
        }
        settingsWindow?.show(settings: settings, status: status)
    }
}
