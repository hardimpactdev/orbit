import CoreGraphics
import XCTest
@testable import OrbitRemoteControlHelper

/// The injector posts through a closure; these tests collect the events instead of posting them.
private final class Recorder {
    struct Posted {
        let event: CGEvent
        let origin: InputOrigin

        var type: CGEventType { event.type }
        var keycode: Int64 { event.getIntegerValueField(.keyboardEventKeycode) }
        /// The device-independent flags.
        var flags: CGEventFlags { event.flags.intersection(Recorder.independent) }
        var isAutorepeat: Bool { event.getIntegerValueField(.keyboardEventAutorepeat) != 0 }
        var buttonNumber: Int64 { event.getIntegerValueField(.mouseEventButtonNumber) }
        var scrollPhase: Int64 { event.getIntegerValueField(.scrollWheelEventScrollPhase) }
        var momentumPhase: Int64 { event.getIntegerValueField(.scrollWheelEventMomentumPhase) }
    }

    static let independent: CGEventFlags = [
        .maskShift, .maskControl, .maskAlternate, .maskCommand, .maskAlphaShift,
        .maskSecondaryFn, .maskNumericPad, .maskHelp,
    ]

    private(set) var events: [Posted] = []

    func append(_ event: CGEvent, _ origin: InputOrigin) {
        events.append(Posted(event: event, origin: origin))
    }

    /// The events posted since the last call.
    func take() -> [Posted] {
        defer { events = [] }
        return events
    }
}

private func makeInjector() -> (InputInjector, Recorder) {
    let recorder = Recorder()
    let injector = InputInjector(post: { event, origin in recorder.append(event, origin) })
    return (injector, recorder)
}

private enum Code {
    static let a: Int64 = 0x00
    static let b: Int64 = 0x0B
    static let v: Int64 = 0x09
    static let space: Int64 = 0x31
    static let tab: Int64 = 0x30
    static let command: Int64 = 0x37
    static let shift: Int64 = 0x38
    static let rightShift: Int64 = 0x3C
    static let capsLock: Int64 = 0x39
    static let control: Int64 = 0x3B
    static let option: Int64 = 0x3A
    static let function: Int64 = 0x3F
    static let left: Int64 = 0x7B
}

private func raw(_ phase: RawKeyPhase, _ keycode: Int64, _ mods: UInt32 = 0) -> RawKeyEvent {
    RawKeyEvent(epoch: 1, phase: phase, keycode: UInt16(keycode), mods: mods)
}

private func click(_ kind: PointerKind, _ button: MouseButtonName = .left, mods: UInt32 = 0) -> PointerEvent {
    PointerEvent(
        epoch: 1, kind: kind, x: 0.5, y: 0.5, button: button, clickCount: 1,
        dx: nil, dy: nil, precise: nil, mods: mods
    )
}

private func scroll(
    dx: Double = 0,
    dy: Double = 0,
    fixedDx: Double? = nil,
    fixedDy: Double? = nil,
    continuous: Bool? = true,
    phase: ScrollPhase? = nil,
    momentum: MomentumPhase? = nil,
    mods: UInt32 = 0
) -> PointerEvent {
    PointerEvent(
        epoch: 1, kind: .scroll, x: 0.5, y: 0.5, button: nil, clickCount: nil,
        dx: dx, dy: dy, precise: nil, mods: mods,
        fixedDx: fixedDx, fixedDy: fixedDy, isContinuous: continuous,
        scrollPhase: phase, momentumPhase: momentum
    )
}

private let leftCommandDevice = CGEventFlags(rawValue: 0x08)
private let leftShiftDevice = CGEventFlags(rawValue: 0x02)
private let rightShiftDevice = CGEventFlags(rawValue: 0x04)

final class RawKeyTests: XCTestCase {
    func testCommandSpaceGoesOutAsALocalKeyboardWould() throws {
        let (input, posted) = makeInjector()
        try input.rawKey(raw(.flags, Code.command, Mods.command))
        try input.rawKey(raw(.down, Code.space, Mods.command))
        try input.rawKey(raw(.up, Code.space, Mods.command))
        try input.rawKey(raw(.flags, Code.command, 0))
        let events = posted.take()
        XCTAssertEqual(events.map(\.type), [.flagsChanged, .keyDown, .keyUp, .flagsChanged])
        XCTAssertEqual(events.map(\.keycode), [Code.command, Code.space, Code.space, Code.command])
        XCTAssertEqual(events.map(\.flags), [.maskCommand, .maskCommand, .maskCommand, []])
        XCTAssertTrue(events.allSatisfy { $0.origin == .raw }, "raw keys use the HID system source")
        XCTAssertTrue(events[0].event.flags.contains(leftCommandDevice), "the left Command key is named")
        XCTAssertFalse(events[3].event.flags.contains(leftCommandDevice), "and released")
        XCTAssertFalse(input.holdsInput)
    }

