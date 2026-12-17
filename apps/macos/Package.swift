// swift-tools-version: 6.2
import PackageDescription

let package = Package(
    name: "OrbitMac",
    platforms: [.macOS("27.0")],
    products: [
        .library(name: "OrbitCore", targets: ["OrbitCore"]),
        .executable(name: "OrbitApp", targets: ["OrbitApp"]),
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
