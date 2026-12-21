// swift-tools-version: 6.0
import PackageDescription

// Remote Control Helper (executable `ConnScreen`): the macOS screen helper of Remote Control.app.
// Copied from conn/apps/server/macos/ConnScreen; Factory keeps its own copy until "Remote Control 9".
// See README.md.
//
// Language mode: Swift 5. The code keeps its mutable state on serial dispatch queues
// (`@unchecked Sendable` classes), which Swift 6 strict concurrency cannot prove, and the
// ScreenCaptureKit and VideoToolbox callbacks would need annotations that differ between SDKs.
let package = Package(
    name: "ConnScreen",
    platforms: [.macOS(.v15)],
    products: [
        .executable(name: "ConnScreen", targets: ["ConnScreen"]),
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
            name: "ConnScreen",
            dependencies: ["CGVirtualDisplayPrivate"],
            path: "Sources/ConnScreen",
            linkerSettings: [
                .linkedFramework("AppKit"),
                .linkedFramework("ApplicationServices"),
                .linkedFramework("Carbon"),
                .linkedFramework("CoreGraphics"),
                .linkedFramework("CoreMedia"),
                .linkedFramework("CoreVideo"),
                .linkedFramework("Foundation"),
                .linkedFramework("ScreenCaptureKit"),
                .linkedFramework("VideoToolbox"),
            ]
        ),
        .testTarget(
            name: "ConnScreenTests",
            dependencies: ["ConnScreen"],
            path: "Tests/ConnScreenTests"
        ),
    ],
    swiftLanguageModes: [.v5]
)