    func testCommandTabKeepsCommandAcrossTabs() throws {
        let (input, posted) = makeInjector()
        try input.rawKey(raw(.down, Code.command, Mods.command))
        for _ in 0..<2 {
            try input.rawKey(raw(.down, Code.tab, Mods.command))
            try input.rawKey(raw(.up, Code.tab, Mods.command))
        }
        try input.rawKey(raw(.up, Code.command, 0))
        let events = posted.take()
        XCTAssertEqual(
            events.map(\.type),
            [.flagsChanged, .keyDown, .keyUp, .keyDown, .keyUp, .flagsChanged]
        )
        XCTAssertEqual(
            events.map(\.keycode),
            [Code.command, Code.tab, Code.tab, Code.tab, Code.tab, Code.command]
        )
        XCTAssertEqual(
            events.map(\.flags),
            [.maskCommand, .maskCommand, .maskCommand, .maskCommand, .maskCommand, []]
        )
        XCTAssertFalse(events.contains { $0.isAutorepeat }, "a released Tab pressed again is no repeat")
    }

    func testLeftAndRightShiftTogetherKeepShiftUntilBothAreUp() throws {
        let (input, posted) = makeInjector()
        try input.rawKey(raw(.flags, Code.shift, Mods.shift))
        try input.rawKey(raw(.flags, Code.rightShift, Mods.shift))
        try input.rawKey(raw(.flags, Code.shift, Mods.shift))
        try input.rawKey(raw(.flags, Code.rightShift, 0))
        let events = posted.take()
        XCTAssertEqual(events.map(\.type), Array(repeating: .flagsChanged, count: 4))
        XCTAssertEqual(events.map(\.keycode), [Code.shift, Code.rightShift, Code.shift, Code.rightShift])
        XCTAssertEqual(events.map(\.flags), [.maskShift, .maskShift, .maskShift, []])
        XCTAssertTrue(events[1].event.flags.contains(leftShiftDevice))
        XCTAssertTrue(events[1].event.flags.contains(rightShiftDevice), "both sides are down")
        XCTAssertFalse(events[2].event.flags.contains(leftShiftDevice), "the left one is up")
        XCTAssertTrue(events[2].event.flags.contains(rightShiftDevice), "the right one still holds Shift")
    }

    func testCapsLockIsAToggleNotAHeldKey() throws {
        let (input, posted) = makeInjector()
        try input.rawKey(raw(.down, Code.capsLock, Mods.capsLock))
        try input.rawKey(raw(.up, Code.capsLock, Mods.capsLock))
        XCTAssertFalse(input.holdsInput, "Caps Lock is not held")
        try input.rawKey(raw(.down, Code.a, Mods.capsLock))
        try input.rawKey(raw(.up, Code.a, Mods.capsLock))
        try input.rawKey(raw(.flags, Code.capsLock, 0))
        let events = posted.take()
        XCTAssertEqual(events.map(\.type), [.flagsChanged, .keyDown, .keyUp, .flagsChanged])
        XCTAssertEqual(events.map(\.flags), [.maskAlphaShift, .maskAlphaShift, .maskAlphaShift, []])
        input.releaseAll()
        XCTAssertTrue(posted.take().isEmpty, "nothing to release")
    }

    func testAHeldKeyRepeats() throws {
        let (input, posted) = makeInjector()
        try input.rawKey(raw(.down, Code.a))
        try input.rawKey(raw(.down, Code.a))
        try input.rawKey(raw(.down, Code.a))
        try input.rawKey(raw(.up, Code.a))
        let events = posted.take()
        XCTAssertEqual(events.map(\.type), [.keyDown, .keyDown, .keyDown, .keyUp])
        XCTAssertEqual(events.map(\.isAutorepeat), [false, true, true, false])
        XCTAssertFalse(input.holdsInput)
    }

    func testControlLeftKeepsItsFnAndNumericPadFlagsAndReleasesNoFn() throws {
        let (input, posted) = makeInjector()
        try input.rawKey(raw(.down, Code.control, Mods.control))
        // macOS reports an arrow with Fn in its flags; the viewer's mods say so, too.
        try input.rawKey(raw(.down, Code.left, Mods.control | Mods.function))
        try input.rawKey(raw(.up, Code.left, Mods.control | Mods.function))
        try input.rawKey(raw(.up, Code.control, 0))
        let events = posted.take()
        XCTAssertEqual(events.map(\.type), [.flagsChanged, .keyDown, .keyUp, .flagsChanged])
        let arrow: CGEventFlags = [.maskControl, .maskSecondaryFn, .maskNumericPad]
        XCTAssertEqual(events.map(\.flags), [.maskControl, arrow, arrow, []])
        XCTAssertFalse(events.contains { $0.keycode == Code.function }, "the built-in Fn is no Fn key")
        XCTAssertFalse(input.holdsInput, "nothing is left held")
        try input.pointer(click(.down))
        try input.pointer(click(.up))
        input.releaseAll()
        let after = posted.take()
        XCTAssertEqual(after.map(\.type), [.leftMouseDown, .leftMouseUp], "no Fn release afterwards")
    }

