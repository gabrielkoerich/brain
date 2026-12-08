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
        case unreadable(String, String)
        case readableByOthers(String)
        case badURL(String)

        public var description: String {
            switch self {
            case .missing(let path): return "no login at \(path). Run `brain setup`"
            case .unreadable(let path, let why): return "cannot read \(path): \(why)"
            case .readableByOthers(let path): return "\(path) is readable by others. Run: chmod 600 \(path)"
            case .badURL(let url): return "the server URL \(url) is not an http or https address. Run `brain setup`"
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
            // The file may be a link into a dotfiles folder, and the mode that counts is its target's
            let real = URL(fileURLWithPath: path).resolvingSymlinksInPath().path
            if FileManager.default.fileExists(atPath: real) {
                do {
                    let attributes = try FileManager.default.attributesOfItem(atPath: real)
                    let mode = (attributes[.posixPermissions] as? NSNumber)?.intValue ?? 0
                    if mode & 0o077 != 0 {
                        throw Failure.readableByOthers(path)
                    }
                    let fields = parse(try String(contentsOfFile: real, encoding: .utf8))
                    url = url ?? clean(fields["url"])
                    token = token ?? clean(fields["token"])
                } catch let failure as Failure {
                    throw failure
                } catch {
                    throw Failure.unreadable(path, error.localizedDescription)
                }
            } else if url == nil {
                throw Failure.missing(path)
            }
        }
        guard let text = url else {
            throw Failure.missing(self.path(environment: environment))
        }
        guard let parsed = URL(string: text), ["http", "https"].contains(parsed.scheme?.lowercased() ?? ""), parsed.host != nil else {
            throw Failure.badURL(text)
        }
        return Login(url: parsed, token: token)
    }

    /// The file holds two string keys, so this reads `key = value` lines with the four string forms of TOML
    static func parse(_ text: String) -> [String: String] {
        var fields: [String: String] = [:]
        for line in text.split(whereSeparator: \.isNewline) {
            let line = line.trimmingCharacters(in: .whitespaces)
            guard !line.hasPrefix("#"), let equals = line.firstIndex(of: "=") else {
                continue
            }
            let key = line[..<equals].trimmingCharacters(in: .whitespaces)
            let value = line[line.index(after: equals)...].trimmingCharacters(in: .whitespaces)
            fields[key] = string(value)
        }
        return fields
    }

    /// A basic string has escapes and a literal one has none. The `toml` crate picks the form by what the value holds
    private static func string(_ value: String) -> String {
        for (quote, escapes) in [("\"\"\"", true), ("'''", false), ("\"", true), ("'", false)] {
            if value.count >= 2 * quote.count, value.hasPrefix(quote), value.hasSuffix(quote) {
                let inner = String(value.dropFirst(quote.count).dropLast(quote.count))
                return escapes ? unescape(inner) : inner
            }
        }
        return value
    }

    private static func unescape(_ text: String) -> String {
        var out = ""
        var rest = Substring(text)
        while let slash = rest.firstIndex(of: "\\") {
            out += rest[..<slash]
            rest = rest[rest.index(after: slash)...]
            guard let kind = rest.first else {
                break
            }
            rest = rest.dropFirst()
            switch kind {
            case "n": out += "\n"
            case "t": out += "\t"
            case "r": out += "\r"
            case "b": out += "\u{8}"
            case "f": out += "\u{c}"
            case "u", "U":
                let digits = rest.prefix(kind == "u" ? 4 : 8)
                if digits.count == (kind == "u" ? 4 : 8), let code = UInt32(digits, radix: 16), let scalar = Unicode.Scalar(code) {
                    out.unicodeScalars.append(scalar)
                    rest = rest.dropFirst(digits.count)
                }
            default: out.append(kind)
            }
        }
        return out + rest
    }

    private static func clean(_ value: String?) -> String? {
        guard let value = value?.trimmingCharacters(in: .whitespacesAndNewlines), !value.isEmpty else {
            return nil
        }
        return value
    }
}
