import Foundation

/// Where entries go. The app hands every entry to one sink and knows nothing else about its destination
public protocol Sink: Sendable {
    /// The line the menu shows about this destination, after asking it
    func status() async -> String
    func deliver(_ entry: Entry) async -> Delivery
}

/// brain: a journal entry is appended to today's daily note on the server
public struct BrainSink: Sink {
    let client: BrainClient

    public init(client: BrainClient) {
        self.client = client
    }

    public func status() async -> String {
        if let name = await client.whoami() {
            return "brain: connected as \(name)"
        }
        return "brain: \(client.login.url.host ?? "server") does not answer"
    }

    public func deliver(_ entry: Entry) async -> Delivery {
        await client.capture(text: entry.text, key: entry.key)
    }
}

/**
 * A folder of markdown files, such as a folder of an Obsidian vault, for use with no brain server.
 * An entry is a bullet in `<folder>/<YYYY-MM-DD>.md`, in the layout brain gives its own daily notes.
 * The day and the time are local, as Obsidian names its daily notes
 **/
public struct FolderSink: Sink {
    let folder: URL
    let calendar: Calendar

    public init(folder: URL, calendar: Calendar = .current) {
        self.folder = folder
        self.calendar = calendar
    }

    private var exists: Bool {
        var isFolder: ObjCBool = false
        return FileManager.default.fileExists(atPath: folder.path, isDirectory: &isFolder) && isFolder.boolValue
    }

    public func status() async -> String {
        exists ? "writes to \(folder.path)" : "\(folder.path) is not a folder"
    }

    public func deliver(_ entry: Entry) async -> Delivery {
        // A missing folder may be a disk that is not mounted yet, so the entry waits and no folder is made
        guard exists else {
            return .retry("\(folder.path) is not a folder")
        }
        let parts = calendar.dateComponents([.year, .month, .day, .hour, .minute], from: entry.created)
        let day = String(format: "%04d-%02d-%02d", parts.year ?? 0, parts.month ?? 0, parts.day ?? 0)
        let time = String(format: "%02d:%02d", parts.hour ?? 0, parts.minute ?? 0)
        let file = folder.appendingPathComponent("\(day).md")
        // Later lines of an entry are indented, so the whole entry stays one bullet
        let body = entry.text.split(separator: "\n", omittingEmptySubsequences: false).joined(separator: "\n  ")
        do {
            var text = (try? String(contentsOf: file, encoding: .utf8)) ?? "# \(day)\n"
            if !text.hasSuffix("\n") {
                text += "\n"
            }
            text += "\n- \(time) \(body)\n"
            try text.write(to: file, atomically: true, encoding: .utf8)
            return .stored
        } catch {
            return .retry(error.localizedDescription)
        }
    }
}
