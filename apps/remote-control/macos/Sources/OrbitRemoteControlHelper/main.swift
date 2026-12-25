// Remote Control helper: the macOS screen helper inside
// Orbit Remote Control.app/Contents/Helpers/Orbit Remote Control Helper.app (see ../../README.md).
import AppKit
import Darwin
import Foundation

let usage = """
Usage: orbit-remote-control-helper [--socket <path>] | --request-permissions | --self-test | --help

Serves the Mac's display as H.264 (its own, or a virtual one sized to the viewer) and injects
input for Remote Control, over a Unix socket.

  --socket <path>         The socket to bind when launchd did not pass one
                          (default: ~/.orbit/remote-control/screen.sock).
  --request-permissions   Ask for Screen Recording, Accessibility and event posting, print
                          the three states and exit.
  --self-test             Capture and encode the main display until the first IDR and its
                          avcC (10 s at most), print their sizes and exit 0, or exit 1.
  --help                  Print this help.
"""

enum Mode {
    case serve(socketPath: String)
    case requestPermissions
    case selfTest
    case help
}

struct UsageError: Error {
    let message: String
}

func parseArguments(_ arguments: [String]) throws -> Mode {
    var socketPath: String?
    var mode: Mode?
    var index = 0
    func setMode(_ next: Mode, _ flag: String) -> String? {
        if mode != nil { return "\(flag) cannot be combined with another mode" }
        mode = next
        return nil
    }
    while index < arguments.count {
        let argument = arguments[index]
        switch argument {
        case "--socket":
            guard index + 1 < arguments.count, !arguments[index + 1].isEmpty else {
                throw UsageError(message: "--socket needs a path")
            }
            socketPath = arguments[index + 1]
            index += 1
        case "--request-permissions":
            if let error = setMode(.requestPermissions, argument) { throw UsageError(message: error) }
        case "--self-test":
            if let error = setMode(.selfTest, argument) { throw UsageError(message: error) }
        case "--help", "-h":
            return .help
        default:
            // launchd and Finder may add -psn_... style arguments; refuse anything else.
            if argument.hasPrefix("-psn_") { break }
            throw UsageError(message: "unknown argument \(argument)")
        }
        index += 1
    }
    if let mode { return mode }
    return .serve(socketPath: socketPath ?? defaultSocketPath())
}

// MARK: - Self-test

/// Captures the main display until the first IDR and its avcC, then exits.
final class SelfTest: VideoSink, @unchecked Sendable {
    private let queue = DispatchQueue(label: "dev.hardimpact.orbit.remote-control.helper.self-test", qos: .userInteractive)
    private let pipeline: VideoPipeline
    private var avcConfigBytes: Int?
    private var encodedSize = ""

    init() {
        pipeline = VideoPipeline(queue: queue, owner: -1)
        pipeline.sink = self
    }

    func run() {
        guard CGPreflightScreenCaptureAccess() else {
            print("self-test failed: Screen Recording is not granted (run --request-permissions)")
            exit(1)
        }
        queue.async { self.pipeline.start(captureAllowed: true) }
        queue.asyncAfter(deadline: .now() + .seconds(10)) {
            print("self-test failed: no IDR within 10 s")
            exit(1)
        }
    }

    func pipelineSend(_ message: HelperMessage) {
        switch message {
        case let .config(config):
            encodedSize = "\(config.encodedWidth)x\(config.encodedHeight)"
            print("config: epoch \(config.epoch), display \(config.displayID) "
                + "\(config.logicalWidth)x\(config.logicalHeight) pt at scale \(config.scale), "
                + "encoded \(encodedSize)")
        case let .error(code, message):
            print("self-test failed: \(code): \(message)")
            exit(1)
        default:
            break
        }
    }

    func pipelineDisplayWillChange() {} // The self-test sends no input.

    func pipelineFailed(_ reason: String) {
        print("self-test failed: \(reason)")
        exit(1)
    }

    func pipelineSend(_ kind: Connection.Kind, frame: Data) {
        let payloadBytes = frame.count - ScreenProtocol.lengthPrefixBytes - 1
        switch kind {
        case .avcConfig:
            avcConfigBytes = payloadBytes
        case .keyFrame:
            guard let avcConfigBytes else {
                print("self-test failed: an IDR came before its avcC")
                exit(1)
            }
            print("avcC: \(avcConfigBytes) bytes")
            print("IDR: \(payloadBytes) bytes at \(encodedSize)")
            print("self-test passed")
            pipeline.stop()
            exit(0)
        case .deltaFrame, .json:
            break
        }
    }
}

// MARK: - Main

/// Runs AppKit on the main thread, so NSPasteboard and the run loop work. No Dock icon.
func runApplication() -> Never {
    MainActor.assumeIsolated {
        let app = NSApplication.shared
        app.setActivationPolicy(.accessory)
        app.run()
    }
    exit(0)
}

_ = signal(SIGPIPE, SIG_IGN)

let selectedMode: Mode = {
    do {
        return try parseArguments(Array(CommandLine.arguments.dropFirst()))
    } catch let error as UsageError {
        connLog(error.message)
        FileHandle.standardError.write(Data((usage + "\n").utf8))
        exit(2)
    } catch {
        connLog("\(error)")
        exit(2)
    }
}()

switch selectedMode {
case .help:
    print(usage)
    exit(0)
case .requestPermissions:
    Permissions.request()
    exit(0)
case .selfTest:
    let selfTest = SelfTest()
    selfTest.run()
    runApplication()
case let .serve(socketPath):
    connLogStarted()
    let server = SocketServer(socketPath: socketPath)
    do {
        try server.start()
    } catch {
        connLog("cannot serve: \(error)")
        exit(1)
    }
    // launchd stops the job with SIGTERM: release held input and remove our socket first.
    var signalSources: [DispatchSourceSignal] = []
    for signalNumber in [SIGTERM, SIGINT, SIGHUP] {
        _ = signal(signalNumber, SIG_IGN)
        let source = DispatchSource.makeSignalSource(signal: signalNumber, queue: .main)
        source.setEventHandler {
            connLog("stopping on signal \(signalNumber)")
            server.shutdown()
            exit(0)
        }
        source.resume()
        signalSources.append(source)
    }
    let tcc = Permissions.tcc()
    connLog("ready (screen_capture: \(tcc.screenCapture), accessibility: \(tcc.accessibility), post_events: \(tcc.postEvents))")
    withExtendedLifetime(signalSources) {
        runApplication()
    }
}
