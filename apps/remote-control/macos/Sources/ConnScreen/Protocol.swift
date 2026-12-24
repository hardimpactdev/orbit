import Foundation

// The screen protocol, as `contracts/screen-transport` defines it in Rust. Field names, tags,
// limits and modifier bits here must match it byte for byte: `ProtocolParityTests` checks this
// file against `contracts/screen-transport/fixtures/protocol-vectors.json`, which the Rust tests
// read too. Add a vector there for every message or field both sides speak.

enum ScreenProtocol {
    /// `hello.protocol_version`.
    static let version: UInt32 = 1
    /// The largest frame `len` (tag plus payload) either side accepts.
    static let maxFrameBytes = 16 * 1024 * 1024
    /// The size of a frame's big-endian length prefix.
    static let lengthPrefixBytes = 4
    /// The largest clipboard text, in UTF-8 bytes.
    static let maxClipboardBytes = 1024 * 1024
    /// `hello.raw_input`: this helper replays `raw_key`, complete scroll events and the back
    /// and forward buttons.
    static let rawInput = true
    /// `hello.pause`: this helper honours `pause` and `resume`, keeping its socket and display
    /// while video is stopped.
    static let pause = true
}

/// What a frame's payload holds.
enum FrameTag: UInt8 {
    /// A UTF-8 JSON control message.
    case json = 0x00
    /// A decoder configuration record (ISO/IEC 14496-15): `avcC` when `config.codec` is absent
    /// or `"h264"`, `hvcC` when `config.codec` is `"hevc"`.
    case avcConfig = 0x01
    /// A keyframe access unit (H.264 IDR or HEVC IRAP: BLA/IDR/CRA), 4-byte length-prefixed.
    case keyFrame = 0x02
    /// A non-keyframe access unit, 4-byte length-prefixed.
    case deltaFrame = 0x03
}

/// Modifier bits of the stateless `mods` field.
enum Mods {
    static let shift: UInt32 = 1 << 0
    static let control: UInt32 = 1 << 1
    static let option: UInt32 = 1 << 2
    static let command: UInt32 = 1 << 3
    static let capsLock: UInt32 = 1 << 4
    static let function: UInt32 = 1 << 5
    static let all: UInt32 = shift | control | option | command | capsLock | function
}

// MARK: - Helper to server

struct TccStatus: Encodable, Equatable {
    var screenCapture: Bool
    var accessibility: Bool
    var postEvents: Bool

    enum CodingKeys: String, CodingKey {
        case screenCapture = "screen_capture"
        case accessibility
        case postEvents = "post_events"
    }
}

struct DisplayInfo: Encodable, Equatable {
    var displayID: UInt32
    /// Size in points (`CGDisplayBounds`).
    var logicalWidth: UInt32
    var logicalHeight: UInt32
    /// Size in pixels.
    var pixelWidth: UInt32
    var pixelHeight: UInt32
    /// Pixels per point.
    var scale: Float

    enum CodingKeys: String, CodingKey {
        case displayID = "display_id"
        case logicalWidth = "logical_width"
        case logicalHeight = "logical_height"
        case pixelWidth = "pixel_width"
        case pixelHeight = "pixel_height"
        case scale
    }
}

/// How the captured display is sized (`ScreenDisplayMode` in Rust).
enum DisplayMode: String, Codable, Equatable {
    /// The Mac's own main display.
    case fixed
    /// A virtual display sized to the client's view, at 2x.
    case dynamic
}

/// Video codec negotiated for the stream (`ScreenCodec` in Rust).
/// Absent `codecs` in `configure` or absent `codec` in `config` means `h264`.
enum VideoCodec: String, Codable, Equatable {
    case h264
    case hevc
}

struct StreamConfig: Equatable {
    var epoch: UInt64
    var displayID: UInt32
    var logicalWidth: UInt32
    var logicalHeight: UInt32
    var encodedWidth: UInt32
    var encodedHeight: UInt32
    var scale: Float
    var mode: DisplayMode
    var codec: VideoCodec
}

/// A JSON message the helper sends (`ScreenServerMessage` in Rust).
enum HelperMessage: Encodable {
    case hello(
        tcc: TccStatus,
        screenLocked: Bool,
        secureInput: Bool,
        controlGranted: Bool,
        display: DisplayInfo?
    )
    case config(StreamConfig)
    case clipboard(text: String)
    case clipboardAck
    case error(code: String, message: String)
    case pong(ts: UInt64?)

