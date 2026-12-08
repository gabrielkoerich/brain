import CoreGraphics
import Foundation

/// One look at the screen: which window was in front, and the text read from it when a frame was taken
public struct Moment: Codable, Equatable, Sendable {
    public var at: Date
    public var app: String
    public var bundle: String
    public var title: String
    /// The text recognised in the window. Nil for a line of the timeline with no frame
    public var text: String?

    public init(at: Date, app: String, bundle: String, title: String, text: String? = nil) {
        self.at = at
        self.app = app
        self.bundle = bundle
        self.title = title
        self.text = text
    }
}

/**
 * What is never captured. A window is left out by its app or by a word in its title. The built-in
 * lists always apply, and what the owner adds in `settings.json` comes on top, so a newer build's
 * longer list reaches a Mac that saved its settings with an older one
 **/
public struct Exclusions: Codable, Equatable, Sendable {
    /// Bundle ids the owner added, matched whole or as a prefix that ends in a dot
    public var bundles: [String]
    /// Words in a bundle id the owner added, such as the name of a banking app
    public var bundleWords: [String]
    /// Words in a window title the owner added, matched without case
    public var titleWords: [String]

    public init(bundles: [String] = [], bundleWords: [String] = [], titleWords: [String] = []) {
        self.bundles = bundles
        self.bundleWords = bundleWords
        self.titleWords = titleWords
    }

    public init(from decoder: Decoder) throws {
        // A file that names one list keeps the others empty, and never resets the rest of the settings
        let values = try decoder.container(keyedBy: CodingKeys.self)
        bundles = try values.decodeIfPresent([String].self, forKey: .bundles) ?? []
        bundleWords = try values.decodeIfPresent([String].self, forKey: .bundleWords) ?? []
        titleWords = try values.decodeIfPresent([String].self, forKey: .titleWords) ?? []
    }

    /// This app, the system's own secret and login windows, and System Settings
    static let builtInBundles = [
        "com.gabrielkoerich.brain.app",
        "com.gabrielkoerich.passbox",
        "com.apple.keychainaccess",
        "com.apple.passwords",
        "com.apple.securityagent",
        "com.apple.loginwindow",
        "com.apple.screensaver.engine",
        "com.apple.systempreferences",
    ]

    /// Password managers by a word of their bundle id, which also takes an id with a team prefix
    static let builtInBundleWords = [
        "1password", "agilebits", "bitwarden", "lastpass", "dashlane", "keepass", "enpass",
        "strongbox", "keeper", "proton.pass", "protonpass", "nordpass", "roboform", "passbox",
    ]

    /// How browsers mark a private window in its title, in the languages checked so far
    static let builtInTitleWords = [
        "private browsing", "incognito", "inprivate", "private window", "(private)", "private with tor",
        "navegação anônima", "navegação anónima", "navegação privativa", "navegação privada", "janela anônima",
        "incógnito", "navegación privada", "ventana privada",
        "privater modus", "privates fenster", "inkognito",
        "navigation privée", "fenêtre privée",
        "navigazione anonima", "finestra anonima", "in incognito",
    ]

    public func allows(bundle: String, title: String) -> Bool {
        let bundle = bundle.lowercased()
        // An app with no bundle id cannot be checked against any list
        if bundle.isEmpty {
            return false
        }
        for excluded in (Self.builtInBundles + bundles).map({ $0.lowercased() }) {
            if bundle == excluded || (excluded.hasSuffix(".") && bundle.hasPrefix(excluded)) {
                return false
            }
        }
        if (Self.builtInBundleWords + bundleWords).contains(where: { !$0.isEmpty && bundle.contains($0.lowercased()) }) {
            return false
        }
        let title = title.lowercased()
        return !(Self.builtInTitleWords + titleWords).contains { !$0.isEmpty && title.contains($0.lowercased()) }
    }
}

/// The window in front, as far as the system tells without a frame
public struct FrontWindow: Equatable, Sendable {
    public var pid: Int32
    public var app: String
    public var bundle: String
    public var title: String

