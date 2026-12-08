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
        // The queue holds what the owner wrote and what was on screen
        try Private.makeFolder(folder)
        let encoder = JSONEncoder()
        encoder.dateEncodingStrategy = .iso8601
        encoder.outputFormatting = [.prettyPrinted]
        try Private.write(try encoder.encode(entry), to: file(entry, in: folder))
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
     * other kind still go. A refused journal entry is set aside with its reason for the owner to
     * read. Refused screen text is deleted: it is never kept anywhere for good
     **/
    @discardableResult
    public func flush(takes: (Kind) -> Bool = { _ in true }, _ send: (Entry) async -> Delivery) async -> Flushed {
        var result = Flushed()
        for entry in pending().filter({ takes($0.kind) }) {
            if result.waiting[entry.kind] != nil {
                result.left += 1
                continue
            }
            switch await send(entry) {
            case .stored:
                try? FileManager.default.removeItem(at: file(entry, in: folder))
                result.stored += 1
            case .refused(let why):
                var kept = entry
                kept.refusal = why
                // The copy in refused/ is written first, so a failure there leaves the entry in the queue
                if entry.kind == .activity || (try? write(kept, in: refusedFolder)) != nil {
                    try? FileManager.default.removeItem(at: file(entry, in: folder))
                }
                result.refused += 1
            case .retry(let why):
                result.waiting[entry.kind] = why
                result.left += 1
            }
        }
        return result
    }
}

/// What a flush did, and for each kind that waits, why
public struct Flushed: Equatable, Sendable {
    public var stored = 0
    public var refused = 0
    public var left = 0
    public var waiting: [Kind: String] = [:]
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

    public func run(outbox: Outbox, sink: Sink) async -> (status: String, again: Bool, waiting: [Kind: String])? {
        if running {
            again = true
            return nil
        }
        running = true
        again = false
        defer { running = false }
        let status = await sink.status()
        let flushed = await outbox.flush(takes: sink.takes) { entry in await sink.deliver(entry) }
        return (status, again, flushed.waiting)
    }
}
