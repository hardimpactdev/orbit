import Foundation
import OrbitCore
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
