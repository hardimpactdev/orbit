import CoreGraphics
import Foundation

/// Why an input event was refused. `code` is the protocol's error code.
struct InputError: Error {
    let code: String
    let message: String
}

/// Posts a session's input through its own private event source and tracks what it holds,
/// so everything can be released. Not thread-safe: use it from the session queue only.
final class InputInjector {
    /// The largest `text` typed in one message, in UTF-8 bytes.
    static let maxTextBytes = 1024 * 1024
    /// UTF-16 code units per typed event.
    static let textChunk = 20

    private let source: CGEventSource?
    /// The display that pointer coordinates are normalized to: the one being captured. The
    /// session sets it with each stream configuration; until then, the main display.
    var displayID: CGDirectDisplayID = CGMainDisplayID()
    private var heldKeys: Set<CGKeyCode> = []
    private var heldButtons: Set<Button> = []
    private var lastLocation: CGPoint?
    /// Modifier flags this session's events put in the system's flag state. Posting a key or
    /// button with modifier flags leaves them there until an event clears them, so a stateless
    /// `Cmd+V` would otherwise leave Command down for every app, even after the session ends.
    private var latchedFlags: CGEventFlags = []

    private enum Button: Hashable {
        case left, right, middle

        init(_ name: MouseButtonName?) {
            switch name {
            case .some(.right): self = .right
            case .some(.middle): self = .middle
            case .some(.left), .none: self = .left
            }
        }

        var cgButton: CGMouseButton {
            switch self {
            case .left: return .left
            case .right: return .right
            case .middle: return .center
            }
        }

        var downType: CGEventType {
            switch self {
            case .left: return .leftMouseDown
            case .right: return .rightMouseDown
            case .middle: return .otherMouseDown
            }
        }

        var upType: CGEventType {
            switch self {
            case .left: return .leftMouseUp
            case .right: return .rightMouseUp
            case .middle: return .otherMouseUp
            }
        }

        var dragType: CGEventType {
            switch self {
            case .left: return .leftMouseDragged
            case .right: return .rightMouseDragged
            case .middle: return .otherMouseDragged
            }
        }

        var number: Int64 {
            switch self {
            case .left: return 0
            case .right: return 1
            case .middle: return 2
            }
        }
    }

    init() {
        source = CGEventSource(stateID: .privateState)
        if source == nil {
            connLog("could not create a private event source; input is off for this session")
        }
    }

    var holdsInput: Bool { !heldKeys.isEmpty || !heldButtons.isEmpty || !latchedFlags.isEmpty }

    // MARK: Flags

    static func flags(_ mods: UInt32) -> CGEventFlags {
        var flags: CGEventFlags = []
        if mods & Mods.shift != 0 { flags.insert(.maskShift) }
        if mods & Mods.control != 0 { flags.insert(.maskControl) }
        if mods & Mods.option != 0 { flags.insert(.maskAlternate) }
        if mods & Mods.command != 0 { flags.insert(.maskCommand) }
        if mods & Mods.capsLock != 0 { flags.insert(.maskAlphaShift) }
        if mods & Mods.function != 0 { flags.insert(.maskSecondaryFn) }
        return flags
    }

    // MARK: Pointer

