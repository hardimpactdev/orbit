#!/usr/bin/env bash
# Tests OrbitCore (the socket IPC), the onboarding state, and inlined Heroicons, as CI's macOS
# IPC check (.github/workflows/macos-ipc.yml) and monorepo/check.py run it.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
# The tests run from a copy, and RemoteControlTests reads the service's LaunchAgent template.
ORBIT_REPOSITORY_ROOT="$(cd ../.. && pwd)"
export ORBIT_REPOSITORY_ROOT
if [[ -n "${ORBIT_SWIFT_SCRATCH_PATH:-}" ]]; then
  mkdir -p "$ORBIT_SWIFT_SCRATCH_PATH"
  package="${ORBIT_SWIFT_SCRATCH_PATH%/}/pkg"
  rm -rf -- "$package"
  mkdir -p "$package"
else
  package="$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/OrbitIPCTests.XXXXXX")"
fi
trap 'rm -rf -- "$package"' EXIT
mkdir -p "$package/Sources/Orbit"
cp -R Sources/OrbitCore "$package/Sources"
cp Sources/Orbit/{DaemonRegistration,DesignTokens,OrbitMark,OrbitState,ToolInstaller,AgentSignature,RemoteControl,KitStyle,SettingsView}.swift "$package/Sources/Orbit"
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
if [[ -n "${ORBIT_SWIFT_SCRATCH_PATH:-}" ]]; then
  swift test --package-path "$package" --scratch-path "${ORBIT_SWIFT_SCRATCH_PATH%/}/build"
else
  swift test --package-path "$package"
fi
scripts/test-build-dmg.sh