    public init(pid: Int32, app: String, bundle: String, title: String) {
        self.pid = pid
        self.app = app
        self.bundle = bundle
        self.title = title
    }
}

/// What the system says right now, read once per decision
public struct ScreenState: Equatable, Sendable {
    public var front: FrontWindow?
    /// A password field has the keyboard, in any app
    public var secureInput: Bool
    /// The screen is locked, or this user's session is not the one on the display
    public var locked: Bool
    public var canReadTitles: Bool
    public var canReadFrames: Bool
    /// Seconds since the owner last touched the keyboard or the mouse
    public var idleSeconds: Double

    public init(front: FrontWindow?, secureInput: Bool, locked: Bool, canReadTitles: Bool, canReadFrames: Bool, idleSeconds: Double) {
        self.front = front
        self.secureInput = secureInput
        self.locked = locked
        self.canReadTitles = canReadTitles
        self.canReadFrames = canReadFrames
        self.idleSeconds = idleSeconds
    }
}

/**
 * Every decision of the watcher, with no call to the system, so each rule has a test. The watcher
 * reads a `ScreenState`, asks here, and does what the answer says
 **/
public struct CapturePolicy: Equatable, Sendable {
    public var exclusions: Exclusions
    public var paused: Bool
    /// Whether the owner has screen activity on. Off answers no to everything
    public var running: Bool
    /// The least time between two frames of one window, in seconds
    public var frameSeconds: Double
    /// With no key or mouse for this long the screen is not changing because of the owner
    public var idleLimit: Double = 120
    /// The least time between any two frames, whatever window they are of
    public var minimumGap: Double = 10

    public init(exclusions: Exclusions, paused: Bool, running: Bool, frameSeconds: Double) {
        self.exclusions = exclusions
        self.paused = paused
        self.running = running
        self.frameSeconds = frameSeconds
    }

    /// The window that may be captured now, or nil. Nil also means no line of the timeline
    public func window(_ state: ScreenState) -> FrontWindow? {
        guard running, !paused, !state.secureInput, !state.locked, let front = state.front,
              exclusions.allows(bundle: front.bundle, title: front.title) else {
            return nil
        }
        return front
    }

    public enum Step: Equatable, Sendable {
        /// Nothing may be captured: forget the last window
        case forget
        case nothing
        /// A new window: write its line, and read a frame once it has stayed in front
        case line(FrontWindow)
        /// The same window as before, and a frame is due
        case frame(FrontWindow)
    }

    /**
     * What a look at the screen leads to, given the window of the last look, whether a frame of it
     * was tried yet, and the time since the last frame of any window. A window with no frame yet
     * gets one as soon as the gap allows, so a quick switch of windows does not cost it its text
     **/
    public func step(_ state: ScreenState, last: FrontWindow?, framed: Bool, sinceLastFrame: Double) -> Step {
        guard let front = window(state) else {
            return .forget
        }
        if front != last {
            return .line(front)
        }
        let due = sinceLastFrame >= (framed ? frameSeconds : minimumGap)
        return due && state.idleSeconds < idleLimit ? .frame(front) : .nothing
    }

    /**
     * Whether a frame of `target` may be read now. It needs both permissions and a title, since a
     * window with no title cannot be told from a private one, and the window must still be in front
     **/
    public func mayRead(_ state: ScreenState, target: FrontWindow, sinceLastFrame: Double, load: Verdict) -> Bool {
        state.canReadFrames && state.canReadTitles && !target.title.isEmpty
            && window(state) == target
            && state.idleSeconds < idleLimit
            && sinceLastFrame >= minimumGap
            && load == .run
    }

    /// Whether the text of a frame may be kept: the owner may have moved on, paused or turned capture off while it was read
    public func mayKeep(_ state: ScreenState, target: FrontWindow, text: String?, lastText: String) -> Bool {
        guard let text, !text.isEmpty, text != lastText else {
            return false
        }
        return window(state) == target
    }
}

/// One on-screen window of an app, as the window server lists it
public struct WindowShape: Equatable, Sendable {
    public var title: String
    public var frame: CGRect