    func testAModifierHeldAcrossAReleaseStillReachesTheNextChord() throws {
        for ending in ["viewer lets go", "disconnect"] {
            let (input, posted) = makeInjector()
            try input.rawKey(raw(.down, Code.option, Mods.option))
            // A display change releases everything; the viewer still holds Option and sends no
            // second press.
            input.releaseAll()
            _ = posted.take()
            try input.rawKey(raw(.down, Code.a, Mods.option))
            try input.rawKey(raw(.up, Code.a, Mods.option))
            try input.rawKey(raw(.down, Code.b, Mods.option))
            try input.rawKey(raw(.up, Code.b, Mods.option))
            let chord = posted.take()
            XCTAssertEqual(chord.map(\.type), [.keyDown, .keyUp, .keyDown, .keyUp], ending)
            XCTAssertEqual(chord.map(\.keycode), [Code.a, Code.a, Code.b, Code.b], ending)
            XCTAssertEqual(chord.map(\.flags), Array(repeating: .maskAlternate, count: 4), "mods' Option rides on the chord")
            XCTAssertTrue(chord.allSatisfy { $0.origin == .raw }, ending)
            // Scrolling and clicking while Option is still held, with and without OPTION in
            // their mods, release nothing.
            try input.pointer(scroll(dy: 2, continuous: nil, mods: Mods.option))
            try input.pointer(scroll(dy: -1, fixedDy: -1.5, phase: .ended))
            try input.pointer(click(.down, mods: Mods.option))
            try input.pointer(click(.up))
            try input.key(KeyEvent(epoch: 1, phase: .down, key: "c", mods: 0))
            try input.key(KeyEvent(epoch: 1, phase: .up, key: "c", mods: 0))
            try input.text("é")
            let pointer = posted.take()
            XCTAssertEqual(
                pointer.map(\.type),
                [.scrollWheel, .scrollWheel, .leftMouseDown, .leftMouseUp, .keyDown, .keyUp, .keyDown, .keyUp],
                "no flagsChanged: \(ending)"
            )
            XCTAssertTrue(pointer.allSatisfy { $0.flags.contains(.maskAlternate) }, "Option stays down: \(ending)")
            XCTAssertTrue(pointer.allSatisfy { $0.origin == .legacy }, ending)
            if ending == "viewer lets go" {
                try input.rawKey(raw(.flags, Code.option, 0))
            } else {
                input.releaseAll()
            }
            let release = posted.take()
            XCTAssertEqual(release.map(\.type), [.flagsChanged], ending)
            XCTAssertEqual(release.map(\.keycode), [Code.option], ending)
            XCTAssertEqual(release.first?.flags, [], ending)
            XCTAssertEqual(release.first?.origin, .raw, "released through the HID source: \(ending)")
            XCTAssertFalse(input.holdsInput, ending)
            input.releaseAll()
            XCTAssertTrue(posted.take().isEmpty, "released once: \(ending)")
        }
    }

    func testSwitchingShiftHandsAfterAnUnseenPressLeavesNoShift() throws {
        for start in ["before focus", "across release_all"] {
            let (input, posted) = makeInjector()
            if start == "across release_all" {
                try input.rawKey(raw(.flags, Code.shift, Mods.shift))
                input.releaseAll()
            }
            _ = posted.take()
            // Left Shift is down and the helper saw no press for it. Right Shift goes down, left
            // comes up, right comes up.
            try input.rawKey(raw(.flags, Code.rightShift, Mods.shift))
            try input.rawKey(raw(.flags, Code.shift, Mods.shift))
            try input.rawKey(raw(.flags, Code.rightShift, 0))
            let events = posted.take()
            XCTAssertTrue(events.allSatisfy { $0.type == .flagsChanged && $0.origin == .raw }, start)
            XCTAssertEqual(events.last?.keycode, Code.rightShift, start)
            XCTAssertEqual(events.last?.flags, [], "the zero snapshot clears Shift: \(start)")
            XCTAssertEqual(
                events.dropLast().map(\.flags),
                Array(repeating: .maskShift, count: events.count - 1),
                "Shift holds until then: \(start)"
            )
            XCTAssertFalse(input.holdsInput, start)
            try input.rawKey(raw(.down, Code.a, 0))
            try input.rawKey(raw(.up, Code.a, 0))
            let letter = posted.take()
            XCTAssertEqual(letter.map(\.type), [.keyDown, .keyUp], start)
            XCTAssertEqual(letter.map(\.flags), [[], []], "an unmodified letter: \(start)")
            input.releaseAll()
            XCTAssertTrue(posted.take().isEmpty, "no extra release on cleanup: \(start)")
        }
    }

