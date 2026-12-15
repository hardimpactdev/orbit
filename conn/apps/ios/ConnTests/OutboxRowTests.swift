import XCTest
@testable import Conn

/// A reply on its way from this device shows in the existing queue, as its own kind of row.
final class OutboxRowTests: XCTestCase {
    private func row(_ state: FfiOutboxState, detail: String? = nil, editable: Bool = true) -> FfiOutboxRow {
        FfiOutboxRow(
            messageId: "message-k1", text: "Synthetic reply", attachments: [],
            createdAt: "2026-12-15T10:00:00.000Z", state: state, detail: detail, editable: editable)
    }

    func testAnOutboxRowIsALocalQueueRowNamedByItsMessage() {
        let message = QueuedMessage(outbox: row(.waiting))
        XCTAssertEqual(message.runId, "local:message-k1")
        XCTAssertEqual(QueuedMessage.localMessageId(message.runId), "message-k1")
        XCTAssertNil(QueuedMessage.localMessageId("run-1"), "a server run is not local")
        XCTAssertEqual(message.local?.state, .waiting)
    }

    func testEachStateReadsQuietly() {
        XCTAssertEqual(row(.waiting).statusText, "Waiting for connection")
        XCTAssertEqual(row(.sending).statusText, "Sending…")
        XCTAssertEqual(row(.retrying).statusText, "Retrying…")
        XCTAssertEqual(row(.queued).statusText, "Queued")
        XCTAssertEqual(row(.failed, detail: "Thread is archived.").statusText, "Not sent: Thread is archived.")
    }
}
