// swift-tools-version: 6.0
import PackageDescription

// ConnScreen: the macOS screen helper of Conn Server. See README.md.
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
        .executableTarget(
            name: "ConnScreen",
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
    ],
    swiftLanguageModes: [.v5]
)
