// swift-tools-version:5.10
//
// `sace-adapter-swift`: SACE `LanguageAdapter` stdio sidecar for Swift (Issue #11).
//
// One JSON request per stdin line -> one JSON response per stdout line, the same wire protocol as
// `crates/sace-adapter-stdio/src/lib.rs` (see `Sources/SaceAdapterSwift/Protocol.swift`).
//
// Build modes (all driven by environment variables read when the manifest is evaluated):
//
//   swift build -c release                     Full adapter: parses with Apple's swift-syntax
//                                              (Apache-2.0, https://github.com/swiftlang/swift-syntax).
//   SACE_SWIFT_ZERO_DEP=1 swift build          Zero-dependency build: no swift-syntax. Sources gate
//                                              parser use behind `#if canImport(SwiftParser)` and fall
//                                              back to the hand-written lexer path.
//   SACE_SWIFT_SCAFFOLD=1 swift build          Protocol-only build: compiles fail-closed stub
//                                              services (Main.swift) instead of Extract.swift,
//                                              Contracts.swift, Refs.swift, Check.swift,
//                                              Project.swift and Rename.swift. For protocol tests.
//
// `sace-model` / `sace-engine` stay language-agnostic: nothing in the Rust core depends on this
// package; it is spawned with `--adapter swift=<path>/.build/release/sace-adapter-swift`.

import PackageDescription
import Foundation

let environment = ProcessInfo.processInfo.environment
let zeroDependency = environment["SACE_SWIFT_ZERO_DEP"] == "1"
let scaffoldOnly = environment["SACE_SWIFT_SCAFFOLD"] == "1"

/// swift-syntax 600.x pairs with the Swift 6.0 compiler and still builds with Swift 5.10
/// toolchains; 601.x pairs with Swift 6.1. Major versions track compiler releases, hence the range.
let swiftSyntaxRange: Range<Version> = "600.0.0"..<"602.0.0"

var packageDependencies: [Package.Dependency] = []
var targetDependencies: [Target.Dependency] = []
if !zeroDependency {
    packageDependencies.append(
        .package(url: "https://github.com/swiftlang/swift-syntax.git", swiftSyntaxRange)
    )
    targetDependencies.append(contentsOf: [
        .product(name: "SwiftSyntax", package: "swift-syntax"),
        .product(name: "SwiftParser", package: "swift-syntax"),
        .product(name: "SwiftParserDiagnostics", package: "swift-syntax"),
    ])
}

var swiftSettings: [SwiftSetting] = []
if zeroDependency {
    swiftSettings.append(.define("SACE_SWIFT_ZERO_DEP"))
}

// Files owned by the service agents (Issue #11 agents 11-15). Excluded in scaffold mode, where
// Main.swift supplies fail-closed stand-ins with the same type names.
let serviceSources = [
    "Extract.swift",
    "Contracts.swift",
    "Refs.swift",
    "Check.swift",
    "Project.swift",
    "Rename.swift",
]
var excludedSources: [String] = []
if scaffoldOnly {
    swiftSettings.append(.define("SACE_SWIFT_SCAFFOLD"))
    let sourcesDir = URL(fileURLWithPath: Context.packageDirectory)
        .appendingPathComponent("Sources/SaceAdapterSwift")
    excludedSources = serviceSources.filter {
        FileManager.default.fileExists(atPath: sourcesDir.appendingPathComponent($0).path)
    }
}

let package = Package(
    name: "sace-adapter-swift",
    platforms: [.macOS(.v13)],
    products: [
        .executable(name: "sace-adapter-swift", targets: ["SaceAdapterSwift"]),
    ],
    dependencies: packageDependencies,
    targets: [
        .executableTarget(
            name: "SaceAdapterSwift",
            dependencies: targetDependencies,
            path: "Sources/SaceAdapterSwift",
            exclude: excludedSources,
            swiftSettings: swiftSettings
        ),
    ],
    swiftLanguageVersions: [.v5]
)
