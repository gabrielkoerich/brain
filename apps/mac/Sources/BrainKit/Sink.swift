import Foundation

/// Where entries go. The app hands every entry to one sink and knows nothing else about its destination
public protocol Sink: Sendable {
    /// The line the menu shows about this destination, after asking it
    func status() async -> String
    /// Whether the sink has a place for this kind. One it does not take is never queued for it
    func takes(_ kind: Kind) -> Bool
    func deliver(_ entry: Entry) async -> Delivery
}

/// brain: a journal entry is appended to today's daily note on the server
public struct BrainSink: Sink {
    let client: BrainClient

    public init(client: BrainClient) {
        self.client = client
    }

    public func status() async -> String {
        switch await client.whoami() {
        case .client(let name): return "brain: connected as \(name)"
        case .refused(let status): return "brain: the server does not take this login (\(status)). Run `brain setup`"
        case .away: return "brain: \(client.login.url.host ?? "server") does not answer"
        }
    }

    /// Screen activity waits for the server to accept sessions of a new agent, a change that is not in brain yet
    public func takes(_ kind: Kind) -> Bool {
        kind == .journal
    }

    public func deliver(_ entry: Entry) async -> Delivery {
        // The queue never sends such an entry. Should one arrive, it waits and is not set aside
        guard takes(entry.kind) else {
            return .retry("brain has no place for \(entry.kind.rawValue) entries yet")
        }
        return await client.capture(text: entry.text, key: entry.key)
    }
}

/**
 * A folder of markdown files, such as a folder of an Obsidian vault, for use with no brain server.
 * An entry is a bullet in `<folder>/<YYYY-MM-DD>.md`, in the layout brain gives its own daily notes.
 * The day and the time are local and come from when the entry was written, as Obsidian names its notes
 **/
public struct FolderSink: Sink {
    let folder: URL
    let calendar: Calendar

    public init(folder: URL, calendar: Calendar = .current) {
        self.folder = folder
        self.calendar = calendar
    }

    /// Whether the whole bullet is in the text. A longer entry that starts with the same line goes on with an indented line
    static func holds(_ text: String, bullet: String) -> Bool {
        var from = text.startIndex
        while let found = text.range(of: bullet, range: from..<text.endIndex) {
            if !text[found.upperBound...].hasPrefix("  ") {
                return true
            }
            from = found.upperBound
        }
        return false
    }

    /// An hour of activity is a file of its own in `Activity/`, named by its key. Writing it again replaces it
    private func activity(_ entry: Entry) -> Delivery {
        let dir = folder.appendingPathComponent("Activity")
        do {
            try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
            try entry.text.write(to: dir.appendingPathComponent("\(entry.key).md"), atomically: true, encoding: .utf8)
            return .stored
        } catch {
            return .retry(error.localizedDescription)
        }
    }

    private var exists: Bool {
        var isFolder: ObjCBool = false
        return FileManager.default.fileExists(atPath: folder.path, isDirectory: &isFolder) && isFolder.boolValue
    }

    public func status() async -> String {
        exists ? "writes to \(folder.path)" : "\(folder.path) is not a folder"
    }

    public func takes(_ kind: Kind) -> Bool {
        true
    }

    public func deliver(_ entry: Entry) async -> Delivery {
        // A missing folder may be a disk that is not mounted yet, so the entry waits and no folder is made
        guard exists else {
            return .retry("\(folder.path) is not a folder")
        }
        if entry.kind == .activity {
            return activity(entry)
        }
        let parts = calendar.dateComponents([.year, .month, .day, .hour, .minute], from: entry.created)
        let day = String(format: "%04d-%02d-%02d", parts.year ?? 0, parts.month ?? 0, parts.day ?? 0)
        let time = String(format: "%02d:%02d", parts.hour ?? 0, parts.minute ?? 0)
        let file = folder.appendingPathComponent("\(day).md")

        var failure: Delivery?
        var coordination: NSError?
        // Another writer of the file, such as a notes app or a sync client, waits for this edit and it for theirs
        NSFileCoordinator().coordinate(writingItemAt: file, options: .forMerging, error: &coordination) { url in
            do {
                var text = (try? String(contentsOf: url, encoding: .utf8)) ?? "# \(day)\n"
                let newline = text.contains("\r\n") ? "\r\n" : "\n"
                // Later lines of an entry are indented, so the whole entry stays one bullet
                let body = entry.text.split(separator: "\n", omittingEmptySubsequences: false).joined(separator: "\(newline)  ")
                let bullet = "- \(time) \(body)\(newline)"
                // The file has no place for a key, so an entry sent again after a crash is known by its own text
                if Self.holds(text, bullet: "\(newline)\(bullet)") {
                    return
                }
                if text.utf8.last != 10 {
                    text += newline
                }
                text += "\(newline)\(bullet)"
                try text.write(to: url, atomically: true, encoding: .utf8)
            } catch {
                failure = .retry(error.localizedDescription)
            }
        }
        if let coordination {
            return .retry(coordination.localizedDescription)
        }
        return failure ?? .stored
    }
}
