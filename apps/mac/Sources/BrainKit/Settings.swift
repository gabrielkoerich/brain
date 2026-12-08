import Foundation

/// What the owner chose, kept as JSON in Application Support
public struct Settings: Codable, Equatable, Sendable {
    public var schedules: [Schedule] = [Schedule(id: "21:30", hour: 21, minute: 30)]
    public var limits = Limits()
    public var paused = false
    /// A folder of markdown files that takes the entries in place of brain. Nil sends them to brain
    public var folder: String?
    /// Screen activity is off until the owner turns it on
    public var activity = false
    public var exclusions = Exclusions()
    /// The least time between two frames of the same window, in seconds
    public var frameSeconds: Double = 60

    public init() {}

    public init(from decoder: Decoder) throws {
        // A file from an older build lacks the newer keys, which then keep their defaults
        let values = try decoder.container(keyedBy: CodingKeys.self)
        schedules = try values.decodeIfPresent([Schedule].self, forKey: .schedules) ?? schedules
        limits = try values.decodeIfPresent(Limits.self, forKey: .limits) ?? limits
        paused = try values.decodeIfPresent(Bool.self, forKey: .paused) ?? paused
        folder = try values.decodeIfPresent(String.self, forKey: .folder)
        activity = try values.decodeIfPresent(Bool.self, forKey: .activity) ?? activity
        exclusions = try values.decodeIfPresent(Exclusions.self, forKey: .exclusions) ?? exclusions
        frameSeconds = try values.decodeIfPresent(Double.self, forKey: .frameSeconds) ?? frameSeconds
    }

    /// The sink the owner chose. With no folder set it is brain, which needs the login `brain setup` saves
    public func sink(environment: [String: String] = ProcessInfo.processInfo.environment) throws -> Sink {
        if let folder = folder?.trimmingCharacters(in: .whitespaces), !folder.isEmpty {
            return FolderSink(folder: URL(fileURLWithPath: NSString(string: folder).expandingTildeInPath))
        }
        return BrainSink(client: BrainClient(login: try Login.load(environment: environment)))
    }

    public static func folder(home: URL = FileManager.default.homeDirectoryForCurrentUser) -> URL {
        home.appendingPathComponent("Library/Application Support/brain-app")
    }

    public static func load(from folder: URL) -> Settings {
        let file = folder.appendingPathComponent("settings.json")
        guard let data = try? Data(contentsOf: file), let settings = try? JSONDecoder().decode(Settings.self, from: data) else {
            return Settings()
        }
        return settings
    }

    public func save(to folder: URL) throws {
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        try encoder.encode(self).write(to: folder.appendingPathComponent("settings.json"), options: .atomic)
    }
}

/// What the settings window edits, and nothing else. Pause and screen activity are set from the
/// menu, so a window opened before they changed can never write the old values back
public struct SettingsEdit: Equatable, Sendable {
    public var schedules: [Schedule]
    public var maxLoadPerCore: Double
    public var runOnBattery: Bool
    public var folder: String?

    public init(schedules: [Schedule], maxLoadPerCore: Double, runOnBattery: Bool, folder: String?) {
        self.schedules = schedules
        self.maxLoadPerCore = maxLoadPerCore
        self.runOnBattery = runOnBattery
        self.folder = folder
    }

    public func apply(to settings: inout Settings) {
        settings.schedules = schedules
        settings.limits.maxLoadPerCore = maxLoadPerCore
        settings.limits.runOnBattery = runOnBattery
        settings.folder = folder
    }
}