    func pointer(_ event: PointerEvent) throws {
        guard let source else { throw Self.noSource }
        guard event.x.isFinite, event.y.isFinite else {
            throw InputError(code: "invalid_pointer", message: "pointer coordinates must be numbers")
        }
        let point = displayPoint(x: event.x, y: event.y)
        let flags = Self.flags(event.mods)
        switch event.kind {
        case .move:
            let type: CGEventType
            let cgButton: CGMouseButton
            if let held = [Button.left, .right, .middle].first(where: { heldButtons.contains($0) }) {
                type = held.dragType
                cgButton = held.cgButton
            } else {
                type = .mouseMoved
                cgButton = .left
            }
            try post(mouse: type, at: point, button: cgButton, flags: flags, source: source)
        case .down, .up:
            let button = Button(event.button)
            let isDown = event.kind == .down
            let clicks = Int64(min(max(event.clickCount ?? 1, 1), 255))
            guard let cgEvent = CGEvent(
                mouseEventSource: source,
                mouseType: isDown ? button.downType : button.upType,
                mouseCursorPosition: point,
                mouseButton: button.cgButton
            ) else {
                throw Self.noEvent
            }
            cgEvent.setIntegerValueField(.mouseEventClickState, value: clicks)
            cgEvent.setIntegerValueField(.mouseEventButtonNumber, value: button.number)
            cgEvent.flags = flags
            cgEvent.post(tap: .cghidEventTap)
            latch(flags)
            if isDown {
                heldButtons.insert(button)
            } else {
                heldButtons.remove(button)
                settleFlags(source: source)
            }
        case .scroll:
            let dx = event.dx ?? 0
            let dy = event.dy ?? 0
            guard dx.isFinite, dy.isFinite else {
                throw InputError(code: "invalid_pointer", message: "scroll deltas must be numbers")
            }
            guard let cgEvent = CGEvent(
                scrollWheelEvent2Source: source,
                units: event.precise == true ? .pixel : .line,
                wheelCount: 2,
                wheel1: Self.int32(dy),
                wheel2: Self.int32(dx),
                wheel3: 0
            ) else {
                throw Self.noEvent
            }
            cgEvent.location = point
            cgEvent.flags = flags
            cgEvent.post(tap: .cghidEventTap)
            latch(flags)
            settleFlags(source: source)
        }
        lastLocation = point
    }

    // MARK: Keys

    func key(_ event: KeyEvent) throws {
        guard let source else { throw Self.noSource }
        guard let keyCode = KeyMap.code(for: event.key) else {
            throw InputError(code: "unknown_key", message: "unknown key name")
        }
        let isDown = event.phase == .down
        guard let cgEvent = CGEvent(keyboardEventSource: source, virtualKey: keyCode, keyDown: isDown) else {
            throw Self.noEvent
        }
        var flags = Self.flags(event.mods)
        if let modifier = KeyMap.modifierFlag(for: keyCode) {
            // A modifier key changes the flags. The stateless `mods` should already say so;
            // make the event agree with its own key in case it does not.
            if isDown {
                flags.insert(modifier)
            } else if !heldKeys.contains(where: { $0 != keyCode && KeyMap.modifierFlag(for: $0) == modifier }) {
                flags.remove(modifier)
            }
            cgEvent.type = .flagsChanged
        } else if isDown && heldKeys.contains(keyCode) {
            cgEvent.setIntegerValueField(.keyboardEventAutorepeat, value: 1)
        }
        cgEvent.flags = flags
        cgEvent.post(tap: .cghidEventTap)
        let isModifier = KeyMap.modifierFlag(for: keyCode) != nil
        if isModifier {
            // A flagsChanged event states the whole set.
            latchedFlags = flags.intersection(Self.heldModifierMasks)
        } else {
            latch(flags)
        }
        if isDown {
            heldKeys.insert(keyCode)
        } else {
            heldKeys.remove(keyCode)
            if !isModifier {
                settleFlags(source: source)
            }
        }
    }

    // MARK: Text

    /// Types `text` as Unicode, independent of the keyboard layout, with no modifiers. A single
    /// US-ASCII character goes on its own US keycode (Shift for its shifted half) as well, so
    /// apps that read raw keycodes (terminals, GPUI views, games) see the right key, not `A`.
    func text(_ text: String) throws {
        guard let source else { throw Self.noSource }
        guard text.utf8.count <= Self.maxTextBytes else {
            throw InputError(code: "text_too_large", message: "text is above 1 MiB")
        }
        if let (keyCode, shifted) = KeyMap.asciiKey(for: text) {
            try type(keyCode: keyCode, shifted: shifted, text: text, source: source)
            return
        }
        let units = Array(text.utf16)
        var start = 0
        while start < units.count {
            var end = min(start + Self.textChunk, units.count)
            // Never split a surrogate pair: end after a high surrogate moves back one.
            if end < units.count, UTF16.isLeadSurrogate(units[end - 1]), end - 1 > start {
                end -= 1
            }
            let chunk = Array(units[start..<end])
            for keyDown in [true, false] {
                guard let cgEvent = CGEvent(keyboardEventSource: source, virtualKey: 0, keyDown: keyDown) else {
                    throw Self.noEvent
                }
                cgEvent.flags = []
                chunk.withUnsafeBufferPointer { buffer in
                    cgEvent.keyboardSetUnicodeString(stringLength: buffer.count, unicodeString: buffer.baseAddress)
                }
                cgEvent.post(tap: .cghidEventTap)
            }
            start = end
        }
    }