    func testLettingGoOfOptionDuringADragReleasesItOnceAndAtOnce() throws {
        for start in ["before focus", "across release_all"] {
            let (input, posted) = makeInjector()
            if start == "across release_all" {
                try input.rawKey(raw(.down, Code.option, Mods.option))
                input.releaseAll()
            }
            _ = posted.take()
            // The drag starts with Option already down: the pointer down is the first input
            // that carries it.
            try input.pointer(click(.down, mods: Mods.option))
            let down = posted.take()
            XCTAssertEqual(down.map(\.type), [.leftMouseDown], start)
            XCTAssertEqual(down.map(\.flags), [.maskAlternate], start)
            // Option comes up while the button stays down.
            try input.rawKey(raw(.flags, Code.option, 0))
            let release = posted.take()
            XCTAssertEqual(release.map(\.type), [.flagsChanged], "one immediate release: \(start)")
            XCTAssertEqual(release.map(\.keycode), [Code.option], start)
            XCTAssertEqual(release.first?.flags, [], start)
            XCTAssertEqual(release.first?.origin, .legacy, "through the source that latched it: \(start)")
            try input.pointer(PointerEvent(
                epoch: 1, kind: .move, x: 0.6, y: 0.5, button: nil, clickCount: nil,
                dx: nil, dy: nil, precise: nil, mods: 0
            ))
            try input.pointer(click(.up))
            let rest = posted.take()
            XCTAssertEqual(rest.map(\.type), [.leftMouseDragged, .leftMouseUp], "no second release: \(start)")
            XCTAssertEqual(rest.map(\.flags), [[], []], start)
            XCTAssertFalse(input.holdsInput, start)
            input.releaseAll()
            XCTAssertTrue(posted.take().isEmpty, "nothing on cleanup: \(start)")
        }
    }

    func testAModifiedHoverAfterAReleaseIsReleasedOnce() throws {
        let hover = { (mods: UInt32) in
            PointerEvent(
                epoch: 1, kind: .move, x: 0.4, y: 0.5, button: nil, clickCount: nil,
                dx: nil, dy: nil, precise: nil, mods: mods
            )
        }
        for ending in ["raw release", "cleanup"] {
            let (input, posted) = makeInjector()
            try input.rawKey(raw(.down, Code.option, Mods.option))
            // A display resize releases everything; the viewer still holds Option.
            input.releaseAll()
            _ = posted.take()
            // The first input of the new epoch is a hover that carries Option.
            try input.pointer(hover(Mods.option))
            let moved = posted.take()
            XCTAssertEqual(moved.map(\.type), [.mouseMoved], ending)
            XCTAssertEqual(moved.map(\.flags), [.maskAlternate], ending)
            XCTAssertTrue(input.holdsInput, "the hover's Option is remembered: \(ending)")
            if ending == "raw release" {
                // Option comes up while the pointer rests.
                try input.rawKey(raw(.flags, Code.option, 0))
            } else {
                input.releaseAll()
            }
            let release = posted.take()
            XCTAssertEqual(release.map(\.type), [.flagsChanged], "one release, at once: \(ending)")
            XCTAssertEqual(release.map(\.keycode), [Code.option], ending)
            XCTAssertEqual(release.first?.flags, [], ending)
            XCTAssertEqual(release.first?.origin, .legacy, "through the source that posted the hover: \(ending)")
            XCTAssertFalse(input.holdsInput, ending)
            if ending == "raw release" {
                try input.pointer(hover(0))
                XCTAssertEqual(posted.take().map(\.type), [.mouseMoved], "no second release: \(ending)")
            }
            input.releaseAll()
            XCTAssertTrue(posted.take().isEmpty, "nothing more on cleanup: \(ending)")
        }
    }

    func testAHoverNeverReleasesARawHold() throws {
        let (input, posted) = makeInjector()
        try input.rawKey(raw(.down, Code.command, Mods.command))
        try input.pointer(PointerEvent(
            epoch: 1, kind: .move, x: 0.4, y: 0.5, button: nil, clickCount: nil,
            dx: nil, dy: nil, precise: nil, mods: 0
        ))
        try input.pointer(click(.down))
        try input.pointer(click(.up))
        let events = posted.take()
        XCTAssertEqual(events.map(\.type), [.flagsChanged, .mouseMoved, .leftMouseDown, .leftMouseUp])
        XCTAssertTrue(events.allSatisfy { $0.flags.contains(.maskCommand) }, "Command stays down")
        try input.rawKey(raw(.up, Code.command, 0))
        let release = posted.take()
        XCTAssertEqual(release.map(\.type), [.flagsChanged])
        XCTAssertEqual(release.first?.origin, .raw)
        input.releaseAll()
        XCTAssertTrue(posted.take().isEmpty)
    }

