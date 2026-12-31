import Foundation
@testable import OrbitCore
import Testing

@Test func decodesWhoAmIEnvelope() throws {
    let json = """
    {"data":{"node":"nicks-macbook","ip":"10.20.0.42","nats_url":"nats://10.20.0.1:4222","subject_prefix":"orbit"}}
    """
    let env = try JSONDecoder().decode(ApiEnvelope<WhoAmIData>.self, from: Data(json.utf8))
    #expect(env.data.node == "nicks-macbook")
    #expect(env.data.ip == "10.20.0.42")
    #expect(env.data.natsUrl == "nats://10.20.0.1:4222")
    #expect(env.data.subjectPrefix == "orbit")
}

private let nodeID = "7d9f1c1e-5b1a-4c57-9c1c-3b1f0e6a2d11"
private let hubKey = String(repeating: "A", count: 43)

/// Decodes an enrollment that has `data` and `credentials` beside what every Hub answers.
private func enrollment(_ data: [String: String], _ credentials: [String: String]?) throws -> SelfEnrollEnvelope {
    var answer: [String: Any] = [
        "data": ["node": "mac", "ip": "10.6.0.7", "subject_prefix": "orbit"].merging(data) { $1 },
    ]
    answer["credentials"] = credentials
    return try JSONDecoder().decode(SelfEnrollEnvelope.self, from: JSONSerialization.data(withJSONObject: answer))
}

@Test func decodesEnrollmentsWithAndWithoutNATSFields() throws {
    let nats = ["nats_url": "nats://10.6.0.1:4222"]
    let hub = ["id": nodeID, "hub_url": "https://hub.example.com:8443", "hub_public_key": hubKey]

    let former = try enrollment(nats, ["nats_seed": "synthetic-seed"])
    #expect(former.data == WhoAmIData(
        node: "mac", ip: "10.6.0.7", natsUrl: "nats://10.6.0.1:4222", subjectPrefix: "orbit"))
    #expect(former.credentials == SelfEnrollCredentials(natsSeed: "synthetic-seed"))

    // Today's answer, of a Hub with an origin and of one without.
    let both = ["nats_seed": "synthetic-seed", "node_seed": "synthetic-seed"]
    let mixed = try enrollment(nats.merging(hub) { $1 }, both)
    #expect(mixed.data == WhoAmIData(
        id: nodeID, node: "mac", ip: "10.6.0.7", natsUrl: "nats://10.6.0.1:4222", subjectPrefix: "orbit",
        hubUrl: "https://hub.example.com:8443", hubPublicKey: hubKey))
    #expect(mixed.credentials == SelfEnrollCredentials(natsSeed: "synthetic-seed", nodeSeed: "synthetic-seed"))
    #expect(try enrollment(nats, both).data.hubUrl == nil)

    let busOnly = try enrollment(hub, ["node_seed": "synthetic-seed"])
    #expect(busOnly.data == WhoAmIData(
        id: nodeID, node: "mac", ip: "10.6.0.7", subjectPrefix: "orbit",
        hubUrl: "https://hub.example.com:8443", hubPublicKey: hubKey))
    #expect(busOnly.credentials == SelfEnrollCredentials(nodeSeed: "synthetic-seed"))
}

@Test func refusesAnEnrollmentTheAgentCannotUse() {
    let nats = ["nats_url": "nats://10.6.0.1:4222"]
    let hub = ["hub_url": "https://hub.example.com", "hub_public_key": hubKey]
    let node = ["node_seed": "synthetic-seed"]
    let cases: [([String: String], [String: String]?, String)] = [
        (nats, nil, "no node key"),
        (nats, [:], "no node key"),
        (hub, [:], "no node key"),
        (hub, ["node_seed": ""], "no node key"),
        (hub, ["nats_seed": "synthetic-seed"], "no node key"),
        (nats, ["nats_seed": "synthetic-seed", "node_seed": "synthetic-other"], "two different node keys"),
        (hub, ["nats_seed": "synthetic-other", "node_seed": "synthetic-seed"], "two different node keys"),
        (["hub_public_key": hubKey], node, "no Hub address"),
        (["hub_url": "https://hub.example.com"], node, "no Hub public key"),
        (nats, node, "no Hub address"),
        (hub.merging(["hub_url": "https://user:synthetic-secret@hub.orbit"]) { $1 }, node, "invalid Hub address"),
        (nats.merging(["hub_url": "https://hub.orbit/synthetic-secret"]) { $1 }, ["nats_seed": "synthetic-seed"],
         "invalid Hub address"),
    ]
    for (data, credentials, reason) in cases {
        let error = #expect(throws: AgentClientError.self) { try enrollment(data, credentials) }
        #expect(error?.localizedDescription.contains(reason) == true)
        #expect(!String(reflecting: error).contains("synthetic"))
    }
}

