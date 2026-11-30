// Deterministic, lossless one-way projection of a Swift container to `.swift` source plus a
// byte-exact, total `SymbolMap` (SACE spec §6).
//
// Layout
// ------
// 1. Optional SACE banner line (only when a snapshot id is passed; `#!` shebangs stay first).
// 2. `external_imports`, verbatim and in stored order (`import`, `@testable import`,
//    `@_exported import`, `#if canImport(X) ... #endif` import blocks, file header comments).
// 3. Every live top-level member body in `(order_rank, symbol_id)` order (UTF-8 byte order on
//    the id, matching Rust's `BTreeMap`). Bodies carry their own `///` doc comments, attributes
//    (`@MainActor`, `@Observable`, `@Sendable`, `@Test`, ...) and `#if ... #endif` blocks, so all
//    of those round-trip byte for byte.
//
// Separators: an item whose text ends with `"\n"` is followed by nothing (its trailing
// whitespace IS the real gap to the next item, which is how an importer keeps non-default gaps
// lossless). Otherwise the default separator follows: `"\n"` between header items, `"\n\n"`
// between the header and the first member, `separator(after:before:)` between members, and a
// final `"\n"` after the last item.
//
// Nested members
// --------------
// A member whose `parent_id` is another live member of the same container is a child of that
// "host" (a `struct` / `class` / `actor` / `enum` / `protocol` / `extension` shell). Child bodies
// are stored dedented (column 0); projection splices them, in `(order_rank, symbol_id)` order,
// right before the line holding the shell's final closing `}`, re-indenting every non-empty line
// by `memberIndent(forShell:)`. Hosts nest recursively (types inside types). A host whose shell
// does not end with `}` keeps its children as following siblings instead (deterministic; the
// compiler then reports the misplaced members).
//
// Importers must use `splitShell(_:)`, `memberIndent(forShell:)` and `dedentMember(_:indent:)`
// (the exact inverse of `indentMember(_:indent:)`) so `project(import(file)) == file`.
//
// SymbolMap
// ---------
// Entries are contiguous and cover every byte. Header bytes map to `symbol_id: nil` with
// `line_offset: 0`. Symbol bytes map to their symbol with `line_offset` = the 1-based line of the
// symbol's own (dedented) body at which the span starts: `1` for whole bodies, child bodies and
// a host's head, and the shell line of the closing brace for a host's tail span.

import Foundation

/// `project_container` service (see `ProjectService` in `Protocol.swift`).
struct Project: ProjectService {
    init() {}

    func projectContainer(snapshot: Snapshot, containerId: ContainerId) throws -> ProjectedContainer {
        guard let ctr = snapshot.containers[containerId] else {
            throw AdapterError.containerNotFound(containerId)
        }
        let members = snapshot.symbols.values
            .filter { $0.alive && $0.containerId == containerId }
            .map {
                SwiftProjectionMember(
                    symbolId: $0.symbolId,
                    parentId: $0.parentId,
                    orderRank: $0.orderRank,
                    body: $0.body
                )
            }
        let file = SwiftProjection.project(
            path: ctr.pathMeta,
            externalImports: ctr.externalImports,
            members: members
        )
        return ProjectedContainer(files: [file.path: file.text], maps: [file.path: file.map])
    }
}

/// One live member to project.
struct SwiftProjectionMember: Sendable, Equatable {
    var symbolId: String
    /// Host member this one is nested in (`nil` for top-level declarations).
    var parentId: String?
    var orderRank: UInt64
    /// Declaration text; child bodies are stored dedented (column 0).
    var body: String

    init(symbolId: String, parentId: String? = nil, orderRank: UInt64, body: String) {
        self.symbolId = symbolId
        self.parentId = parentId
        self.orderRank = orderRank
        self.body = body
    }
}

/// A projected `.swift` file and its total `SymbolMap`.
struct SwiftProjectedFile: Sendable, Equatable {
    var path: String
    var text: String
    var map: [SymbolMapEntry]

    init(path: String, text: String, map: [SymbolMapEntry]) {
        self.path = path
        self.text = text
        self.map = map
    }

