// Conn's client for Vault's Connected Apps XPC version 1 (`nckrtl/vault` CONNECTED_APPS.md,
// Mac/ConnectedAppsAgent.swift and Mac/ConnectedAppsXPC.swift).
//
// One call is one Vault operation:
//
// 1. Ask the per-user Mach service `group.com.nckrtl.vault.connected-apps` for Vault's endpoint
//    with `Discovery(version: 1, endpoint: nil)`. A missing endpoint or a disconnect ends the call
//    as unavailable.
// 2. Open one fresh inactive session to that endpoint. Set the peer requirement, the incoming
//    message handler and the cancellation handler, then activate it.
// 3. Send one one-way `Frame(payload:)` of at most 64 KiB of UTF-8 JSON.
// 4. Answer Vault's empty-dictionary audit challenge with an empty Codable struct.
// 5. Receive one one-way result `Frame(payload:)` of at most 64 KiB, then cancel the session.
//
// Both sessions pin Vault's signing identity before activation. The shim never logs a frame.
// Rust (`src/mac.rs`) calls the `@_cdecl` functions below; every call settles exactly once.

import Foundation
import LightweightCodeRequirements
import Security
import XPC
import os

struct ConnectedAppsDiscovery: Codable, Sendable {
    let version: Int
    let endpoint: XPCEndpoint?
    var teamIdentifier: String? = nil
    var signingIdentifier: String? = nil
}

struct ConnectedAppsFrame: Codable, Sendable {
    let payload: Data
}

struct ConnectedAppsChallengeReply: Codable, Sendable {}

let connectedAppsService = "group.com.nckrtl.vault.connected-apps"
let connectedAppsFrameLimit = 64 * 1024

/// Outcome codes shared with `src/mac.rs`.
enum CallStatus: Int32 {
    case ok = 0
    case unavailable = 1
    case refused = 2
    case interrupted = 3
    case cancelled = 4
}

/// Which code a session's peer must be. Shared with `src/mac.rs`.
enum PeerPin: Int32 {
    /// Vault: team `9SVJ4SYB9B`, signing identifier `com.nckrtl.vault.mac`.
    case vault = 0
    /// This very executable (its code-directory hash). Only the test fixture uses it.
    case current = 1
}

public typealias CallCallback = @convention(c) (UnsafeMutableRawPointer?, Int32, UnsafePointer<UInt8>?, Int) -> Void

enum PeerRequirements {
    static func vault(allowDevelopment: Bool) throws -> XPCPeerRequirement {
        if allowDevelopment {
            // A debug Conn also trusts a development-signed (Debug) Vault, as Debug Vault
            // trusts development-signed callers.
            return .codeRequirement(try ProcessCodeRequirement.allOf {
                TeamIdentifier("9SVJ4SYB9B")
                SigningIdentifier("com.nckrtl.vault.mac")
                ValidationCategory.in(.developerID, .appStore, .development)
            })
        }
        return .codeRequirement(try ProcessCodeRequirement.allOf {
            TeamIdentifier("9SVJ4SYB9B")
            SigningIdentifier("com.nckrtl.vault.mac")
            ValidationCategory.in(.developerID, .appStore)
            ProcessCodeSigningFlags.isSuperset(of: .isHardenedRuntimeEnforced)
        })
    }

    static func current() throws -> XPCPeerRequirement {
        var code: SecCode?, binary: SecStaticCode?, info: CFDictionary?
        guard SecCodeCopySelf([], &code) == errSecSuccess, let code,
              SecCodeCopyStaticCode(code, [], &binary) == errSecSuccess, let binary,
              SecCodeCopySigningInformation(binary, [], &info) == errSecSuccess,
              let hash = (info as? [String: Any])?[kSecCodeInfoUnique as String] as? Data, !hash.isEmpty
        else { throw CocoaError(.featureUnsupported) }
        return .codeRequirement(try ProcessCodeRequirement.allOf { CodeDirectoryHash(hash) })
    }

    static func make(_ raw: Int32, allowDevelopment: Bool) throws -> XPCPeerRequirement {
        switch PeerPin(rawValue: raw) {
        case .vault: return try vault(allowDevelopment: allowDevelopment)
        case .current: return try current()
        case nil: throw CocoaError(.featureUnsupported)
        }
    }
}

