// swift-tools-version:6.0
//
// SACE Swift adapter fixture (Issue #11): a small multi-target SwiftPM package used by
// `crates/sace-sim/tests/it/swift_adapter_e2e.rs`. It covers a library target, an executable
// target that depends on it, and a test target mixing XCTest and Swift Testing.

import PackageDescription

let package = Package(
    name: "SamplePkg",
    platforms: [.macOS(.v13)],
    products: [
        .library(name: "Core", targets: ["Core"]),
        .executable(name: "App", targets: ["App"]),
    ],
    targets: [
        .target(name: "Core"),
        .executableTarget(name: "App", dependencies: ["Core"]),
        .testTarget(name: "CoreTests", dependencies: ["Core"]),
    ],
    swiftLanguageModes: [.v5]
)