    /// Taps `keyCode` carrying `text`. A shifted key goes between a left-Shift `flagsChanged`
    /// down and up, so Shift is released even if posting the key fails. A Shift key this
    /// session holds already stays down.
    private func type(keyCode: CGKeyCode, shifted: Bool, text: String, source: CGEventSource) throws {
        let shiftKey: CGKeyCode = 0x38
        let flags: CGEventFlags = shifted ? .maskShift : []
        let synthesizeShift = shifted && !heldModifierFlags.contains(.maskShift)
        if synthesizeShift {
            guard let down = CGEvent(keyboardEventSource: source, virtualKey: shiftKey, keyDown: true) else {
                throw Self.noEvent
            }
            down.type = .flagsChanged
            down.flags = .maskShift
            down.post(tap: .cghidEventTap)
        }
        defer {
            if synthesizeShift, let up = CGEvent(keyboardEventSource: source, virtualKey: shiftKey, keyDown: false) {
                up.type = .flagsChanged
                up.flags = []
                up.post(tap: .cghidEventTap)
            }
        }
        let units = Array(text.utf16)
        for keyDown in [true, false] {
            guard let cgEvent = CGEvent(keyboardEventSource: source, virtualKey: keyCode, keyDown: keyDown) else {
                throw Self.noEvent
            }
            cgEvent.flags = flags
            units.withUnsafeBufferPointer { buffer in
                cgEvent.keyboardSetUnicodeString(stringLength: buffer.count, unicodeString: buffer.baseAddress)
            }
            cgEvent.post(tap: .cghidEventTap)
        }
    }

    // MARK: Release

    /// Releases every held key (modifiers included) and mouse button, with no flags.
    func releaseAll() {
        guard let source, holdsInput else { return }
        for keyCode in heldKeys {
            guard let cgEvent = CGEvent(keyboardEventSource: source, virtualKey: keyCode, keyDown: false) else {
                continue
            }
            if KeyMap.modifierFlag(for: keyCode) != nil {
                cgEvent.type = .flagsChanged
            }
            cgEvent.flags = []
            cgEvent.post(tap: .cghidEventTap)
        }
        latchedFlags.subtract(heldModifierFlags)
        heldKeys.removeAll()
        let location = lastLocation ?? CGEvent(source: nil)?.location ?? .zero
        for button in heldButtons {
            guard let cgEvent = CGEvent(
                mouseEventSource: source,
                mouseType: button.upType,
                mouseCursorPosition: location,
                mouseButton: button.cgButton
            ) else {
                continue
            }
            cgEvent.setIntegerValueField(.mouseEventButtonNumber, value: button.number)
            cgEvent.flags = []
            cgEvent.post(tap: .cghidEventTap)
        }
        heldButtons.removeAll()
        settleFlags(source: source)
    }

    // MARK: Helpers

    /// The modifier flags of the modifier keys this session holds.
    private var heldModifierFlags: CGEventFlags {
        heldKeys.reduce(into: CGEventFlags()) { flags, code in
            if let flag = KeyMap.modifierFlag(for: code) { flags.insert(flag) }
        }
    }

    /// Remembers the modifier flags an event carried. Caps Lock is a toggle, not held.
    private func latch(_ flags: CGEventFlags) {
        latchedFlags.formUnion(flags.intersection(Self.heldModifierMasks))
    }

    /// Releases modifier flags no held modifier key backs, as a real keyboard's key-up does:
    /// one `flagsChanged` per modifier, down to the held set.
    private func settleFlags(source: CGEventSource) {
        var flags = latchedFlags.union(heldModifierFlags)
        for (mask, code) in Self.modifierKeys where latchedFlags.contains(mask) && !heldModifierFlags.contains(mask) {
            flags.remove(mask)
            guard let cgEvent = CGEvent(keyboardEventSource: source, virtualKey: code, keyDown: false) else {
                continue
            }
            cgEvent.type = .flagsChanged
            cgEvent.flags = flags
            cgEvent.post(tap: .cghidEventTap)
        }
        latchedFlags = heldModifierFlags
    }

