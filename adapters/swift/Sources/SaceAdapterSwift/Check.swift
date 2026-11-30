// `Check.swift`: `validate_scoped` for the SACE Swift adapter (Issue #11).
//
// Every Swift container of the snapshot is projected (`Project`) and overlaid onto a PERSISTENT
// mirror of its SwiftPM package (never the repo root itself). The mirror keeps its own `.build/`
// across requests, so SwiftPM's incremental fingerprints stay warm: files are rewritten only when
// their bytes change. `.build/` is purged (dependency caches excepted) whenever the mtime / size
// stamp of `Package.swift`, `Package.resolved` or a `Package@swift-*.swift` (or the projected
// manifest text) moves. Compiler output (`file.swift:line:col: error: ...`) is mapped back to
// `symbol_id` + symbol-relative line through each projection's symbol map; anything that cannot be
// attributed or understood fails CLOSED (a `__package__` / `__adapter__` diagnostic, or a thrown
// `AdapterError`), never open.
//
// Tiers (engine from `SACE_SWIFT_ENGINE`, default `auto`):
//   0. platform gate   unguarded `import UIKit` / `SwiftUI` / ... that the HOST cannot provide
//                      (any Apple SDK module on Linux, iOS-only modules on macOS) fail closed with
//                      an attributed diagnostic, or are delegated to `SACE_SWIFT_REMOTE_CMD`.
//   1. `swiftc -parse` fast syntax reject of the edited files.
//   2. `swiftc -typecheck` per touched target, only when it is FAITHFUL to the real build (plain
//                      Swift target, no custom swiftSettings / plugins, dependency modules built
//                      from the current overlay). Fast reject; untrusted output escalates.
//   3. `swift build --target <T>` for the maximal targets of the affected subgraph (touched targets
//                      plus their reverse target dependencies): the certifying verdict.
// Engines:
//   auto       1 -> 2 -> 3                                   (StaticSound)
//   build      1 -> 3                                        (StaticSound)
//   typecheck  1 -> 2, escalating to 3 when 2 is unfaithful  (TypecheckOnly)
//   sourcekit  1 -> `SACE_SWIFT_SOURCEKIT_CMD` hook (fast reject only) -> 3
//   remote     `SACE_SWIFT_REMOTE_CMD` (e.g. ssh to a macOS host + xcodebuild)  (RemoteDelegated)
// Files outside any SwiftPM package are type-checked per directory with `swiftc` directly.
//
// Environment:
//   SACE_SWIFT_ENGINE            auto | build | typecheck | sourcekit | remote
//   SACE_REPO_ROOT               repo root (else roots noted by `Check.noteRepoRoot`, else cwd)
//   SACE_SWIFT_SCRATCH_DIR       persistent mirror parent shared across processes (default:
//                                per-process dir under $TMPDIR, removed on shutdown)
//   SACE_SWIFT, SACE_SWIFTC      toolchain driver names / paths (default `swift`, `swiftc`)
//   SACE_SWIFT_TIMEOUT_SECS      per-command timeout (default 900)
//   SACE_SWIFT_JOBS              `swift build -j`
//   SACE_SWIFT_OFFLINE=1         `--disable-automatic-resolution` (never touch the network)
//   SACE_SWIFT_ALL_TARGETS=1     also rebuild test targets depending on touched targets
//   SACE_SWIFT_REMOTE_CMD        `/bin/sh -c` command run in the mirror with SACE_SWIFT_MIRROR,
//                                SACE_SWIFT_PACKAGE_REL, SACE_SWIFT_TARGETS (comma list, empty =
//                                whole package), SACE_SWIFT_ALL_TARGETS; it must print compiler
//                                diagnostics and exit non-zero on failure
//   SACE_SWIFT_REMOTE_ROOT       path prefix the remote reports (stripped); else suffix-matched
//   SACE_SWIFT_SOURCEKIT_CMD     optional `/bin/sh -c` hook (e.g. a sourcekit-lsp client) run in
//                                the mirror with SACE_SWIFT_FILES (newline list); prints
//                                compiler-format diagnostics
//   SACE_SWIFT_UNAVAILABLE_MODULES  extra comma-separated modules the host cannot import
//
// Known limits (reported via `lastValidation.notes`, never silently passed): `.package(path:)`
// dependencies outside the package are rewritten to their on-disk absolute path, so staged edits
// inside them are not overlaid; files that belong to no target of their package are not compiled
// by SwiftPM and therefore not validated.

import Dispatch
import Foundation

// MARK: - Service

final class Check: CheckService {
    // MARK: Public types

    enum Engine: String, CaseIterable, Sendable {
        case auto
        case build
        case typecheck
        case sourcekit
        case remote

        /// `param` (per-request) wins over `SACE_SWIFT_ENGINE`; both default to `auto`.
        static func select(_ param: String? = nil) throws -> Engine {
            let raw = param ?? ProcessInfo.processInfo.environment["SACE_SWIFT_ENGINE"] ?? "auto"
            let key = raw.trimmingCharacters(in: .whitespaces).lowercased()
            if key.isEmpty { return .auto }
            if let e = Engine(rawValue: key) { return e }
            if key == "swiftc" { return .typecheck }
            if key == "swift-build" || key == "swiftpm" { return .build }
            throw AdapterError.failed(
                "unknown Swift check engine `\(raw)` (expected one of: "
                    + Engine.allCases.map(\.rawValue).joined(separator: ", ") + ")"
            )
        }
    }

    /// Strength of a verdict, weakest first.
    enum Soundness: String, Sendable, Comparable {
        /// Validation refused: the host cannot compile what was asked (platform SDK gate).
        case blocked = "Blocked"
        /// Only `swiftc -typecheck` ran (no SIL diagnostics, dependents not rebuilt).
        case typecheckOnly = "TypecheckOnly"
        /// The verdict came from `SACE_SWIFT_REMOTE_CMD`; as sound as that command.
        case remoteDelegated = "RemoteDelegated"
        /// A real `swift build` / `swiftc -c` of the affected subgraph certified it.
        case staticSound = "StaticSound"

        private var rank: Int {
            switch self {
            case .blocked: return 0
            case .typecheckOnly: return 1
            case .remoteDelegated: return 2
            case .staticSound: return 3
            }
        }

        static func < (lhs: Soundness, rhs: Soundness) -> Bool { lhs.rank < rhs.rank }
    }

    /// Full report of the last `validateScoped` (diagnostics plus how they were produced).
    struct Validation: Sendable {
        var diagnostics: [Diagnostic] = []
        var engine: Engine
        /// Tiers that produced output, in order: `platform-gate`, `swiftc-parse`,
        /// `swiftc-typecheck`, `sourcekit-hook`, `swift-build`, `swiftc-loose`, `remote`.
        var backends: [String] = []
        var soundness: Soundness = .staticSound
        var totalMs: UInt64 = 0
        var parseMs: UInt64?
        var typecheckMs: UInt64?
        var buildMs: UInt64?
        var remoteMs: UInt64?
        /// A faster tier was asked for but the verdict came from a stronger one.
        var escalated = false
        var notes: [String] = []
        /// Repo-relative package dirs (`""` = repo root, `<loose>` = no package) that were checked.
        var packageDirs: [String] = []
        /// `--target`s built, or nil when a whole package was built.
        var targets: [String]?
        /// Modules that tripped the platform gate.
        var platformBlockedModules: [String] = []

        init(engine: Engine) { self.engine = engine }

        mutating func weaken(to s: Soundness) { if s < soundness { soundness = s } }

        func toJSON() -> [String: Any] {
            var out: [String: Any] = [
                "engine": engine.rawValue,
                "backend": backends.isEmpty ? "none" : backends.joined(separator: "+"),
                "soundness": soundness.rawValue,
                "backend_ms": Int(clamping: totalMs),
                "escalated": escalated,
                "package_dirs": packageDirs,
                "diagnostics": diagnostics.map { d -> [String: Any] in
                    var m: [String: Any] = [
                        "symbol_id": d.symbolId, "line": Int(d.line), "message": d.message,
                    ]
                    m["suggestion"] = d.suggestion.map { $0 as Any } ?? NSNull()
                    return m
                },
            ]
            func ms(_ x: UInt64?) -> Any { x.map { Int(clamping: $0) as Any } ?? NSNull() }
            out["parse_ms"] = ms(parseMs)
            out["typecheck_ms"] = ms(typecheckMs)
            out["build_ms"] = ms(buildMs)
            out["remote_ms"] = ms(remoteMs)
            out["note"] = notes.isEmpty ? NSNull() as Any : notes.joined(separator: "; ") as Any
            out["targets"] = targets.map { $0 as Any } ?? NSNull()
            out["platform_blocked_modules"] = platformBlockedModules
            return out
        }
    }

    /// One parsed compiler line (`file:line:col: severity: text`) plus the notes that follow it.
    struct CompilerMessage: Sendable, Equatable {
        /// nil for unlocated messages (`error: ...`, `<unknown>:0: error: ...`).
        var file: String?
        var line: UInt32
        var column: UInt32
        /// `error`, `warning`, `note` or `remark` (`fatal error` folds into `error`).
        var severity: String
        var text: String
        var notes: [CompilerMessage] = []
    }

    /// An `import` the host toolchain cannot satisfy.
    struct PlatformImport: Sendable, Equatable {
        var module: String
        /// 1-based line in the scanned text.
        var line: UInt32
        /// Inside an `#if canImport(...)` / `#if os(...)` / `#if targetEnvironment(...)` block.
        var guarded: Bool
    }

    /// Symbol ids of non-symbol diagnostics.
    static let adapterSymbol = "__adapter__"
    static let packageSymbol = "__package__"

    // MARK: State (requests are served one at a time; no locking needed except for shutdown)

    /// The last full report (backend, soundness, timings) for clients that want more than
    /// diagnostics.
    private(set) var lastValidation: Validation?
    private var configuredEngine: Engine = .auto

    /// container_id -> path_meta of every Swift container seen (routes whole-file deletes).
    private var containerPaths: [String: String] = [:]
    /// container_id -> (projection fingerprint, projections).
    private var projectionMemo: [String: (String, [Projection])] = [:]
    /// Mirror dirs fully synced with their base tree by this process.
    private var synced: Set<String> = []
    /// Overlay rel paths (and their content hash) written into each mirror on the last run.
    private var lastOverlay: [String: [String: UInt64]] = [:]
    /// Rel paths removed from each mirror on the last run (whole-file deletes).
    private var lastGone: [String: Set<String>] = [:]
    /// Manifest stamp of each mirror.
    private var manifestStamps: [String: String] = [:]
    /// `swift package describe` per mirror, keyed by its manifest stamp.
    private var graphs: [String: (String, PackageGraph?)] = [:]
    /// mirror -> target -> overlay fingerprint its module was last built from.
    private var builtTargetFP: [String: [String: UInt64]] = [:]
    /// mirror -> manifest stamp of the last successful build (product dependency modules exist).
    private var builtStamp: [String: String] = [:]
    /// Scratch parents created by this process (removed on shutdown).
    private let owned = OwnedDirs()
    private let child = ChildProcess()

