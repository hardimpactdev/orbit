import Foundation
import XCTest
@testable import OrbitRemoteControlHelper

final class LogTests: XCTestCase {
    func testLinesCarryUTCMillisecondsAndThePid() {
        let date = Date(timeIntervalSince1970: 1_798_090_490.111)
        XCTAssertEqual(
            connLogLine("ready", at: date, pid: 4242),
            "2026-12-24T05:34:50.111Z pid=4242 Remote Control: ready"
        )
        XCTAssertEqual(utcMillis(Date(timeIntervalSince1970: 951_782_400)), "2000-02-29T00:00:00.000Z")
        XCTAssertEqual(utcMillis(Date(timeIntervalSince1970: 0.007)), "1970-01-01T00:00:00.007Z")
    }

    func testTheCommitIsStampedOrUnknown() {
        let commit = connSourceCommit
        XCTAssertTrue(
            commit == "unknown" || (commit.count == 40 && commit.allSatisfy(\.isHexDigit)),
            commit
        )
    }
}