    private static let heldModifierMasks: CGEventFlags = [
        .maskShift, .maskControl, .maskAlternate, .maskCommand, .maskSecondaryFn,
    ]
    /// Each held modifier's flag and the left-hand key that releases it.
    private static let modifierKeys: [(CGEventFlags, CGKeyCode)] = [
        (.maskCommand, 0x37), (.maskShift, 0x38), (.maskAlternate, 0x3A), (.maskControl, 0x3B),
        (.maskSecondaryFn, 0x3F),
    ]

    private static let noSource = InputError(code: "input_unavailable", message: "no event source")
    private static let noEvent = InputError(code: "input_failed", message: "could not create the event")

    private func post(
        mouse type: CGEventType,
        at point: CGPoint,
        button: CGMouseButton,
        flags: CGEventFlags,
        source: CGEventSource
    ) throws {
        guard let cgEvent = CGEvent(
            mouseEventSource: source,
            mouseType: type,
            mouseCursorPosition: point,
            mouseButton: button
        ) else {
            throw Self.noEvent
        }
        cgEvent.flags = flags
        cgEvent.post(tap: .cghidEventTap)
    }

    /// Maps normalized coordinates to the captured display (`displayID`), in global points.
    /// A display that went away falls back to the main one.
    private func displayPoint(x: Double, y: Double) -> CGPoint {
        var bounds = CGDisplayBounds(displayID)
        if bounds.isEmpty { bounds = CGDisplayBounds(CGMainDisplayID()) }
        let nx = min(max(x, 0), 1)
        let ny = min(max(y, 0), 1)
        let px = min(Double(bounds.width) * nx, max(Double(bounds.width) - 1, 0))
        let py = min(Double(bounds.height) * ny, max(Double(bounds.height) - 1, 0))
        return CGPoint(x: Double(bounds.minX) + px, y: Double(bounds.minY) + py)
    }

    private static func int32(_ value: Double) -> Int32 {
        let rounded = value.rounded()
        if rounded >= Double(Int32.max) { return Int32.max }
        if rounded <= Double(Int32.min) { return Int32.min }
        return Int32(rounded)
    }
}

/// Key names to ANSI virtual keycodes (`HIToolbox/Events.h`, `kVK_*`).
enum KeyMap {
    static func code(for name: String) -> CGKeyCode? {
        if let code = codes[name] { return code }
        return codes[name.lowercased()]
    }

    /// The US-layout key that types `text`, and whether it needs Shift. Nil unless `text` is
    /// one printable US-ASCII character (`a`-`z`, `A`-`Z`, digits, space, US punctuation).
    static func asciiKey(for text: String) -> (CGKeyCode, Bool)? {
        guard text.unicodeScalars.count == 1, let scalar = text.unicodeScalars.first,
              scalar.isASCII
        else {
            return nil
        }
        let char = Character(scalar)
        if let code = unshiftedASCII[char] { return (code, false) }
        if let base = shiftedASCII[char], let code = unshiftedASCII[base] { return (code, true) }
        return nil
    }

    /// Unshifted printable US-ASCII characters and their keycodes.
    private static let unshiftedASCII: [Character: CGKeyCode] = {
        var map: [Character: CGKeyCode] = [:]
        for char in "abcdefghijklmnopqrstuvwxyz0123456789-=[]\\;',./` " {
            if let code = codes[String(char)] { map[char] = code }
        }
        return map
    }()

    /// Shifted printable US-ASCII characters and the unshifted character on the same key.
    private static let shiftedASCII: [Character: Character] = {
        var map: [Character: Character] = [:]
        for letter in "abcdefghijklmnopqrstuvwxyz" {
            map[Character(letter.uppercased())] = letter
        }
        for (shifted, base) in zip("!@#$%^&*()_+{}|:\"<>?~", "1234567890-=[]\\;',./`") {
            map[shifted] = base
        }
        return map
    }()

    /// The flag a modifier keycode controls, or nil for other keys.
    static func modifierFlag(for code: CGKeyCode) -> CGEventFlags? {
        switch code {
        case 0x38, 0x3C: return .maskShift
        case 0x3B, 0x3E: return .maskControl
        case 0x3A, 0x3D: return .maskAlternate
        case 0x37, 0x36: return .maskCommand
        case 0x39: return .maskAlphaShift
        case 0x3F: return .maskSecondaryFn
        default: return nil
        }
    }

