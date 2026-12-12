import Foundation

public enum GatewayWebURL {
    public static func parse(_ address: String) -> URL? {
        let value = address.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !value.contains("\\"),
              let parts = URLComponents(string: value),
              let scheme = parts.scheme?.lowercased(), ["http", "https"].contains(scheme),
              let host = parts.host, !host.isEmpty,
              parts.user == nil, parts.password == nil,
              parts.query == nil, parts.fragment == nil,
              (1...65535).contains(parts.port ?? 80)
        else { return nil }
        return parts.url
    }
}
