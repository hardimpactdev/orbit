// In-process stand-in for Vault's Connected Apps service, built only with the crate's `fixture`
// feature. Two anonymous `XPCListener`s play the LaunchAgent's discovery directory and Vault's
// endpoint listener. The endpoint side follows `ConnectedAppsXPC.Call`: it takes one one-way
// `Frame`, sends an empty `XPCDictionary` challenge that expects a reply, and only after the
// reply sends one one-way result `Frame`.

import Foundation
import XPC
import os

enum FixtureMode: Int32 {
    /// Challenge, then reply with the request's own payload after `delay`.
    case echo = 0
    /// Challenge, then never reply.
    case hang = 1
    /// Cancel the session on the request, before any challenge (a refused caller).
    case refuse = 2
    /// Challenge, then cancel the session.
    case dropAfterChallenge = 3
    /// Challenge, then reply with one byte more than 64 KiB.
    case oversized = 4
    /// Discovery answers without an endpoint (Vault not running).
    case noEndpoint = 5
    /// Reply without a challenge, then never challenge.
    case skipChallenge = 6
}

final class ConnVaultFixture: DiscoverySource, @unchecked Sendable {
    struct Stats {
        var discoveries: Int64 = 0
        var frames: Int64 = 0
        var challengesAnswered: Int64 = 0
        var active: Int64 = 0
        var maxActive: Int64 = 0
        var sessionsEnded: Int64 = 0
        var unsettledCalls: Int64 = 0
        var settledCalls: Int64 = 0
    }

    let mode: FixtureMode
    let delay: DispatchTimeInterval
    let stats = OSAllocatedUnfairLock(initialState: Stats())
    private var vault: XPCListener!
    private var directory: XPCListener!

    init(mode: FixtureMode, delayMs: Int) {
        self.mode = mode
        delay = .milliseconds(delayMs)
        // `stop()` cancels both listeners and then releases the fixture, but a session request
        // already queued on a listener can still arrive afterwards. Capture weakly and refuse it.
        vault = XPCListener(targetQueue: nil, options: .none) { [weak self] incoming in
            guard let self else { return incoming.reject(reason: "Stopped") }
            return incoming.accept { session in FixtureCall(session: session, fixture: self) }
        }
        directory = XPCListener(targetQueue: nil, options: .none) { [weak self] incoming in
            guard self != nil else { return incoming.reject(reason: "Stopped") }
            return incoming.accept(incomingMessageHandler: { [weak self] (message: XPCReceivedMessage) -> (any Encodable)? in
                guard let self, message.expectsReply,
                      let query = try? message.decode(as: ConnectedAppsDiscovery.self),
                      query.version == 1, query.endpoint == nil else { return nil }
                self.stats.withLock { $0.discoveries += 1 }
                let endpoint = self.mode == .noEndpoint ? nil : self.vault.endpoint
                return ConnectedAppsDiscovery(version: 1, endpoint: endpoint)
            }, cancellationHandler: nil)
        }
    }

    var discoveryEndpoint: XPCEndpoint { directory.endpoint }

    func callStarted() { stats.withLock { $0.unsettledCalls += 1 } }

    func callSettled() {
        stats.withLock {
            $0.unsettledCalls -= 1
            $0.settledCalls += 1
        }
    }

    func stop() {
        vault.cancel()
        directory.cancel()
    }
}

final class FixtureCall: XPCPeerHandler, @unchecked Sendable {
    private enum Stage { case waiting, active, done }
    private let session: XPCSession
    private let fixture: ConnVaultFixture
    private let stage = OSAllocatedUnfairLock(initialState: Stage.waiting)

    init(session: XPCSession, fixture: ConnVaultFixture) {
        self.session = session
        self.fixture = fixture
    }