    /// Map a 1-based line of `text` to `(symbol_id, 1-based line within that symbol's body)`;
    /// header / generated lines map to `(nil, line)`.
    func locate(line: Int) -> (symbolId: String?, line: Int) {
        let bytes = Array(text.utf8)
        var lineStarts = [0]
        for (i, b) in bytes.enumerated() where b == UInt8(ascii: "\n") {
            lineStarts.append(i + 1)
        }
        guard line >= 1, line <= lineStarts.count else { return (nil, max(line, 1)) }
        let byte = lineStarts[line - 1]
        guard let entry = map.first(where: { byte >= $0.startByte && byte < $0.endByte })
            ?? map.last(where: { byte == $0.endByte && $0.startByte < $0.endByte }),
            let sid = entry.symbolId
        else { return (nil, line) }
        let startLine = lineStarts.lastIndex(where: { $0 <= entry.startByte }).map { $0 + 1 } ?? 1
        return (sid, Int(entry.lineOffset) + (line - startLine))
    }
}

enum SwiftProjection {
    /// Default one-level indentation for members of a host whose shell has no indented line.
    static let defaultIndentUnit = "    "

    /// SACE banner marker, built from parts so no source line spells it out (SACE's banner
    /// stripper drops every comment line that starts with the marker).
    static let bannerMarker = ["GENERATED", "BY", "SACE"].joined(separator: " ")

    // MARK: - Projection

    /// Pure projection (see the file header for the exact layout rules).
    static func project(
        path: String,
        externalImports: [String],
        members: [SwiftProjectionMember],
        bannerSnapshotId: String? = nil
    ) -> SwiftProjectedFile {
        var out = Output()

        // Header: shebang(s), banner, external imports.
        var header = externalImports
        var shebangs: [String] = []
        while let first = header.first, first.hasPrefix("#!") {
            shebangs.append(first)
            header.removeFirst()
        }
        var headerItems = shebangs
        if let snap = bannerSnapshotId {
            headerItems.append("// \(bannerMarker) — snapshot \(snap) — do not edit")
        }
        headerItems.append(contentsOf: header)

        let tree = MemberTree(members)
        let items = tree.roots.flatMap { tree.items(for: $0) }

        var headerText = ""
        for (i, item) in headerItems.enumerated() {
            headerText += item
            if endsWithNewline(item) { continue }
            let last = i == headerItems.count - 1
            headerText += last && !items.isEmpty ? "\n\n" : "\n"
        }
        out.append(headerText, symbolId: nil, line: 0)

        for piece in join(items) {
            out.append(piece.text, symbolId: piece.symbolId, line: piece.line)
        }
        return SwiftProjectedFile(path: path, text: out.text, map: out.map)
    }

    // MARK: - Layout primitives shared with the importer

    /// Default separator between two sibling member bodies that do not already end with `"\n"`:
    /// `"\n"` between two single-line declarations (`let a = 1` / `var b: Int`; trailing
    /// whitespace does not count as a line), else a blank line.
    static func separator(after previous: String, before next: String) -> String {
        isMultiline(previous) || isMultiline(next) ? "\n\n" : "\n"
    }

    static func isMultiline(_ text: String) -> Bool {
        let scalars = text.unicodeScalars
        guard let last = scalars.lastIndex(where: { !isWhitespace($0) }) else { return false }
        return scalars[..<last].contains("\n")
    }

    /// Split a host shell at its final closing brace: `head` is everything before the line that
    /// holds the final `}` (ending in `"\n"`, or with `"\n"` appended when the brace shares a line
    /// with other code, e.g. `struct A {}`), `tail` is that brace line through the end of the
    /// shell, `tailLine` the 1-based shell line where `tail` starts, and `atLineStart` whether the
    /// final `}` starts its own line (only indentation before it). `nil` when the last
    /// non-whitespace character of the shell is not `}` (not a host).
    static func splitShell(
        _ shell: String
    ) -> (head: String, tail: String, tailLine: UInt32, atLineStart: Bool)? {
        let scalars = Array(shell.unicodeScalars)
        guard let close = scalars.lastIndex(where: { !isWhitespace($0) }),
              scalars[close] == "}"
        else { return nil }
        var start = close
        while start > 0, scalars[start - 1] == " " || scalars[start - 1] == "\t" {
            start -= 1
        }
        let atLineStart = start == 0 || scalars[start - 1] == "\n"
        let split = atLineStart ? start : close
        var head = String(String.UnicodeScalarView(scalars[..<split]))
        let tail = String(String.UnicodeScalarView(scalars[split...]))
        if !atLineStart { head += "\n" }
        let newlines = scalars[..<split].reduce(0) { $1 == "\n" ? $0 + 1 : $0 }
        return (head, tail, UInt32(clamping: newlines + 1), atLineStart)
    }

