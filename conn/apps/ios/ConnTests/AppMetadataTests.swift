import XCTest
@testable import Conn

/// The app shows the Conn identity, keeps its Conn bundle identifier and opens both `orbit://` and
/// `conn://` links.
final class AppMetadataTests: XCTestCase {
    #if DEBUG && targetEnvironment(simulator)
    func testOnlyConnTestsUsesTheLightweightHost() {
        XCTAssertTrue(SimulatorMain.isUnitTestHost)
        XCTAssertFalse(SimulatorMain.hostsConnTests(bundlePath: nil))
        XCTAssertFalse(SimulatorMain.hostsConnTests(bundlePath: "/PlugIns/ConnUITests.xctest"))
    }
    #endif

    private var info: [String: Any] {
        get throws { try XCTUnwrap(Bundle(for: CoreStore.self).infoDictionary) }
    }

    func testDisplayNameIsConn() throws {
        XCTAssertEqual(try info["CFBundleDisplayName"] as? String, "Conn")
    }

    func testBundleIdentifierIsUnchanged() throws {
        XCTAssertEqual(try info["CFBundleIdentifier"] as? String, "com.nckrtl.conn.ios")
    }

    func testOrbitAndConnLinksOpenTheApp() throws {
        let types = try XCTUnwrap(try info["CFBundleURLTypes"] as? [[String: Any]])
        let schemes = types.flatMap { $0["CFBundleURLSchemes"] as? [String] ?? [] }
        XCTAssertEqual(Set(schemes), ["orbit", "conn"])
    }

    /// Without it iOS suspends a dictation when the iPhone locks.
    func testAppDeclaresAudioBackgroundMode() throws {
        XCTAssertEqual(try info["UIBackgroundModes"] as? [String], ["audio"])
    }

    func testUsageDescriptionsNameConn() throws {
        let info = try info
        XCTAssertEqual(info["NSLocalNetworkUsageDescription"] as? String,
                       "Conn connects to your Orbit devices on the local network.")
        XCTAssertEqual(info["NSMicrophoneUsageDescription"] as? String,
                       "Conn uses the microphone to dictate messages and for voice calls with Codex.")
        XCTAssertEqual(info["NSSpeechRecognitionUsageDescription"] as? String,
                       "Conn uses speech recognition on this device to turn your dictation into text.")
    }
}