    func testAModifierMissingFromModsIsReleasedBeforeTheKey() throws {
        let (input, posted) = makeInjector()
        try input.rawKey(raw(.down, Code.a, Mods.option))
        try input.rawKey(raw(.up, Code.a, Mods.option))
        _ = posted.take()
        try input.rawKey(raw(.down, Code.b, 0))
        let events = posted.take()
        XCTAssertEqual(events.map(\.type), [.flagsChanged, .keyDown])
        XCTAssertEqual(events.map(\.keycode), [Code.option, Code.b])
        XCTAssertEqual(events.map(\.flags), [[], []], "the snapshot no longer names Option")
    }

    func testALegacyModifierTapLeavesARawHoldAlone() throws {
        for ending in ["raw release", "release all"] {
            let (input, posted) = makeInjector()
            try input.rawKey(raw(.down, Code.shift, Mods.shift))
            _ = posted.take()
            try input.key(KeyEvent(epoch: 1, phase: .down, key: "shift", mods: Mods.shift))
            try input.key(KeyEvent(epoch: 1, phase: .up, key: "shift", mods: 0))
            let legacy = posted.take()
            XCTAssertTrue(legacy.allSatisfy { $0.origin == .legacy }, "no HID release from a legacy tap")
            XCTAssertTrue(legacy.allSatisfy { $0.flags.contains(.maskShift) }, "Shift stays down: \(legacy.map(\.flags))")
            XCTAssertTrue(input.holdsInput, "the raw hold survives")
            if ending == "raw release" {
                try input.rawKey(raw(.up, Code.shift, 0))
            } else {
                input.releaseAll()
            }
            let release = posted.take()
            XCTAssertEqual(release.map(\.type), [.flagsChanged], ending)
            XCTAssertEqual(release.map(\.keycode), [Code.shift], ending)
            XCTAssertEqual(release.first?.flags, [], ending)
            XCTAssertEqual(release.first?.origin, .raw, ending)
            input.releaseAll()
            XCTAssertTrue(posted.take().isEmpty, "the only release: \(ending)")
        }
    }

    func testRawCommandSurvivesClicksScrollsAndALegacyCommandV() throws {
        let (input, posted) = makeInjector()
        try input.rawKey(raw(.down, Code.command, Mods.command))
        try input.pointer(click(.down))
        try input.pointer(click(.up))
        try input.pointer(scroll(dy: 3, continuous: nil))
        try input.pointer(scroll(dy: -1, fixedDy: -1.5, phase: .changed))
        try input.key(KeyEvent(epoch: 1, phase: .down, key: "v", mods: Mods.command))
        try input.key(KeyEvent(epoch: 1, phase: .up, key: "v", mods: Mods.command))
        try input.text("x")
        let held = posted.take()
        XCTAssertEqual(held.first?.keycode, Code.command)
        XCTAssertTrue(
            held.allSatisfy { $0.flags.contains(.maskCommand) },
            "every event still carries Command: \(held.map(\.flags))"
        )
        XCTAssertFalse(
            held.dropFirst().contains { $0.type == .flagsChanged && [Code.command, 0x36].contains($0.keycode) },
            "nothing else releases Command"
        )
        try input.rawKey(raw(.up, Code.command, 0))
        let release = posted.take()
        XCTAssertEqual(release.map(\.type), [.flagsChanged])
        XCTAssertEqual(release.first?.flags, [])
        XCTAssertEqual(release.first?.origin, .raw)
        input.releaseAll()
        let rest = posted.take()
        XCTAssertFalse(rest.contains { $0.keycode == Code.command }, "Command was released once")
        XCTAssertEqual(rest.map(\.scrollPhase), [ScrollPhase.ended.rawValue], "the open gesture ends")
    }

    func testRawCommandHeldUntilADisconnectReleasesItOnce() throws {
        let (input, posted) = makeInjector()
        try input.rawKey(raw(.down, Code.command, Mods.command))
        try input.key(KeyEvent(epoch: 1, phase: .down, key: "v", mods: Mods.command))
        try input.key(KeyEvent(epoch: 1, phase: .up, key: "v", mods: Mods.command))
        _ = posted.take()
        // A disconnect (and a stale epoch, a display change or release_all) releases everything.
        input.releaseAll()
        let released = posted.take()
        XCTAssertEqual(released.map(\.type), [.flagsChanged])
        XCTAssertEqual(released.map(\.keycode), [Code.command])
        XCTAssertEqual(released.first?.origin, .raw, "released through the source that pressed it")
        XCTAssertEqual(released.first?.flags, [])
        input.releaseAll()
        XCTAssertTrue(posted.take().isEmpty, "a second release posts nothing")
    }

