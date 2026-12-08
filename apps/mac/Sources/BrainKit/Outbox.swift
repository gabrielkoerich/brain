import Foundation

/// What an entry is, which decides where a sink puts it
public enum Kind: String, Codable, Sendable, Hashable {
    /// What the owner wrote in the journal window, a bullet of the daily note
    case journal
    /// One hour of screen activity, a session of its own
    case activity
}

/// One text waiting to reach its destination
public struct Entry: Codable, Equatable, Sendable {
    public var key: String
    public var kind: Kind
    public var text: String
    public var created: Date
    /// Why the server refused it, set when the entry moves to `refused/`
    public var refusal: String?

    public init(key: String = UUID().uuidString, kind: Kind = .journal, text: String, created: Date = Date(), refusal: String? = nil) {
        self.key = key
        self.kind = kind
        self.text = text
        self.created = created
        self.refusal = refusal
    }

    public init(from decoder: Decoder) throws {
        let values = try decoder.container(keyedBy: CodingKeys.self)
        key = try values.decode(String.self, forKey: .key)
        // A file written before entries had a kind is a journal entry
        kind = try values.decodeIfPresent(Kind.self, forKey: .kind) ?? .journal
        text = try values.decode(String.self, forKey: .text)
        created = try values.decode(Date.self, forKey: .created)
        refusal = try values.decodeIfPresent(String.self, forKey: .refusal)
    }
}

/**
 * Entries on disk until the server has them, one JSON file each, so a quit or a crash loses nothing.
 * An entry the server refuses moves to `refused/`, where the owner can read it, and never blocks the rest
 **/
public struct Outbox: Sendable {
    public let folder: URL

    public init(folder: URL) {
        self.folder = folder
    }

    public var refusedFolder: URL { folder.appendingPathComponent("refused") }

    private func file(_ entry: Entry, in folder: URL) -> URL {
        folder.appendingPathComponent("\(entry.key).json")
    }

    public func add(_ entry: Entry) throws {
        try write(entry, in: folder)
    }

    private func write(_ entry: Entry, in folder: URL) throws {
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        let encoder = JSONEncoder()
        encoder.dateEncodingStrategy = .iso8601
        encoder.outputFormatting = [.prettyPrinted]
        try encoder.encode(entry).write(to: file(entry, in: folder), options: .atomic)
    }

    /// Oldest first
    public func pending() -> [Entry] {
        entries(in: folder)
    }

    /// What the server would not take, oldest first, each with its reason
    public func refused() -> [Entry] {
        entries(in: refusedFolder)
    }

    private func entries(in folder: URL) -> [Entry] {
        let decoder = JSONDecoder()
        decoder.dateDecodingStrategy = .iso8601
        let files = (try? FileManager.default.contentsOfDirectory(at: folder, includingPropertiesForKeys: nil)) ?? []
        return files
            .filter { $0.pathExtension == "json" }
            .compactMap { try? decoder.decode(Entry.self, from: Data(contentsOf: $0)) }
            .sorted { ($0.created, $0.key) < ($1.created, $1.key) }
    }

    /// Removes the queued entries of one kind that are older than `date`, so captured text never stays for good
    public func drop(_ kind: Kind, olderThan date: Date) {
        for entry in pending() where entry.kind == kind && entry.created < date {
            try? FileManager.default.removeItem(at: file(entry, in: folder))
        }
    }

    /**
     * Sends every entry the destination takes, oldest first. An entry worth a retry stops the rest
     * of its own kind, since the server is then away or not set up for that kind, and entries of the
     * other kind still go: an hour of screen text the server does not take never holds a journal
     * entry back. An entry of a kind the destination has no place for stays untouched
     **/
    @discardableResult
    public func flush(takes: (Kind) -> Bool = { _ in true }, _ send: (Entry) async -> Delivery) async -> (stored: Int, refused: Int, left: Int) {
        var stored = 0
        var refusedCount = 0
        var left = 0
        var stopped = Set<Kind>()
        for entry in pending().filter({ takes($0.kind) }) {
            if stopped.contains(entry.kind) {
                left += 1
                continue
            }
            switch await send(entry) {
            case .stored:
                try? FileManager.default.removeItem(at: file(entry, in: folder))
                stored += 1
            case .refused(let why):
                var kept = entry
                kept.refusal = why
                // The copy in refused/ is written first, so a failure there leaves the entry in the queue
                if (try? write(kept, in: refusedFolder)) != nil {
                    try? FileManager.default.removeItem(at: file(entry, in: folder))
                }
                refusedCount += 1
            case .retry:
                stopped.insert(entry.kind)
                left += 1
            }
        }
        return (stored, refusedCount, left)
    }
}

/**
 * Runs one flush at a time. A timer, a Save and a change of settings each ask for a flush, and two at
 * once would send the same entry twice. A call that arrives while one runs returns nil, and the one
 * that runs then reports `again`, so its caller goes round once more with the sink of that moment
 **/
public actor Courier {
    private var running = false
    private var again = false

    public init() {}

    public func run(outbox: Outbox, sink: Sink) async -> (status: String, again: Bool)? {
        if running {
            again = true
            return nil
        }
        running = true
        again = false
        defer { running = false }
        let status = await sink.status()
        // Screen text that no destination took in a week is dropped
        outbox.drop(.activity, olderThan: Date().addingTimeInterval(-7 * 86_400))
        await outbox.flush(takes: sink.takes) { entry in await sink.deliver(entry) }
        return (status, again)
    }
}
