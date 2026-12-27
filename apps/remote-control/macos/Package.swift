// swift-tools-version: 6.0
import PackageDescription

// Orbit Remote Control Helper: the macOS screen helper of Orbit Remote Control.app.
// See README.md.
//
// Language mode: Swift 5. The code keeps its mutable state on serial dispatch queues
// (`@unchecked Sendable` classes), which Swift 6 strict concurrency cannot prove, and the
// ScreenCaptureKit and VideoToolbox callbacks would need annotations that differ between SDKs.
let package = Package(
    name: "OrbitRemoteControlHelper",
    platforms: [.macOS("27.0")],
    products: [
        .executable(name: "OrbitRemoteControlHelper", targets: ["OrbitRemoteControlHelper"]),
    ],
    targets: [
        // Declarations of CoreGraphics' private virtual display classes (no code of its own).
        .target(
            name: "CGVirtualDisplayPrivate",
            path: "Sources/CGVirtualDisplayPrivate",
            linkerSettings: [
                .linkedFramework("CoreGraphics"),
                .linkedFramework("Foundation"),
            ]
        ),
        .executableTarget(
            name: "OrbitRemoteControlHelper",
            dependencies: ["CGVirtualDisplayPrivate"],
            path: "Sources/OrbitRemoteControlHelper",
            linkerSettings: [
                .linkedFramework("AppKit"),
                .linkedFramework("ApplicationServices"),
                .linkedFramework("Carbon"),
                .linkedFramework("CoreGraphics"),
                .linkedFramework("CoreMedia"),
                .linkedFramework("CoreVideo"),
                .linkedFramework("Foundation"),
                .linkedFramework("IOKit"),
                .linkedFramework("ScreenCaptureKit"),
                .linkedFramework("VideoToolbox"),
            ]
        ),
        .testTarget(
            name: "OrbitRemoteControlHelperTests",
            dependencies: ["OrbitRemoteControlHelper"],
            path: "Tests/OrbitRemoteControlHelperTests"
        ),
    ],
    swiftLanguageModes: [.v5]
)
