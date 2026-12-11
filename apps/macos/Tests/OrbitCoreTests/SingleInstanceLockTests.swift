import Foundation
import OrbitCore
import Testing

@Test func singleInstanceLockBlocksSecondAcquireUntilReleased() throws {
    let dir = FileManager.default.temporaryDirectory
        .appendingPathComponent("orbit-single-instance-\(UUID().uuidString)", isDirectory: true)
    defer { try? FileManager.default.removeItem(at: dir) }
    let lockPath = dir.appendingPathComponent("app.lock").path

    let first = try SingleInstanceLock.tryAcquire(at: lockPath)
    #expect(first != nil)

    let second = try SingleInstanceLock.tryAcquire(at: lockPath)
    #expect(second == nil)

    first?.release()

    let third = try SingleInstanceLock.tryAcquire(at: lockPath)
    #expect(third != nil)
    third?.release()
}