    init() {
        let owned = self.owned
        let child = self.child
        Lifecycle.shared.onShutdown {
            child.terminate()
            owned.removeAll()
        }
    }

    deinit {
        child.terminate()
        owned.removeAll()
    }

    var engineName: String {
        if let v = lastValidation, !v.backends.isEmpty {
            return v.backends.joined(separator: "+")
        }
        switch configuredEngine {
        case .auto: return "swiftc -parse/-typecheck + swift build"
        case .build: return "swift build"
        case .typecheck: return "swiftc -typecheck"
        case .sourcekit: return "sourcekit hook + swift build"
        case .remote: return "remote (SACE_SWIFT_REMOTE_CMD)"
        }
    }

    /// Record an import root (call from `import_repo` / `import_files`) so later validations can
    /// find the files on disk without `SACE_REPO_ROOT`.
    static func noteRepoRoot(_ path: String) {
        RootRegistry.shared.note(path)
    }

    // MARK: CheckService

    func validateScoped(snapshot: Snapshot, toCheck: [SymbolId]) throws -> [Diagnostic] {
        let engine = try Engine.select()
        configuredEngine = engine
        let v = try validate(snapshot: snapshot, toCheck: toCheck, engine: engine)
        lastValidation = v
        return v.diagnostics
    }

    /// `validateScoped` with an explicit engine, returning the full report.
    func validate(snapshot: Snapshot, toCheck: [SymbolId], engine: Engine) throws -> Validation {
        let started = Self.nowNanos()
        var v = Validation(engine: engine)
        do {
            let diagnostics = try validateInner(snapshot: snapshot, toCheck: toCheck, v: &v)
            v.diagnostics = diagnostics
        } catch let e as CheckFailure {
            lastValidation = v
            throw e.adapterError
        }
        v.diagnostics = Self.dedup(v.diagnostics)
        v.totalMs = Self.millis(since: started)
        if v.diagnostics.isEmpty, v.backends.isEmpty { v.backends = ["none"] }
        return v
    }

    // MARK: Pipeline

    private func validateInner(
        snapshot: Snapshot,
        toCheck: [SymbolId],
        v: inout Validation
    ) throws -> [Diagnostic] {
        let swiftContainers = snapshot.containers.values
            .filter { $0.language == SaceSwift.language }
            .sorted { utf8Less($0.containerId, $1.containerId) }
        for c in swiftContainers {
            containerPaths[c.containerId] = Self.normalizeRel(c.pathMeta)
        }

        // 1. Project every Swift container: staged edits anywhere in the package are visible.
        var projections: [String: Projection] = [:]
        var projected: Set<String> = []
        var out: [Diagnostic] = []
        for c in swiftContainers {
            do {
                for p in try project(snapshot: snapshot, container: c) {
                    projections[p.path] = p
                }
                projected.insert(c.containerId)
            } catch {
                out.append(Diagnostic(
                    symbolId: c.containerId, line: 1,
                    message: "cannot project Swift container `\(c.pathMeta)` for validation: \(error) (fail-closed)",
                    suggestion: nil
                ))
            }
        }
        if !out.isEmpty { return out }

        // 2. Route every symbol to check to the file it lives in (tombstones by last known path).
        var touched: Set<String> = []
        var deleted: Set<String> = []
        for sid in toCheck {
            guard let sv = snapshot.symbols[sid] else { continue }
            if let c = snapshot.containers[sv.containerId] {
                let path = Self.normalizeRel(c.pathMeta)
                if c.language == SaceSwift.language {
                    if sv.alive, !projected.contains(c.containerId) {
                        out.append(Diagnostic(
                            symbolId: sid, line: 1,
                            message: "container `\(c.pathMeta)` of this symbol was not projected; it cannot be type-checked (fail-closed)",
                            suggestion: nil
                        ))
                    }
                    touched.insert(path)
                } else if Self.isManifestPath(path) {
                    touched.insert(path)
                }
                continue
            }
            guard sv.language == SaceSwift.language else { continue }
            if !sv.alive, let path = containerPaths[sv.containerId] {
                deleted.insert(path)
                touched.insert(path)
            } else {
                out.append(Diagnostic(
                    symbolId: sid, line: 1,
                    message: sv.alive
                        ? "container `\(sv.containerId)` of this symbol is not in the snapshot; it cannot be type-checked (fail-closed)"
                        : "the file of deleted container `\(sv.containerId)` is unknown to this adapter process, so the delete cannot be validated (fail-closed)",
                    suggestion: sv.alive ? nil : "re-run validation after `import_repo` in this adapter process"
                ))
            }
        }
        deleted.subtract(projections.keys)
        if !out.isEmpty { return out }
        if touched.isEmpty { return [] }

        // 3. Platform gate: the host must be able to import every module the edited files need.
        var engine = v.engine
        let host = HostPlatform.current
        let unavailable = host.unavailableModules
        var blocked: [Diagnostic] = []
        for path in touched.sorted(by: utf8Less) {
            guard let p = projections[path] else { continue }
            for imp in Self.scanImports(p.text) where !imp.guarded && unavailable.contains(imp.module) {
                let (sid, line) = p.locate(line: imp.line)
                v.platformBlockedModules.append(imp.module)
                blocked.append(Diagnostic(
                    symbolId: sid, line: line,
                    message: "error: `import \(imp.module)` needs an Apple \(Self.sdkName(imp.module)) SDK that this \(host.name) host does not have; the Swift adapter cannot type-check \(path) here and refuses to pass it unverified (platform gate, \(path):\(imp.line))",
                    suggestion: "set SACE_SWIFT_REMOTE_CMD to a macOS validator (e.g. `ssh mac 'cd $SACE_SWIFT_MIRROR && xcodebuild ...'`), or guard the code with `#if canImport(\(imp.module))`"
                ))
            }
        }
        if !blocked.isEmpty {
            if Self.env("SACE_SWIFT_REMOTE_CMD") != nil {
                if engine != .remote {
                    v.escalated = true
                    v.notes.append("unguarded \(Set(v.platformBlockedModules).sorted().joined(separator: ", ")) import(s) need an Apple SDK: delegated to SACE_SWIFT_REMOTE_CMD")
                }
                engine = .remote
                v.platformBlockedModules = Array(Set(v.platformBlockedModules)).sorted()
            } else {
                v.backends.append("platform-gate")
                v.weaken(to: .blocked)
                v.platformBlockedModules = Array(Set(v.platformBlockedModules)).sorted()
                return blocked
            }
        }
        if engine == .remote, Self.env("SACE_SWIFT_REMOTE_CMD") == nil {
            throw CheckFailure.config("engine `remote` needs SACE_SWIFT_REMOTE_CMD")
        }

        // 4. Group the touched files by the SwiftPM package that owns them.
        let root = try pickRoot(snapshot: snapshot, projections: projections)
        var groups: [String: Set<String>] = [:]
        var loose: Set<String> = []
        for path in touched {
            if let pkg = packageDir(of: path, root: root, projections: projections, deleted: deleted) {
                groups[pkg, default: []].insert(path)
            } else {
                loose.insert(path)
            }
        }

        for pkg in groups.keys.sorted(by: utf8Less) {
            v.packageDirs.append(pkg)
            out += try checkPackage(
                pkgRel: pkg, touched: groups[pkg]!, root: root, projections: projections,
                deleted: deleted, engine: engine, v: &v
            )
        }
        if !loose.isEmpty {
            v.packageDirs.append("<loose>")
            out += try checkLoose(
                touched: loose, root: root, projections: projections, deleted: deleted,
                engine: engine, v: &v
            )
        }
        return out
    }

    // MARK: Projection

    private func project(snapshot: Snapshot, container c: Container) throws -> [Projection] {
        let members = snapshot.liveMembers(of: c.containerId)
        var fp = c.containerHash + "|" + c.pathMeta
        for m in members { fp += "|" + m.symbolId + "=" + m.versionHash }
        if case let (memoFP, ps)? = projectionMemo[c.containerId], memoFP == fp { return ps }
        let projected = try Project().projectContainer(snapshot: snapshot, containerId: c.containerId)
        var ps: [Projection] = []
        for path in projected.files.keys.sorted(by: utf8Less) {
            ps.append(Projection(
                containerId: c.containerId,
                path: Self.normalizeRel(path),
                text: projected.files[path] ?? "",
                map: projected.maps[path] ?? []
            ))
        }
        if ps.isEmpty {
            throw CheckFailure.failed("projection of `\(c.pathMeta)` produced no file")
        }
        if projectionMemo.count > 8192 { projectionMemo.removeAll() }
        projectionMemo[c.containerId] = (fp, ps)
        return ps
    }

    // MARK: Root / package discovery

    private func pickRoot(snapshot: Snapshot, projections: [String: Projection]) throws -> URL {
        var candidates: [String] = []
        if let r = Self.env("SACE_REPO_ROOT") { candidates.append(r) }
        candidates += RootRegistry.shared.roots.reversed()
        candidates.append(FileManager.default.currentDirectoryPath)
        let sample = Array(projections.keys.sorted(by: utf8Less).prefix(64))
        let fm = FileManager.default
        var dirMatch: URL?
        for raw in candidates {
            let url = URL(fileURLWithPath: raw).resolvingSymlinksInPath()
            var isDir: ObjCBool = false
            guard fm.fileExists(atPath: url.path, isDirectory: &isDir), isDir.boolValue else { continue }
            if sample.contains(where: { fm.fileExists(atPath: url.appendingPathComponent($0).path) }) {
                return url
            }
            if dirMatch == nil, sample.contains(where: {
                let parent = Self.parentRel($0)
                return !parent.isEmpty && fm.fileExists(atPath: url.appendingPathComponent(parent).path)
            }) {
                dirMatch = url
            }
        }
        if let d = dirMatch { return d }
        throw CheckFailure.config(
            "cannot locate the repo root for this snapshot: no known import root contains its Swift files (import through this adapter process or set SACE_REPO_ROOT)"
        )
    }

    /// Nearest ancestor dir (repo-relative, `""` = root) holding a `Package.swift`, staged
    /// manifests included.
    private func packageDir(
        of path: String,
        root: URL,
        projections: [String: Projection],
        deleted: Set<String>
    ) -> String? {
        var dir = Self.parentRel(path)
        while true {
            let manifest = Self.joinRel(dir, "Package.swift")
            if !deleted.contains(manifest),
               projections[manifest] != nil
                || FileManager.default.fileExists(atPath: root.appendingPathComponent(manifest).path)
            {
                return dir
            }
            if dir.isEmpty { return nil }
            dir = Self.parentRel(dir)
        }
    }