    private static let codes: [String: CGKeyCode] = {
        var map: [String: CGKeyCode] = [
            // Letters
            "a": 0x00, "s": 0x01, "d": 0x02, "f": 0x03, "h": 0x04, "g": 0x05, "z": 0x06,
            "x": 0x07, "c": 0x08, "v": 0x09, "b": 0x0B, "q": 0x0C, "w": 0x0D, "e": 0x0E,
            "r": 0x0F, "y": 0x10, "t": 0x11, "o": 0x1F, "u": 0x20, "i": 0x22, "p": 0x23,
            "l": 0x25, "j": 0x26, "k": 0x28, "n": 0x2D, "m": 0x2E,
            // Digits
            "1": 0x12, "2": 0x13, "3": 0x14, "4": 0x15, "6": 0x16, "5": 0x17, "9": 0x19,
            "7": 0x1A, "8": 0x1C, "0": 0x1D,
            // Punctuation
            "=": 0x18, "equal": 0x18, "-": 0x1B, "minus": 0x1B,
            "]": 0x1E, "bracketright": 0x1E, "[": 0x21, "bracketleft": 0x21,
            "'": 0x27, "quote": 0x27, ";": 0x29, "semicolon": 0x29,
            "\\": 0x2A, "backslash": 0x2A, ",": 0x2B, "comma": 0x2B,
            "/": 0x2C, "slash": 0x2C, ".": 0x2F, "period": 0x2F,
            "`": 0x32, "backquote": 0x32, "grave": 0x32,
            // Editing and navigation
            "enter": 0x24, "return": 0x24, "tab": 0x30, "space": 0x31, " ": 0x31,
            "backspace": 0x33, "escape": 0x35, "esc": 0x35,
            "delete": 0x75, "forwarddelete": 0x75, "help": 0x72, "insert": 0x72,
            "home": 0x73, "end": 0x77, "pageup": 0x74, "pagedown": 0x79,
            "left": 0x7B, "arrowleft": 0x7B, "right": 0x7C, "arrowright": 0x7C,
            "down": 0x7D, "arrowdown": 0x7D, "up": 0x7E, "arrowup": 0x7E,
            // Function keys
            "f1": 0x7A, "f2": 0x78, "f3": 0x63, "f4": 0x76, "f5": 0x60, "f6": 0x61,
            "f7": 0x62, "f8": 0x64, "f9": 0x65, "f10": 0x6D, "f11": 0x67, "f12": 0x6F,
            "f13": 0x69, "f14": 0x6B, "f15": 0x71, "f16": 0x6A, "f17": 0x40, "f18": 0x4F,
            "f19": 0x50, "f20": 0x5A,
            // Modifiers
            "shift": 0x38, "shiftleft": 0x38, "shiftright": 0x3C, "rightshift": 0x3C,
            "control": 0x3B, "ctrl": 0x3B, "controlleft": 0x3B,
            "controlright": 0x3E, "rightcontrol": 0x3E,
            "option": 0x3A, "alt": 0x3A, "altleft": 0x3A, "optionleft": 0x3A,
            "altright": 0x3D, "optionright": 0x3D, "rightoption": 0x3D, "rightalt": 0x3D,
            "command": 0x37, "meta": 0x37, "cmd": 0x37, "metaleft": 0x37, "commandleft": 0x37,
            "metaright": 0x36, "commandright": 0x36, "rightcommand": 0x36, "rightmeta": 0x36,
            "capslock": 0x39, "fn": 0x3F, "function": 0x3F,
            // Keypad
            "numpad0": 0x52, "numpad1": 0x53, "numpad2": 0x54, "numpad3": 0x55,
            "numpad4": 0x56, "numpad5": 0x57, "numpad6": 0x58, "numpad7": 0x59,
            "numpad8": 0x5B, "numpad9": 0x5C, "numpaddecimal": 0x41, "numpadmultiply": 0x43,
            "numpadadd": 0x45, "numpadsubtract": 0x4E, "numpaddivide": 0x4B,
            "numpadenter": 0x4C, "numpadequal": 0x51, "numlock": 0x47, "clear": 0x47,
        ]
        // DOM `KeyboardEvent.code` names for letters and digits: "keya", "digit1".
        for letter in "abcdefghijklmnopqrstuvwxyz" {
            if let code = map[String(letter)] { map["key\(letter)"] = code }
        }
        for digit in "0123456789" {
            if let code = map[String(digit)] { map["digit\(digit)"] = code }
        }
        return map
    }()
}