/// The cases of `hub_url::parse` in `crates/proto`.
@Test func theHubAddressIsAnOrigin() {
    for origin in [
        "https://hub.orbit", "https://Hub.Orbit:443/", "https://hub.example.com:8443", "http://10.232.2.11:8080/",
        "http://hub:80", "https://hub.3com", "https://hub:80", "http://[FD00::1]:8080",
    ] {
        #expect(HubOrigin.isValid(origin), "\(origin)")
    }
    for other in [
        "", "hub.orbit", "https://", "https:///hub.orbit", "https:hub.orbit", "ftp://hub.orbit",
        "nats://hub.orbit:4222", "https://synthetic-user:synthetic-secret@hub.orbit",
        "https://synthetic-secret@hub.orbit", "https://@hub.orbit", "https://hub.orbit/api", "https://hub.orbit//",
        "https://hub.orbit?token=synthetic-secret", "https://hub.orbit/#synthetic-secret", "https://hub.orbit:",
        "https://hub.orbit:0", "https://hub.orbit:+80", "https://hub.orbit:65536", "https://hub.orbit:8443:1",
        " https://hub.orbit", "https://hub.orbit\n", "https://hub.orbit\nORBIT_NODE=other", "https://hub\\orbit",
        "https://hub'orbit", "https://-hub.orbit", "https://hub..orbit", "https://10.0.0.256", "https://10.0.0.0x1",
        "https://[fd00::1", "https://[fd00::1]8443", "HTTPS://hub.orbit", "https://10.0.0.1\0", "https://[fe80::1%en0]",
        "https://h\u{fc}b.orbit", "https://010.0.0.1", "https://[00001::1]",
        "https://[::ffff:01.2.3.4]",
    ] {
        #expect(!HubOrigin.isValid(other), "\(other)")
    }
}

@Test func decodesAgentStatusEnvelope() throws {
    let json = """
    {"ok":true,"data":{"enrolled":true,"online":true,"node":"nicks-macbook","ip":"10.20.0.42","version":"0.1.0","os":"macos","arch":"arm64","os_version":"15.4","metrics":{"cpu_pct":14,"mem_pct":55,"disk_pct":41},"auto_maintain":true,"networks":[{"id":"home","name":"Home Orbit","ip":"10.20.0.42","active":true}],"activity":[]}}
    """
    let env = try JSONDecoder().decode(IpcEnvelope<AgentStatus>.self, from: Data(json.utf8))
    #expect(env.ok == true)
    #expect(env.data?.enrolled == true)
    #expect(env.data?.online == true)
    #expect(env.data?.node == "nicks-macbook")
    #expect(env.data?.metrics?.cpuPct == 14)
    #expect(env.data?.networks.first?.name == "Home Orbit")
}

