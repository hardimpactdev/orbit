// swift-tools-version: 6.2
import Foundation
import PackageDescription

let relativeKit = URL(fileURLWithPath: #filePath)
    .deletingLastPathComponent()
    .appendingPathComponent("../../../design-kit/DesignKit")
    .standardizedFileURL.path
let fallbackKit = NSString(string: "~/apps/design-kit/DesignKit").expandingTildeInPath
let designKitPath = FileManager.default.fileExists(atPath: relativeKit) ? relativeKit : fallbackKit

let package = Package(
    name: "OrbitMac",
    platforms: [.macOS("27.0")],
    products: [
        .library(name: "OrbitCore", targets: ["OrbitCore"]),
        .executable(name: "OrbitApp", targets: ["OrbitApp"]),
    ],
    dependencies: [
        .package(path: designKitPath),
    ],
    targets: [
        .target(
            name: "OrbitCore",
            path: "Sources/OrbitCore"
        ),
        .executableTarget(
            name: "OrbitApp",
            dependencies: [
                "OrbitCore",
                .product(name: "DesignKit", package: "DesignKit"),
            ],
            path: "Sources/OrbitApp"
        ),
        .testTarget(
            name: "OrbitCoreTests",
            dependencies: ["OrbitCore"],
            path: "Tests/OrbitCoreTests"
        ),
        .testTarget(
            name: "OrbitAppTests",
            dependencies: ["OrbitApp"],
            path: "Tests/OrbitAppTests"
        ),
    ]
)