    func testReleaseAllReleasesEveryKeyThroughItsSourceExactlyOnce() throws {
        // release_all, a stale epoch and a disconnect each end in releaseAll.
        let (input, posted) = makeInjector()
        try input.rawKey(raw(.down, Code.shift, Mods.shift))
        try input.rawKey(raw(.down, Code.a, Mods.shift))
        try input.key(KeyEvent(epoch: 1, phase: .down, key: "b", mods: 0))
        _ = posted.take()
        input.releaseAll()
        let released = posted.take()
        XCTAssertEqual(released.map(\.type), [.keyUp, .keyUp, .flagsChanged])
        XCTAssertEqual(released.map(\.keycode), [Code.a, Code.b, Code.shift])
        XCTAssertEqual(released.map(\.origin), [.raw, .legacy, .raw])
        XCTAssertEqual(released.map(\.flags), [.maskShift, .maskShift, []], "modifiers go last")
        XCTAssertFalse(input.holdsInput)
        input.releaseAll()
        XCTAssertTrue(posted.take().isEmpty, "nothing is released twice")
    }

    func testADisplayChangeReleasesARawKeyButtonFourAndMomentumOnce() throws {
        let (input, posted) = makeInjector()
        try input.rawKey(raw(.down, Code.a))
        try input.pointer(click(.down, .back))
        try input.pointer(scroll(dy: -12, fixedDy: -12.5, phase: ScrollPhase.none, momentum: .begin))
        _ = posted.take()
        // The session releases all input when the display changes.
        input.releaseAll()
        let released = posted.take()
        XCTAssertEqual(released.map(\.type), [.keyUp, .otherMouseUp, .scrollWheel])
        XCTAssertEqual(released[0].keycode, Code.a)
        XCTAssertEqual(released[1].buttonNumber, 3, "button 4")
        XCTAssertEqual(released[2].momentumPhase, MomentumPhase.end.rawValue, "momentum ends")
        input.releaseAll()
        XCTAssertTrue(posted.take().isEmpty, "each is released exactly once")
    }

    func testFlagsOnANonModifierKeyIsRefused() {
        let (input, posted) = makeInjector()
        XCTAssertThrowsError(try input.rawKey(raw(.flags, Code.a))) { error in
            XCTAssertEqual((error as? InputError)?.code, "invalid_key")
        }
        XCTAssertTrue(posted.take().isEmpty)
    }

    func testLegacyKeysAndTextProduceTheSameEventsAsBefore() throws {
        let (input, posted) = makeInjector()
        try input.key(KeyEvent(epoch: 1, phase: .down, key: "a", mods: Mods.shift))
        try input.key(KeyEvent(epoch: 1, phase: .up, key: "a", mods: Mods.shift))
        let keys = posted.take()
        XCTAssertEqual(keys.map(\.type), [.keyDown, .keyUp, .flagsChanged])
        XCTAssertEqual(keys.map(\.keycode), [Code.a, Code.a, Code.shift], "the latched Shift is settled")
        XCTAssertEqual(keys.map(\.flags), [.maskShift, .maskShift, []])
        XCTAssertTrue(keys.allSatisfy { $0.origin == .legacy }, "key keeps its private source")

        try input.key(KeyEvent(epoch: 1, phase: .down, key: "left", mods: 0))
        try input.key(KeyEvent(epoch: 1, phase: .up, key: "left", mods: 0))
        XCTAssertEqual(posted.take().map(\.flags), [[], []], "key sets exactly its mods")

        try input.text("A")
        let typed = posted.take()
        XCTAssertEqual(typed.map(\.type), [.flagsChanged, .keyDown, .keyUp, .flagsChanged])
        XCTAssertEqual(typed.map(\.keycode), [Code.shift, Code.a, Code.a, Code.shift])
        XCTAssertEqual(typed.map(\.flags), [.maskShift, .maskShift, .maskShift, []])
        XCTAssertTrue(typed.allSatisfy { $0.origin == .legacy }, "text keeps its private source")

        try input.text("héllo")
        let unicode = posted.take()
        XCTAssertEqual(unicode.map(\.type), [.keyDown, .keyUp])
        XCTAssertEqual(unicode.map(\.flags), [[], []])
        XCTAssertFalse(input.holdsInput)
    }
}

final class ScrollAndButtonTests: XCTestCase {
    func testASlowMovementCarriesOnlyAFractionalFixedPointDelta() throws {
        let (input, posted) = makeInjector()
        try input.pointer(scroll(dx: 0, dy: 0, fixedDx: 0, fixedDy: 0.375, phase: .changed))
        let event = try XCTUnwrap(posted.take().first?.event)
        XCTAssertEqual(event.type, .scrollWheel)
        XCTAssertEqual(event.getIntegerValueField(.scrollWheelEventPointDeltaAxis1), 0)
        XCTAssertEqual(event.getDoubleValueField(.scrollWheelEventFixedPtDeltaAxis1), 0.375, accuracy: 1e-4)
        XCTAssertEqual(event.getDoubleValueField(.scrollWheelEventFixedPtDeltaAxis2), 0, accuracy: 1e-4)
        XCTAssertEqual(event.getIntegerValueField(.scrollWheelEventIsContinuous), 1)
        XCTAssertEqual(event.getIntegerValueField(.scrollWheelEventScrollPhase), ScrollPhase.changed.rawValue)
    }

