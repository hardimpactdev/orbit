#!/usr/bin/env bash
# Tests OrbitCore (the socket IPC) and compiles the onboarding state, as CI's macOS IPC check
# (.github/workflows/macos-ipc.yml) and monorepo/check.py run it. The full app links a private
# DesignKit checkout; these targets use only the macOS SDK, so they build in a separate package.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
package="$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/OrbitIPCTests.XXXXXX")"
trap 'rm -rf "$package"' EXIT
mkdir -p "$package/Sources/OrbitApp"
cp -R Sources/OrbitCore "$package/Sources"
cp Sources/OrbitApp/{DaemonRegistration,OrbitMark,OrbitState,TechnicianSignature}.swift "$package/Sources/OrbitApp"
cp -R Tests "$package"
cat > "$package/Package.swift" <<'SWIFT'
// swift-tools-version: 6.2
import PackageDescription
let package = Package(
    name: "OrbitIPCTests",
    platforms: [.macOS("27.0")],
    targets: [
        .target(name: "OrbitCore"),
        .target(name: "OrbitApp", dependencies: ["OrbitCore"]),
        .testTarget(name: "OrbitCoreTests", dependencies: ["OrbitCore"]),
        .testTarget(name: "OrbitAppTests", dependencies: ["OrbitApp"]),
    ]
)
SWIFT
swift test --package-path "$package"
scripts/test-build-dmg.sh
