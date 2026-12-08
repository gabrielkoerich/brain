import AppKit
import BrainKit

/**
 * Keeps the timeline and the text of the screen while it is on. It reads the state of the screen,
 * asks `CapturePolicy` what that allows, and does that: a line when the window in front changes, a
 * frame once that window has stayed in front, and then one at most every `frameSeconds`. Stopping it
 * hands over what it holds, so no screen text stays on disk after capture is turned off
 **/
@MainActor
final class ActivityWatcher {
    /// How long a window must be in front before its first frame
    private static let settle = 4.0
    /// An hour no destination took in this many days is dropped
    private static let keepDays = 7.0

    let store: ActivityStore
    var settings: () -> Settings
    /// Queues one stretch of capture. False when the destination has no place for it
    var deliver: (Entry) -> Bool

    private var timer: Timer?
    private var settleTimer: Timer?
    private var last: FrontWindow?
    private var lastFrame = Date.distantPast
    private var lastText = ""
    /// Whether a frame of the window in front was tried since it came to the front
    private var framed = false
    private var reading = false
    private var lastBatch = Date.distantPast
    private(set) var running = false

    init(store: ActivityStore, settings: @escaping () -> Settings, deliver: @escaping (Entry) -> Bool) {
        self.store = store
        self.settings = settings
        self.deliver = deliver
    }

    private var policy: CapturePolicy {
        let settings = settings()
        return CapturePolicy(
            exclusions: settings.exclusions, paused: settings.paused, running: running, frameSeconds: settings.frameSeconds
        )
    }

    func start() {
        guard !running else {
            return
        }
        running = true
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

    /// Stops capture and hands over everything captured so far, the hour in progress included
    func stop() {
        guard running else {
            return
        }
        running = false
        NSWorkspace.shared.notificationCenter.removeObserver(self, name: NSWorkspace.didActivateApplicationNotification, object: nil)
        timer?.invalidate()
        timer = nil
        settleTimer?.invalidate()
        settleTimer = nil
        last = nil
        handOver(all: true)
    }

    @objc private func look() {
        guard running else {
            return
        }
        handOver(all: false)
        switch policy.step(Screen.state(), last: last, framed: framed, sinceLastFrame: Date().timeIntervalSince(lastFrame)) {
        case .forget:
            // An excluded window leaves no line, not even its name
            last = nil
            settleTimer?.invalidate()
        case .nothing:
            break
        case .line(let window):
            last = window
            lastText = ""
            framed = false
            try? store.add(Moment(at: Date(), app: window.app, bundle: window.bundle, title: Redactor.redact(window.title).text))
            settleTimer?.invalidate()
            settleTimer = Timer.scheduledTimer(withTimeInterval: Self.settle, repeats: false) { [weak self] _ in
                Task { @MainActor in await self?.read(window) }
            }
        case .frame(let window):
            Task { await read(window) }
        }
    }

    /// Reads one frame of `window`, and keeps its text when the policy still allows it after the read
    private func read(_ window: FrontWindow) async {
        let settings = settings()
        let load = mayRun(load: .now(), limits: settings.limits, paused: settings.paused)
        let since = Date().timeIntervalSince(lastFrame)
        guard !reading, policy.mayRead(Screen.state(), target: window, sinceLastFrame: since, load: load) else {
            return
        }
        reading = true
        defer { reading = false }
        lastFrame = Date()
        if window == last {
            framed = true
        }
        let (pid, bundle, title, exclusions) = (window.pid, window.bundle, window.title, settings.exclusions)
        // Read now, while the checked window is still the one in front
        let frame = Screen.focusedFrame(of: pid)
        let text = await Task.detached(priority: .utility) {
            await FrameReader.text(of: pid, title: title, frame: frame) { exclusions.allows(bundle: bundle, title: $0) }
        }.value
        // The policy is asked again with the state of now: the owner may have moved on, paused or turned capture off
        guard policy.mayKeep(Screen.state(), target: window, text: text, lastText: lastText), let text else {
            return
        }
        lastText = text
        try? store.add(Moment(
            at: Date(), app: window.app, bundle: window.bundle,
            title: Redactor.redact(window.title).text, text: Redactor.redact(text).text
        ))
    }

    /// Hands over what a crash or a kill left in the store while capture is off. A stop does this by
    /// itself, and the app calls it once at start
    func handOverLeftovers() {
        if !running {
            handOver(all: true)
        }
    }

    /// Drops the hours that are too old, also while capture is off. The app calls it on its own timer
    func expire(now: Date = Date()) {
        for hour in store.hours() {
            if let first = store.moments(of: hour).first, now.timeIntervalSince(first.at) > Self.keepDays * 86_400 {
                store.remove(hour)
            }
        }
    }

    /**
     * Renders each stretch of capture and queues it. With `all` the hour in progress goes too, and
     * what the destination has no place for is deleted, since capture is ending. Otherwise only the
     * hours that are over go, at most every few minutes, and an hour nobody takes waits
     **/
    private func handOver(all: Bool) {
        let now = Date()
        guard all || now.timeIntervalSince(lastBatch) > 300 else {
            return
        }
        lastBatch = now
        let host = Host.current().localizedName ?? "mac"
        for hour in store.hours(before: all ? nil : now) {
            let moments = store.moments(of: hour)
            guard let text = render(moments: moments), let first = moments.first else {
                store.remove(hour)
                continue
            }
            let entry = Entry(key: activityKey(host: host, hour: hour, first: first.at), kind: .activity, text: text, created: first.at)
            if deliver(entry) || all {
                store.remove(hour)
            }
        }
        expire(now: now)
    }
}