/// Where discovery starts: Vault's Mach service, or a test fixture's anonymous listener.
protocol DiscoverySource: AnyObject, Sendable {
    var discoveryEndpoint: XPCEndpoint { get }
    func callStarted()
    func callSettled()
}

/// One Vault operation. Every path ends in `settle`, which runs the callback exactly once.
final class VaultCall: @unchecked Sendable {
    private enum Stage { case discovering, sending, challenged, settled }

    private struct State {
        var stage = Stage.discovering
        var context: UnsafeMutableRawPointer?
        var discovery: XPCSession?
        var session: XPCSession?
    }

    private let state: OSAllocatedUnfairLock<State>
    private let callback: CallCallback
    private let queue = DispatchQueue(label: "conn.vault-xpc.call")
    private let source: DiscoverySource?

    init(context: UnsafeMutableRawPointer?, callback: @escaping CallCallback, source: DiscoverySource?) {
        state = OSAllocatedUnfairLock(uncheckedState: State(context: context))
        self.callback = callback
        self.source = source
        source?.callStarted()
    }

    func start(payload: Data, discoveryPin: Int32, endpointPin: Int32, allowDevelopment: Bool) {
        guard !payload.isEmpty, payload.count <= connectedAppsFrameLimit else {
            settle(.interrupted)
            return
        }
        let discoveryRequirement: XPCPeerRequirement
        let endpointRequirement: XPCPeerRequirement
        do {
            discoveryRequirement = try PeerRequirements.make(discoveryPin, allowDevelopment: allowDevelopment)
            endpointRequirement = try PeerRequirements.make(endpointPin, allowDevelopment: allowDevelopment)
        } catch {
            settle(.unavailable)
            return
        }
        let discovery: XPCSession
        do {
            if let source {
                discovery = try XPCSession(endpoint: source.discoveryEndpoint, targetQueue: queue, options: .inactive)
            } else {
                discovery = try XPCSession(machService: connectedAppsService, targetQueue: queue, options: .inactive)
            }
        } catch {
            settle(.unavailable)
            return
        }
        discovery.setPeerRequirement(discoveryRequirement)
        guard keep(discovery: discovery) else {
            discovery.cancel(reason: "Call ended")
            return
        }
        do {
            try discovery.activate()
            try discovery.send(ConnectedAppsDiscovery(version: 1, endpoint: nil)) {
                [weak self] (result: Result<ConnectedAppsDiscovery, any Error>) in
                guard let self else { return }
                guard case .success(let reply) = result, reply.version == 1, let endpoint = reply.endpoint else {
                    self.settle(.unavailable)
                    return
                }
                self.open(endpoint, requirement: endpointRequirement, payload: payload)
            }
        } catch {
            settle(.unavailable)
        }
    }

    private func keep(discovery: XPCSession) -> Bool {
        state.withLockUnchecked { state in
            guard state.stage == .discovering else { return false }
            state.discovery = discovery
            return true
        }
    }

    private func open(_ endpoint: XPCEndpoint, requirement: XPCPeerRequirement, payload: Data) {
        let finished = state.withLockUnchecked { state -> XPCSession? in
            let discovery = state.discovery
            state.discovery = nil
            return discovery
        }
        finished?.cancel(reason: "Discovered")

        let session: XPCSession
        do {
            session = try XPCSession(endpoint: endpoint, targetQueue: queue, options: .inactive)
        } catch {
            settle(.unavailable)
            return
        }
        session.setPeerRequirement(requirement)
        session.setIncomingMessageHandler { [weak self] (message: XPCReceivedMessage) -> (any Encodable)? in
            guard let self else { return nil }
            if message.expectsReply {
                // Vault's audit challenge: it reads the kernel connection, never the body.
                guard self.challenged() else { return nil }
                return ConnectedAppsChallengeReply()
            }
            // Vault replies only after its challenge; an earlier frame is not Vault's reply.
            guard self.wasChallenged(),
                  let frame = try? message.decode(as: ConnectedAppsFrame.self),
                  !frame.payload.isEmpty, frame.payload.count <= connectedAppsFrameLimit
            else {
                self.settle(.interrupted)
                return nil
            }
            self.settle(.ok, frame.payload)
            return nil
        }
        session.setCancellationHandler { [weak self] _ in self?.ended() }
        let kept = state.withLockUnchecked { state -> Bool in
            guard state.stage == .discovering else { return false }
            state.stage = .sending
            state.session = session
            return true
        }
        guard kept else {
            session.cancel(reason: "Call ended")
            return
        }
        do {
            try session.activate()
            try session.send(ConnectedAppsFrame(payload: payload))
        } catch {
            settle(.unavailable)
        }
    }

