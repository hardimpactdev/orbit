import UIKit
import XCTest
@testable import Conn

final class ThreadLinkTests: XCTestCase {
    func testOrbitThreadURLParses() throws {
        let link = try XCTUnwrap(ThreadLink(url: URL(string: "orbit://thread/env-1/thread-2")!))
        XCTAssertEqual(link, ThreadLink(environmentId: "env-1", threadId: "thread-2"))
    }

    func testConnThreadURLParses() throws {
        let link = try XCTUnwrap(ThreadLink(url: URL(string: "conn://thread/env-1/thread-2")!))
        XCTAssertEqual(link, ThreadLink(environmentId: "env-1", threadId: "thread-2"))
    }

    func testAgentThreadURLParses() throws {
        let link = try XCTUnwrap(ThreadLink(url: URL(string: "t3-thread://v2/env-1/thread-2")!))
        XCTAssertEqual(link, ThreadLink(environmentId: "env-1", threadId: "thread-2"))
    }

    func testOtherURLsAreRefused() {
        for text in ["conn://thread/env-1", "conn://thread/env-1/thread-2/extra", "conn://other/env-1/thread-2",
                     "https://thread/env-1/thread-2", "t3-thread://v1/env-1/thread-2", "conn://thread//thread-2",
                     "orbit://thread/env-1", "orbit://thread/env-1/thread-2/extra", "orbit://other/env-1/thread-2",
                     "orbit://thread//thread-2", "orbit-dev://thread/env-1/thread-2"] {
            XCTAssertNil(ThreadLink(url: URL(string: text)!), text)
        }
    }

    /// A link the store cannot open in place waits for the workspace to show it.
    @MainActor
    func testOpenKeepsTheLinkForTheWorkspace() {
        let store = CoreStore(scope: "test-" + UUID().uuidString, deferOrbit: true)
        let link = ThreadLink(environmentId: "env-1", threadId: "thread-2")
        store.open(link)
        XCTAssertEqual(store.pendingLink, link)
        XCTAssertEqual(store.consumePendingLink(), link)
        XCTAssertNil(store.pendingLink)
    }
}

/// Conn has no push registration: launch and sign-out reach neither APNs nor
/// a Hub push route.
final class NoRemotePushTests: XCTestCase {
    override func setUp() {
        super.setUp()
        PushRouteRecorder.reset()
        URLProtocol.registerClass(PushRouteRecorder.self)
    }

    override func tearDown() {
        URLProtocol.unregisterClass(PushRouteRecorder.self)
        super.tearDown()
    }

    @MainActor
    func testLaunchDoesNotRegisterForRemoteNotifications() {
        XCTAssertFalse(UIApplication.shared.isRegisteredForRemoteNotifications)
    }

    @MainActor
    func testSignOutCallsNoPushRoute() async throws {
        let store = CoreStore(scope: "test-" + UUID().uuidString, deferOrbit: true)
        store.disconnect()
        try await Task.sleep(for: .milliseconds(300))
        XCTAssertEqual(PushRouteRecorder.requests, [])
    }
}

/// Records, and fails, any request to a push route.
private final class PushRouteRecorder: URLProtocol, @unchecked Sendable {
    private static let lock = NSLock()
    nonisolated(unsafe) private static var recorded: [String] = []

    static var requests: [String] { lock.withLock { recorded } }
    static func reset() { lock.withLock { recorded = [] } }

    override class func canInit(with request: URLRequest) -> Bool {
        let path = request.url?.path() ?? ""
        guard path.contains("/conn/me/push") || path.hasSuffix("/conn/me") else { return false }
        lock.withLock { recorded.append("\(request.httpMethod ?? "GET") \(path)") }
        return true
    }

    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

    override func startLoading() {
        client?.urlProtocol(self, didFailWithError: URLError(.cancelled))
    }

    override func stopLoading() {}
}
