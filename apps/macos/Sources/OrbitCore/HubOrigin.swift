import Darwin

/// The Hub's rule for its own HTTP origin (`hub_url::parse` in `crates/proto`), which Orbit Agent applies too.
enum HubOrigin {
    /// Whether `text` is `http` or `https`, a host and an optional port, with no credentials, path, query or fragment.
    static func isValid(_ text: String) -> Bool {
        // Only printable ASCII is left, so a character is a byte and no text ends early in `inet_pton`.
        guard text.utf8.allSatisfy({ (0x21 ... 0x7E).contains($0) }),
              let scheme = ["http://", "https://"].first(where: text.hasPrefix)
        else { return false }
        var authority = text.dropFirst(scheme.count)
        if authority.hasSuffix("/") { authority.removeLast() }
        let port: Substring
        if authority.hasPrefix("[") {
            guard let end = authority.firstIndex(of: "]") else { return false }
            let address = authority[..<end].dropFirst()
            guard address.allSatisfy({ $0.isHexDigit || $0 == ":" || $0 == "." }), isAddress(address, AF_INET6)
            else { return false }
            port = authority[end...].dropFirst()
        } else {
            let end = authority.firstIndex(of: ":") ?? authority.endIndex
            guard isHost(authority[..<end]) else { return false }
            port = authority[end...]
        }
        if port.isEmpty { return true }
        let digits = port.dropFirst()
        return port.hasPrefix(":") && digits.allSatisfy(\.isNumber) && UInt16(digits).map { $0 > 0 } == true
    }

    /// An IPv4 address or a DNS name. A name whose last label is a number is neither: URL parsers read it as an address.
    private static func isHost(_ host: Substring) -> Bool {
        let labels = host.split(separator: ".", omittingEmptySubsequences: false)
        guard host.count <= 253, let last = labels.last,
              labels.allSatisfy({ label in
                  (1 ... 63).contains(label.count) && !label.hasPrefix("-") && !label.hasSuffix("-")
                      && label.allSatisfy { $0.isLetter || $0.isNumber || $0 == "-" }
              })
        else { return false }
        if last.allSatisfy(\.isNumber) { return isAddress(host, AF_INET) }
        return !(last.lowercased().hasPrefix("0x") && last.dropFirst(2).allSatisfy(\.isHexDigit))
    }

    private static func isAddress(_ text: Substring, _ family: Int32) -> Bool {
        // Darwin also takes `010.0.0.1` and `00001::1`, which the Hub refuses.
        for group in text.split(separator: ":") {
            let octets = group.split(separator: ".")
            let padded = octets.count > 1 ? octets.contains { $0.count > 1 && $0.hasPrefix("0") } : group.count > 4
            if padded { return false }
        }
        var address = in6_addr()
        return inet_pton(family, String(text), &address) == 1
    }
}
