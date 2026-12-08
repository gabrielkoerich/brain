import AppKit
import BrainKit

/**
 * Keeps the timeline and the text of the screen while it is on. A line is written when the window
 * in front changes. A frame is read a few seconds after a change, once the window is still, and
 * then at most every `frameSeconds` while the owner keeps working in it. Nothing is read in an
 * excluded window, while a password field has the keyboard, or when the resource rule says wait
 **/
@MainActor
final class ActivityWatcher {
    /// How long a window must be in front before its first frame
    private static let settle = 4.0
    /// With no key or mouse for this long the screen is not changing because of the owner
    private static let idle = 120.0
    /// An hour no sink took in this many days is dropped, so text never piles up on disk
    private static let keepDays = 7.0

    let store: ActivityStore
    var settings: () -> Settings
    /// Hands one finished hour over. False keeps the hour for the next try
    var deliver: (Entry) -> Bool

    private var timer: Timer?
    private var settleTimer: Timer?
    private var last: FrontWindow?
    private var lastFrame = Date.distantPast
    private var lastText = ""
    private var reading = false
    private var lastBatch = Date.distantPast

    init(store: ActivityStore, settings: @escaping () -> Settings, deliver: @escaping (Entry) -> Bool) {
        self.store = store
        self.settings = settings
        self.deliver = deliver
    }

    func start() {
        guard timer == nil else {
            return
        }
        NSWorkspace.shared.notificationCenter.addObserver(
            self, selector: #selector(look), name: NSWorkspace.didActivateApplicationNotification, object: nil
        )
        // A change of window inside one app sends no notification, so the title is looked at on a slow tick
        let timer = Timer.scheduledTimer(withTimeInterval: 15, repeats: true) { [weak self] _ in
            Task { @MainActor in self?.look() }
        }
        timer.tolerance = 5
        self.timer = timer
        look()
    }

    func stop() {
        NSWorkspace.shared.notificationCenter.removeObserver(self, name: NSWorkspace.didActivateApplicationNotification, object: nil)
        timer?.invalidate()
        timer = nil
        settleTimer?.invalidate()
        settleTimer = nil
        last = nil
    }

    private func allowed(_ window: FrontWindow) -> Bool {
        let settings = settings()
        return mayCapture(
            bundle: window.bundle, title: window.title, exclusions: settings.exclusions,
            paused: settings.paused, secureInput: Screen.secureInput
        )
    }

    @objc private func look() {
        handOver()
        guard let window = Screen.front(), allowed(window) else {
            // An excluded window leaves no line, not even its name
            last = nil
            settleTimer?.invalidate()
            return
        }
        if window != last {
            last = window
            lastText = ""
            try? store.add(Moment(at: Date(), app: window.app, bundle: window.bundle, title: window.title))
            settleTimer?.invalidate()
            settleTimer = Timer.scheduledTimer(withTimeInterval: Self.settle, repeats: false) { [weak self] _ in
                Task { @MainActor in await self?.read() }
            }
            return
        }
        if Screen.idleSeconds < Self.idle, Date().timeIntervalSince(lastFrame) >= settings().frameSeconds {
            Task { await read() }
        }
    }

    /// Reads one frame of the window in front, and keeps its text when it is new
    private func read() async {
        // With no title a private window cannot be told from another, so no frame is read without Accessibility
        guard !reading, Screen.canReadFrames, Screen.canReadTitles, let window = last, !window.title.isEmpty,
              window == Screen.front(), allowed(window) else {
            return
        }
        let settings = settings()
        guard mayRun(load: .now(), limits: settings.limits, paused: settings.paused) == .run else {
            return
        }
        reading = true
        defer { reading = false }
        lastFrame = Date()
        let (pid, bundle, title, exclusions) = (window.pid, window.bundle, window.title, settings.exclusions)
        let text = await Task.detached(priority: .utility) {
            await FrameReader.text(of: pid, title: title) { exclusions.allows(bundle: bundle, title: $0) }
        }.value
        // The owner may have moved on while the frame was read, to a window that must not be kept
        guard let text, text != lastText, window == Screen.front(), allowed(window) else {
            return
        }
        lastText = text
        try? store.add(Moment(at: Date(), app: window.app, bundle: window.bundle, title: window.title, text: text))
    }

    /// Renders each hour that is over and hands it to the sink, at most every few minutes
    private func handOver() {
        let now = Date()
        guard now.timeIntervalSince(lastBatch) > 300 else {
            return
        }
        lastBatch = now
        for hour in store.finished(now: now) {
            let moments = store.moments(of: hour)
            guard let text = render(hour: hour, moments: moments), let first = moments.first else {
                store.remove(hour)
                continue
            }
            if deliver(Entry(key: "activity-\(hour)", kind: .activity, text: text, created: first.at)) {
                store.remove(hour)
            } else if now.timeIntervalSince(first.at) > Self.keepDays * 86_400 {
                store.remove(hour)
            }
        }
    }
}