    private enum Key: String, CodingKey {
        case type
        case protocolVersion = "protocol_version"
        case tcc
        case screenLocked = "screen_locked"
        case secureInput = "secure_input"
        case controlGranted = "control_granted"
        case display
        case rawInput = "raw_input"
        case pause
        case epoch
        case displayID = "display_id"
        case logicalWidth = "logical_width"
        case logicalHeight = "logical_height"
        case encodedWidth = "encoded_width"
        case encodedHeight = "encoded_height"
        case scale
        case mode
        case codec
        case text
        case code
        case message
        case ts
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: Key.self)
        switch self {
        case let .hello(tcc, screenLocked, secureInput, controlGranted, display):
            try c.encode("hello", forKey: .type)
            try c.encode(ScreenProtocol.version, forKey: .protocolVersion)
            try c.encode(tcc, forKey: .tcc)
            try c.encode(screenLocked, forKey: .screenLocked)
            try c.encode(secureInput, forKey: .secureInput)
            try c.encode(controlGranted, forKey: .controlGranted)
            if let display {
                try c.encode(display, forKey: .display)
            } else {
                try c.encodeNil(forKey: .display)
            }
            try c.encode(ScreenProtocol.rawInput, forKey: .rawInput)
            try c.encode(ScreenProtocol.pause, forKey: .pause)
        case let .config(config):
            try c.encode("config", forKey: .type)
            try c.encode(config.epoch, forKey: .epoch)
            try c.encode(config.displayID, forKey: .displayID)
            try c.encode(config.logicalWidth, forKey: .logicalWidth)
            try c.encode(config.logicalHeight, forKey: .logicalHeight)
            try c.encode(config.encodedWidth, forKey: .encodedWidth)
            try c.encode(config.encodedHeight, forKey: .encodedHeight)
            try c.encode(config.scale, forKey: .scale)
            try c.encode(config.mode, forKey: .mode)
            try c.encode(config.codec, forKey: .codec)
        case let .clipboard(text):
            try c.encode("clipboard", forKey: .type)
            try c.encode(text, forKey: .text)
        case .clipboardAck:
            try c.encode("clipboard_ack", forKey: .type)
        case let .error(code, message):
            try c.encode("error", forKey: .type)
            try c.encode(code, forKey: .code)
            try c.encode(message, forKey: .message)
        case let .pong(ts):
            try c.encode("pong", forKey: .type)
            if let ts {
                try c.encode(ts, forKey: .ts)
            } else {
                try c.encodeNil(forKey: .ts)
            }
        }
    }
}

// MARK: - Server to helper

enum PointerKind: String, Decodable {
    case move, down, up, scroll
}

enum MouseButtonName: String, Decodable {
    /// `back` is button 4 (button number 3), `forward` button 5 (button number 4).
    case left, right, middle, back, forward
}

enum KeyPhase: String, Decodable {
    case down, up
}

/// What a `raw_key` does. `flags` is a modifier change (`flagsChanged`).
enum RawKeyPhase: String, Decodable {
    case down, up, flags
}

/// A scroll gesture's phase, as macOS's integer (`CGScrollPhase`; 0 is no phase).
enum ScrollPhase: Int64 {
    case none = 0
    case began = 1
    case changed = 2
    case ended = 4
    case cancelled = 8
    case mayBegin = 128
}

/// The momentum after a gesture, as macOS's integer (`CGMomentumScrollPhase`).
enum MomentumPhase: Int64 {
    case none = 0
    case begin = 1
    case `continue` = 2
    case end = 3
}

struct PointerEvent {
    var epoch: UInt64
    var kind: PointerKind
    var x: Double
    var y: Double
    var button: MouseButtonName?
    var clickCount: Int?
    var dx: Double?
    var dy: Double?
    var precise: Bool?
    var mods: UInt32
    /// Scroll only: macOS's fractional fixed-point deltas.
    var fixedDx: Double? = nil
    var fixedDy: Double? = nil
    /// A trackpad or Magic Mouse rather than a wheel.
    var isContinuous: Bool? = nil
    var scrollPhase: ScrollPhase? = nil
    var momentumPhase: MomentumPhase? = nil

    /// Whether this scroll is a complete macOS scroll event: `dx` and `dy` are then whole
    /// point deltas and `fixedDx` and `fixedDy` the fractional ones. Without any of these
    /// fields, a scroll keeps its original meaning.
    var isCompleteScroll: Bool {
        fixedDx != nil || fixedDy != nil || isContinuous != nil || scrollPhase != nil || momentumPhase != nil
    }
}

struct KeyEvent {
    var epoch: UInt64
    var phase: KeyPhase
    var key: String
    var mods: UInt32
}

/// A physical key as a macOS virtual keycode (`kVK_*`).
struct RawKeyEvent {
    var epoch: UInt64
    var phase: RawKeyPhase
    var keycode: UInt16
    var mods: UInt32
}

/// A `configure`. Absent fields keep their current value.
struct ConfigureRequest: Equatable {
    var maxWidth: UInt32?
    var maxHeight: UInt32?
    var fps: UInt32?
    var mode: DisplayMode?
    /// The client's view in points, for `dynamic`.
    var logicalWidth: UInt32?
    var logicalHeight: UInt32?
    /// Codecs the client can decode. Absent keeps the current codec preference.
    var codecs: [VideoCodec]?
}