    // MARK: Package check

    private func checkPackage(
        pkgRel: String,
        touched: Set<String>,
        root: URL,
        projections: [String: Projection],
        deleted: Set<String>,
        engine: Engine,
        v: inout Validation
    ) throws -> [Diagnostic] {
        let pkgDir = pkgRel.isEmpty ? root : root.appendingPathComponent(pkgRel)
        let mirror = try syncPackageMirror(
            pkgRel: pkgRel, pkgDir: pkgDir, projections: projections, deleted: deleted
        )
        let stamp = refreshManifestStamp(mirror: mirror, projections: projections)
        let manifestText = (try? String(contentsOf: mirror.dir.appendingPathComponent("Package.swift"), encoding: .utf8)) ?? ""
        let tools = Self.toolsVersion(manifestText)
        let languageMode = (tools.map { $0.0 >= 6 } ?? false) ? "6" : "5"
        let faithful = (tools.map { $0.0 >= 5 } ?? false) && !Self.hasCustomBuildSettings(manifestText)
        if !faithful {
            v.notes.append("\(pkgRel.isEmpty ? "root package" : pkgRel): custom build settings / plugins: fast swiftc tiers skipped")
        }
        let ctx = MapContext(
            mirror: mirror, projections: projections,
            remoteRoot: Self.env("SACE_SWIFT_REMOTE_ROOT")
        )
        // Mirror-relative paths of touched files.
        let touchedRel: [String] = touched.compactMap { Self.relUnder($0, base: pkgRel) }.sorted(by: utf8Less)

        if engine == .remote {
            return try runRemote(mirror: mirror, targets: nil, ctx: ctx, v: &v)
        }

        // Tier 1: parse.
        if faithful {
            let files = touchedRel.filter {
                $0.hasSuffix(".swift") && !Self.isManifestPath($0)
                    && FileManager.default.fileExists(atPath: mirror.dir.appendingPathComponent($0).path)
            }
            if !files.isEmpty {
                let t = Self.nowNanos()
                let run = try runTool(
                    [Self.swiftc, "-parse", "-swift-version", languageMode] + files,
                    cwd: mirror.dir, logDir: mirror.parent
                )
                v.parseMs = (v.parseMs ?? 0) + Self.millis(since: t)
                let msgs = Self.parseCompilerOutput(run.output)
                let errs = msgs.filter { $0.severity == "error" }
                if !errs.isEmpty, errs.allSatisfy({ Self.isTrustedFastError($0) && $0.file != nil }) {
                    v.backends.append("swiftc-parse")
                    return Self.diagnostics(from: msgs, tool: "swiftc -parse", ctx: ctx)
                }
                if !errs.isEmpty || run.status != 0 {
                    v.notes.append("swiftc -parse output not trusted; deferred to the build")
                }
            }
        }

        // Target graph.
        let graph = describe(mirror: mirror, stamp: stamp)
        var touchedTargets: Set<String> = []
        var wholePackage = graph == nil
        var unvalidated: [String] = []
        if let g = graph {
            for rel in touchedRel {
                if Self.isManifestPath(rel) {
                    wholePackage = true
                    continue
                }
                guard rel.hasSuffix(".swift") else { continue }
                let onDisk = FileManager.default.fileExists(atPath: pkgDir.appendingPathComponent(rel).path)
                if let t = g.owner(of: rel, onDisk: onDisk) {
                    touchedTargets.insert(t)
                } else {
                    unvalidated.append(Self.joinRel(pkgRel, rel))
                }
            }
        }
        if !unvalidated.isEmpty {
            v.notes.append("not part of any SwiftPM target (not compiled, not validated): " + unvalidated.joined(separator: ", "))
        }
        if !wholePackage, touchedTargets.isEmpty { return [] }

        let allTargets = Self.envFlag("SACE_SWIFT_ALL_TARGETS")
        let affected: Set<String>
        let buildTargets: [String]?
        if wholePackage {
            affected = Set(graph?.targets.keys.map { $0 } ?? [])
            buildTargets = nil
        } else {
            let g = graph!
            let includeTests = allTargets || touchedTargets.contains { g.targets[$0]?.isTest == true }
            affected = g.reverseClosure(of: touchedTargets, includeTests: includeTests)
            buildTargets = g.maximal(of: affected)
        }

        // Tier 2: sourcekit hook / typecheck (fast reject).
        if !wholePackage, let g = graph, engine != .build {
            if engine == .sourcekit {
                if let cmd = Self.env("SACE_SWIFT_SOURCEKIT_CMD") {
                    let t = Self.nowNanos()
                    let files = touchedRel.filter { $0.hasSuffix(".swift") }
                        .map { mirror.dir.appendingPathComponent($0).path }
                    let run = try runTool(
                        ["/bin/sh", "-c", cmd], cwd: mirror.dir, logDir: mirror.parent,
                        extraEnv: [
                            "SACE_SWIFT_FILES": files.joined(separator: "\n"),
                            "SACE_SWIFT_MIRROR": mirror.dir.path,
                        ],
                        direct: true
                    )
                    v.typecheckMs = (v.typecheckMs ?? 0) + Self.millis(since: t)
                    let msgs = Self.parseCompilerOutput(run.output)
                    let errs = msgs.filter { $0.severity == "error" }
                    if !errs.isEmpty, errs.allSatisfy({ Self.isTrustedFastError($0) && $0.file != nil }) {
                        v.backends.append("sourcekit-hook")
                        return Self.diagnostics(from: msgs, tool: "sourcekit", ctx: ctx)
                    }
                } else {
                    v.notes.append("engine `sourcekit` without SACE_SWIFT_SOURCEKIT_CMD")
                }
                v.escalated = true
            } else if faithful {
                var eligible: [String] = []
                var ineligible = false
                for t in touchedTargets.sorted(by: utf8Less) {
                    if typecheckEligible(target: t, graph: g, mirror: mirror, stamp: stamp) {
                        eligible.append(t)
                    } else {
                        ineligible = true
                    }
                }
                var typecheckClean = true
                for t in eligible {
                    let start = Self.nowNanos()
                    let run = try runTool(
                        typecheckCommand(target: t, graph: g, mirror: mirror, languageMode: languageMode, tools: tools),
                        cwd: mirror.dir, logDir: mirror.parent
                    )
                    v.typecheckMs = (v.typecheckMs ?? 0) + Self.millis(since: start)
                    let msgs = Self.parseCompilerOutput(run.output)
                    let errs = msgs.filter { $0.severity == "error" }
                    if errs.isEmpty, run.status == 0 { continue }
                    typecheckClean = false
                    if !errs.isEmpty, errs.allSatisfy({ Self.isTrustedFastError($0) && $0.file != nil }) {
                        v.backends.append("swiftc-typecheck")
                        return Self.diagnostics(from: msgs, tool: "swiftc -typecheck", ctx: ctx)
                    }
                    v.notes.append("swiftc -typecheck of `\(t)` not trusted; escalated to swift build")
                }
                if engine == .typecheck {
                    let dependents = affected.subtracting(touchedTargets)
                    if !ineligible, typecheckClean, !eligible.isEmpty {
                        v.backends.append("swiftc-typecheck")
                        v.weaken(to: .typecheckOnly)
                        v.targets = eligible
                        if !dependents.isEmpty {
                            v.notes.append("dependent targets not re-checked by `typecheck`: " + dependents.sorted(by: utf8Less).joined(separator: ", "))
                        }
                        return []
                    }
                    v.escalated = true
                    if ineligible {
                        v.notes.append("swiftc -typecheck not faithful for some touched targets (dependency modules stale, C deps, tests or settings): escalated to swift build")
                    }
                }
            } else if engine == .typecheck {
                v.escalated = true
            }
        } else if engine == .typecheck || engine == .sourcekit {
            v.escalated = true
        }

        // Tier 3: swift build (certifying).
        return try runBuild(
            mirror: mirror, graph: graph, buildTargets: buildTargets, affected: affected,
            stamp: stamp, allTargets: allTargets, ctx: ctx, v: &v
        )
    }

    private func runBuild(
        mirror: Mirror,
        graph: PackageGraph?,
        buildTargets: [String]?,
        affected: Set<String>,
        stamp: String,
        allTargets: Bool,
        ctx: MapContext,
        v: inout Validation
    ) throws -> [Diagnostic] {
        var base = [Self.swift, "build", "--package-path", mirror.dir.path]
        if let jobs = Self.env("SACE_SWIFT_JOBS"), Int(jobs) != nil { base += ["-j", jobs] }
        if Self.envFlag("SACE_SWIFT_OFFLINE") { base.append("--disable-automatic-resolution") }
        var invocations: [[String]] = []
        if let targets = buildTargets {
            for t in targets { invocations.append(base + ["--target", t]) }
            v.targets = (v.targets ?? []) + targets
        } else {
            invocations.append(allTargets ? base + ["--build-tests"] : base)
        }
        let start = Self.nowNanos()
        var msgs: [CompilerMessage] = []
        var failedOutputs: [String] = []
        var ok = true
        for argv in invocations {
            let run = try runTool(argv, cwd: mirror.dir, logDir: mirror.parent)
            let parsed = Self.parseCompilerOutput(run.output)
            let hasErrors = parsed.contains { $0.severity == "error" }
            if run.status != 0 || hasErrors {
                ok = false
                if hasErrors { msgs += parsed } else { failedOutputs.append(run.output) }
            }
        }
        v.buildMs = (v.buildMs ?? 0) + Self.millis(since: start)
        v.backends.append("swift-build")

        // Module freshness bookkeeping for the typecheck tier.
        let key = mirror.dir.path
        let built: Set<String> = graph.map { g in
            buildTargets.map { g.closure(of: Set($0)) } ?? Set(g.targets.keys)
        } ?? []
        if ok {
            var fps = builtTargetFP[key] ?? [:]
            if let g = graph {
                for t in built { if let info = g.targets[t] { fps[t] = overlayFingerprint(mirror: mirror, targetPath: info.path) } }
            }
            builtTargetFP[key] = fps
            builtStamp[key] = stamp
            return []
        }
        if var fps = builtTargetFP[key] {
            for t in built.union(affected) { fps[t] = nil }
            builtTargetFP[key] = fps
        }
        var diags = Self.diagnostics(from: msgs, tool: "swift build", ctx: ctx)
        for output in failedOutputs where diags.isEmpty {
            diags.append(Diagnostic(
                symbolId: Self.packageSymbol, line: 1,
                message: "error: swift build failed without a parseable diagnostic (fail-closed): " + Self.tail(output),
                suggestion: nil
            ))
        }
        if diags.isEmpty {
            diags.append(Diagnostic(
                symbolId: Self.packageSymbol, line: 1,
                message: "error: swift build failed (fail-closed)", suggestion: nil
            ))
        }
        return diags
    }

