import Foundation

/**
 * Takes the common shapes of a secret out of screen text before it is stored on this Mac. The brain
 * server redacts what it receives with its own, larger set of rules. This pass is for what stays
 * here and for the folder sink, which has no server behind it. It knows shapes and no context, so a
 * secret of a shape that is not listed still gets through
 **/
public enum Redactor {
    static let mark = "[redacted]"

    /// Whole matches that are a secret by their shape
    private static let shapes: [NSRegularExpression] = [
        #"gh[pousr]_[A-Za-z0-9]{20,}"#,
        #"github_pat_[A-Za-z0-9_]{20,}"#,
        #"\bsk-[A-Za-z0-9_\-]{20,}"#,
        #"xox[baprs]-[A-Za-z0-9\-]{10,}"#,
        #"AKIA[0-9A-Z]{16}"#,
        #"eyJ[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}"#,
        #"-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?(-----END [A-Z ]*PRIVATE KEY-----|\z)"#,
        #"\b[A-Fa-f0-9]{40,}\b"#,
    ].map { try! NSRegularExpression(pattern: $0) }

    /**
     * A name that announces a secret, then its value in the group. The name stays and the value goes.
     * The scheme rules come first: after `Authorization:` the secret is the word after `Bearer` or
     * `Basic`. The scheme word is passed over only when white space of any kind and a token follow it on the same line, so a value
     * that merely starts with that word is still a value. A plain word after a name is no value
     * either, so a name needs `:` or `=`
     **/
    private static let named: [NSRegularExpression] = [
        #"(?i)\b(?:bearer|basic)[^\S\r\n]+(\S{6,})"#,
        #"(?i)\b(?:password|passwd|senha|secret|token|api[_\- ]?key|authorization)\b\s*[:=]\s*(?!(?:bearer|basic)[^\S\r\n]+\S)(\S{6,})"#,
    ].map { try! NSRegularExpression(pattern: $0) }

    public static func redact(_ text: String) -> (text: String, found: Int) {
        var out = text
        var found = 0
        for shape in shapes {
            let range = NSRange(out.startIndex..., in: out)
            found += shape.numberOfMatches(in: out, range: range)
            out = shape.stringByReplacingMatches(in: out, range: range, withTemplate: NSRegularExpression.escapedTemplate(for: mark))
        }
        for name in named {
            let range = NSRange(out.startIndex..., in: out)
            // A value that is already the mark was counted by its shape
            let values = name.matches(in: out, range: range).filter { match in
                Range(match.range(at: 1), in: out).map { !out[$0].hasPrefix(mark) } ?? false
            }
            found += values.count
            for match in values.reversed() {
                if let value = Range(match.range(at: 1), in: out) {
                    out.replaceSubrange(value, with: mark)
                }
            }
        }
        return (out, found)
    }
}