    public init(title: String, frame: CGRect) {
        self.title = title
        self.frame = frame
    }
}

/**
 * The index of the one window to read among an app's on-screen windows, or nil when it cannot be
 * told apart. A title inside another title is no match, since that could be another window. The
 * window is the one with the size Accessibility gave for the window in front, and with its
 * position or its exact title. With no size from Accessibility, only an exact title counts. Two
 * candidates mean no frame, and the window's own title must pass `allows` too
 **/
public func pickWindow(_ windows: [WindowShape], title: String, frame: CGRect?, allows: (String) -> Bool) -> Int? {
    guard !title.isEmpty, allows(title) else {
        return nil
    }
    let near = { (a: CGFloat, b: CGFloat) in abs(a - b) <= 2 }
    let matches = windows.indices.filter { index in
        let window = windows[index]
        guard let frame else {
            return window.title == title
        }
        let sameSize = near(window.frame.width, frame.width) && near(window.frame.height, frame.height)
        let samePlace = near(window.frame.minX, frame.minX) && near(window.frame.minY, frame.minY)
        return sameSize && (samePlace || window.title == title)
    }
    guard matches.count == 1, allows(windows[matches[0]].title) else {
        return nil
    }
    return matches[0]
}

/**
 * The moments of each hour in one file, `<YYYY-MM-DD-HH>.jsonl` in UTC, a line per moment. The
 * files are private to the user and left out of backups. An hour is rendered and removed when it is
 * over, when capture is turned off, or when the app quits
 **/
public struct ActivityStore: Sendable {
    public let folder: URL

    public init(folder: URL) {
        self.folder = folder
    }

    static func hour(of date: Date) -> String {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = TimeZone(identifier: "UTC")!
        let parts = calendar.dateComponents([.year, .month, .day, .hour], from: date)
        return String(format: "%04d-%02d-%02d-%02d", parts.year ?? 0, parts.month ?? 0, parts.day ?? 0, parts.hour ?? 0)
    }

    private func file(_ hour: String) -> URL {
        folder.appendingPathComponent("\(hour).jsonl")
    }

    public func add(_ moment: Moment) throws {
        try Private.makeFolder(folder)
        let encoder = JSONEncoder()
        encoder.dateEncodingStrategy = .iso8601
        var line = try encoder.encode(moment)
        line.append(10)
        let file = file(Self.hour(of: moment.at))
        if let handle = try? FileHandle(forWritingTo: file) {
            defer { try? handle.close() }
            try handle.seekToEnd()
            try handle.write(contentsOf: line)
        } else {
            try Private.write(line, to: file)
        }
    }

    /// Every hour with a file, oldest first. `before` keeps only the hours that are over at that time
    public func hours(before now: Date? = nil) -> [String] {
        let current = now.map(Self.hour(of:))
        let files = (try? FileManager.default.contentsOfDirectory(at: folder, includingPropertiesForKeys: nil)) ?? []
        return files
            .filter { $0.pathExtension == "jsonl" }
            .map { $0.deletingPathExtension().lastPathComponent }
            .filter { hour in current.map { hour < $0 } ?? true }
            .sorted()
    }

    /// A line that does not parse is skipped, so one bad write never hides the hour
    public func moments(of hour: String) -> [Moment] {
        let decoder = JSONDecoder()
        decoder.dateDecodingStrategy = .iso8601
        guard let text = try? String(contentsOf: file(hour), encoding: .utf8) else {
            return []
        }
        return text.split(separator: "\n").compactMap { try? decoder.decode(Moment.self, from: Data($0.utf8)) }
    }

    public func remove(_ hour: String) {
        try? FileManager.default.removeItem(at: file(hour))
    }
}

/// Files that hold what was on screen: readable by the user alone, and never in a backup
enum Private {
    static func makeFolder(_ folder: URL) throws {
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
        var folder = folder
        var values = URLResourceValues()
        values.isExcludedFromBackup = true
        try? folder.setResourceValues(values)
    }

    static func write(_ data: Data, to file: URL) throws {
        try data.write(to: file, options: .atomic)
        try? FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: file.path)
    }
}