    private func runRemote(
        mirror: Mirror,
        targets: [String]?,
        ctx: MapContext,
        v: inout Validation
    ) throws -> [Diagnostic] {
        guard let cmd = Self.env("SACE_SWIFT_REMOTE_CMD") else {
            throw CheckFailure.config("engine `remote` needs SACE_SWIFT_REMOTE_CMD")
        }
        let start = Self.nowNanos()
        let run = try runTool(
            ["/bin/sh", "-c", cmd], cwd: mirror.dir, logDir: mirror.parent,
            extraEnv: [
                "SACE_SWIFT_MIRROR": mirror.dir.path,
                "SACE_SWIFT_PACKAGE_REL": mirror.pkgRel,
                "SACE_SWIFT_TARGETS": (targets ?? []).joined(separator: ","),
                "SACE_SWIFT_ALL_TARGETS": Self.envFlag("SACE_SWIFT_ALL_TARGETS") ? "1" : "0",
            ],
            direct: true
        )
        v.remoteMs = (v.remoteMs ?? 0) + Self.millis(since: start)
        v.backends.append("remote")
        v.weaken(to: .remoteDelegated)
        let msgs = Self.parseCompilerOutput(run.output)
        var diags = Self.diagnostics(from: msgs, tool: "remote", ctx: ctx)
        if run.status != 0, diags.isEmpty {
            diags.append(Diagnostic(
                symbolId: Self.packageSymbol, line: 1,
                message: "error: SACE_SWIFT_REMOTE_CMD exited with status \(run.status) without a parseable diagnostic (fail-closed): " + Self.tail(run.output),
                suggestion: "the remote command must print `file.swift:line:col: error: ...` lines"
            ))
        }
        return diags
    }

    // MARK: Loose files (no Package.swift)

    private func checkLoose(
        touched: Set<String>,
        root: URL,
        projections: [String: Projection],
        deleted: Set<String>,
        engine: Engine,
        v: inout Validation
    ) throws -> [Diagnostic] {
        let parent = try scratchParent(forKey: root.path + "\u{0}loose")
        let dir = parent.appendingPathComponent("loose")
        try Self.mkdir(dir)
        let mirror = Mirror(parent: parent, dir: dir, pkgRel: "", pkgDir: root)
        let ctx = MapContext(mirror: mirror, projections: projections, remoteRoot: Self.env("SACE_SWIFT_REMOTE_ROOT"))
        let fm = FileManager.default
        var dirs: Set<String> = []
        for p in touched where p.hasSuffix(".swift") { dirs.insert(Self.parentRel(p)) }

        var out: [Diagnostic] = []
        for d in dirs.sorted(by: utf8Less) {
            // Siblings on disk + staged files of this directory, minus whole-file deletes.
            var files: [String: Data] = [:]
            let diskDir = d.isEmpty ? root : root.appendingPathComponent(d)
            for name in (try? fm.contentsOfDirectory(atPath: diskDir.path)) ?? [] where name.hasSuffix(".swift") {
                let rel = Self.joinRel(d, name)
                if deleted.contains(rel) { continue }
                if let data = fm.contents(atPath: diskDir.appendingPathComponent(name).path) { files[rel] = data }
            }
            for (path, p) in projections where Self.parentRel(path) == d && path.hasSuffix(".swift") {
                files[path] = Data(p.text.utf8)
            }
            let mdir = d.isEmpty ? dir : dir.appendingPathComponent(d)
            try Self.mkdir(mdir)
            for name in (try? fm.contentsOfDirectory(atPath: mdir.path)) ?? []
            where name.hasSuffix(".swift") && files[Self.joinRel(d, name)] == nil {
                try? fm.removeItem(at: mdir.appendingPathComponent(name))
            }
            for (rel, data) in files { _ = try Self.writeIfChanged(dir.appendingPathComponent(rel), data) }
            let rels = files.keys.sorted(by: utf8Less)
            if rels.isEmpty { continue }

            if engine == .remote {
                out += try runRemote(mirror: mirror, targets: nil, ctx: ctx, v: &v)
                continue
            }
            let texts = rels.map { String(decoding: files[$0]!, as: UTF8.self) }
            let hasMain = rels.contains { ($0 as NSString).lastPathComponent == "main.swift" }
            let library = (rels.count > 1 && !hasMain) || texts.contains { $0.contains("@main") }
            let module = Self.moduleName(for: d)
            var common = ["-module-name", module]
            if library { common.append("-parse-as-library") }

            let start = Self.nowNanos()
            let tc = try runTool([Self.swiftc, "-typecheck"] + common + rels, cwd: dir, logDir: parent)
            v.typecheckMs = (v.typecheckMs ?? 0) + Self.millis(since: start)
            var msgs = Self.parseCompilerOutput(tc.output)
            var errs = msgs.filter { $0.severity == "error" }
            var tool = "swiftc -typecheck"
            if errs.isEmpty, tc.status == 0, engine != .typecheck {
                // Certify with a real (whole-module) compile: SIL diagnostics (definite
                // initialization, missing return, exclusivity) only run here.
                let objDir = parent.appendingPathComponent("loose-obj")
                try Self.mkdir(objDir)
                let obj = objDir.appendingPathComponent(String(format: "%016llx.o", Self.fnv64(Array(d.utf8))))
                let start2 = Self.nowNanos()
                let cc = try runTool(
                    [Self.swiftc, "-c", "-wmo", "-Onone"] + common + rels + ["-o", obj.path],
                    cwd: dir, logDir: parent
                )
                v.buildMs = (v.buildMs ?? 0) + Self.millis(since: start2)
                msgs = Self.parseCompilerOutput(cc.output)
                errs = msgs.filter { $0.severity == "error" }
                tool = "swiftc -c"
                if !v.backends.contains("swiftc-loose") { v.backends.append("swiftc-loose") }
                if cc.status != 0, errs.isEmpty {
                    out.append(Diagnostic(
                        symbolId: Self.packageSymbol, line: 1,
                        message: "error: swiftc -c of \(d.isEmpty ? "<root>" : d) failed without a parseable diagnostic (fail-closed): " + Self.tail(cc.output),
                        suggestion: nil
                    ))
                    continue
                }
            } else {
                if !v.backends.contains("swiftc-typecheck") { v.backends.append("swiftc-typecheck") }
                if engine == .typecheck { v.weaken(to: .typecheckOnly) }
                if tc.status != 0, errs.isEmpty {
                    out.append(Diagnostic(
                        symbolId: Self.packageSymbol, line: 1,
                        message: "error: swiftc -typecheck of \(d.isEmpty ? "<root>" : d) failed without a parseable diagnostic (fail-closed): " + Self.tail(tc.output),
                        suggestion: nil
                    ))
                    continue
                }
            }
            out += Self.diagnostics(from: msgs, tool: tool, ctx: ctx)
        }
        return out
    }

    // MARK: Mirror

    private struct Mirror {
        /// Per-package scratch parent (stamp + run logs live here, outside the mirror).
        let parent: URL
        /// The mirrored package dir (`.build/` lives inside).
        let dir: URL
        /// Repo-relative package dir (`""` = repo root).
        let pkgRel: String
        /// The original package dir on disk.
        let pkgDir: URL
    }

    private func scratchParent(forKey key: String) throws -> URL {
        let hash = String(format: "%016llx", Self.fnv64(Array(key.utf8)))
        let base: URL
        let explicit = Self.env("SACE_SWIFT_SCRATCH_DIR")
        if let e = explicit {
            base = URL(fileURLWithPath: e)
        } else {
            base = FileManager.default.temporaryDirectory.appendingPathComponent("sace-swift-scratch")
        }
        let leaf = explicit != nil ? hash : "\(hash)-p\(ProcessInfo.processInfo.processIdentifier)"
        let parent = base.appendingPathComponent(leaf)
        try Self.mkdir(parent)
        let canonical = parent.resolvingSymlinksInPath()
        if explicit == nil { owned.insert(canonical.path) }
        return canonical
    }

    /// Mirror the package into its persistent scratch dir with every projection overlaid.
    private func syncPackageMirror(
        pkgRel: String,
        pkgDir: URL,
        projections: [String: Projection],
        deleted: Set<String>
    ) throws -> Mirror {
        let parent = try scratchParent(forKey: pkgDir.resolvingSymlinksInPath().path)
        let dir = parent.appendingPathComponent("pkg")
        try Self.mkdir(dir)
        let mirror = Mirror(parent: parent, dir: dir, pkgRel: pkgRel, pkgDir: pkgDir)
        let key = dir.path

        var overlay: [String: Data] = [:]
        for (path, p) in projections {
            guard let rel = Self.relUnder(path, base: pkgRel), !rel.isEmpty else { continue }
            if rel.split(separator: "/").contains(where: { $0 == ".build" }) { continue }
            overlay[rel] = Data(p.text.utf8)
        }
        // The manifest is always generated: relative `.package(path:)` dependencies must keep
        // resolving from the mirror's location.
        let manifestData = overlay["Package.swift"]
            ?? FileManager.default.contents(atPath: pkgDir.appendingPathComponent("Package.swift").path)
        if let m = manifestData {
            let text = String(decoding: m, as: UTF8.self)
            overlay["Package.swift"] = Data(Self.rewriteLocalPackagePaths(text, packageDir: pkgDir).utf8)
        }
        let gone: Set<String> = Set(deleted.compactMap { Self.relUnder($0, base: pkgRel) })
            .subtracting(overlay.keys)

        let fm = FileManager.default
        if !synced.contains(key) {
            let base = Self.walk(pkgDir)
            let baseSet = Set(base)
            for rel in base where overlay[rel] == nil && !gone.contains(rel) {
                if let data = fm.contents(atPath: pkgDir.appendingPathComponent(rel).path) {
                    _ = try Self.writeIfChanged(dir.appendingPathComponent(rel), data)
                }
            }
            for rel in Self.walk(dir) where !baseSet.contains(rel) && overlay[rel] == nil {
                try? fm.removeItem(at: dir.appendingPathComponent(rel))
            }
            synced.insert(key)
        } else {
            // Restore base files the previous overlay / delete replaced but this one does not.
            let previous = Set((lastOverlay[key] ?? [:]).keys).union(lastGone[key] ?? [])
            for rel in previous where overlay[rel] == nil && !gone.contains(rel) {
                let src = pkgDir.appendingPathComponent(rel)
                if let data = fm.contents(atPath: src.path) {
                    _ = try Self.writeIfChanged(dir.appendingPathComponent(rel), data)
                } else {
                    try? fm.removeItem(at: dir.appendingPathComponent(rel))
                }
            }
        }
        var hashes: [String: UInt64] = [:]
        for (rel, data) in overlay {
            _ = try Self.writeIfChanged(dir.appendingPathComponent(rel), data)
            hashes[rel] = Self.fnv64(Array(data))
        }
        for rel in gone { try? fm.removeItem(at: dir.appendingPathComponent(rel)) }
        lastOverlay[key] = hashes
        lastGone[key] = gone
        return mirror
    }

