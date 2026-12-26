import Foundation

public enum GatewayWebURL {
    public static func parse(_ address: String) -> URL? {
        // Foundation can silently repair malformed input differently across OS versions.
        let value = address.trimmingCharacters(in: CharacterSet(charactersIn: " "))
        guard !value.contains("\\"),
              value.rangeOfCharacter(from: .controlCharacters) == nil,
              value.rangeOfCharacter(from: .whitespacesAndNewlines) == nil,
              value.range(of: "%(?![0-9A-Fa-f]{2})", options: .regularExpression) == nil,
              // Encode non-ASCII scalars first. Foundation otherwise double-encodes
              // existing escapes in a path containing both Unicode and e.g. %20.
              let ascii = value.addingPercentEncoding(withAllowedCharacters: CharacterSet(charactersIn: "\u{21}"..."\u{7E}")),
              let parts = URLComponents(string: ascii),
              let scheme = parts.scheme?.lowercased(), ["http", "https"].contains(scheme),
              let host = parts.host, !host.isEmpty,
              parts.user == nil, parts.password == nil,
              parts.query == nil, parts.fragment == nil,
              (1...65535).contains(parts.port ?? 80),
              let url = parts.url, url.absoluteString == ascii,
              let separator = ascii.range(of: "://")
        else { return nil }

        // A port too large for Int appears as nil, just like an omitted port.
        // Separate the bracketed IPv6 host before checking for a port suffix.
        let authority = ascii[separator.upperBound...].prefix { $0 != "/" }
        let suffix = authority.lastIndex(of: "]").map { authority[authority.index(after: $0)...] } ?? authority
        if suffix.contains(":"), !suffix.hasSuffix(":"), parts.port == nil {
            return nil
        }
        return url
    }
}