    func testWholePointDeltasAndFixedDeltasAreBothKept() throws {
        let (input, posted) = makeInjector()
        try input.pointer(scroll(dx: 2, dy: -4, fixedDx: 2.5, fixedDy: -4.25, phase: .changed))
        let event = try XCTUnwrap(posted.take().first?.event)
        XCTAssertEqual(event.getIntegerValueField(.scrollWheelEventPointDeltaAxis1), -4)
        XCTAssertEqual(event.getIntegerValueField(.scrollWheelEventPointDeltaAxis2), 2)
        XCTAssertEqual(event.getDoubleValueField(.scrollWheelEventFixedPtDeltaAxis1), -4.25, accuracy: 1e-4)
        XCTAssertEqual(event.getDoubleValueField(.scrollWheelEventFixedPtDeltaAxis2), 2.5, accuracy: 1e-4)
    }

    func testAWheelIsNotContinuous() throws {
        let (input, posted) = makeInjector()
        try input.pointer(scroll(dy: 1, fixedDy: 1, continuous: false))
        let event = try XCTUnwrap(posted.take().first?.event)
        XCTAssertEqual(event.getIntegerValueField(.scrollWheelEventIsContinuous), 0)
    }

    func testPhasesAndMomentumGoOutInOrderEvenWithoutMovement() throws {
        let (input, posted) = makeInjector()
        try input.pointer(scroll(phase: .mayBegin))
        try input.pointer(scroll(fixedDy: 0, phase: .began))
        try input.pointer(scroll(dy: 1, fixedDy: 1.25, phase: .changed))
        try input.pointer(scroll(phase: .ended))
        try input.pointer(scroll(dy: 6, fixedDy: 6, phase: ScrollPhase.none, momentum: .begin))
        try input.pointer(scroll(dy: 2, fixedDy: 2.5, phase: ScrollPhase.none, momentum: .continue))
        try input.pointer(scroll(phase: ScrollPhase.none, momentum: .end))
        let events = posted.take()
        XCTAssertEqual(events.count, 7, "zero-movement phase events are replayed")
        XCTAssertTrue(events.allSatisfy { $0.type == .scrollWheel })
        XCTAssertEqual(events.map(\.scrollPhase), [128, 1, 2, 4, 0, 0, 0])
        XCTAssertEqual(events.map(\.momentumPhase), [0, 0, 0, 0, 1, 2, 3])
        XCTAssertFalse(input.holdsInput, "the gesture and its momentum ended")
        input.releaseAll()
        XCTAssertTrue(posted.take().isEmpty)
    }

    func testReleaseAllDuringAGestureEndsItOnce() throws {
        let (input, posted) = makeInjector()
        try input.pointer(scroll(phase: .began))
        try input.pointer(scroll(dy: 1, fixedDy: 1, phase: .changed))
        _ = posted.take()
        input.releaseAll()
        let ended = posted.take()
        XCTAssertEqual(ended.map(\.type), [.scrollWheel])
        XCTAssertEqual(ended.map(\.scrollPhase), [ScrollPhase.ended.rawValue])
        XCTAssertEqual(ended.first?.event.getIntegerValueField(.scrollWheelEventPointDeltaAxis1), 0)
        input.releaseAll()
        XCTAssertTrue(posted.take().isEmpty, "a gesture ends once")

        try input.pointer(scroll(phase: .mayBegin))
        _ = posted.take()
        input.releaseAll()
        XCTAssertEqual(posted.take().map(\.scrollPhase), [ScrollPhase.cancelled.rawValue], "a resting gesture is cancelled")
    }

    func testOldScrollMessagesBehaveAsBefore() throws {
        let (input, posted) = makeInjector()
        try input.pointer(PointerEvent(
            epoch: 1, kind: .scroll, x: 0.5, y: 0.5, button: nil, clickCount: nil,
            dx: 0, dy: 3, precise: nil, mods: 0
        ))
        try input.pointer(PointerEvent(
            epoch: 1, kind: .scroll, x: 0.5, y: 0.5, button: nil, clickCount: nil,
            dx: 0, dy: 7, precise: true, mods: 0
        ))
        let events = posted.take()
        XCTAssertEqual(events.map(\.type), [.scrollWheel, .scrollWheel])
        XCTAssertEqual(events[0].event.getIntegerValueField(.scrollWheelEventDeltaAxis1), 3, "lines")
        XCTAssertEqual(events[0].event.getIntegerValueField(.scrollWheelEventIsContinuous), 0)
        XCTAssertEqual(events[1].event.getIntegerValueField(.scrollWheelEventPointDeltaAxis1), 7, "pixels")
        XCTAssertEqual(events.map(\.scrollPhase), [0, 0])
        XCTAssertFalse(input.holdsInput, "an old scroll opens no gesture")
    }