    func handleIncomingRequest(_ message: XPCReceivedMessage) -> (any Encodable)? {
        guard !message.expectsReply,
              let frame = try? message.decode(as: ConnectedAppsFrame.self),
              !frame.payload.isEmpty, frame.payload.count <= connectedAppsFrameLimit,
              stage.withLock({ stage in
                  guard stage == .waiting else { return false }
                  stage = .active
                  return true
              })
        else {
            session.cancel(reason: "Bad request")
            return nil
        }
        fixture.stats.withLock {
            $0.frames += 1
            $0.active += 1
            $0.maxActive = max($0.maxActive, $0.active)
        }
        switch fixture.mode {
        case .refuse:
            finish()
            session.cancel(reason: "Refused")
        case .skipChallenge:
            send(frame.payload)
        default:
            session.send(message: XPCDictionary()) { [self] result in
                guard case .success = result else {
                    session.cancel(reason: "Challenge failed")
                    return
                }
                fixture.stats.withLock { $0.challengesAnswered += 1 }
                switch fixture.mode {
                case .echo:
                    DispatchQueue.global().asyncAfter(deadline: .now() + fixture.delay) { [self] in
                        send(frame.payload)
                    }
                case .oversized:
                    send(Data(repeating: 0x20, count: connectedAppsFrameLimit + 1))
                case .dropAfterChallenge:
                    finish()
                    session.cancel(reason: "Dropped")
                default:
                    break
                }
            }
        }
        return nil
    }

    private func send(_ payload: Data) {
        guard finish() else { return }
        try? session.send(ConnectedAppsFrame(payload: payload))
    }

    @discardableResult private func finish() -> Bool {
        let finished = stage.withLock { stage in
            guard stage == .active else { return false }
            stage = .done
            return true
        }
        if finished { fixture.stats.withLock { $0.active -= 1 } }
        return finished
    }

    func handleCancellation(error: XPCRichError) {
        finish()
        fixture.stats.withLock { $0.sessionsEnded += 1 }
    }
}

/// Starts a fixture; returns a retained pointer, or null if the listeners could not start.
@_cdecl("conn_vault_xpc_fixture_start")
public func conn_vault_xpc_fixture_start(_ mode: Int32, _ delayMs: Int32) -> UnsafeMutableRawPointer? {
    guard let mode = FixtureMode(rawValue: mode) else { return nil }
    let fixture = ConnVaultFixture(mode: mode, delayMs: Int(max(delayMs, 0)))
    return Unmanaged.passRetained(fixture as AnyObject).toOpaque()
}

/// Writes up to `count` counters, in `Stats` field order, to `out`.
@_cdecl("conn_vault_xpc_fixture_stats")
public func conn_vault_xpc_fixture_stats(_ fixture: UnsafeRawPointer, _ out: UnsafeMutablePointer<Int64>, _ count: Int) {
    guard let fixture = Unmanaged<AnyObject>.fromOpaque(fixture).takeUnretainedValue() as? ConnVaultFixture else { return }
    let s = fixture.stats.withLock { $0 }
    let values = [s.discoveries, s.frames, s.challengesAnswered, s.active, s.maxActive, s.sessionsEnded,
                  s.unsettledCalls, s.settledCalls]
    for (index, value) in values.prefix(max(count, 0)).enumerated() { out[index] = value }
}

/// Cancels the listeners and releases the pointer from `conn_vault_xpc_fixture_start`.
@_cdecl("conn_vault_xpc_fixture_stop")
public func conn_vault_xpc_fixture_stop(_ fixture: UnsafeMutableRawPointer) {
    let object = Unmanaged<AnyObject>.fromOpaque(fixture)
    (object.takeUnretainedValue() as? ConnVaultFixture)?.stop()
    object.release()
}

/// Whether the code at the NUL-terminated `path` counts as a release build (see `CallerSigning`).
@_cdecl("conn_vault_xpc_fixture_is_release_signed")
public func conn_vault_xpc_fixture_is_release_signed(_ path: UnsafePointer<CChar>) -> Bool {
    CallerSigning.isRelease(at: URL(fileURLWithPath: String(cString: path)))
}
