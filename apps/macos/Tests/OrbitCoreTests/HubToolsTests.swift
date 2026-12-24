import Foundation
@testable import OrbitCore
import Testing

private let operationID = "00000000-0000-4000-8000-000000000001"
private let marker = "synthetic-private-value"

private final class HubStub: URLProtocol, @unchecked Sendable {
    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func stopLoading() {}

    override func startLoading() {
        let url = request.url!
        do {
            let (status, json) = try reply(url)
            let response = HTTPURLResponse(url: url, statusCode: status, httpVersion: nil, headerFields: nil)!
            client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
            client?.urlProtocol(self, didLoad: Data(json.utf8))
            client?.urlProtocolDidFinishLoading(self)
        } catch {
            client?.urlProtocol(self, didFailWithError: error)
        }
    }

    private func body() throws -> Data {
        if let data = request.httpBody { return data }
        let stream = try #require(request.httpBodyStream)
        stream.open()
        defer { stream.close() }
        var data = Data()
        var bytes = [UInt8](repeating: 0, count: 512)
        while true {
            let n = stream.read(&bytes, maxLength: 512)
            try #require(n >= 0)
            if n == 0 { return data }
            data.append(contentsOf: bytes.prefix(n))
        }
    }

    private func reply(_ url: URL) throws -> (Int, String) {
        let method = request.httpMethod ?? ""
        if url.host == "offline.invalid" {
            throw URLError(.notConnectedToInternet, userInfo: [NSLocalizedDescriptionKey: marker])
        }
        if url.path == "/root/api/v1/nodes/whoami" {
            #expect(method == "GET")
            if url.host == "denied.invalid" {
                return (403, #"{"error":{"message":"\#(marker)"}}"#)
            }
            return (200, #"{"data":{"node":"local-mac","ip":"192.0.2.1","nats_url":"","subject_prefix":""}}"#)
        }
        switch (method, url.path) {
        case ("GET", "/root/api/v1/tools/search"):
            #expect(url.query == "node=local-mac&q=c%2B%2B%20%26%20tools")
            return (
                200,
                """
                {"data":{"groups":[{"name":"Sample","recommended":{"manager":"brew","package":"sample"},
                "options":[
                {"manager":"brew-cask","package":"sample","name":"Sample","active_on_node":false,
                 "version":null,"state":"available","warnings":["Deprecated by Homebrew","Requires Linux"]},
                {"manager":"brew","package":"sample","name":"Sample","version":"2",
                 "active_on_node":true,"state":"unmanaged","warnings":[]},
                {"manager":"npm","package":"@scope/sample","name":"Sample","version":"3",
                 "active_on_node":true,"state":"managed","tool_id":42,"warnings":[]}
                ]}],"warnings":[{"manager":"cargo","message":"Registry unavailable"}]}}
                """
            )
        case ("GET", "/root/api/v1/tools"):
            #expect(url.query == "node=local-mac")
            return (
                200,
                """
                {"data":[{"id":42,"manager":"npm","package":"@scope/sample","status":"failed",
                "failed_operation":"install","owned":false,"installed_version":null}]}
                """
            )
        case ("GET", "/root/api/v1/tool-managers"):
            #expect(url.query == "node=local-mac")
            return (200, #"{"data":{"managers":[{"manager":"brew","state":"active","writes":true}]}}"#)
        case ("POST", "/root/api/v1/tools"), ("POST", "/root/api/v1/tools/adopt"):
            #expect(request.value(forHTTPHeaderField: "Content-Type") == "application/json")
            let payload = try JSONDecoder().decode([String: String].self, from: body())
            if let status = Int(payload["package"] ?? "") {
                let code = status == 409 ? "node.busy" : "validation.failed"
                return (status, #"{"error":{"code":"\#(code)","message":"\#(marker)"}}"#)
            }
            #expect(payload == ["manager": "brew-cask", "package": "vendor/tap/sample", "node": "local-mac"])
            if url.lastPathComponent == "adopt" { return (201, #"{"data":{"tool":{"id":12}}}"#) }
            return (202, #"{"data":{"id":"\#(operationID)","status":"running","poll_after_seconds":3}}"#)
        case ("GET", "/root/api/v1/operations/\(operationID)"):
            return (
                200,
                #"{"data":{"id":"\#(operationID)","status":"failed","error":"\#(marker)","error_code":"\#(marker)"}}"#
            )
        case (_, "/root/api/v1/tool-preferences"):
            #expect(url.query == (method == "GET" ? "platform=macos" : "node=local-mac"))
            if method == "PUT" {
                let payload = try JSONDecoder().decode([String: [String]].self, from: body())
                #expect(payload == ["priority": ["npm", "brew"], "muted": ["brew"]])
                return (200, #"{"data":{"source":"node","priority":["npm","brew"],"muted":["brew"]}}"#)
            }
            #expect(method == "GET" || method == "DELETE")
            return (200, #"{"data":{"source":"fleet","priority":["brew"],"muted":[]}}"#)
        default:
            throw URLError(.unsupportedURL)
        }
    }
}

private func hubClient(_ host: String = "hub.invalid") -> AgentClient {
    let configuration = URLSessionConfiguration.ephemeral
    configuration.protocolClasses = [HubStub.self]
    return AgentClient(
        gatewayBaseURL: URL(string: "https://\(host)/root")!, session: URLSession(configuration: configuration))
}

@Test func groupedSearchUsesLocalIdentityAndPreservesManagerStates() async throws {
    let client = hubClient()
    let results = try await client.searchTools("c++ & tools")
    #expect(results.warnings.first?.manager == "cargo")
    let group = try #require(results.groups.first)
    #expect(group.name == "Sample")
    #expect(group.recommended == ToolPackage(manager: "brew", package: "sample"))
    #expect(group.options.map(\.state) == [.available, .unmanaged, .managed])
    #expect(group.options.first?.activeOnNode == false)
    #expect(group.options.first?.warnings == ["Deprecated by Homebrew", "Requires Linux"])
    #expect(group.options.last?.toolID == 42)
    let tools = try await client.managedTools()
    let record = try #require(tools.first)
    #expect(record.id == group.options.last?.toolID)
    #expect(record.status == .failed)
    #expect(record.failedOperation == "install")
    #expect(!record.owned)
    let managers = try await client.toolManagers()
    #expect(managers.first?.canInstall == true)
}

@Test func installPollAndAdoptUseDifferentEnvelopes() async throws {
    let client = hubClient()
    let package = ToolPackage(manager: "brew-cask", package: "vendor/tap/sample")
    let accepted = try await client.installTool(package)
    let operation = try #require(accepted)
    #expect(operation.pollAfterSeconds == 3)
    let result = try await client.toolOperation(operation.id)
    #expect(result.status == .failed)
    let failure = try #require(result.failure)
    #expect(!failure.localizedDescription.contains(marker))
    try await client.adoptTool(package)
}

@Test func preferencesSendBothListsAndOneScope() async throws {
    let client = hubClient()
    let fleet = try await client.toolPreferences(.fleet)
    let saved = try await client.setToolPreferences(.mac, priority: ["npm", "brew"], muted: ["brew"])
    #expect(saved.source == .node)
    #expect(saved.muted == ["brew"])
    let reset = try await client.resetToolPreferences(.mac)
    #expect(reset == fleet)
}

@Test func hubErrorsNeverEchoServerOrTransportDetails() async throws {
    for (host, package, expected) in [
        ("hub.invalid", "409", "busy"), ("hub.invalid", "422", "validate"),
        ("denied.invalid", "sample", "registered"), ("offline.invalid", "sample", "reach the Hub"),
    ] {
        do {
            _ = try await hubClient(host).installTool(ToolPackage(manager: "brew", package: package))
            Issue.record("Expected Hub request to fail")
        } catch let error as AgentClientError {
            #expect(error.localizedDescription.contains(expected))
            #expect(!String(reflecting: error).contains(marker))
        }
    }
}
