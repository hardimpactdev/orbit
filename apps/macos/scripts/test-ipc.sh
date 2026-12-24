#!/usr/bin/env bash
# Tests OrbitCore (the socket IPC), the onboarding state, and inlined Heroicons, as CI's macOS
# IPC check (.github/workflows/macos-ipc.yml) and monorepo/check.py run it.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
package="$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/OrbitIPCTests.XXXXXX")"
trap 'rm -rf "$package"' EXIT
mkdir -p "$package/Sources/Orbit"
cp -R Sources/OrbitCore "$package/Sources"
cp Sources/Orbit/{DaemonRegistration,DesignTokens,OrbitMark,OrbitState,ToolInstaller,AgentSignature,RemoteControl}.swift "$package/Sources/Orbit"
cp -R Tests "$package"
cat > "$package/Package.swift" <<'SWIFT'
// swift-tools-version: 6.2
import PackageDescription
let package = Package(
    name: "OrbitIPCTests",
    platforms: [.macOS("27.0")],
    targets: [
        .target(name: "OrbitCore"),
        .target(name: "Orbit", dependencies: ["OrbitCore"]),
        .testTarget(name: "OrbitCoreTests", dependencies: ["OrbitCore"]),
        .testTarget(name: "OrbitTests", dependencies: ["Orbit"]),
    ]
)
SWIFT
swift test --package-path "$package"
scripts/test-build-dmg.sh