    /// Indentation of the members spliced into `shell`: the leading whitespace of the first
    /// non-blank line after the opening-brace line that is indented deeper than the closing
    /// brace; otherwise the closing-brace indentation plus one unit (a tab when that indentation
    /// uses tabs, else `defaultIndentUnit`).
    static func memberIndent(forShell shell: String) -> String {
        guard let parts = splitShell(shell) else { return defaultIndentUnit }
        let closeIndent: String
        if !parts.atLineStart {
            // Brace shared its line with other code (`struct A {}`): indent of that line. A brace
            // at column 0 of its own line (a top-level type) is NOT this case: its indentation
            // is the empty prefix of the tail, whatever indent unit the members use.
            let lines = parts.head.split(separator: "\n", omittingEmptySubsequences: false)
            let braceLine = lines.count >= 2 ? String(lines[lines.count - 2]) : ""
            closeIndent = leadingWhitespace(braceLine)
        } else {
            closeIndent = leadingWhitespace(parts.tail)
        }
        let lines = parts.head.split(separator: "\n", omittingEmptySubsequences: false).map(String.init)
        if let open = lines.firstIndex(where: { $0.contains("{") }) {
            for line in lines[(open + 1)...] where !line.allSatisfy({ $0 == " " || $0 == "\t" || $0 == "\r" }) {
                let ws = leadingWhitespace(line)
                if ws.count > closeIndent.count, ws.hasPrefix(closeIndent) { return ws }
            }
        }
        let unit = closeIndent.contains("\t") ? "\t" : defaultIndentUnit
        return closeIndent + unit
    }

    /// Prefix every non-empty line of `text` with `indent` (empty lines stay empty, so the
    /// semantic value of multiline string literals is unchanged: their closing delimiter moves
    /// by the same amount). A CRLF blank line (`"\r\n"`) is an empty line too.
    static func indentMember(_ text: String, indent: String) -> String {
        if indent.isEmpty { return text }
        let scalars = Array(text.unicodeScalars)
        var out = String.UnicodeScalarView()
        var atLineStart = true
        for (i, ch) in scalars.enumerated() {
            if atLineStart, !isEmptyLine(scalars, at: i) { out.append(contentsOf: indent.unicodeScalars) }
            out.append(ch)
            atLineStart = ch == "\n"
        }
        return String(out)
    }

    /// Whether the line starting at `scalars[i]` is empty: `"\n"`, `"\r\n"`, or end of text.
    static func isEmptyLine(_ scalars: [Unicode.Scalar], at i: Int) -> Bool {
        guard i < scalars.count else { return true }
        if scalars[i] == "\n" { return true }
        return scalars[i] == "\r" && i + 1 < scalars.count && scalars[i + 1] == "\n"
    }

    /// Exact inverse of `indentMember`: strips `indent` from every non-empty line (`"\n"` and
    /// `"\r\n"` blank lines pass through unchanged), or returns
    /// `nil` when some non-empty line does not start with it (the importer then keeps the member
    /// inside its host shell instead of splitting it out).
    static func dedentMember(_ text: String, indent: String) -> String? {
        if indent.isEmpty { return text }
        let prefix = Array(indent.unicodeScalars)
        let scalars = Array(text.unicodeScalars)
        var out = String.UnicodeScalarView()
        var i = 0
        while i < scalars.count {
            if !isEmptyLine(scalars, at: i) {
                guard scalars.count - i >= prefix.count, Array(scalars[i..<(i + prefix.count)]) == prefix else {
                    return nil
                }
                i += prefix.count
            }
            while i < scalars.count {
                let c = scalars[i]
                out.append(c)
                i += 1
                if c == "\n" { break }
            }
        }
        return String(out)
    }

    // MARK: - Internals

    struct Piece {
        var text: String
        var symbolId: String
        var line: UInt32
    }

    /// One sibling-level item: consecutive pieces that render one member (a host with its
    /// spliced children is several pieces).
    typealias Item = [Piece]