    /// Records Vault's challenge. Only an exchange still waiting for its reply answers one.
    private func challenged() -> Bool {
        state.withLockUnchecked { state in
            switch state.stage {
            case .sending, .challenged:
                state.stage = .challenged
                return true
            case .discovering, .settled:
                return false
            }
        }
    }

    private func wasChallenged() -> Bool {
        state.withLockUnchecked { $0.stage == .challenged }
    }

    /// The endpoint session ended before a reply. Before the challenge, Vault (or the kernel's
    /// peer check) turned the caller away; after it, the exchange broke.
    private func ended() {
        let stage = state.withLockUnchecked { $0.stage }
        switch stage {
        case .sending: settle(.refused)
        case .challenged: settle(.interrupted)
        case .discovering, .settled: settle(.unavailable)
        }
    }

    func cancel() {
        settle(.cancelled)
    }

    private func settle(_ status: CallStatus, _ payload: Data? = nil) {
        let taken = state.withLockUnchecked { state -> (UnsafeMutableRawPointer?, XPCSession?, XPCSession?)? in
            guard state.stage != .settled else { return nil }
            state.stage = .settled
            let taken = (state.context, state.discovery, state.session)
            state.context = nil
            state.discovery = nil
            state.session = nil
            return taken
        }
        guard let (context, discovery, session) = taken else { return }
        discovery?.cancel(reason: "Call ended")
        session?.cancel(reason: "Call ended")
        if let payload {
            payload.withUnsafeBytes { bytes in
                let base = bytes.bindMemory(to: UInt8.self).baseAddress
                callback(context, status.rawValue, base, bytes.count)
            }
        } else {
            callback(context, status.rawValue, nil, 0)
        }
        source?.callSettled()
    }
}

/// Starts one Vault call. `fixture` is null for Vault's Mach service, or a pointer from
/// `conn_vault_xpc_fixture_start`. `callback(context, status, bytes, length)` runs exactly once,
/// possibly before this returns; `bytes` lives only during the callback. Returns a retained
/// handle for `conn_vault_xpc_cancel` and `conn_vault_xpc_release`.
@_cdecl("conn_vault_xpc_start")
public func conn_vault_xpc_start(
    _ payload: UnsafePointer<UInt8>?, _ length: Int, _ fixture: UnsafeRawPointer?,
    _ discoveryPin: Int32, _ endpointPin: Int32, _ allowDevelopment: Bool,
    _ context: UnsafeMutableRawPointer?, _ callback: CallCallback
) -> UnsafeMutableRawPointer {
    let source = fixture.map { Unmanaged<AnyObject>.fromOpaque($0).takeUnretainedValue() as? DiscoverySource } ?? nil
    let call = VaultCall(context: context, callback: callback, source: source)
    let handle = Unmanaged.passRetained(call).toOpaque()
    let data = payload.map { Data(bytes: $0, count: max(length, 0)) } ?? Data()
    call.start(payload: data, discoveryPin: discoveryPin, endpointPin: endpointPin, allowDevelopment: allowDevelopment)
    return handle
}

/// Ends the call if it has not settled; its callback then runs with `cancelled`.
@_cdecl("conn_vault_xpc_cancel")
public func conn_vault_xpc_cancel(_ handle: UnsafeMutableRawPointer) {
    Unmanaged<VaultCall>.fromOpaque(handle).takeUnretainedValue().cancel()
}

/// Releases the handle returned by `conn_vault_xpc_start`.
@_cdecl("conn_vault_xpc_release")
public func conn_vault_xpc_release(_ handle: UnsafeMutableRawPointer) {
    Unmanaged<VaultCall>.fromOpaque(handle).release()
}
