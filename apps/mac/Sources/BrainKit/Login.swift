import Foundation

/// The login `brain setup` saves in `~/.config/brain`, a TOML file with `url` and `token`
public struct Login: Equatable, Sendable {
    public var url: URL
    public var token: String?

    public init(url: URL, token: String?) {
        self.url = url
        self.token = token
    }

    public enum Failure: Error, Equatable, CustomStringConvertible {
        case missing(String)
        case readableByOthers(String)
        case noURL

        public var description: String {
            switch self {
            case .missing(let path): return "no login at \(path). Run `brain setup`"
            case .readableByOthers(let path): return "\(path) is readable by others. Run: chmod 600 \(path)"
            case .noURL: return "the login has no server URL. Run `brain setup`"
            }
        }
    }

    public static func path(environment: [String: String]) -> String {
        let base: String
        if let dir = environment["XDG_CONFIG_HOME"], !dir.isEmpty {
            base = dir
        } else {
            base = (environment["HOME"] ?? NSHomeDirectory()) + "/.config"
        }
        return base + "/brain/credentials"
    }

    /// `BRAIN_URL` and `BRAIN_TOKEN` win over the file, as in the CLI. A file others can read is refused
    public static func load(environment: [String: String] = ProcessInfo.processInfo.environment) throws -> Login {
        var url = clean(environment["BRAIN_URL"])
        var token = clean(environment["BRAIN_TOKEN"])
        if url == nil || token == nil {
            let path = self.path(environment: environment)
            if let attributes = try? FileManager.default.attributesOfItem(atPath: path) {
                let mode = (attributes[.posixPermissions] as? NSNumber)?.intValue ?? 0
                if mode & 0o077 != 0 {
                    throw Failure.readableByOthers(path)
                }
                let fields = parse(try String(contentsOfFile: path, encoding: .utf8))
                url = url ?? clean(fields["url"])
                token = token ?? clean(fields["token"])
            } else if url == nil {
                throw Failure.missing(path)
            }
        }
        guard let text = url, let parsed = URL(string: text), parsed.scheme != nil else {
            throw Failure.noURL
        }
        return Login(url: parsed, token: token)
    }

    /// The file holds two plain string keys, so this reads `key = "value"` lines and nothing more of TOML
    static func parse(_ text: String) -> [String: String] {
        var fields: [String: String] = [:]
        for line in text.split(whereSeparator: \.isNewline) {
            let line = line.trimmingCharacters(in: .whitespaces)
            guard !line.hasPrefix("#"), let equals = line.firstIndex(of: "=") else {
                continue
            }
            let key = line[..<equals].trimmingCharacters(in: .whitespaces)
            var value = line[line.index(after: equals)...].trimmingCharacters(in: .whitespaces)
            if value.count >= 2, let quote = value.first, quote == "\"" || quote == "'", value.last == quote {
                value = String(value.dropFirst().dropLast())
                if quote == "\"" {
                    value = value.replacingOccurrences(of: "\\\"", with: "\"").replacingOccurrences(of: "\\\\", with: "\\")
                }
            }
            fields[key] = value
        }
        return fields
    }

    private static func clean(_ value: String?) -> String? {
        guard let value = value?.trimmingCharacters(in: .whitespacesAndNewlines), !value.isEmpty else {
            return nil
        }
        return value
    }
}
