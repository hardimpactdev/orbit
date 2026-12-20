import XCTest
@testable import Conn

/// The app shows the Conn identity, keeps its Conn bundle identifier and opens both `orbit://` and
/// `conn://` links.
final class AppMetadataTests: XCTestCase {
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

    func testUsageDescriptionsNameConnAndFactory() throws {
        let info = try info
        XCTAssertEqual(info["NSLocalNetworkUsageDescription"] as? String,
                       "Conn connects to your Factory on the local network.")
        XCTAssertEqual(info["NSMicrophoneUsageDescription"] as? String,
                       "Conn records your voice to dictate messages.")
        XCTAssertEqual(info["NSSpeechRecognitionUsageDescription"] as? String,
                       "Conn uses speech recognition on this device to turn your dictation into text.")
    }
}