@Test func decodesMasToolItem() throws {
    let json = """
    {"name":"Screens 5","kind":"mas","package":"1663047912","current":"5.10.5","latest":"5.10.8","outdated":true,"needs_quit":true}
    """
    let item = try JSONDecoder().decode(ToolItem.self, from: Data(json.utf8))
    #expect(item.name == "Screens 5")
    #expect(item.package == "1663047912")
    #expect(item.upgradeTarget == "mas:1663047912")
    #expect(item.kindLabel == "App Store")
    #expect(item.id == "mas:1663047912")

    let caskJson = """
    {"name":"ghostty","kind":"cask","current":"1.3.0","latest":"1.4.0","outdated":true,"needs_quit":true}
    """
    let cask = try JSONDecoder().decode(ToolItem.self, from: Data(caskJson.utf8))
    #expect(cask.upgradeTarget == "brew-cask:ghostty")

    let formulaJson = """
    {"name":"ripgrep","kind":"formula","current":"14.1.0","latest":"14.1.1","outdated":true,"needs_quit":false}
    """
    let formula = try JSONDecoder().decode(ToolItem.self, from: Data(formulaJson.utf8))
    #expect(formula.upgradeTarget == "brew:ripgrep")

    let composerJson = """
    {"name":"laravel/pint","kind":"composer","current":"1.27.0","latest":"1.28.0","outdated":true,"needs_quit":false}
    """
    let composer = try JSONDecoder().decode(ToolItem.self, from: Data(composerJson.utf8))
    #expect(composer.upgradeTarget == "composer:laravel/pint")
    #expect(composer.kindLabel == "Composer")

    let bunJson = """
    {"name":"@google/gemini-cli","kind":"bun","current":"0.40.1","latest":"0.73.0","outdated":true,"needs_quit":false}
    """
    let bun = try JSONDecoder().decode(ToolItem.self, from: Data(bunJson.utf8))
    #expect(bun.upgradeTarget == "bun:@google/gemini-cli")
    #expect(bun.kindLabel == "Bun")

    for (kind, name, label) in [
        ("vp", "@anthropic-ai/claude-code", "Vite+"),
        ("uv", "ruff", "uv"),
        ("cargo", "cargo-deny", "Cargo"),
        ("pnpm", "@hardimpactdev/liftoff-vue", "pnpm"),
        ("npm", "corepack", "npm"),
    ] {
        let json = """
        {"name":"\(name)","kind":"\(kind)","current":"1.0.0","latest":"1.1.0","outdated":true,"needs_quit":false}
        """
        let item = try JSONDecoder().decode(ToolItem.self, from: Data(json.utf8))
        #expect(item.upgradeTarget == "\(kind):\(name)")
        #expect(item.kindLabel == label)
    }
}

@Test func orbitAppsShowTheirVersionAndInstallState() throws {
    func item(_ current: String, _ state: String) throws -> ToolItem {
        let json = """
        {"name":"Sample App","kind":"orbit","package":"sample-app","current":"\(current)","latest":"\(current)",\
        "outdated":false,"needs_quit":false\(state)}
        """
        return try JSONDecoder().decode(ToolItem.self, from: Data(json.utf8))
    }
    let sha = "0123456789abcdef0123456789abcdef01234567"

    let installed = try item(sha, #","status":"installed""#)
    #expect(installed.kindLabel == "Orbit")
    #expect(installed.upgradeTarget == "orbit:sample-app")
    #expect(installed.installedDetail == "Orbit · 0123456")
    #expect(installed.failure == nil)

    let neverInstalled = try item("", #","status":"failed","failed_operation":"install""#)
    #expect(neverInstalled.failure == "Install failed")
    #expect(neverInstalled.installedDetail == "Orbit · Install failed")

    let staleUpdate = try item("1.2.0", #","status":"failed","failed_operation":"update""#)
    #expect(staleUpdate.installedDetail == "Orbit · 1.2.0 · Update failed")

    #expect(try item("", #","status":"installing""#).installedDetail == "Orbit · Installing…")
    // The state is unknown when the Hub is older than the agent.
    #expect(try item("", "").installedDetail == "Orbit")
}

@Test func decodesSnapshotPushEventEnvelope() throws {
    let json = """
    {"ok":true,"event":"snapshot","data":{"status":{"enrolled":true,"online":false,"node":"nick","ip":"10.44.0.6","version":"0.1.0","os":"macos","arch":"arm64","os_version":"15.4","metrics":{"cpu_pct":18,"mem_pct":62,"disk_pct":79},"auto_maintain":true,"networks":[],"activity":[]},"tools":[{"name":"ripgrep","kind":"formula","current":"14.1.0","latest":"14.1.1","outdated":true,"needs_quit":false}],"processes":[],"updates_checked_at":"2026-12-11T01:00:00Z"}}
    """
    let env = try JSONDecoder().decode(IpcEventEnvelope<AgentSnapshot>.self, from: Data(json.utf8))
    #expect(env.ok == true)
    #expect(env.event == "snapshot")
    #expect(env.data?.status.online == false)
    #expect(env.data?.tools.count == 1)
    #expect(env.data?.tools.first?.outdated == true)
    #expect(env.data?.updatesCheckedAt == "2026-12-11T01:00:00Z")
}
