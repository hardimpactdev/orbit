import CoreGraphics
import Foundation

/// Why an input event was refused. `code` is the protocol's error code.
struct InputError: Error {
    let code: String
    let message: String
}

/// The event source an event goes through. `key`, `text` and pointer events use the session's
/// private source; `raw_key` uses the HID system's, so system shortcuts such as Cmd+Space and
/// Cmd+Tab see its modifiers as they would a local keyboard's.
enum InputOrigin: Equatable {
    case legacy
    case raw
}

/// Posts a session's input and tracks what it holds, so everything can be released. Not
/// thread-safe: use it from the session queue only.
///
/// One record covers both sources: a key is held once, by the source that pressed it, and is
/// released through that source. Events from one source carry the modifiers the other holds,
/// so a click, scroll, `key` or `text` never releases a modifier a raw key holds.
final class InputInjector {
    /// The largest `text` typed in one message, in UTF-8 bytes.
    static let maxTextBytes = 1024 * 1024
    /// UTF-16 code units per typed event.
    static let textChunk = 20

    /// Posts one event created on `origin`'s source.
    typealias Poster = (CGEvent, InputOrigin) -> Void

    private let legacySource: CGEventSource?
    private let rawSource: CGEventSource?
    private let post: Poster
    /// The display that pointer coordinates are normalized to: the one being captured. The
    /// session sets it with each stream configuration; until then, the main display.
    var displayID: CGDirectDisplayID = CGMainDisplayID()
    /// Every held key and the source that pressed it.
    private var heldKeys: [CGKeyCode: InputOrigin] = [:]
    private var heldButtons: Set<Button> = []
    private var lastLocation: CGPoint?
    /// Modifier flags stateless input (`key`, pointer) put in the system's flag state that no
    /// held key or raw snapshot backs. Posting a key or button with modifier flags leaves them
    /// there until an event clears them, so a stateless `Cmd+V` would otherwise leave Command
    /// down for every app, even after the session ends.
    private var latchedFlags: CGEventFlags = []
    /// Modifiers a raw key's `mods` named that no held key backs: held on the viewer since
    /// before this session saw a press (before focus, or across a release of everything).
    /// Every event carries them, like a raw-held key's, until a raw snapshot stops naming them
    /// or everything is released; both release them through the HID source.
    private var snapshotFlags: CGEventFlags = []
    /// The phase that ends the scroll gesture in progress, if one is.
    private var openScroll: ScrollPhase?
    /// Whether momentum scrolling is in progress.
    private var openMomentum = false

    private enum Button: Hashable, CaseIterable {
        case left, right, middle, back, forward

        init(_ name: MouseButtonName?) {
            switch name {
            case .some(.right): self = .right
            case .some(.middle): self = .middle
            case .some(.back): self = .back
            case .some(.forward): self = .forward
            case .some(.left), .none: self = .left
            }
        }

        var cgButton: CGMouseButton {
            switch self {
            case .left: return .left
            case .right: return .right
            case .middle: return .center
            // Buttons above the third have no case of their own; the button number field
            // names them.
            case .back, .forward: return CGMouseButton(rawValue: UInt32(number)) ?? .center
            }
        }

        var downType: CGEventType {
            switch self {
            case .left: return .leftMouseDown
            case .right: return .rightMouseDown
            case .middle, .back, .forward: return .otherMouseDown
            }
        }

        var upType: CGEventType {
            switch self {
            case .left: return .leftMouseUp
            case .right: return .rightMouseUp
            case .middle, .back, .forward: return .otherMouseUp
            }
        }

        var dragType: CGEventType {
            switch self {
            case .left: return .leftMouseDragged
            case .right: return .rightMouseDragged
            case .middle, .back, .forward: return .otherMouseDragged
            }
        }

        var number: Int64 {
            switch self {
            case .left: return 0
            case .right: return 1
            case .middle: return 2
            case .back: return 3
            case .forward: return 4
            }
        }
    }