/// A JSON message the helper receives (`ScreenClientMessage` in Rust).
enum ClientMessage: Decodable {
    case configure(ConfigureRequest)
    case requestKeyframe
    case pointer(PointerEvent)
    case key(KeyEvent)
    case rawKey(RawKeyEvent)
    case text(epoch: UInt64, text: String)
    case releaseAll
    case setClipboard(text: String)
    case getClipboard
    case claimControl
    case ping(ts: UInt64?)
    /// Stops capture and encoding; the socket and the display stay in place.
    case pause
    /// Ends a `pause` with a fresh `config`, decoder record and keyframe.
    case resume

    private enum Key: String, CodingKey {
        case type
        case maxWidth = "max_width"
        case maxHeight = "max_height"
        case fps
        case mode
        case logicalWidth = "logical_width"
        case logicalHeight = "logical_height"
        case codecs
        case epoch
        case kind
        case x
        case y
        case button
        case clickCount = "click_count"
        case dx
        case dy
        case precise
        case mods
        case fixedDx = "fixed_dx"
        case fixedDy = "fixed_dy"
        case isContinuous = "is_continuous"
        case scrollPhase = "scroll_phase"
        case momentumPhase = "momentum_phase"
        case phase
        case key
        case keycode
        case text
        case ts
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: Key.self)
        let type = try c.decode(String.self, forKey: .type)
        switch type {
        case "configure":
            self = .configure(ConfigureRequest(
                maxWidth: try c.decodeIfPresent(UInt32.self, forKey: .maxWidth),
                maxHeight: try c.decodeIfPresent(UInt32.self, forKey: .maxHeight),
                fps: try c.decodeIfPresent(UInt32.self, forKey: .fps),
                // A mode this helper does not know keeps the current one.
                mode: try c.decodeIfPresent(String.self, forKey: .mode).flatMap(DisplayMode.init(rawValue:)),
                logicalWidth: try c.decodeIfPresent(UInt32.self, forKey: .logicalWidth),
                logicalHeight: try c.decodeIfPresent(UInt32.self, forKey: .logicalHeight),
                // Unknown codec names are ignored; absent keeps the current list.
                codecs: try c.decodeIfPresent([String].self, forKey: .codecs)?.compactMap(VideoCodec.init(rawValue:))
            ))
        case "request_keyframe":
            self = .requestKeyframe
        case "pointer":
            self = .pointer(PointerEvent(
                epoch: try c.decode(UInt64.self, forKey: .epoch),
                kind: try c.decode(PointerKind.self, forKey: .kind),
                x: try c.decode(Double.self, forKey: .x),
                y: try c.decode(Double.self, forKey: .y),
                button: try c.decodeIfPresent(MouseButtonName.self, forKey: .button),
                clickCount: try c.decodeIfPresent(Int.self, forKey: .clickCount),
                dx: try c.decodeIfPresent(Double.self, forKey: .dx),
                dy: try c.decodeIfPresent(Double.self, forKey: .dy),
                precise: try c.decodeIfPresent(Bool.self, forKey: .precise),
                mods: Self.mods(try c.decode(UInt64.self, forKey: .mods)),
                fixedDx: try c.decodeIfPresent(Double.self, forKey: .fixedDx),
                fixedDy: try c.decodeIfPresent(Double.self, forKey: .fixedDy),
                isContinuous: try c.decodeIfPresent(Bool.self, forKey: .isContinuous),
                scrollPhase: try c.decodeIfPresent(Int64.self, forKey: .scrollPhase).map { raw in
                    guard let phase = ScrollPhase(rawValue: raw) else {
                        throw DecodingError.dataCorruptedError(
                            forKey: .scrollPhase, in: c, debugDescription: "unknown scroll phase"
                        )
                    }
                    return phase
                },
                momentumPhase: try c.decodeIfPresent(Int64.self, forKey: .momentumPhase).map { raw in
                    guard let phase = MomentumPhase(rawValue: raw) else {
                        throw DecodingError.dataCorruptedError(
                            forKey: .momentumPhase, in: c, debugDescription: "unknown momentum phase"
                        )
                    }
                    return phase
                }
            ))
        case "key":
            self = .key(KeyEvent(
                epoch: try c.decode(UInt64.self, forKey: .epoch),
                phase: try c.decode(KeyPhase.self, forKey: .phase),
                key: try c.decode(String.self, forKey: .key),
                mods: Self.mods(try c.decode(UInt64.self, forKey: .mods))
            ))
        case "raw_key":
            self = .rawKey(RawKeyEvent(
                epoch: try c.decode(UInt64.self, forKey: .epoch),
                phase: try c.decode(RawKeyPhase.self, forKey: .phase),
                keycode: try c.decode(UInt16.self, forKey: .keycode),
                mods: Self.mods(try c.decode(UInt64.self, forKey: .mods))
            ))
        case "text":
            self = .text(
                epoch: try c.decode(UInt64.self, forKey: .epoch),
                text: try c.decode(String.self, forKey: .text)
            )
        case "release_all":
            self = .releaseAll
        case "set_clipboard":
            self = .setClipboard(text: try c.decode(String.self, forKey: .text))
        case "get_clipboard":
            self = .getClipboard
        case "claim_control":
            // Legacy: the service accepts it as a no-op and does not forward it.
            self = .claimControl
        case "ping":
            self = .ping(ts: try c.decodeIfPresent(UInt64.self, forKey: .ts))
        case "pause":
            self = .pause
        case "resume":
            self = .resume
        default:
            throw DecodingError.dataCorruptedError(
                forKey: .type, in: c, debugDescription: "unknown message type"
            )
        }
    }

    /// Keeps only the defined bits; the rest are ignored, as the protocol says.
    private static func mods(_ raw: UInt64) -> UInt32 {
        UInt32(truncatingIfNeeded: raw) & Mods.all
    }
}