    func testNonFiniteDeltasAreRefused() {
        let (input, posted) = makeInjector()
        for event in [
            scroll(dy: .nan, continuous: nil),
            scroll(dx: .infinity, phase: .changed),
            scroll(fixedDy: .nan, phase: .changed),
            scroll(fixedDx: -.infinity, phase: .changed),
        ] {
            XCTAssertThrowsError(try input.pointer(event)) { error in
                XCTAssertEqual((error as? InputError)?.code, "invalid_pointer")
            }
        }
        XCTAssertTrue(posted.take().isEmpty, "nothing is posted")
    }

    func testBackAndForwardAreButtonsFourAndFive() throws {
        let (input, posted) = makeInjector()
        try input.pointer(click(.down, .back))
        try input.pointer(PointerEvent(
            epoch: 1, kind: .move, x: 0.6, y: 0.5, button: nil, clickCount: nil,
            dx: nil, dy: nil, precise: nil, mods: 0
        ))
        try input.pointer(click(.up, .back))
        try input.pointer(click(.down, .forward))
        try input.pointer(click(.up, .forward))
        let events = posted.take()
        XCTAssertEqual(
            events.map(\.type),
            [.otherMouseDown, .otherMouseDragged, .otherMouseUp, .otherMouseDown, .otherMouseUp]
        )
        XCTAssertEqual(events.map(\.buttonNumber), [3, 3, 3, 4, 4])
        XCTAssertFalse(input.holdsInput)
    }
}

final class RawInputProtocolTests: XCTestCase {
    private func decode(_ json: String) throws -> ClientMessage {
        try JSONDecoder().decode(ClientMessage.self, from: Data(json.utf8))
    }

    func testRawKeyAndCompleteScrollDecode() throws {
        guard case let .rawKey(key) = try decode(#"{"type":"raw_key","epoch":2,"phase":"flags","keycode":55,"mods":8}"#) else {
            return XCTFail("a raw key")
        }
        XCTAssertEqual(key.phase, .flags)
        XCTAssertEqual(key.keycode, 55)
        XCTAssertEqual(key.mods, Mods.command)

        let json = #"{"type":"pointer","epoch":2,"kind":"scroll","x":0.5,"y":0.5,"button":null,"click_count":null,"dx":0,"dy":0,"precise":null,"mods":0,"fixed_dx":0.125,"fixed_dy":-0.0625,"is_continuous":true,"scroll_phase":128,"momentum_phase":2}"#
        guard case let .pointer(pointer) = try decode(json) else { return XCTFail("a pointer") }
        XCTAssertTrue(pointer.isCompleteScroll)
        XCTAssertEqual(pointer.fixedDx, 0.125)
        XCTAssertEqual(pointer.fixedDy, -0.0625)
        XCTAssertEqual(pointer.isContinuous, true)
        XCTAssertEqual(pointer.scrollPhase, .mayBegin)
        XCTAssertEqual(pointer.momentumPhase, .continue)

        guard case let .pointer(button) = try decode(#"{"type":"pointer","epoch":2,"kind":"down","x":0.5,"y":0.5,"button":"forward","click_count":1,"dx":null,"dy":null,"precise":null,"mods":0}"#) else {
            return XCTFail("a pointer")
        }
        XCTAssertEqual(button.button, .forward)
        XCTAssertFalse(button.isCompleteScroll, "no scroll fields, the old meaning")
    }

    func testUnknownPhasesAreRefused() {
        for json in [
            #"{"type":"pointer","epoch":1,"kind":"scroll","x":0.5,"y":0.5,"dx":0,"dy":0,"mods":0,"scroll_phase":3}"#,
            #"{"type":"pointer","epoch":1,"kind":"scroll","x":0.5,"y":0.5,"dx":0,"dy":0,"mods":0,"momentum_phase":4}"#,
            #"{"type":"raw_key","epoch":1,"phase":"repeat","keycode":0,"mods":0}"#,
            #"{"type":"raw_key","epoch":1,"phase":"down","keycode":70000,"mods":0}"#,
        ] {
            XCTAssertThrowsError(try decode(json), json)
        }
    }

    func testHelloReportsRawInput() throws {
        let frame = try XCTUnwrap(Framing.json(.hello(
            tcc: TccStatus(screenCapture: true, accessibility: true, postEvents: true),
            screenLocked: false,
            secureInput: false,
            controlGranted: false,
            display: nil
        )))
        let payload = frame.dropFirst(ScreenProtocol.lengthPrefixBytes + 1)
        let hello = try XCTUnwrap(JSONSerialization.jsonObject(with: payload) as? [String: Any])
        XCTAssertEqual(hello["raw_input"] as? Bool, true)
    }
}