    /// mtime / size stamp of the manifests; purges `.build/` (dependency caches kept) when it moves
    /// and seeds dependency caches from the original package's `.build/`.
    private func refreshManifestStamp(mirror: Mirror, projections: [String: Projection]) -> String {
        let fm = FileManager.default
        var parts: [String] = []
        let names = ((try? fm.contentsOfDirectory(atPath: mirror.pkgDir.path)) ?? [])
            .filter { $0 == "Package.swift" || $0 == "Package.resolved" || ($0.hasPrefix("Package@swift") && $0.hasSuffix(".swift")) }
            .sorted(by: utf8Less)
        for name in names {
            let attrs = (try? fm.attributesOfItem(atPath: mirror.pkgDir.appendingPathComponent(name).path)) ?? [:]
            let mtime = (attrs[.modificationDate] as? Date)?.timeIntervalSince1970 ?? 0
            parts.append("\(name):\(String(format: "%.6f", mtime)):\(Self.fileSize(attrs))")
        }
        if let staged = projections[Self.joinRel(mirror.pkgRel, "Package.swift")] {
            parts.append(String(format: "staged:%016llx", Self.fnv64(Array(staged.text.utf8))))
        }
        let stamp = parts.joined(separator: "|")
        let key = mirror.dir.path
        let stampFile = mirror.parent.appendingPathComponent(".sace-manifest-stamp")
        let previous = manifestStamps[key]
            ?? (try? String(contentsOf: stampFile, encoding: .utf8))
        let build = mirror.dir.appendingPathComponent(".build")
        if previous != stamp {
            if fm.fileExists(atPath: build.path) {
                let keep: Set<String> = ["checkouts", "repositories", "artifacts", "workspace-state.json"]
                for name in (try? fm.contentsOfDirectory(atPath: build.path)) ?? [] where !keep.contains(name) {
                    try? fm.removeItem(at: build.appendingPathComponent(name))
                }
            }
            builtTargetFP[key] = nil
            builtStamp[key] = nil
            graphs[key] = nil
            try? Data(stamp.utf8).write(to: stampFile, options: .atomic)
        }
        manifestStamps[key] = stamp
        // Seed dependency caches so a fresh mirror does not re-fetch what the package already has.
        let origBuild = mirror.pkgDir.appendingPathComponent(".build")
        for name in ["repositories", "checkouts", "artifacts", "workspace-state.json"] {
            let src = origBuild.appendingPathComponent(name)
            let dst = build.appendingPathComponent(name)
            if fm.fileExists(atPath: src.path), !fm.fileExists(atPath: dst.path) {
                try? Self.mkdir(build)
                try? fm.copyItem(at: src, to: dst)
            }
        }
        return stamp
    }

    /// Fingerprint of the overlay entries inside `targetPath` (module freshness).
    private func overlayFingerprint(mirror: Mirror, targetPath: String) -> UInt64 {
        let key = mirror.dir.path
        let prefix = targetPath.isEmpty ? "" : targetPath + "/"
        var s = ""
        for (rel, h) in (lastOverlay[key] ?? [:]).sorted(by: { utf8Less($0.key, $1.key) }) where rel.hasPrefix(prefix) {
            s += "\(rel)=\(h)\n"
        }
        for rel in (lastGone[key] ?? []).sorted(by: utf8Less) where rel.hasPrefix(prefix) {
            s += "gone:\(rel)\n"
        }
        return Self.fnv64(Array(s.utf8))
    }

    // MARK: Package graph

    private struct TargetInfo {
        var name: String
        var c99name: String
        /// Relative to the package dir.
        var path: String
        /// Relative to the package dir.
        var sources: [String]
        var type: String
        var moduleType: String
        var targetDeps: [String]
        var productDeps: [String]

        var isTest: Bool { type == "test" }
        var isSwift: Bool { moduleType == "SwiftTarget" || moduleType.isEmpty }
    }

    private struct PackageGraph {
        var name: String
        var targets: [String: TargetInfo]
        /// Every source file (package-relative) at describe time.
        var describedFiles: Set<String>

        /// Owning target: longest target path containing `rel`. A file that exists in the original
        /// package but is in none of that target's described sources is `exclude:`d (not compiled);
        /// a staged NEW file is owned by path.
        func owner(of rel: String, onDisk: Bool) -> String? {
            var best: TargetInfo?
            for t in targets.values {
                let inside = t.path.isEmpty || rel.hasPrefix(t.path + "/")
                if inside, (best?.path.count ?? -1) < t.path.count { best = t }
            }
            guard let b = best else { return nil }
            if onDisk, !b.sources.isEmpty, !b.sources.contains(rel) { return nil }
            return b.name
        }

        /// Targets plus their transitive target dependencies.
        func closure(of names: Set<String>) -> Set<String> {
            var seen: Set<String> = []
            var stack = Array(names)
            while let n = stack.popLast() {
                guard seen.insert(n).inserted, let t = targets[n] else { continue }
                stack += t.targetDeps
            }
            return seen.filter { targets[$0] != nil }
        }

        /// Targets plus everything that (transitively) depends on them.
        func reverseClosure(of names: Set<String>, includeTests: Bool) -> Set<String> {
            var seen = names
            var changed = true
            while changed {
                changed = false
                for t in targets.values where !seen.contains(t.name) {
                    if !includeTests, t.isTest { continue }
                    if t.targetDeps.contains(where: { seen.contains($0) }) {
                        seen.insert(t.name)
                        changed = true
                    }
                }
            }
            return seen
        }

        /// The members of `set` no other member depends on (building them builds the rest).
        func maximal(of set: Set<String>) -> [String] {
            var covered: Set<String> = []
            for n in set { covered.formUnion(closure(of: Set(targets[n]?.targetDeps ?? []))) }
            return set.subtracting(covered).sorted(by: utf8Less)
        }
    }

    private func describe(mirror: Mirror, stamp: String) -> PackageGraph? {
        let key = mirror.dir.path
        if case let (s, g)? = graphs[key], s == stamp { return g }
        var graph: PackageGraph?
        if let run = try? runTool(
            [Self.swift, "package", "--package-path", mirror.dir.path, "describe", "--type", "json"],
            cwd: mirror.dir, logDir: mirror.parent
        ), run.status == 0 {
            graph = Self.parseDescribe(run.output, mirror: mirror)
        }
        graphs[key] = (stamp, graph)
        return graph
    }

    private static func parseDescribe(_ output: String, mirror: Mirror) -> PackageGraph? {
        guard let open = output.firstIndex(of: "{"), let close = output.lastIndex(of: "}"), open < close,
              let obj = try? JSONSerialization.jsonObject(with: Data(output[open...close].utf8)) as? [String: Any],
              let rawTargets = obj["targets"] as? [[String: Any]]
        else { return nil }
        let dirPath = mirror.dir.path
        var targets: [String: TargetInfo] = [:]
        var files: Set<String> = []
        for t in rawTargets {
            guard let name = t["name"] as? String else { continue }
            var path = (t["path"] as? String) ?? ""
            if path.hasPrefix("/") { path = relUnderAbs(path, base: dirPath) ?? path }
            path = normalizeRel(path)
            let sources = ((t["sources"] as? [String]) ?? []).map { joinRel(path, normalizeRel($0)) }
            files.formUnion(sources)
            targets[name] = TargetInfo(
                name: name,
                c99name: (t["c99name"] as? String) ?? name,
                path: path,
                sources: sources,
                type: (t["type"] as? String) ?? "library",
                moduleType: (t["module_type"] as? String) ?? "",
                targetDeps: (t["target_dependencies"] as? [String]) ?? [],
                productDeps: (t["product_dependencies"] as? [String]) ?? []
            )
        }
        return PackageGraph(name: (obj["name"] as? String) ?? "", targets: targets, describedFiles: files)
    }

    // MARK: Typecheck tier

    /// `swiftc -typecheck` of one target is only trusted when it sees what `swift build` would:
    /// a plain Swift library/executable whose target dependencies' modules were built from the
    /// CURRENT overlay and whose product dependencies were built under the current manifests.
    private func typecheckEligible(target: String, graph: PackageGraph, mirror: Mirror, stamp: String) -> Bool {
        guard let t = graph.targets[target], t.isSwift, !t.isTest,
              t.type == "library" || t.type == "executable"
        else { return false }
        let key = mirror.dir.path
        let deps = graph.closure(of: Set(t.targetDeps))
        let needsModules = !deps.isEmpty || graph.closure(of: [target]).contains { !(graph.targets[$0]?.productDeps.isEmpty ?? true) }
        if !needsModules { return true }
        guard builtStamp[key] == stamp, !modulesDirs(mirror).isEmpty else { return false }
        for d in deps {
            guard let info = graph.targets[d], info.isSwift,
                  let fp = builtTargetFP[key]?[d],
                  fp == overlayFingerprint(mirror: mirror, targetPath: info.path)
            else { return false }
        }
        return true
    }

    private func modulesDirs(_ mirror: Mirror) -> [String] {
        let debug = mirror.dir.appendingPathComponent(".build/debug")
        return [debug.appendingPathComponent("Modules"), debug]
            .map(\.path)
            .filter { FileManager.default.fileExists(atPath: $0) }
    }

    private func typecheckCommand(
        target: String,
        graph: PackageGraph,
        mirror: Mirror,
        languageMode: String,
        tools: (Int, Int)?
    ) -> [String] {
        let t = graph.targets[target]!
        let fm = FileManager.default
        let prefix = t.path.isEmpty ? "" : t.path + "/"
        var sources = Set(t.sources.filter { fm.fileExists(atPath: mirror.dir.appendingPathComponent($0).path) })
        for rel in (lastOverlay[mirror.dir.path] ?? [:]).keys where rel.hasPrefix(prefix) && rel.hasSuffix(".swift") {
            // Staged new files of this target (describe ran before they existed).
            let onDisk = fm.fileExists(atPath: mirror.pkgDir.appendingPathComponent(rel).path)
            if graph.owner(of: rel, onDisk: onDisk) == target {
                sources.insert(rel)
            }
        }
        let sorted = sources.sorted(by: utf8Less)
        var argv = [
            Self.swiftc, "-typecheck", "-module-name", t.c99name, "-swift-version", languageMode,
            "-DSWIFT_PACKAGE", "-DDEBUG", "-Onone", "-enable-testing",
        ]
        if let tv = tools, tv.0 > 5 || (tv.0 == 5 && tv.1 >= 9) {
            argv += ["-package-name", Self.packageIdentity(mirror.pkgDir)]
        }
        let isMainStyle = t.type == "executable" && sorted.contains { ($0 as NSString).lastPathComponent == "main.swift" }
        if !isMainStyle { argv.append("-parse-as-library") }
        for d in modulesDirs(mirror) { argv += ["-I", d] }
        return argv + sorted
    }