// MARK: - Framing

enum Framing {
    /// One UDS frame: `[u32 big-endian len][u8 tag][payload]`, or nil when `len` would exceed
    /// the limit.
    static func frame(_ tag: FrameTag, payload: Data) -> Data? {
        let len = payload.count + 1
        guard len <= ScreenProtocol.maxFrameBytes else { return nil }
        var frame = Data(capacity: ScreenProtocol.lengthPrefixBytes + len)
        appendHeader(to: &frame, tag: tag, len: len)
        frame.append(payload)
        return frame
    }

    /// A JSON message as one frame.
    static func json(_ message: HelperMessage) -> Data? {
        let encoder = JSONEncoder()
        guard let payload = try? encoder.encode(message) else { return nil }
        return frame(.json, payload: payload)
    }

    /// Appends the length prefix and tag for a frame whose `len` (tag plus payload) is `len`.
    static func appendHeader(to data: inout Data, tag: FrameTag, len: Int) {
        let n = UInt32(truncatingIfNeeded: len)
        data.append(UInt8(truncatingIfNeeded: n >> 24))
        data.append(UInt8(truncatingIfNeeded: n >> 16))
        data.append(UInt8(truncatingIfNeeded: n >> 8))
        data.append(UInt8(truncatingIfNeeded: n))
        data.append(tag.rawValue)
    }
}

enum FrameError: Error, CustomStringConvertible {
    case empty
    case tooLarge(Int)
    case unknownTag(UInt8)

    var description: String {
        switch self {
        case .empty: return "frame has no tag"
        case let .tooLarge(len): return "frame of \(len) bytes is above the 16 MiB limit"
        case let .unknownTag(tag): return "unknown frame tag 0x" + String(tag, radix: 16)
        }
    }
}

/// Splits a byte stream into frames. A frame's length is checked as soon as its prefix is in,
/// so an oversized frame fails before its body is buffered. The buffer holds at most one
/// frame plus one read.
struct FrameDecoder {
    struct Frame {
        let tag: FrameTag
        let payload: Data
    }

    private var buffer: [UInt8] = []
    private var start = 0

    mutating func append(_ bytes: UnsafeRawBufferPointer) {
        if start > 0 {
            buffer.removeFirst(start)
            start = 0
        }
        buffer.append(contentsOf: bytes)
    }

    /// The next complete frame, or nil until more bytes arrive.
    mutating func next() throws -> Frame? {
        let available = buffer.count - start
        guard available >= ScreenProtocol.lengthPrefixBytes else { return nil }
        let len = Int(buffer[start]) << 24
            | Int(buffer[start + 1]) << 16
            | Int(buffer[start + 2]) << 8
            | Int(buffer[start + 3])
        guard len >= 1 else { throw FrameError.empty }
        guard len <= ScreenProtocol.maxFrameBytes else { throw FrameError.tooLarge(len) }
        guard available >= ScreenProtocol.lengthPrefixBytes + len else { return nil }
        let tagByte = buffer[start + ScreenProtocol.lengthPrefixBytes]
        guard let tag = FrameTag(rawValue: tagByte) else { throw FrameError.unknownTag(tagByte) }
        let payloadStart = start + ScreenProtocol.lengthPrefixBytes + 1
        let payloadEnd = start + ScreenProtocol.lengthPrefixBytes + len
        let payload = Data(buffer[payloadStart..<payloadEnd])
        start = payloadEnd
        if start == buffer.count {
            buffer.removeAll(keepingCapacity: buffer.capacity <= 1024 * 1024)
            start = 0
        }
        return Frame(tag: tag, payload: payload)
    }
}
