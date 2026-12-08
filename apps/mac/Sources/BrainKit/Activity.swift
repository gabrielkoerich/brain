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

/// What is never captured. A window is left out by its app or by a word in its title
public struct Exclusions: Codable, Equatable, Sendable {
    /// Bundle ids, matched whole or as a prefix that ends in a dot
    public var bundles: [String]
    /// Words that mark a private window of a browser, matched without case
    public var titleWords: [String]

    public init(bundles: [String] = Exclusions.defaultBundles, titleWords: [String] = Exclusions.defaultTitleWords) {
        self.bundles = bundles
        self.titleWords = titleWords
    }

    /// Password managers, the system's own secret stores and this app
    public static let defaultBundles = [
        "com.gabrielkoerich.brain.app",
        "com.gabrielkoerich.passbox",
        "com.apple.keychainaccess",
        "com.apple.Passwords",
        "com.1password.",
        "com.agilebits.",
        "com.bitwarden.",
        "com.lastpass.",
        "com.dashlane.",
        "org.keepassxc.",
        "com.apple.systempreferences",
    ]

    public static let defaultTitleWords = ["private browsing", "incognito", "inprivate", "private window"]

    public func allows(bundle: String, title: String) -> Bool {
        let bundle = bundle.lowercased()
        for excluded in bundles.map({ $0.lowercased() }) {
            if bundle == excluded || (excluded.hasSuffix(".") && bundle.hasPrefix(excluded)) {
                return false
            }
        }
        let title = title.lowercased()
        return !titleWords.contains { !$0.isEmpty && title.contains($0.lowercased()) }
    }
}

/// When a frame may be read. A pause, a password field with the keyboard and an excluded window each stop it
public func mayCapture(bundle: String, title: String, exclusions: Exclusions, paused: Bool, secureInput: Bool) -> Bool {
    !paused && !secureInput && exclusions.allows(bundle: bundle, title: title)
}

/**
 * The moments of each hour in one file, `<YYYY-MM-DD-HH>.jsonl` in UTC, a line per moment. An hour
 * that is over is rendered to one session and its file removed, so the text stays on disk for an hour
 * at most before it leaves for the sink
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
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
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
            try line.write(to: file, options: .atomic)
        }
    }

    /// The hours that are over, oldest first
    public func finished(now: Date) -> [String] {
        let current = Self.hour(of: now)
        let files = (try? FileManager.default.contentsOfDirectory(at: folder, includingPropertiesForKeys: nil)) ?? []
        return files
            .filter { $0.pathExtension == "jsonl" }
            .map { $0.deletingPathExtension().lastPathComponent }
            .filter { $0 < current }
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

/// The text of a frame as lines worth keeping: trimmed, without the short scraps recognition leaves
func lines(of text: String) -> [String] {
    text.split(whereSeparator: \.isNewline)
        .map { $0.trimmingCharacters(in: .whitespaces) }
        .filter { $0.count >= 3 }
}

/**
 * One hour as a markdown session. Each moment is a heading with its local time, app and window. Under
 * it are only the lines no earlier frame of the hour showed, so a window that stays open adds its new
 * text and never repeats the rest. The whole text is capped, since one busy hour could fill a note
 **/
public func render(hour: String, moments: [Moment], calendar: Calendar = .current, cap: Int = 60_000) -> String? {
    guard let first = moments.first else {
        return nil
    }
    let stamp = { (date: Date) -> String in
        let parts = calendar.dateComponents([.hour, .minute], from: date)
        return String(format: "%02d:%02d", parts.hour ?? 0, parts.minute ?? 0)
    }
    let day = calendar.dateComponents([.year, .month, .day], from: first.at)
    var out = String(format: "# Screen activity %04d-%02d-%02d %@\n", day.year ?? 0, day.month ?? 0, day.day ?? 0, stamp(first.at))
    var seen = Set<String>()
    var last = ""
    for moment in moments {
        let fresh = lines(of: moment.text ?? "").filter { seen.insert($0).inserted }
        let heading = "\(moment.app): \(moment.title)"
        // The same window again with nothing new adds no line
        if heading == last && fresh.isEmpty {
            continue
        }
        last = heading
        out += "\n## \(stamp(moment.at)) \(heading)\n"
        if !fresh.isEmpty {
            out += "\n" + fresh.joined(separator: "\n") + "\n"
        }
        if out.count > cap {
            out += "\n(cut at \(cap) characters)\n"
            break
        }
    }
    return out
}
