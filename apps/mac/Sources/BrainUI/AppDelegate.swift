import AppKit
import BrainKit

@MainActor
public final class AppDelegate: NSObject, NSApplicationDelegate, NSMenuDelegate {
    private let folder = Settings.folder()
    private lazy var outbox = Outbox(folder: folder.appendingPathComponent("outbox"))
    private var settings = Settings()
    /// The line the menu shows about the server
    private var status = "checking brain"
    private var statusItem: NSStatusItem!
    private var healthTimer: Timer?
    private var journalTimer: Timer?
    private var journal: JournalPanel?
    private var settingsWindow: SettingsWindow?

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
        // A timer set before sleep fires late or not at all, so the next journal is planned again on wake
        NSWorkspace.shared.notificationCenter.addObserver(
            self, selector: #selector(planJournal), name: NSWorkspace.didWakeNotification, object: nil
        )
        planJournal()
        Task { await refresh() }
    }

    /// Asks the sink how it is and sends what waits. The login is read again each time, so a new `brain setup` is picked up
    private func refresh() async {
        do {
            let sink = try settings.sink()
            status = await sink.status()
            await outbox.flush { entry in await sink.deliver(entry) }
        } catch {
            status = "brain: \(error)"
        }
    }

    // MARK: Menu

    public func menuNeedsUpdate(_ menu: NSMenu) {
        menu.removeAllItems()
        menu.addItem(info(status))
        let waiting = outbox.pending().count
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

    @objc private func togglePause() {
        settings.paused.toggle()
        try? settings.save(to: folder)
        planJournal()
    }

    // MARK: Journal

    @objc private func planJournal() {
        journalTimer?.invalidate()
        journalTimer = nil
        guard !settings.paused, let next = nextJournal(settings.schedules, after: Date()) else {
            return
        }
        let timer = Timer(fire: next.at, interval: 0, repeats: false) { [weak self] _ in
            Task { @MainActor in
                self?.openJournal(template: next.schedule.template)
                self?.planJournal()
            }
        }
        RunLoop.main.add(timer, forMode: .common)
        journalTimer = timer
    }

    @objc private func writeNow() {
        openJournal(template: settings.schedules.first?.template ?? Schedule.defaultTemplate)
    }

    private func openJournal(template: String) {
        // An entry the owner is still writing stays, a second popup would cover it
        if let journal, journal.isVisible {
            journal.show()
            return
        }
        let panel = JournalPanel(template: template, opened: Date())
        panel.onSave = { [weak self] text in self?.send(text) }
        panel.onLater = { [weak self] in
            Timer.scheduledTimer(withTimeInterval: 3600, repeats: false) { _ in
                Task { @MainActor in self?.openJournal(template: template) }
            }
        }
        journal = panel
        panel.show()
    }

    /// The entry goes to disk first, so it survives a quit, and to the server when it answers
    private func send(_ text: String) {
        do {
            try outbox.add(Entry(text: text))
        } catch {
            NSAlert(error: error).runModal()
            return
        }
        Task { await refresh() }
    }

    // MARK: Settings

    @objc private func openSettings() {
        if settingsWindow == nil {
            let window = SettingsWindow(settings: settings, status: status)
            window.onSave = { [weak self] changed in
                guard let self else {
                    return
                }
                self.settings = changed
                try? changed.save(to: self.folder)
                self.planJournal()
                Task { await self.refresh() }
            }
            settingsWindow = window
        }
        settingsWindow?.show(settings: settings, status: status)
    }
}