    // MARK: Diagnostic mapping

    private struct MapContext {
        let mirror: Mirror
        let projections: [String: Projection]
        let remoteRoot: String?
    }

    /// Map compiler messages to SACE diagnostics. Errors only (warnings never block); an error that
    /// cannot be attributed lands on `__package__`, never dropped.
    private static func diagnostics(from msgs: [CompilerMessage], tool: String, ctx: MapContext) -> [Diagnostic] {
        let errors = msgs.filter { $0.severity == "error" }
        let located = errors.contains { $0.file != nil }
        var out: [Diagnostic] = []
        let unavailable = HostPlatform.current.unavailableModules
        for m in errors {
            if m.file == nil, located, isDriverNoise(m.text) { continue }
            var suggestionParts: [String] = []
            if let n = m.notes.first { suggestionParts.append("note: \(n.text)") }
            if let hint = classify(m.text) { suggestionParts.append(hint) }
            if let module = missingModule(m.text), unavailable.contains(module) {
                suggestionParts.append(
                    "`\(module)` needs an Apple \(sdkName(module)) SDK that this \(HostPlatform.current.name) host lacks: set SACE_SWIFT_REMOTE_CMD to a macOS validator or guard with `#if canImport(\(module))`"
                )
            }
            let suggestion = suggestionParts.isEmpty ? nil : suggestionParts.joined(separator: " | ")
            guard let file = m.file else {
                out.append(Diagnostic(
                    symbolId: packageSymbol, line: 1,
                    message: "error: \(m.text) (\(tool))", suggestion: suggestion
                ))
                continue
            }
            let snap = snapshotPath(for: file, ctx: ctx)
            let shown = snap ?? file
            let message = "error: \(m.text) (\(tool), \(shown):\(m.line)\(m.column > 0 ? ":\(m.column)" : ""))"
            if let s = snap, let p = ctx.projections[s] {
                let (sid, line) = p.locate(line: max(m.line, 1))
                out.append(Diagnostic(symbolId: sid, line: line, message: message, suggestion: suggestion))
            } else {
                out.append(Diagnostic(symbolId: packageSymbol, line: max(m.line, 1), message: message, suggestion: suggestion))
            }
        }
        return out
    }

    /// Repo-relative snapshot path of a compiler-reported file (mirror, remote or relative).
    private static func snapshotPath(for file: String, ctx: MapContext) -> String? {
        let mirrorPaths = [ctx.mirror.dir.path, ctx.mirror.dir.resolvingSymlinksInPath().path]
        var rel: String?
        if file.hasPrefix("/") {
            let resolved = URL(fileURLWithPath: file).resolvingSymlinksInPath().path
            for base in mirrorPaths {
                if let r = relUnderAbs(file, base: base) ?? relUnderAbs(resolved, base: base) { rel = r; break }
            }
            if rel == nil, let remote = ctx.remoteRoot {
                rel = relUnderAbs(file, base: URL(fileURLWithPath: remote).standardizedFileURL.path)
            }
            if rel == nil {
                // Remote / foreign absolute path: longest known projection suffix.
                var best: String?
                for path in ctx.projections.keys {
                    guard let r = relUnder(path, base: ctx.mirror.pkgRel), !r.isEmpty, file.hasSuffix("/" + r) else { continue }
                    if (best?.count ?? 0) < r.count { best = r }
                }
                rel = best
            }
        } else {
            rel = normalizeRel(file)
        }
        guard let r = rel, !r.isEmpty else { return nil }
        return joinRel(ctx.mirror.pkgRel, r)
    }

    /// Fast-tier errors that may stem from the tier's own approximation (missing modules, driver
    /// flags) rather than the code: never trusted as a verdict.
    private static func isTrustedFastError(_ m: CompilerMessage) -> Bool {
        let t = m.text
        let untrusted = [
            "no such module", "could not build", "unknown argument", "unsupported argument",
            "module compiled with", "compiled module was created by", "missing required module",
            "cannot load underlying module", "invalid value", "unable to load", "no input files",
            "error opening input file", "malformed compiled module", "failed to build module",
            "unable to execute command",
        ]
        return !untrusted.contains { t.contains($0) }
    }

    private static func isDriverNoise(_ text: String) -> Bool {
        let noise = [
            "emit-module command failed", "compile command failed", "fatalError",
            "build stopped", "command failed with exit code", "Compiling", "build had",
        ]
        return noise.contains { text.contains($0) }
    }

    private static func missingModule(_ text: String) -> String? {
        guard let r = text.range(of: "no such module '") else { return nil }
        let rest = text[r.upperBound...]
        guard let end = rest.firstIndex(of: "'") else { return nil }
        return String(rest[..<end])
    }

    /// Category hint for the classic Swift failure shapes.
    static func classify(_ text: String) -> String? {
        let t = text
        if t.contains("is not marked with 'try'") || t.contains("call can throw")
            || t.contains("errors thrown from here are not handled") || t.contains("throwing function")
        {
            return "missing `try`: mark the throwing call with `try` inside a `throws` function or a `do { } catch { }` (or use `try?` / `try!`)"
        }
        if t.contains("'async'") && (t.contains("not marked with 'await'") || t.contains("does not support concurrency"))
            || t.contains("expression is 'async'") || t.contains("missing 'await'")
        {
            return "missing `await`: prefix the call with `await` and make the caller `async` (or start a `Task { }`)"
        }
        if t.contains("does not conform to protocol") || t.contains("protocol requires")
            || t.contains("does not conform to the protocol")
        {
            return "missing protocol stubs: implement every requirement the conformance lists (the compiler's `add stubs for conformance` fix-it names them)"
        }
        if t.contains("Sendable") || t.contains("actor-isolated") || t.contains("data race")
            || t.contains("nonisolated") || t.contains("global actor") || t.contains("isolation")
            || t.contains("concurrency-safe")
        {
            return "actor isolation / Sendable: hop to the owning actor with `await`, mark the declaration `nonisolated` / `@MainActor`, or make the crossing type `Sendable`"
        }
        if t.contains("cannot convert value of type") || t.contains("cannot assign value of type")
            || t.contains("cannot convert return expression") || t.contains("mismatched types")
            || t.contains("type of expression is ambiguous") || t.contains("has no member")
            || t.contains("cannot be used as")
        {
            return "type mismatch: convert explicitly or align the declared types"
        }
        if t.contains("cannot find '") && t.contains("in scope") {
            return "unresolved name: check spelling, the module `import`, and access control"
        }
        if t.contains("missing argument") || t.contains("extra argument") || t.contains("incorrect argument label") {
            return "call shape mismatch: match the callee's current signature (labels, arity)"
        }
        return nil
    }

    // MARK: Compiler output parsing

    /// Parse `swiftc` / `swift build` output (llvm or swift diagnostic style; ANSI stripped).
    static func parseCompilerOutput(_ output: String) -> [CompilerMessage] {
        var out: [CompilerMessage] = []
        var lastPrimary: Int?
        for raw in output.split(omittingEmptySubsequences: false, whereSeparator: { $0 == "\n" }) {
            var line = stripANSI(String(raw))
            if line.hasSuffix("\r") { line.removeLast() }
            guard let m = parseLine(line) else { continue }
            if m.severity == "note" {
                if let i = lastPrimary { out[i].notes.append(m) }
                continue
            }
            out.append(m)
            lastPrimary = out.count - 1
        }
        return out
    }

    private static let markers: [(String, String)] = [
        ("error", ": error: "), ("error", ": fatal error: "), ("warning", ": warning: "),
        ("note", ": note: "), ("remark", ": remark: "),
    ]

    private static func parseLine(_ line: String) -> CompilerMessage? {
        var best: (Range<String.Index>, String)?
        for (sev, marker) in markers {
            if let r = line.range(of: marker), best.map({ r.lowerBound < $0.0.lowerBound }) ?? true {
                best = (r, sev)
            }
        }
        if case let (r, sev)? = best, let loc = parseLocation(String(line[..<r.lowerBound])) {
            return CompilerMessage(
                file: loc.0, line: loc.1, column: loc.2, severity: sev,
                text: String(line[r.upperBound...])
            )
        }
        let trimmed = line.drop(while: { $0 == " " })
        for (sev, prefix) in [("error", "error: "), ("error", "fatal error: ")] where trimmed.hasPrefix(prefix) {
            return CompilerMessage(file: nil, line: 0, column: 0, severity: sev, text: String(trimmed.dropFirst(prefix.count)))
        }
        return nil
    }

    /// `path:line:col` / `path:line` / `<unknown>:0` -> (file or nil, line, col).
    private static func parseLocation(_ prefix: String) -> (String?, UInt32, UInt32)? {
        let parts = prefix.split(separator: ":", omittingEmptySubsequences: false).map(String.init)
        let n = parts.count
        var file: String
        var line: UInt32
        var col: UInt32 = 0
        if n >= 3, let l = UInt32(parts[n - 2]), let c = UInt32(parts[n - 1]) {
            file = parts[0..<(n - 2)].joined(separator: ":")
            line = l
            col = c
        } else if n >= 2, let l = UInt32(parts[n - 1]) {
            file = parts[0..<(n - 1)].joined(separator: ":")
            line = l
        } else {
            return nil
        }
        file = file.trimmingCharacters(in: .whitespaces)
        if file.isEmpty || file.contains("\t") { return nil }
        if file == "<unknown>" { return (nil, line, col) }
        return (file, line, col)
    }

    private static func stripANSI(_ s: String) -> String {
        guard s.contains("\u{1B}") else { return s }
        var out = String.UnicodeScalarView()
        var it = s.unicodeScalars.makeIterator()
        while let c = it.next() {
            if c == "\u{1B}" {
                guard let next = it.next() else { break }
                if next == "[" {
                    while let x = it.next() { if (0x40...0x7E).contains(x.value) { break } }
                }
                continue
            }
            out.append(c)
        }
        return String(out)
    }

    // MARK: Platform gate

    private enum HostPlatform {
        case linux, macOS, windows, other

