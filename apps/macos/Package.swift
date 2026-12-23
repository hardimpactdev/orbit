// swift-tools-version: 6.2
import PackageDescription

let package = Package(
    name: "OrbitMac",
    platforms: [.macOS("27.0")],
    products: [
        .library(name: "OrbitCore", targets: ["OrbitCore"]),
        .executable(name: "Orbit", targets: ["Orbit"]),
    ],
    targets: [
        .target(
            name: "OrbitCore",
            path: "Sources/OrbitCore"
        ),
        .executableTarget(
            name: "Orbit",
            dependencies: [
                "OrbitCore",
            ],
            path: "Sources/Orbit"
        ),
        .testTarget(
            name: "OrbitCoreTests",
            dependencies: ["OrbitCore"],
            path: "Tests/OrbitCoreTests"
        ),
        .testTarget(
            name: "OrbitTests",
            dependencies: ["Orbit"],
            path: "Tests/OrbitTests"
        ),
    ]
)
