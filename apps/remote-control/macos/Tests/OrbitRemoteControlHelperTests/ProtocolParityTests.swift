import Foundation
import XCTest
@testable import OrbitRemoteControlHelper

/// Holds `Protocol.swift` to the shared vectors in
/// `contracts/screen-transport/fixtures/protocol-vectors.json`, which the Rust crate's tests
/// round-trip too. The helper decodes what the viewer sends (`client_to_helper`), refuses what
/// neither side accepts (`invalid_client_to_helper`), and encodes what the viewer decodes
/// (`helper_to_client`, `frames`).
final class ProtocolParityTests: XCTestCase {
    private static let vectors: [String: Any] = {
        // apps/remote-control/macos/Tests/OrbitRemoteControlHelperTests/<file> -> the repository root.
        var root = URL(fileURLWithPath: #filePath)
        for _ in 0..<6 {
            root.deleteLastPathComponent()
        }
        let url = root.appendingPathComponent("contracts/screen-transport/fixtures/protocol-vectors.json")
        guard let data = try? Data(contentsOf: url),
              let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
        else {
            fatalError("cannot read \(url.path)")
        }
        return object
    }()

    private func section(_ name: String) -> [(name: String, vector: [String: Any])] {
        guard let list = Self.vectors[name] as? [[String: Any]] else {
            XCTFail("\(name) is a list")
            return []
        }
        return list.map { ($0["name"] as? String ?? "", $0) }
    }

    private func json(_ vector: [String: Any]) -> Data {
        // swiftlint:disable:next force_try
        try! JSONSerialization.data(withJSONObject: vector["json"] as Any)
    }

    private func hex(_ text: String) -> Data {
        var data = Data()
        var index = text.startIndex
        while index < text.endIndex {
            let next = text.index(index, offsetBy: 2)
            data.append(UInt8(text[index..<next], radix: 16)!)
            index = next
        }
        return data
    }

    func testLimitsTagsAndModsMatchTheVectors() {
        let limits = Self.vectors["limits"] as? [String: Int] ?? [:]
        XCTAssertEqual(limits["protocol_version"], Int(ScreenProtocol.version))
        XCTAssertEqual(limits["max_frame_bytes"], ScreenProtocol.maxFrameBytes)
        XCTAssertEqual(limits["length_prefix_bytes"], ScreenProtocol.lengthPrefixBytes)
        XCTAssertEqual(limits["max_clipboard_bytes"], ScreenProtocol.maxClipboardBytes)
        let tags = Self.vectors["tags"] as? [String: Int] ?? [:]
        XCTAssertEqual(tags, [
            "json": Int(FrameTag.json.rawValue),
            "avc_config": Int(FrameTag.avcConfig.rawValue),
            "key_frame": Int(FrameTag.keyFrame.rawValue),
            "delta_frame": Int(FrameTag.deltaFrame.rawValue),
        ])
        let mods = Self.vectors["mods"] as? [String: Int] ?? [:]
        XCTAssertEqual(mods, [
            "shift": Int(Mods.shift),
            "control": Int(Mods.control),
            "option": Int(Mods.option),
            "command": Int(Mods.command),
            "caps_lock": Int(Mods.capsLock),
            "function": Int(Mods.function),
            "all": Int(Mods.all),
        ])
    }

    func testDecodesEveryClientToHelperVector() throws {
        let vectors = section("client_to_helper")
        XCTAssertFalse(vectors.isEmpty)
        for (name, vector) in vectors {
            let message: ClientMessage
            do {
                message = try JSONDecoder().decode(ClientMessage.self, from: json(vector))
            } catch {
                XCTFail("\(name) does not decode: \(error)")
                continue
            }
            let expected = vector["json"] as? NSDictionary
            XCTAssertEqual(NSDictionary(dictionary: canonical(message)), expected, name)
        }
    }

    func testRefusesEveryInvalidClientToHelperVector() {
        let vectors = section("invalid_client_to_helper")
        XCTAssertFalse(vectors.isEmpty)
        for (name, vector) in vectors {
            XCTAssertThrowsError(
                try JSONDecoder().decode(ClientMessage.self, from: json(vector)),
                "\(name) is refused"
            )
        }
    }

    func testEncodesEveryHelperToClientVector() throws {
        let vectors = section("helper_to_client")
        XCTAssertEqual(Set(vectors.map(\.name)), Set(Self.helperMessages.keys), "one message per vector")
        for (name, vector) in vectors {
            guard let message = Self.helperMessages[name] else { continue }
            let encoded = try JSONEncoder().encode(message)
            let object = try JSONSerialization.jsonObject(with: encoded) as? NSDictionary
            XCTAssertEqual(object, vector["json"] as? NSDictionary, name)
            // The same message as a socket frame.
            let frame = try XCTUnwrap(Framing.json(message), name)
            var decoder = FrameDecoder()
            frame.withUnsafeBytes { decoder.append($0) }
            let decoded = try XCTUnwrap(try decoder.next(), name)
            XCTAssertEqual(decoded.tag, .json, name)
            // JSONEncoder may order keys differently on each call: compare the objects.
            let framed = try JSONSerialization.jsonObject(with: decoded.payload) as? NSDictionary
            XCTAssertEqual(framed, object, name)
        }
    }

    func testFramesEncodeAndDecodeLikeTheVectors() throws {
        for (name, vector) in section("frames") {
            let tag = try XCTUnwrap(FrameTag(rawValue: UInt8(vector["tag"] as? Int ?? -1)), name)
            let payload = hex(vector["payload_hex"] as? String ?? "")
            let uds = hex(vector["uds_hex"] as? String ?? "")
            XCTAssertEqual(Framing.frame(tag, payload: payload), uds, name)
            var decoder = FrameDecoder()
            uds.withUnsafeBytes { decoder.append($0) }
            let decoded = try XCTUnwrap(try decoder.next(), name)
            XCTAssertEqual(decoded.tag, tag, name)
            XCTAssertEqual(decoded.payload, payload, name)
            XCTAssertNil(try decoder.next(), "\(name) is one frame")
        }
        for (name, vector) in section("invalid_frames") {
            var decoder = FrameDecoder()
            hex(vector["uds_hex"] as? String ?? "").withUnsafeBytes { decoder.append($0) }
            XCTAssertThrowsError(try decoder.next(), name) { error in
                let kind: String
                switch error as? FrameError {
                case .empty: kind = "empty"
                case .tooLarge: kind = "too_large"
                case .unknownTag: kind = "unknown_tag"
                case nil: kind = "other"
                }
                XCTAssertEqual(kind, vector["error"] as? String, name)
            }
        }
    }

    /// What the helper sends for each `helper_to_client` vector.
    private static let helperMessages: [String: HelperMessage] = [
        "hello_with_display": .hello(
            tcc: TccStatus(screenCapture: true, accessibility: true, postEvents: true),
            screenLocked: false,
            secureInput: false,
            controlGranted: true,
            display: DisplayInfo(
                displayID: 1, logicalWidth: 1440, logicalHeight: 900,
                pixelWidth: 2880, pixelHeight: 1800, scale: 2
            )
        ),
        "hello_again_after_a_lock": .hello(
            tcc: TccStatus(screenCapture: true, accessibility: true, postEvents: true),
            screenLocked: true,
            secureInput: false,
            controlGranted: true,
            display: DisplayInfo(
                displayID: 1, logicalWidth: 1440, logicalHeight: 900,
                pixelWidth: 2880, pixelHeight: 1800, scale: 2
            )
        ),
        "hello_locked_without_display": .hello(
            tcc: TccStatus(screenCapture: false, accessibility: true, postEvents: false),
            screenLocked: true,
            secureInput: true,
            controlGranted: false,
            display: nil
        ),
        "config_dynamic_hevc": .config(StreamConfig(
            epoch: 3, displayID: 7, logicalWidth: 920, logicalHeight: 1100,
            encodedWidth: 1840, encodedHeight: 2200, scale: 2, mode: .dynamic, codec: .hevc
        )),
        "config_fixed_h264": .config(StreamConfig(
            epoch: 2, displayID: 1, logicalWidth: 1440, logicalHeight: 900,
            encodedWidth: 1440, encodedHeight: 900, scale: 1, mode: .fixed, codec: .h264
        )),
        "clipboard": .clipboard(text: "synthetic clipboard"),
        "clipboard_ack": .clipboardAck,
        "error": .error(code: "invalid_message", message: "not a screen client message"),
        "pong": .pong(ts: 5),
        "pong_without_ts": .pong(ts: nil),
    ]

    /// A decoded message in the JSON shape Rust's `ScreenClientMessage` serializes: fields
    /// without `skip_serializing_if` are `null` when absent, the others are left out.
    private func canonical(_ message: ClientMessage) -> [String: Any] {
        func orNull<T>(_ value: T?) -> Any { value.map { $0 as Any } ?? NSNull() }
        switch message {
        case let .configure(request):
            var out: [String: Any] = [
                "type": "configure",
                "max_width": orNull(request.maxWidth),
                "max_height": orNull(request.maxHeight),
                "fps": orNull(request.fps),
            ]
            if let mode = request.mode { out["mode"] = mode.rawValue }
            if let width = request.logicalWidth { out["logical_width"] = width }
            if let height = request.logicalHeight { out["logical_height"] = height }
            if let codecs = request.codecs { out["codecs"] = codecs.map(\.rawValue) }
            return out
        case .requestKeyframe:
            return ["type": "request_keyframe"]
        case let .pointer(event):
            var out: [String: Any] = [
                "type": "pointer",
                "epoch": event.epoch,
                "kind": event.kind.rawValue,
                "x": event.x,
                "y": event.y,
                "button": orNull(event.button?.rawValue),
                "click_count": orNull(event.clickCount),
                "dx": orNull(event.dx),
                "dy": orNull(event.dy),
                "precise": orNull(event.precise),
                "mods": event.mods,
            ]
            if let value = event.fixedDx { out["fixed_dx"] = value }
            if let value = event.fixedDy { out["fixed_dy"] = value }
            if let value = event.isContinuous { out["is_continuous"] = value }
            if let value = event.scrollPhase { out["scroll_phase"] = value.rawValue }
            if let value = event.momentumPhase { out["momentum_phase"] = value.rawValue }
            return out
        case let .key(event):
            return [
                "type": "key", "epoch": event.epoch, "phase": event.phase.rawValue,
                "key": event.key, "mods": event.mods,
            ]
        case let .rawKey(event):
            return [
                "type": "raw_key", "epoch": event.epoch, "phase": event.phase.rawValue,
                "keycode": event.keycode, "mods": event.mods,
            ]
        case let .text(epoch, text):
            return ["type": "text", "epoch": epoch, "text": text]
        case .releaseAll:
            return ["type": "release_all"]
        case let .setClipboard(text):
            return ["type": "set_clipboard", "text": text]
        case .getClipboard:
            return ["type": "get_clipboard"]
        case .claimControl:
            return ["type": "claim_control"]
        case let .ping(ts):
            return ["type": "ping", "ts": orNull(ts)]
        case .pause:
            return ["type": "pause"]
        case .resume:
            return ["type": "resume"]
        }
    }
}