/// The text of a frame as lines worth keeping: trimmed, and without what is no word
func lines(of text: String) -> [String] {
    text.split(whereSeparator: \.isNewline)
        .map { $0.trimmingCharacters(in: .whitespaces) }
        .filter { $0.count >= 2 }
}

/// One line with no line break or control character, as a heading needs
func oneLine(_ text: String) -> String {
    String(text.map { $0.isNewline || $0.unicodeScalars.contains(where: { $0.properties.generalCategory == .control }) ? " " : $0 })
        .trimmingCharacters(in: .whitespaces)
}

/**
 * The moments of one stretch of capture as a markdown session. Each moment is a heading with its
 * local time, app and window. Under it, in a fenced block so no line is read as a heading, a link
 * or a tag, are only the lines that window had not shown before. The text is cut at `cap`
 **/
public func render(moments: [Moment], calendar: Calendar = .current, cap: Int = 60_000) -> String? {
    guard let first = moments.first else {
        return nil
    }
    let stamp = { (date: Date) -> String in
        let parts = calendar.dateComponents([.hour, .minute], from: date)
        return String(format: "%02d:%02d", parts.hour ?? 0, parts.minute ?? 0)
    }
    let day = calendar.dateComponents([.year, .month, .day], from: first.at)
    var out = String(format: "# Screen activity %04d-%02d-%02d %@\n", day.year ?? 0, day.month ?? 0, day.day ?? 0, stamp(first.at))
    let cut = "\n(cut at \(cap) characters)\n"
    // What each window showed already, so the same total in two windows is kept in both
    var seen: [String: Set<String>] = [:]
    var last = ""
    for moment in moments {
        let heading = "\(oneLine(moment.app)): \(oneLine(moment.title))"
        let fresh = lines(of: moment.text ?? "").filter { seen[heading, default: []].insert($0).inserted }
        // The same window again with nothing new adds no line
        if heading == last && fresh.isEmpty {
            continue
        }
        last = heading
        var block = "\n## \(stamp(moment.at)) \(heading)\n"
        if !fresh.isEmpty {
            // A fence longer than any run of tildes in the text
            let fence = String(repeating: "~", count: max(3, (fresh.map { run(of: "~", in: $0) }.max() ?? 0) + 1))
            block += "\n\(fence)text\n" + fresh.joined(separator: "\n") + "\n\(fence)\n"
        }
        if out.count + block.count > cap {
            // The heading always goes in. Of the text, as many lines as still fit
            out += "\n## \(stamp(moment.at)) \(heading)\n"
            var kept: [String] = []
            var room = cap - out.count - cut.count - 16
            for line in fresh where line.count + 1 <= room {
                kept.append(line)
                room -= line.count + 1
            }
            if !kept.isEmpty {
                let fence = String(repeating: "~", count: max(3, (kept.map { run(of: "~", in: $0) }.max() ?? 0) + 1))
                out += "\n\(fence)text\n" + kept.joined(separator: "\n") + "\n\(fence)\n"
            }
            return out + cut
        }
        out += block
    }
    return out
}

private func run(of character: Character, in text: String) -> Int {
    var longest = 0
    var current = 0
    for c in text {
        current = c == character ? current + 1 : 0
        longest = max(longest, current)
    }
    return longest
}

/// The id of one stretch of capture: this Mac, the UTC hour, and the minute and second it began.
/// Two Macs never share one, and neither do two stretches of one hour
public func activityKey(host: String, hour: String, first: Date) -> String {
    var calendar = Calendar(identifier: .gregorian)
    calendar.timeZone = TimeZone(identifier: "UTC")!
    let parts = calendar.dateComponents([.minute, .second], from: first)
    let slug = String(host.lowercased().map { $0.isASCII && ($0.isLetter || $0.isNumber) ? $0 : "-" })
        .split(separator: "-").joined(separator: "-")
    return String(format: "screen-%@-%@-%02d%02d", slug.isEmpty ? "mac" : String(slug.prefix(24)), hour, parts.minute ?? 0, parts.second ?? 0)
}