        static var current: HostPlatform {
            #if os(Linux)
            return .linux
            #elseif os(macOS)
            return .macOS
            #elseif os(Windows)
            return .windows
            #else
            return .other
            #endif
        }

        var name: String {
            switch self {
            case .linux: return "Linux"
            case .macOS: return "macOS"
            case .windows: return "Windows"
            case .other: return "non-Apple"
            }
        }

        var unavailableModules: Set<String> {
            var set: Set<String>
            switch self {
            case .macOS: set = Check.iOSOnlyModules
            default: set = Check.appleSDKModules
            }
            if let extra = Check.env("SACE_SWIFT_UNAVAILABLE_MODULES") {
                for m in extra.split(separator: ",") {
                    let t = m.trimmingCharacters(in: .whitespaces)
                    if !t.isEmpty { set.insert(t) }
                }
            }
            return set
        }
    }

    /// Modules that ship only with Apple SDKs (absent from swift.org Linux / Windows toolchains).
    static let appleSDKModules: Set<String> = [
        "Accelerate", "AppIntents", "AppKit", "AppTrackingTransparency", "ARKit", "AuthenticationServices",
        "AVFoundation", "AVKit", "BackgroundTasks", "CallKit", "CarPlay", "Charts", "ClockKit", "CloudKit",
        "Cocoa", "Combine", "Contacts", "ContactsUI", "CoreAnimation", "CoreBluetooth", "CoreData",
        "CoreGraphics", "CoreHaptics", "CoreImage", "CoreLocation", "CoreML", "CoreMotion", "CoreNFC",
        "CoreServices", "CoreSpotlight", "CoreTelephony", "CoreText", "CoreVideo", "CreateML", "CryptoKit",
        "Darwin", "DeviceCheck", "EventKit", "EventKitUI", "GameController", "GameKit", "GameplayKit",
        "GLKit", "HealthKit", "IntentsUI", "Intents", "IOKit", "LinkPresentation", "LocalAuthentication",
        "MapKit", "MessageUI", "Metal", "MetalKit", "MetalPerformanceShaders", "MultipeerConnectivity",
        "MusicKit", "NaturalLanguage", "Network", "ObjectiveC", "OpenGLES", "os", "OSLog", "PassKit",
        "PencilKit", "Photos", "PhotosUI", "QuartzCore", "QuickLook", "RealityKit", "ReplayKit",
        "SafariServices", "SceneKit", "Security", "ShazamKit", "Social", "Speech", "SpriteKit",
        "StoreKit", "SwiftData", "SwiftUI", "SystemConfiguration", "TipKit", "UIKit",
        "UniformTypeIdentifiers", "UserNotifications", "Vision", "VisionKit", "WatchConnectivity",
        "WatchKit", "WebKit", "WidgetKit", "ActivityKit",
    ]

    /// Modules a macOS host's `swift build` (macOS SDK) still cannot import.
    static let iOSOnlyModules: Set<String> = [
        "UIKit", "WatchKit", "ActivityKit", "MessageUI", "ARKit", "CarPlay", "ClockKit",
        "CoreTelephony", "OpenGLES", "ContactsUI", "EventKitUI",
    ]

    private static func sdkName(_ module: String) -> String {
        if iOSOnlyModules.contains(module) { return "iOS" }
        if ["AppKit", "Cocoa", "IOKit"].contains(module) { return "macOS" }
        return "iOS/macOS"
    }

    /// Every `import` of `text` with its `#if` guard state (comments and multi-line strings
    /// skipped). Attributes (`@testable`, `@_exported`, `@preconcurrency`), access modifiers and
    /// import kinds (`import struct Foo.Bar`) are understood; submodules report their top module.
    static func scanImports(_ text: String) -> [PlatformImport] {
        var out: [PlatformImport] = []
        var guards: [Bool] = []
        var inBlockComment = false
        var inMultilineString = false
        var lineNo: UInt32 = 0
        let kinds: Set<String> = ["struct", "class", "enum", "protocol", "typealias", "func", "var", "let"]
        let modifiers: Set<String> = ["public", "internal", "private", "fileprivate", "package", "open"]
        for raw in text.split(omittingEmptySubsequences: false, whereSeparator: { $0 == "\n" }) {
            lineNo += 1
            var line = Substring(raw)
            if inMultilineString {
                if line.components(separatedBy: "\"\"\"").count % 2 == 0 { inMultilineString = false }
                continue
            }
            if inBlockComment {
                guard let end = line.range(of: "*/") else { continue }
                inBlockComment = false
                line = line[end.upperBound...]
            }
            if let c = line.range(of: "//") { line = line[..<c.lowerBound] }
            if let open = line.range(of: "/*") {
                if let close = line.range(of: "*/", range: open.upperBound..<line.endIndex) {
                    line = line[..<open.lowerBound] + line[close.upperBound...]
                } else {
                    inBlockComment = true
                    line = line[..<open.lowerBound]
                }
            }
            if line.components(separatedBy: "\"\"\"").count % 2 == 0 {
                inMultilineString = true
                continue
            }
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            if trimmed.hasPrefix("#if") {
                guards.append(isPlatformCondition(String(trimmed.dropFirst(3))))
                continue
            }
            if trimmed.hasPrefix("#elseif") {
                if !guards.isEmpty {
                    guards[guards.count - 1] = guards[guards.count - 1] || isPlatformCondition(String(trimmed.dropFirst(7)))
                }
                continue
            }
            if trimmed.hasPrefix("#endif") {
                _ = guards.popLast()
                continue
            }
            var tokens = trimmed.split(whereSeparator: { $0 == " " || $0 == "\t" }).map(String.init)
            while let f = tokens.first, f.hasPrefix("@") || modifiers.contains(f) { tokens.removeFirst() }
            guard tokens.first == "import", tokens.count >= 2 else { continue }
            var pathToken = tokens[1]
            if kinds.contains(pathToken), tokens.count >= 3 { pathToken = tokens[2] }
            let module = pathToken.split(separator: ".").first.map(String.init)?
                .trimmingCharacters(in: CharacterSet(charactersIn: ";")) ?? ""
            if module.isEmpty { continue }
            out.append(PlatformImport(module: module, line: lineNo, guarded: guards.contains(true)))
        }
        return out
    }

    private static func isPlatformCondition(_ cond: String) -> Bool {
        cond.contains("canImport(") || cond.contains("os(") || cond.contains("targetEnvironment(")
            || cond.contains("arch(")
    }

    // MARK: Manifest helpers

    static func isManifestPath(_ path: String) -> Bool {
        let name = (path as NSString).lastPathComponent
        return name == "Package.swift" || name == "Package.resolved"
            || (name.hasPrefix("Package@swift") && name.hasSuffix(".swift"))
    }

    /// `// swift-tools-version:5.9` -> (5, 9).
    static func toolsVersion(_ manifest: String) -> (Int, Int)? {
        guard let first = manifest.split(separator: "\n", maxSplits: 1, omittingEmptySubsequences: false).first,
              let r = first.range(of: "swift-tools-version:")
        else { return nil }
        let rest = first[r.upperBound...].trimmingCharacters(in: .whitespaces)
        let nums = rest.prefix(while: { $0.isNumber || $0 == "." }).split(separator: ".").compactMap { Int($0) }
        guard let major = nums.first else { return nil }
        return (major, nums.count > 1 ? nums[1] : 0)
    }

    /// Settings a bare `swiftc` invocation cannot reproduce from outside SwiftPM.
    static func hasCustomBuildSettings(_ manifest: String) -> Bool {
        let markers = [
            "swiftSettings", "unsafeFlags", "swiftLanguageMode", "swiftLanguageVersions",
            "swiftLanguageModes", "enableUpcomingFeature", "enableExperimentalFeature", "plugins:",
            ".macro(", "interoperabilityMode", "cSettings", "cxxSettings",
        ]
        return markers.contains { manifest.contains($0) }
    }

    /// Rewrite relative `.package(path: "...")` dependencies to absolute on-disk paths so they
    /// keep resolving from the mirror.
    static func rewriteLocalPackagePaths(_ text: String, packageDir: URL) -> String {
        var out = ""
        var cursor = text.startIndex
        var search = text.startIndex
        while search < text.endIndex, let call = text.range(of: ".package(", range: search..<text.endIndex) {
            // Find the matching `)` (strings skipped).
            var depth = 1
            var i = call.upperBound
            var inString = false
            while i < text.endIndex, depth > 0 {
                let c = text[i]
                if inString {
                    if c == "\\" {
                        i = text.index(after: i)
                        if i == text.endIndex { break }
                    } else if c == "\"" {
                        inString = false
                    }
                } else if c == "\"" {
                    inString = true
                } else if c == "(" {
                    depth += 1
                } else if c == ")" {
                    depth -= 1
                }
                i = text.index(after: i)
            }
            let callEnd = i
            if let key = text.range(of: "path:", range: call.upperBound..<callEnd) {
                var j = key.upperBound
                while j < callEnd, text[j].isWhitespace { j = text.index(after: j) }
                if j < callEnd, text[j] == "\"" {
                    let litStart = text.index(after: j)
                    if let litEnd = text[litStart..<callEnd].firstIndex(of: "\"") {
                        let lit = String(text[litStart..<litEnd])
                        if !lit.hasPrefix("/"), !lit.contains("\\") {
                            let abs = packageDir.appendingPathComponent(lit).standardizedFileURL.path
                            out += text[cursor..<litStart]
                            out += abs
                            cursor = litEnd
                        }
                    }
                }
            }
            search = callEnd > call.upperBound ? callEnd : call.upperBound
        }
        out += text[cursor...]
        return out
    }

    private static func packageIdentity(_ dir: URL) -> String {
        dir.resolvingSymlinksInPath().lastPathComponent.lowercased()
    }

    private static func moduleName(for dir: String) -> String {
        let leaf = dir.isEmpty ? "Main" : (dir as NSString).lastPathComponent
        var s = String(leaf.unicodeScalars.map { CharacterSet.alphanumerics.contains($0) ? Character($0) : "_" })
        if s.isEmpty || s.first!.isNumber { s = "M_" + s }
        return s
    }

    // MARK: Processes

    private struct RunOutput {
        var status: Int32
        var output: String
    }

    static var swift: String { env("SACE_SWIFT") ?? "swift" }
    static var swiftc: String { env("SACE_SWIFTC") ?? "swiftc" }

