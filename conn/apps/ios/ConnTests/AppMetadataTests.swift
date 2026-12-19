import XCTest
@testable import Conn

/// The app shows the Commander identity while keeping its Conn bundle identifier.
final class AppMetadataTests: XCTestCase {
    private var info: [String: Any] {
        get throws { try XCTUnwrap(Bundle(for: CoreStore.self).infoDictionary) }
    }

    func testDisplayNameIsCommander() throws {
        XCTAssertEqual(try info["CFBundleDisplayName"] as? String, "Commander")
    }

    func testBundleIdentifierIsUnchanged() throws {
        XCTAssertEqual(try info["CFBundleIdentifier"] as? String, "com.nckrtl.conn.ios")
    }

    func testUsageDescriptionsNameCommanderAndAgentStation() throws {
        let info = try info
        XCTAssertEqual(info["NSLocalNetworkUsageDescription"] as? String,
                       "Commander connects to your Agent Station on the local network.")
        XCTAssertEqual(info["NSMicrophoneUsageDescription"] as? String,
                       "Commander records your voice to dictate messages.")
        XCTAssertEqual(info["NSSpeechRecognitionUsageDescription"] as? String,
                       "Commander uses speech recognition on this device to turn your dictation into text.")
    }
}