    /// Join sibling items with the separator rules; the separator is folded into the last piece
    /// of the item it follows, and the last item gets a closing `"\n"`.
    static func join(_ items: [Item]) -> [Piece] {
        var pieces: [Piece] = []
        let texts = items.map { $0.map(\.text).joined() }
        for (i, item) in items.enumerated() {
            guard !item.isEmpty else { continue }
            var item = item
            let text = texts[i]
            if !endsWithNewline(text) {
                let sep = i + 1 < items.count ? separator(after: text, before: texts[i + 1]) : "\n"
                item[item.count - 1].text += sep
            }
            pieces.append(contentsOf: item)
        }
        return pieces
    }

    /// Parent/child structure of the live members, with deterministic sibling order.
    struct MemberTree {
        var byId: [String: SwiftProjectionMember] = [:]
        var children: [String: [SwiftProjectionMember]] = [:]
        var roots: [SwiftProjectionMember] = []

        init(_ members: [SwiftProjectionMember]) {
            let sorted = members.sorted(by: memberLess)
            for m in sorted where byId[m.symbolId] == nil {
                byId[m.symbolId] = m
            }
            for m in sorted where byId[m.symbolId] == m {
                if let parent = attachedParent(of: m) {
                    children[parent, default: []].append(m)
                } else {
                    roots.append(m)
                }
            }
        }

        /// The parent `m` is spliced into, or `nil` (root) when it has none, the parent is not a
        /// live member of this container, or the ancestor chain is cyclic.
        func attachedParent(of m: SwiftProjectionMember) -> String? {
            guard let parent = m.parentId, parent != m.symbolId, byId[parent] != nil else { return nil }
            var seen: Set<String> = [m.symbolId]
            var cur: String? = parent
            while let c = cur {
                if !seen.insert(c).inserted { return nil }
                guard let node = byId[c], let next = node.parentId, byId[next] != nil else { return parent }
                cur = next
            }
            return parent
        }

        /// Items for `m` at its sibling level: one item (host + spliced children), or, when `m`
        /// is not a brace-terminated host, `m` followed by its children as siblings.
        func items(for m: SwiftProjectionMember) -> [Item] {
            let kids = children[m.symbolId] ?? []
            if kids.isEmpty {
                return [[Piece(text: m.body, symbolId: m.symbolId, line: 1)]]
            }
            guard let parts = SwiftProjection.splitShell(m.body) else {
                return [[Piece(text: m.body, symbolId: m.symbolId, line: 1)]]
                    + kids.flatMap { items(for: $0) }
            }
            let indent = SwiftProjection.memberIndent(forShell: m.body)
            var item: Item = [Piece(text: parts.head, symbolId: m.symbolId, line: 1)]
            let inner = SwiftProjection.join(kids.flatMap { items(for: $0) })
            for piece in inner {
                var p = piece
                p.text = SwiftProjection.indentMember(p.text, indent: indent)
                item.append(p)
            }
            item.append(Piece(text: parts.tail, symbolId: m.symbolId, line: parts.tailLine))
            return [item.filter { !$0.text.isEmpty }]
        }
    }

    /// `(order_rank, symbol_id)` with the id compared in UTF-8 byte order (Rust `str` order).
    static func memberLess(_ a: SwiftProjectionMember, _ b: SwiftProjectionMember) -> Bool {
        if a.orderRank != b.orderRank { return a.orderRank < b.orderRank }
        return a.symbolId.utf8.lexicographicallyPrecedes(b.symbolId.utf8)
    }

    struct Output {
        var text = ""
        var bytes = 0
        var map: [SymbolMapEntry] = []

        mutating func append(_ s: String, symbolId: String?, line: UInt32) {
            let n = s.utf8.count
            guard n > 0 else { return }
            map.append(SymbolMapEntry(
                startByte: bytes,
                endByte: bytes + n,
                symbolId: symbolId,
                lineOffset: symbolId == nil ? 0 : line
            ))
            text += s
            bytes += n
        }
    }

    static func endsWithNewline(_ s: String) -> Bool {
        s.unicodeScalars.last == "\n"
    }

    static func isWhitespace(_ c: Unicode.Scalar) -> Bool {
        c == " " || c == "\t" || c == "\n" || c == "\r"
    }

    static func leadingWhitespace(_ line: String) -> String {
        String(line.unicodeScalars.prefix { $0 == " " || $0 == "\t" }.map(Character.init))
    }
}
