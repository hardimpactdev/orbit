import Synchronization

/// Who has the microphone. A voice call and a dictation never have it at the same time: each takes
/// a lease before it touches the audio session and gives it back once the session is released.
/// A dictation may follow another one at once, as each closes its own microphone.
final class MicrophoneAccess: Sendable {
    enum Use: Hashable, Sendable { case dictation, call }

    static let shared = MicrophoneAccess()

    private let held = Mutex<[Use: Int]>([:])

    func take(_ use: Use) -> MicrophoneLease? {
        held.withLock { held in
            let calls = held[.call, default: 0]
            let free = use == .dictation ? calls == 0 : calls == 0 && held[.dictation, default: 0] == 0
            guard free else { return nil }
            held[use, default: 0] += 1
            return MicrophoneLease(access: self, use: use)
        }
    }

    fileprivate func giveBack(_ use: Use) {
        held.withLock { $0[use, default: 1] -= 1 }
    }
}

/// The microphone, until `release` or until nothing holds the lease.
final class MicrophoneLease: Sendable {
    private let access: MicrophoneAccess
    private let use: MicrophoneAccess.Use
    private let released = Mutex(false)

    fileprivate init(access: MicrophoneAccess, use: MicrophoneAccess.Use) {
        self.access = access
        self.use = use
    }

    deinit { release() }

    func release() {
        let first = released.withLock { released in
            defer { released = true }
            return !released
        }
        if first { access.giveBack(use) }
    }
}
