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