    init(post: @escaping Poster = { event, _ in event.post(tap: .cghidEventTap) }) {
        self.post = post
        legacySource = CGEventSource(stateID: .privateState)
        rawSource = CGEventSource(stateID: .hidSystemState)
        if legacySource == nil {
            connLog("could not create a private event source; input is off for this session")
        }
        if rawSource == nil {
            connLog("could not create the HID system event source; raw keys are off for this session")
        }
    }

    var holdsInput: Bool {
        !heldKeys.isEmpty || !heldButtons.isEmpty || !latchedFlags.isEmpty || !snapshotFlags.isEmpty
            || openScroll != nil || openMomentum
    }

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
        guard let source = legacySource else { throw Self.noSource }
        guard event.x.isFinite, event.y.isFinite else {
            throw InputError(code: "invalid_pointer", message: "pointer coordinates must be numbers")
        }
        let point = displayPoint(x: event.x, y: event.y)
        let flags = Self.flags(event.mods).union(rawHeldFlags)
        switch event.kind {
        case .move:
            if let held = Button.allCases.first(where: { heldButtons.contains($0) }) {
                try post(mouse: held.dragType, at: point, button: held, flags: flags, source: source)
            } else {
                try post(mouse: .mouseMoved, at: point, button: nil, flags: flags, source: source)
            }
            // A move's modifiers sit in the flag state like a click's: remember them, so a raw
            // release or a release of everything clears them.
            latch(flags)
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
            post(cgEvent, .legacy)
            latch(flags)
            if isDown {
                heldButtons.insert(button)
            } else {
                heldButtons.remove(button)
                settleFlags()
            }
        case .scroll:
            if event.isCompleteScroll {
                try completeScroll(event, at: point, flags: flags, source: source)
            } else {
                try scroll(event, at: point, flags: flags, source: source)
            }
            latch(flags)
            settleFlags()
        }
        lastLocation = point
    }

    /// A scroll in its original meaning: `dx` and `dy` in lines, or in pixels when `precise`.
    private func scroll(_ event: PointerEvent, at point: CGPoint, flags: CGEventFlags, source: CGEventSource) throws {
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
        post(cgEvent, .legacy)
    }

    /// A complete macOS scroll event: whole point deltas in `dx` and `dy`, fractional
    /// fixed-point deltas in `fixedDx` and `fixedDy`, and the device kind and phases as macOS
    /// reported them. An event with no movement but a phase still goes out: it starts or ends
    /// a gesture.
    private func completeScroll(_ event: PointerEvent, at point: CGPoint, flags: CGEventFlags, source: CGEventSource) throws {
        let dx = event.dx ?? 0
        let dy = event.dy ?? 0
        guard dx.isFinite, dy.isFinite, event.fixedDx?.isFinite ?? true, event.fixedDy?.isFinite ?? true else {
            throw InputError(code: "invalid_pointer", message: "scroll deltas must be numbers")
        }
        let pointDy = Self.int32(dy)
        let pointDx = Self.int32(dx)
        guard let cgEvent = CGEvent(
            scrollWheelEvent2Source: source,
            units: .pixel,
            wheelCount: 2,
            wheel1: pointDy,
            wheel2: pointDx,
            wheel3: 0
        ) else {
            throw Self.noEvent
        }
        cgEvent.location = point
        cgEvent.flags = flags
        cgEvent.setIntegerValueField(.scrollWheelEventPointDeltaAxis1, value: Int64(pointDy))
        cgEvent.setIntegerValueField(.scrollWheelEventPointDeltaAxis2, value: Int64(pointDx))
        if let fixedDy = event.fixedDy {
            cgEvent.setDoubleValueField(.scrollWheelEventFixedPtDeltaAxis1, value: fixedDy)
        }
        if let fixedDx = event.fixedDx {
            cgEvent.setDoubleValueField(.scrollWheelEventFixedPtDeltaAxis2, value: fixedDx)
        }
        if let isContinuous = event.isContinuous {
            cgEvent.setIntegerValueField(.scrollWheelEventIsContinuous, value: isContinuous ? 1 : 0)
        }
        if let phase = event.scrollPhase {
            cgEvent.setIntegerValueField(.scrollWheelEventScrollPhase, value: phase.rawValue)
        }
        if let momentum = event.momentumPhase {
            cgEvent.setIntegerValueField(.scrollWheelEventMomentumPhase, value: momentum.rawValue)
        }
        post(cgEvent, .legacy)
        switch event.scrollPhase {
        case .began, .changed: openScroll = .ended
        case .mayBegin: openScroll = .cancelled
        case .ended, .cancelled: openScroll = nil
        case nil, .some(.none): break
        }
        switch event.momentumPhase {
        case .begin, .continue: openMomentum = true
        case .end: openMomentum = false
        case nil, .some(.none): break
        }
    }

    // MARK: Keys

    func key(_ event: KeyEvent) throws {
        guard let source = legacySource else { throw Self.noSource }
        guard let keyCode = KeyMap.code(for: event.key) else {
            throw InputError(code: "unknown_key", message: "unknown key name")
        }
        let isDown = event.phase == .down
        let isModifier = KeyMap.modifierFlag(for: keyCode) != nil
        // A key a raw key holds stays held: a `key` up neither releases it nor changes the
        // record. Only its raw release or a release of everything does.
        if !isDown, heldKeys[keyCode] == .raw {
            if !isModifier {
                settleFlags()
            }
            return
        }
        guard let cgEvent = CGEvent(keyboardEventSource: source, virtualKey: keyCode, keyDown: isDown) else {
            throw Self.noEvent
        }
        var flags = Self.flags(event.mods)
        if let modifier = KeyMap.modifierFlag(for: keyCode) {
            // A modifier key changes the flags. The stateless `mods` should already say so;
            // make the event agree with its own key in case it does not.
            if isDown {
                flags.insert(modifier)
            } else if !heldKeys.keys.contains(where: { $0 != keyCode && KeyMap.modifierFlag(for: $0) == modifier }) {
                flags.remove(modifier)
            }
            cgEvent.type = .flagsChanged
        } else if isDown && heldKeys[keyCode] != nil {
            cgEvent.setIntegerValueField(.keyboardEventAutorepeat, value: 1)
        }
        if isDown {
            if heldKeys[keyCode] == nil { heldKeys[keyCode] = .legacy }
        } else {
            heldKeys.removeValue(forKey: keyCode)
        }
        flags.formUnion(rawHeldFlags)
        cgEvent.flags = flags
        post(cgEvent, .legacy)
        if isModifier {
            // A flagsChanged event states the whole set.
            latchedFlags = flags.intersection(Self.heldModifierMasks).subtracting(backedFlags)
        } else {
            latch(flags)
            if !isDown {
                settleFlags()
            }
        }
    }

    /// Replays a physical key as local hardware would: through the HID system's source, with
    /// the flags macOS puts on the key itself (Fn on arrow and function keys, the numeric-pad
    /// flag on arrows and the keypad), the modifiers this session holds and the modifier set
    /// `mods` gives. A modifier key posts a real `flagsChanged` for the whole new set; with
    /// left and right Shift held, releasing one keeps Shift down. Caps Lock is a toggle, never
    /// held.
    func rawKey(_ event: RawKeyEvent) throws {
        guard rawSource != nil else { throw Self.noSource }
        let keyCode = CGKeyCode(event.keycode)
        let capsLock: CGEventFlags = event.mods & Mods.capsLock != 0 ? .maskAlphaShift : []
        let snapshot = Self.flags(event.mods).intersection(Self.heldModifierMasks)
        let ownModifier = keyCode == KeyMap.capsLockKey ? nil : KeyMap.modifierFlag(for: keyCode)
        try reconcile(to: snapshot, for: keyCode, ownModifier: ownModifier)
        if keyCode == KeyMap.capsLockKey {
            // The press toggles the lock; the release changes nothing.
            guard event.phase != .up else { return }
            try postRaw(keyCode, down: true, type: .flagsChanged, flags: modifierState.union(capsLock), origin: .raw)
            return
        }
        if let modifier = ownModifier {
            let held = heldKeys[keyCode] != nil
            let named = snapshot.contains(modifier)
            let isDown: Bool
            switch event.phase {
            case .down: isDown = true
            case .up: isDown = false
            // A change of a key this session does not hold is a press while `mods` names its
            // modifier. With the other side held that may be this side's release of a press
            // from before focus; the snapshot that clears the modifier releases both.
            case .flags: isDown = !held && named
            }
            if isDown {
                // Modifier keys do not repeat.
                guard !held else { return }
                heldKeys[keyCode] = .raw
                // The key owns the modifier now.
                snapshotFlags.remove(modifier)
                latchedFlags.remove(modifier)
                try postRaw(keyCode, down: true, type: .flagsChanged, flags: modifierState.union(capsLock), origin: .raw)
                return
            }
            if !named {
                // The viewer holds this modifier on neither side: release every raw side.
                try clearModifier(modifier, releaseKey: keyCode, except: keyCode)
            }
            let origin = heldKeys.removeValue(forKey: keyCode)
            if named {
                // The other side, maybe one this session never saw pressed, still holds it.
                learn(modifier)
            }
            if let origin {
                try postRaw(keyCode, down: false, type: .flagsChanged, flags: modifierState.union(capsLock), origin: origin)
            }
            return
        }
        let isDown: Bool
        switch event.phase {
        case .down: isDown = true
        case .up: isDown = false
        case .flags: throw InputError(code: "invalid_key", message: "flags is for modifier keys")
        }
        let repeats = isDown && heldKeys[keyCode] != nil
        let origin: InputOrigin
        if isDown {
            origin = heldKeys[keyCode] ?? .raw
            heldKeys[keyCode] = origin
        } else {
            origin = heldKeys.removeValue(forKey: keyCode) ?? .raw
        }
        try postRaw(
            keyCode,
            down: isDown,
            type: isDown ? .keyDown : .keyUp,
            flags: modifierState.union(capsLock),
            origin: origin,
            autorepeat: repeats
        )
    }

    /// Brings the modifiers to `snapshot`, the viewer's whole set at this raw key. A modifier
    /// it no longer names is released first: every raw-held side of it and what earlier
    /// snapshots taught, through the HID source, and what stateless input latched, through the
    /// private one. A modifier it names that nothing backs is learned and rides on the key and
    /// on every later event. The key's own modifier follows its press or release, and the Fn a
    /// key carries by itself says nothing about a held Fn.
    private func reconcile(to snapshot: CGEventFlags, for keyCode: CGKeyCode, ownModifier: CGEventFlags?) throws {
        let builtInFn: CGEventFlags = KeyMap.builtInFlags(for: keyCode).contains(.maskSecondaryFn) ? .maskSecondaryFn : []
        let ignored = builtInFn.union(ownModifier ?? [])
        // The own modifier's raw sides follow the key's press or release below.
        for (mask, code) in Self.modifierKeys where !snapshot.contains(mask) && !ignored.contains(mask) {
            try clearModifier(mask, releaseKey: code, except: nil)
        }
        // A stateless latch only the snapshot can end, the own modifier's included: Option
        // that a drag's pointer down carried goes up the moment its raw release says so,
        // through the private source that latched it.
        settleFlags(keep: snapshot.union(builtInFn))
        learn(snapshot.subtracting(ignored))
    }

    /// Releases modifier `mask` from the raw side: each raw-held key of it but `except`, one
    /// `flagsChanged` each, and what snapshots taught, with a `flagsChanged` on `releaseKey`
    /// when that was all that held it.
    private func clearModifier(_ mask: CGEventFlags, releaseKey: CGKeyCode, except: CGKeyCode?) throws {
        let learned = snapshotFlags.contains(mask)
        snapshotFlags.remove(mask)
        let sides = heldKeys
            .filter { $0.value == .raw && $0.key != except && KeyMap.modifierFlag(for: $0.key) == mask }
            .map(\.key)
            .sorted()
        for side in sides {
            heldKeys.removeValue(forKey: side)
            try postRaw(side, down: false, type: .flagsChanged, flags: modifierState, origin: .raw)
        }
        if learned, sides.isEmpty, !modifierState.contains(mask) {
            try postRaw(releaseKey, down: false, type: .flagsChanged, flags: modifierState, origin: .raw)
        }
    }

    /// Records modifiers a raw snapshot names that nothing backs yet.
    private func learn(_ flags: CGEventFlags) {
        let learned = flags.intersection(Self.heldModifierMasks).subtracting(backedFlags)
        snapshotFlags.formUnion(learned)
        latchedFlags.subtract(learned)
    }

    /// Posts `keyCode` through `origin`'s source with `flags` and the key's own built-in flags
    /// (`KeyMap.builtInFlags`), which are never tracked as held.
    private func postRaw(
        _ keyCode: CGKeyCode,
        down: Bool,
        type: CGEventType,
        flags: CGEventFlags,
        origin: InputOrigin,
        autorepeat: Bool = false
    ) throws {
        guard let source = source(origin) else { throw Self.noSource }
        guard let cgEvent = CGEvent(keyboardEventSource: source, virtualKey: keyCode, keyDown: down) else {
            throw Self.noEvent
        }
        let builtIn = cgEvent.flags.intersection(.maskNonCoalesced).union(KeyMap.builtInFlags(for: keyCode))
        cgEvent.type = type
        if autorepeat {
            cgEvent.setIntegerValueField(.keyboardEventAutorepeat, value: 1)
        }
        cgEvent.flags = flags.union(builtIn)
        post(cgEvent, origin)
    }

    // MARK: Text

    /// Types `text` as Unicode, independent of the keyboard layout, with no modifiers but those
    /// raw keys hold. A single US-ASCII character goes on its own US keycode (Shift for its
    /// shifted half) as well, so apps that read raw keycodes (terminals, GPUI views, games) see
    /// the right key, not `A`.
    func text(_ text: String) throws {
        guard let source = legacySource else { throw Self.noSource }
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
                cgEvent.flags = rawHeldFlags
                chunk.withUnsafeBufferPointer { buffer in
                    cgEvent.keyboardSetUnicodeString(stringLength: buffer.count, unicodeString: buffer.baseAddress)
                }
                post(cgEvent, .legacy)
            }
            start = end
        }
    }

    /// Taps `keyCode` carrying `text`. A shifted key goes between a left-Shift `flagsChanged`
    /// down and up, so Shift is released even if posting the key fails. A Shift key this
    /// session holds already stays down.
    private func type(keyCode: CGKeyCode, shifted: Bool, text: String, source: CGEventSource) throws {
        let shiftKey: CGKeyCode = 0x38
        let held = rawHeldFlags
        let flags: CGEventFlags = shifted ? held.union(.maskShift) : held
        let synthesizeShift = shifted && !backedFlags.contains(.maskShift)
        if synthesizeShift {
            guard let down = CGEvent(keyboardEventSource: source, virtualKey: shiftKey, keyDown: true) else {
                throw Self.noEvent
            }
            down.type = .flagsChanged
            down.flags = held.union(.maskShift)
            post(down, .legacy)
        }
        defer {
            if synthesizeShift, let up = CGEvent(keyboardEventSource: source, virtualKey: shiftKey, keyDown: false) {
                up.type = .flagsChanged
                up.flags = held
                post(up, .legacy)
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
            post(cgEvent, .legacy)
        }
    }

    // MARK: Release

    /// Releases every held key (modifiers last) and mouse button, each through the source that
    /// pressed it, and ends an open scroll gesture or momentum. Nothing is released twice: a
    /// second call finds nothing held.
    func releaseAll() {
        guard holdsInput else { return }
        let releasedModifiers = heldModifierFlags
        let order = heldKeys.keys.sorted { a, b in
            let aModifier = KeyMap.modifierFlag(for: a) != nil
            let bModifier = KeyMap.modifierFlag(for: b) != nil
            return aModifier != bModifier ? !aModifier : a < b
        }
        for keyCode in order {
            guard let origin = heldKeys.removeValue(forKey: keyCode), let source = source(origin) else {
                continue
            }
            guard let cgEvent = CGEvent(keyboardEventSource: source, virtualKey: keyCode, keyDown: false) else {
                continue
            }
            let builtIn = origin == .raw
                ? cgEvent.flags.intersection(.maskNonCoalesced).union(KeyMap.builtInFlags(for: keyCode))
                : []
            if KeyMap.modifierFlag(for: keyCode) != nil {
                cgEvent.type = .flagsChanged
            }
            // What raw keys still hold after this one; with only `key` input, nothing.
            cgEvent.flags = rawHeldFlags.union(builtIn)
            post(cgEvent, origin)
        }
        for (mask, code) in Self.modifierKeys where snapshotFlags.contains(mask) {
            snapshotFlags.remove(mask)
            try? postRaw(code, down: false, type: .flagsChanged, flags: modifierState, origin: .raw)
        }
        latchedFlags.subtract(releasedModifiers)
        defer { settleFlags() }
        guard let source = legacySource else {
            heldButtons.removeAll()
            openScroll = nil
            openMomentum = false
            return
        }
        let location = lastLocation ?? CGEvent(source: nil)?.location ?? .zero
        for button in Button.allCases where heldButtons.contains(button) {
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
            post(cgEvent, .legacy)
        }
        heldButtons.removeAll()
        if let phase = openScroll {
            postScrollEnd(at: location, scrollPhase: phase, momentumPhase: nil, source: source)
            openScroll = nil
        }
        if openMomentum {
            postScrollEnd(at: location, scrollPhase: nil, momentumPhase: .end, source: source)
            openMomentum = false
        }
    }

    /// A scroll with no movement that ends a gesture or its momentum.
    private func postScrollEnd(
        at location: CGPoint,
        scrollPhase: ScrollPhase?,
        momentumPhase: MomentumPhase?,
        source: CGEventSource
    ) {
        guard let cgEvent = CGEvent(
            scrollWheelEvent2Source: source,
            units: .pixel,
            wheelCount: 2,
            wheel1: 0,
            wheel2: 0,
            wheel3: 0
        ) else {
            return
        }
        cgEvent.location = location
        cgEvent.flags = []
        cgEvent.setIntegerValueField(.scrollWheelEventIsContinuous, value: 1)
        if let scrollPhase {
            cgEvent.setIntegerValueField(.scrollWheelEventScrollPhase, value: scrollPhase.rawValue)
        }
        if let momentumPhase {
            cgEvent.setIntegerValueField(.scrollWheelEventMomentumPhase, value: momentumPhase.rawValue)
        }
        post(cgEvent, .legacy)
    }

    // MARK: Helpers

    private func source(_ origin: InputOrigin) -> CGEventSource? {
        switch origin {
        case .legacy: return legacySource
        case .raw: return rawSource
        }
    }

    /// The modifier flags of the modifier keys this session holds, from either source.
    private var heldModifierFlags: CGEventFlags {
        heldKeys.keys.reduce(into: CGEventFlags()) { flags, code in
            if let flag = KeyMap.modifierFlag(for: code) { flags.insert(flag) }
        }
    }

    /// The modifier flags, left and right included, of the modifier keys raw keys hold, and
    /// the modifiers raw snapshots taught. Every event carries them, so no other input releases
    /// them.
    private var rawHeldFlags: CGEventFlags {
        heldKeys.reduce(into: snapshotFlags) { flags, entry in
            guard entry.value == .raw, let flag = KeyMap.modifierFlag(for: entry.key) else { return }
            flags.insert(flag)
            flags.insert(KeyMap.deviceFlag(for: entry.key))
        }
    }

    /// Modifiers something other than stateless input holds: a held key or a raw snapshot.
    private var backedFlags: CGEventFlags {
        heldModifierFlags.union(snapshotFlags)
    }

    /// The whole modifier state a raw key carries: every held modifier key, left and right
    /// for raw ones, what raw snapshots taught and what stateless input latched.
    private var modifierState: CGEventFlags {
        heldModifierFlags.union(rawHeldFlags).union(latchedFlags)
    }

    /// Remembers the modifier flags a stateless event carried that nothing backs. Caps Lock is
    /// a toggle, not held.
    private func latch(_ flags: CGEventFlags) {
        latchedFlags.formUnion(flags.intersection(Self.heldModifierMasks).subtracting(backedFlags))
    }

    /// Releases latched flags `keep` does not name, as a real keyboard's key-up does: one
    /// `flagsChanged` per modifier, through the private source whose events latched them.
    /// Modifiers a key or a raw snapshot backs are never latched, so never released here.
    private func settleFlags(keep: CGEventFlags = []) {
        var flags = latchedFlags.union(heldModifierFlags).union(rawHeldFlags)
        for (mask, code) in Self.modifierKeys where latchedFlags.contains(mask) && !keep.contains(mask) {
            flags.remove(mask)
            guard let source = legacySource,
                  let cgEvent = CGEvent(keyboardEventSource: source, virtualKey: code, keyDown: false)
            else {
                continue
            }
            cgEvent.type = .flagsChanged
            cgEvent.flags = flags
            post(cgEvent, .legacy)
        }
        latchedFlags = latchedFlags.intersection(keep)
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
        button: Button?,
        flags: CGEventFlags,
        source: CGEventSource
    ) throws {
        guard let cgEvent = CGEvent(
            mouseEventSource: source,
            mouseType: type,
            mouseCursorPosition: point,
            mouseButton: button?.cgButton ?? .left
        ) else {
            throw Self.noEvent
        }
        if let button {
            cgEvent.setIntegerValueField(.mouseEventButtonNumber, value: button.number)
        }
        cgEvent.flags = flags
        post(cgEvent, .legacy)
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

    /// Caps Lock (`kVK_CapsLock`): a toggle, never held.
    static let capsLockKey: CGKeyCode = 0x39

    /// The flags a Mac keyboard puts on a key by itself: Fn (`NX_SECONDARYFNMASK`) on the arrow,
    /// function and navigation keys, and the numeric-pad flag on the arrows and the keypad.
    /// They belong to the key, not to a held Fn key.
    static func builtInFlags(for code: CGKeyCode) -> CGEventFlags {
        switch code {
        case 0x7B, 0x7C, 0x7D, 0x7E:
            return [.maskSecondaryFn, .maskNumericPad]
        case 0x7A, 0x78, 0x63, 0x76, 0x60, 0x61, 0x62, 0x64, 0x65, 0x6D, 0x67, 0x6F,
             0x69, 0x6B, 0x71, 0x6A, 0x40, 0x4F, 0x50, 0x5A,
             0x72, 0x73, 0x74, 0x75, 0x77, 0x79:
            return .maskSecondaryFn
        case 0x41, 0x43, 0x45, 0x47, 0x4B, 0x4C, 0x4E, 0x51,
             0x52, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5B, 0x5C:
            return .maskNumericPad
        default:
            return []
        }
    }

    /// The device-dependent flag (`NX_DEVICE*KEYMASK`) that tells a left modifier key from a
    /// right one, or none.
    static func deviceFlag(for code: CGKeyCode) -> CGEventFlags {
        switch code {
        case 0x3B: return CGEventFlags(rawValue: 0x0000_0001)
        case 0x38: return CGEventFlags(rawValue: 0x0000_0002)
        case 0x3C: return CGEventFlags(rawValue: 0x0000_0004)
        case 0x37: return CGEventFlags(rawValue: 0x0000_0008)
        case 0x36: return CGEventFlags(rawValue: 0x0000_0010)
        case 0x3A: return CGEventFlags(rawValue: 0x0000_0020)
        case 0x3D: return CGEventFlags(rawValue: 0x0000_0040)
        case 0x3E: return CGEventFlags(rawValue: 0x0000_2000)
        default: return []
        }
    }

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