    /// Run a toolchain command (through `/usr/bin/env` for PATH lookup unless `direct`), stdout and
    /// stderr interleaved through a log file (no pipe deadlocks). Missing toolchain and timeouts
    /// throw: the core then fails closed.
    private func runTool(
        _ argv: [String],
        cwd: URL,
        logDir: URL,
        extraEnv: [String: String] = [:],
        direct: Bool = false
    ) throws -> RunOutput {
        let fm = FileManager.default
        let log = logDir.appendingPathComponent(".sace-run-\(UUID().uuidString).log")
        guard fm.createFile(atPath: log.path, contents: nil),
              let handle = try? FileHandle(forWritingTo: log)
        else { throw CheckFailure.failed("cannot create log file in \(logDir.path)") }
        defer { try? fm.removeItem(at: log) }

        let p = Process()
        if direct || argv[0].hasPrefix("/") {
            p.executableURL = URL(fileURLWithPath: argv[0])
            p.arguments = Array(argv.dropFirst())
        } else {
            p.executableURL = URL(fileURLWithPath: "/usr/bin/env")
            p.arguments = argv
        }
        p.currentDirectoryURL = cwd
        var environment = ProcessInfo.processInfo.environment
        // Never let a parent `swift build` / Xcode redirect our mirror's build.
        for k in ["SWIFTPM_BUILD_DIR", "SWIFTPM_PACKAGE_PATH"] { environment[k] = nil }
        environment["TERM"] = "dumb"
        environment["NO_COLOR"] = "1"
        for (k, val) in extraEnv { environment[k] = val }
        p.environment = environment
        p.standardOutput = handle
        p.standardError = handle
        p.standardInput = FileHandle.nullDevice

        let done = DispatchSemaphore(value: 0)
        p.terminationHandler = { _ in done.signal() }
        do {
            try p.run()
        } catch {
            try? handle.close()
            throw CheckFailure.toolchain("cannot launch `\(argv[0])`: \(error)")
        }
        child.set(p)
        let timeout = Double(Self.env("SACE_SWIFT_TIMEOUT_SECS") ?? "") ?? 900
        let timedOut = done.wait(timeout: .now() + timeout) == .timedOut
        if timedOut {
            p.terminate()
            _ = done.wait(timeout: .now() + 10)
        }
        child.set(nil)
        try? handle.close()
        let data = fm.contents(atPath: log.path) ?? Data()
        let output = String(decoding: data, as: UTF8.self)
        if timedOut {
            throw CheckFailure.toolchain("`\(argv.prefix(3).joined(separator: " "))` timed out after \(Int(timeout))s (SACE_SWIFT_TIMEOUT_SECS)")
        }
        let status = p.terminationStatus
        if status == 127, !direct,
           output.contains("No such file") || output.contains("not found")
        {
            throw CheckFailure.toolchain("`\(argv[0])` not found on PATH (install a Swift toolchain or set SACE_SWIFT / SACE_SWIFTC)")
        }
        return RunOutput(status: status, output: output)
    }

    // MARK: File helpers

    /// Relative regular-file paths under `dir`, skipping build output and VCS metadata.
    private static func walk(_ dir: URL) -> [String] {
        let fm = FileManager.default
        guard let e = fm.enumerator(atPath: dir.path) else { return [] }
        let skipNames: Set<String> = [".build", ".git", "DerivedData", "node_modules", "xcuserdata", ".hg", ".svn"]
        var out: [String] = []
        while let rel = e.nextObject() as? String {
            let name = (rel as NSString).lastPathComponent
            let full = dir.appendingPathComponent(rel).path
            var isDir: ObjCBool = false
            guard fm.fileExists(atPath: full, isDirectory: &isDir) else { continue }
            if isDir.boolValue {
                if skipNames.contains(name) || rel == ".swiftpm/xcode" || name.hasSuffix(".xcodeproj") || name.hasSuffix(".xcworkspace") {
                    e.skipDescendants()
                }
                continue
            }
            if name.hasPrefix(".sace-") { continue }
            out.append(normalizeRel(rel))
        }
        return out.sorted(by: utf8Less)
    }

    @discardableResult
    private static func writeIfChanged(_ url: URL, _ data: Data) throws -> Bool {
        let fm = FileManager.default
        if let existing = fm.contents(atPath: url.path), existing == data { return false }
        try mkdir(url.deletingLastPathComponent())
        do {
            try data.write(to: url, options: .atomic)
        } catch {
            throw CheckFailure.failed("write \(url.path): \(error)")
        }
        return true
    }

    private static func mkdir(_ url: URL) throws {
        do {
            try FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
        } catch {
            throw CheckFailure.failed("mkdir \(url.path): \(error)")
        }
    }

    private static func fileSize(_ attrs: [FileAttributeKey: Any]) -> UInt64 {
        if let n = attrs[.size] as? NSNumber { return n.uint64Value }
        if let n = attrs[.size] as? UInt64 { return n }
        if let n = attrs[.size] as? Int { return UInt64(max(n, 0)) }
        return 0
    }

    // MARK: Path helpers (repo-relative, `/` separators)

    static func normalizeRel(_ p: String) -> String {
        var s = p.replacingOccurrences(of: "\\", with: "/")
        while s.hasPrefix("./") { s.removeFirst(2) }
        while s.hasSuffix("/") { s.removeLast() }
        return s
    }

    static func joinRel(_ a: String, _ b: String) -> String {
        if a.isEmpty { return b }
        if b.isEmpty { return a }
        return a + "/" + b
    }

    static func parentRel(_ p: String) -> String {
        guard let i = p.lastIndex(of: "/") else { return "" }
        return String(p[..<i])
    }

    /// `path` relative to repo-relative dir `base` (`""` = root), or nil when outside.
    static func relUnder(_ path: String, base: String) -> String? {
        if base.isEmpty { return path }
        if path == base { return "" }
        return path.hasPrefix(base + "/") ? String(path.dropFirst(base.count + 1)) : nil
    }

    private static func relUnderAbs(_ path: String, base: String) -> String? {
        let b = base.hasSuffix("/") ? String(base.dropLast()) : base
        guard path.hasPrefix(b + "/") else { return nil }
        return normalizeRel(String(path.dropFirst(b.count + 1)))
    }

    // MARK: Misc helpers

    static func env(_ key: String) -> String? {
        guard let v = ProcessInfo.processInfo.environment[key], !v.isEmpty else { return nil }
        return v
    }

    static func envFlag(_ key: String) -> Bool {
        guard let v = env(key)?.lowercased() else { return false }
        return v == "1" || v == "true" || v == "yes" || v == "on"
    }

    private static func tail(_ output: String, lines: Int = 20) -> String {
        let all = output.split(separator: "\n", omittingEmptySubsequences: true)
        let t = all.suffix(lines).joined(separator: "\n")
        return t.isEmpty ? "(no output)" : t
    }

    private static func dedup(_ ds: [Diagnostic]) -> [Diagnostic] {
        var seen: Set<Diagnostic> = []
        return ds.filter { seen.insert($0).inserted }
    }

    static func fnv64(_ bytes: [UInt8]) -> UInt64 {
        var h: UInt64 = 0xcbf2_9ce4_8422_2325
        for b in bytes {
            h ^= UInt64(b)
            h = h &* 0x0000_0100_0000_01b3
        }
        return h
    }

    private static func nowNanos() -> UInt64 { DispatchTime.now().uptimeNanoseconds }

    private static func millis(since start: UInt64) -> UInt64 {
        (DispatchTime.now().uptimeNanoseconds &- start) / 1_000_000
    }
}

// MARK: - Projection with symbol-map lookup

extension Check {
    /// One projected file plus its symbol map (`locate` mirrors `adapters/rs/src/project.rs`).
    struct Projection: Sendable {
        let containerId: ContainerId
        let path: String
        let text: String
        let map: [SymbolMapEntry]
        /// Byte offsets of every `\n` in `text` (UTF-8).
        private let newlines: [Int]
        private let byteCount: Int

        init(containerId: ContainerId, path: String, text: String, map: [SymbolMapEntry]) {
            self.containerId = containerId
            self.path = path
            self.text = text
            self.map = map
            var nl: [Int] = []
            var n = 0
            for b in text.utf8 {
                if b == 0x0A { nl.append(n) }
                n += 1
            }
            newlines = nl
            byteCount = n
        }

        /// 1-based line of a byte offset.
        func line(ofByte byte: Int) -> UInt32 {
            let b = min(max(byte, 0), byteCount)
            var lo = 0
            var hi = newlines.count
            while lo < hi {
                let mid = (lo + hi) / 2
                if newlines[mid] < b { lo = mid + 1 } else { hi = mid }
            }
            return UInt32(1 + lo)
        }

        /// File line -> (symbol_id, symbol-relative line); non-symbol text maps to the container.
        func locate(line: UInt32) -> (String, UInt32) {
            for e in map {
                let s = self.line(ofByte: e.startByte)
                let t = self.line(ofByte: e.endByte)
                if line >= s, line < max(t, s + 1) {
                    if let sid = e.symbolId { return (sid, line - s + 1) }
                    return (containerId, line)
                }
            }
            return (containerId, max(line, 1))
        }
    }
}

// MARK: - Errors and process-wide registries

extension Check {
    fileprivate enum CheckFailure: Error {
        case toolchain(String)
        case config(String)
        case failed(String)

        var adapterError: AdapterError {
            switch self {
            case .toolchain(let s): return .toolchain(s)
            case .config(let s): return .failed("swift check configuration: \(s)")
            case .failed(let s): return .failed("swift check failed (fail-closed): \(s)")
            }
        }
    }
}

/// Import roots noted by `import_repo` / `import_files` (most recent last).
private final class RootRegistry: @unchecked Sendable {
    static let shared = RootRegistry()
    private let lock = NSLock()
    private var list: [String] = []

    func note(_ path: String) {
        let canonical = URL(fileURLWithPath: path).resolvingSymlinksInPath().path
        lock.lock()
        defer { lock.unlock() }
        list.removeAll { $0 == canonical }
        list.append(canonical)
    }

    var roots: [String] {
        lock.lock()
        defer { lock.unlock() }
        return list
    }
}

/// Per-process scratch parents, removed at shutdown.
private final class OwnedDirs: @unchecked Sendable {
    private let lock = NSLock()
    private var dirs: Set<String> = []

    func insert(_ path: String) {
        lock.lock()
        defer { lock.unlock() }
        dirs.insert(path)
    }

    func removeAll() {
        lock.lock()
        let all = dirs
        dirs.removeAll()
        lock.unlock()
        for d in all { try? FileManager.default.removeItem(atPath: d) }
    }
}

/// The toolchain child currently running (terminated on shutdown).
private final class ChildProcess: @unchecked Sendable {
    private let lock = NSLock()
    private var process: Process?

    func set(_ p: Process?) {
        lock.lock()
        defer { lock.unlock() }
        process = p
    }

    func terminate() {
        lock.lock()
        let p = process
        process = nil
        lock.unlock()
        if let p, p.isRunning { p.terminate() }
    }
}
