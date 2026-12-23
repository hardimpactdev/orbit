import XCTest
@testable import Conn

/// The app shows the Commander identity, keeps its Conn bundle identifier and opens both `orbit://` and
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

    func testDisplayNameIsCommander() throws {
        XCTAssertEqual(try info["CFBundleDisplayName"] as? String, "Commander")
    }

    func testBundleIdentifierIsUnchanged() throws {
        XCTAssertEqual(try info["CFBundleIdentifier"] as? String, "com.nckrtl.conn.ios")
    }

    func testOrbitAndConnLinksOpenTheApp() throws {
        let types = try XCTUnwrap(try info["CFBundleURLTypes"] as? [[String: Any]])
        let schemes = types.flatMap { $0["CFBundleURLSchemes"] as? [String] ?? [] }
        XCTAssertEqual(Set(schemes), ["orbit", "conn"])
    }

    func testUsageDescriptionsNameCommanderAndFactory() throws {
        let info = try info
        XCTAssertEqual(info["NSLocalNetworkUsageDescription"] as? String,
                       "Commander connects to your Factory on the local network.")
        XCTAssertEqual(info["NSMicrophoneUsageDescription"] as? String,
                       "Commander records your voice to dictate messages.")
        XCTAssertEqual(info["NSSpeechRecognitionUsageDescription"] as? String,
                       "Commander uses speech recognition on this device to turn your dictation into text.")
    }
}
