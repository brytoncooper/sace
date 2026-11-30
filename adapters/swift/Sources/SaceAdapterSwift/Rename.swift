// Swift token-aware `rename_symbol_body`: rename `old_name` -> `new_name` inside ONE symbol body
// (or verbatim import line) while keeping every other byte exactly as it was.
//
// Never rewritten:
// - comments (`//`, `///`, nested `/* /* */ */`), string literal text of every flavour
//   (`"..."`, `"""..."""`, raw `#"..."#` / `##"""..."""##`), regex literals (`#/.../#`) and
//   `#if` / `#elseif` compilation conditions;
// - argument labels: external labels in declarations (`func f(oldName x: Int)`), call-site and
//   tuple labels (`f(oldName: 1)`, `(oldName: 1, b: 2)`) and compound-name labels
//   (`#selector(f(_:oldName:))`), plus statement labels (`oldName: for ...`, `break oldName`);
// - the Objective-C names pinned by `@objc(...)`, and the arguments of other compiler attributes
//   (`@available(...)`, `@_silgen_name(...)`, `@_cdecl(...)`, ...);
// - names that are *shadowed*: parameters (`func f(_ oldName: Int)`, the internal name of
//   `func f(label oldName: Int)`, `subscript(oldName: Int)`), closure parameters and capture-list
//   bindings, `let` / `var` locals (from the end of their declaration), `if` / `while` / `guard`
//   / `for` / `catch` / `switch`-`case` pattern bindings, and nested declarations
//   (`func`, `struct`, ... and type members) named `old_name`.
//
// Rewritten: every other identifier token equal to `old_name` (also backticked `` `oldName` ``
// and property-wrapper projections `$oldName`), member accesses `x.oldName` / `.oldName` /
// `\.oldName` (Swift members are first-class symbols; callers re-validate every rewritten body),
// `#selector(...)` / `#keyPath(...)` operands (Swift references, so the expression keeps
// compiling while its labels and any `@objc(...)` name stay put), custom attributes / property
// wrappers `@oldName`, freestanding macros `#oldName`, and string interpolations
// `"\(oldName)"`. `if let oldName {` / `[oldName] in` shorthands unwrap / capture the renamed
// symbol, so they are renamed with their uses (`if let newName {`).
//
// `isDefinition`: the body IS the renamed declaration, so its own top-level name
// (`func oldName`, `var oldName`, `case oldName`, `struct oldName`) is renamed instead of being
// treated as a shadowing declaration.

import Foundation

/// `rename_symbol_body` / `plan_move_containers` service (see `RenameService` in `Protocol.swift`).
struct Rename: RenameService {
    init() {}

    func renameSymbolBody(_ request: RenameRequest) throws -> RenameResult {
        let result = try SwiftRename.renameSymbolBody(
            request.body,
            oldName: request.oldName,
            newName: request.newName,
            isDefinition: request.isDefinition
        )
        return RenameResult(body: result.body, replacements: UInt64(result.replacements))
    }

    /// Swift imports name modules, never files, so moving a `.swift` file rewrites no symbol body
    /// and no header: every move is a plain container rename. A move that changes the SwiftPM
    /// target (`Sources/<Target>/...`, `Tests/<Target>/...`) changes the declarations' module, so
    /// it also reports an advisory edit (importers of the old module may need `import <New>`
    /// and the moved declarations may need `public` / `package` access).
    func planMoveContainers(snapshot: Snapshot, moves: [ContainerMoveRequest]) throws -> MovePlan {
        let paths = Set(snapshot.containers.values.map(\.pathMeta))
        var targets = Set<String>()
        var plan = MovePlan()
        for move in moves {
            guard paths.contains(move.fromPath) else {
                throw AdapterError.failed("plan_move_containers: no Swift container at `\(move.fromPath)`")
            }
            guard move.toPath.hasSuffix(".swift") else {
                throw AdapterError.failed("plan_move_containers: `\(move.toPath)` is not a .swift path")
            }
            guard move.fromPath == move.toPath || !paths.contains(move.toPath),
                  targets.insert(move.toPath).inserted
            else {
                throw AdapterError.failed("plan_move_containers: `\(move.toPath)` already exists")
            }
            plan.containerRenames.append(
                ContainerRename(fromPath: move.fromPath, toPath: move.toPath, externalImports: nil)
            )
            let from = Self.moduleOf(move.fromPath)
            let to = Self.moduleOf(move.toPath)
            if let to, from != to {
                plan.externalFileEdits.append(ExternalFileEdit(
                    path: move.toPath,
                    reason: "moved from module `\(from ?? "?")` to `\(to)`: files of `\(from ?? "?")` "
                        + "that use its declarations need `import \(to)`, and the declarations "
                        + "need `public` / `package` access"
                ))
            }
        }
        return plan
    }

    /// SwiftPM target of a repo-relative path: the directory right after the last
    /// `Sources` / `Tests` / `Plugins` segment.
    static func moduleOf(_ path: String) -> String? {
        let parts = path.split(separator: "/").map(String.init)
        guard let root = parts.lastIndex(where: { ["Sources", "Tests", "Plugins"].contains($0) }),
              root + 2 < parts.count
        else { return nil }
        return parts[root + 1]
    }
}

struct SwiftRenameResult: Sendable, Equatable {
    let body: String
    let replacements: Int

    init(body: String, replacements: Int) {
        self.body = body
        self.replacements = replacements
    }
}

enum SwiftRenameError: Error, Equatable, CustomStringConvertible {
    case invalidIdentifier(String)

    var description: String {
        switch self {
        case let .invalidIdentifier(name):
            return "rename_symbol_body: `\(name)` is not a valid Swift identifier"
        }
    }
}

enum SwiftRename {
    /// Swift keywords that must be backticked to be used as an identifier.
    static let reservedWords: Set<String> = [
        "associatedtype", "class", "deinit", "enum", "extension", "fileprivate", "func", "import",
        "init", "inout", "internal", "let", "open", "operator", "private", "precedencegroup",
        "protocol", "public", "rethrows", "static", "struct", "subscript", "typealias", "var",
        "break", "case", "catch", "continue", "default", "defer", "do", "else", "fallthrough",
        "for", "guard", "if", "in", "repeat", "return", "throw", "switch", "where", "while",
        "Any", "as", "await", "false", "is", "nil", "self", "Self", "super", "throws", "true",
        "try",
    ]

    /// Rename `oldName` -> `newName` in `body` (see the file header for the exact rules).
    /// `renameMemberAccesses: false` keeps `x.oldName` / `.oldName` untouched (for renaming a
    /// top-level declaration that cannot be reached through member syntax).
    /// A non-identifier / empty `oldName`, or `oldName == newName`, is a no-op; an invalid
    /// `newName` throws `SwiftRenameError.invalidIdentifier`.
    static func renameSymbolBody(
        _ body: String,
        oldName: String,
        newName: String,
        isDefinition: Bool,
        renameMemberAccesses: Bool = true
    ) throws -> SwiftRenameResult {
        let old = unbacktick(oldName)
        let new = unbacktick(newName)
        guard isIdentifier(old), old != new, body.contains(old) else {
            return SwiftRenameResult(body: body, replacements: 0)
        }
        guard isIdentifier(new) else { throw SwiftRenameError.invalidIdentifier(newName) }
        var lexer = Lexer(Array(body.unicodeScalars))
        lexer.run()
        var renamer = Renamer(
            tokens: lexer.tokens,
            old: old,
            isDefinition: isDefinition,
            renameMembers: renameMemberAccesses
        )
        renamer.analyze()
        let edits = renamer.edits(newName: new)
        guard !edits.isEmpty else { return SwiftRenameResult(body: body, replacements: 0) }
        var out = String.UnicodeScalarView()
        var pos = 0
        let scalars = lexer.s
        for edit in edits.sorted(by: { $0.start < $1.start }) where edit.start >= pos {
            out.append(contentsOf: scalars[pos..<edit.start])
            out.append(contentsOf: edit.text.unicodeScalars)
            pos = edit.end
        }
        out.append(contentsOf: scalars[pos...])
        return SwiftRenameResult(body: String(out), replacements: edits.count)
    }

    /// Whether `name` is one plain Swift identifier token (`_` alone is not a name).
    static func isIdentifier(_ name: String) -> Bool {
        let scalars = Array(name.unicodeScalars)
        guard let first = scalars.first, name != "_", isIdentStart(first) else { return false }
        return scalars.dropFirst().allSatisfy(isIdentContinue)
    }

    static func unbacktick(_ name: String) -> String {
        if name.count >= 2, name.hasPrefix("`"), name.hasSuffix("`") {
            return String(name.dropFirst().dropLast())
        }
        return name
    }

    static func isIdentStart(_ c: Unicode.Scalar) -> Bool {
        if c == "_" { return true }
        if c.isASCII { return (c >= "a" && c <= "z") || (c >= "A" && c <= "Z") }
        return c.properties.isAlphabetic || c.properties.isEmojiPresentation
    }

    static func isIdentContinue(_ c: Unicode.Scalar) -> Bool {
        if isIdentStart(c) { return true }
        if c.isASCII { return c >= "0" && c <= "9" }
        switch c.properties.generalCategory {
        case .decimalNumber, .nonspacingMark, .spacingMark, .connectorPunctuation, .letterNumber:
            return true
        default:
            return c.properties.isEmoji
        }
    }

    // MARK: - Lexer

    enum Kind: Equatable {
        case ident, punct, newline, string, number, pound, attribute, other
    }

    struct Token {
        var kind: Kind
        /// Identifier / attribute / directive name (no backticks, `$`, `@`, `#`), or punct text.
        var text: String
        var start: Int
        var end: Int
        /// Scalar range of the replaceable name.
        var nameStart: Int
        var nameEnd: Int
        var backticked = false
        var dollar = false
        /// Inside `@objc(...)` & co: never renamed.
        var preserved = false

        func isPunct(_ p: String) -> Bool { kind == .punct && text == p }
        /// A (non-backticked) keyword-like identifier.
        func isWord(_ w: String) -> Bool { kind == .ident && !backticked && !dollar && text == w }
    }

    /// Compiler attributes whose argument list is not Swift code to rename.
    static let opaqueAttributes: Set<String> = [
        "objc", "available", "_silgen_name", "_cdecl", "_spi", "_specialize", "inline",
        "convention", "_effects", "_semantics", "_originallyDefinedIn", "_expose", "backDeployed",
        "_backDeploy", "_implements", "_dynamicReplacement", "_spi_available", "_objcRuntimeName",
        "_section", "_used", "_extern", "_alignment", "_documentation",
    ]

    struct Lexer {
        let s: [Unicode.Scalar]
        var i = 0
        var tokens: [Token] = []

        init(_ s: [Unicode.Scalar]) { self.s = s }

        func at(_ k: Int) -> Unicode.Scalar? { k < s.count && k >= 0 ? s[k] : nil }

        mutating func run() { code(stopAtParen: false) }

        mutating func emit(_ kind: Kind, _ text: String, _ start: Int, _ end: Int) {
            tokens.append(Token(kind: kind, text: text, start: start, end: end, nameStart: start, nameEnd: end))
        }

        /// Lex code until the end, or (in a string interpolation) the unmatched `)`, which is
        /// left unconsumed.
        mutating func code(stopAtParen: Bool) {
            var depth = 0
            while i < s.count {
                let c = s[i]
                switch c {
                case "\n":
                    emit(.newline, "\n", i, i + 1)
                    i += 1
                case " ", "\t", "\r", "\u{0B}", "\u{0C}", "\0":
                    i += 1
                case "/" where at(i + 1) == "/":
                    while i < s.count, s[i] != "\n" { i += 1 }
                case "/" where at(i + 1) == "*":
                    blockComment()
                case "\"":
                    string(hashes: 0)
                case "#":
                    pound()
                case "`":
                    backtick()
                case "$":
                    dollar()
                case "@":
                    attribute()
                case "(", "[", "{":
                    if c == "(" { depth += 1 }
                    emit(.punct, String(c), i, i + 1)
                    i += 1
                case ")", "]", "}":
                    if c == ")" {
                        if stopAtParen, depth == 0 { return }
                        depth -= 1
                    }
                    emit(.punct, String(c), i, i + 1)
                    i += 1
                default:
                    if SwiftRename.isIdentStart(c) {
                        identifier()
                    } else if c.isASCII, c >= "0", c <= "9" {
                        number()
                    } else {
                        punct()
                    }
                }
            }
        }

        mutating func blockComment() {
            var depth = 0
            while i < s.count {
                if s[i] == "/", at(i + 1) == "*" {
                    depth += 1
                    i += 2
                } else if s[i] == "*", at(i + 1) == "/" {
                    depth -= 1
                    i += 2
                    if depth == 0 { return }
                } else {
                    i += 1
                }
            }
        }

        mutating func identifier() {
            let start = i
            while i < s.count, SwiftRename.isIdentContinue(s[i]) { i += 1 }
            emit(.ident, String(String.UnicodeScalarView(s[start..<i])), start, i)
        }

        mutating func number() {
            let start = i
            while i < s.count {
                let c = s[i]
                if SwiftRename.isIdentContinue(c) {
                    i += 1
                } else if c == ".", let n = at(i + 1), n.isASCII, n >= "0", n <= "9" {
                    i += 1
                } else if c == "+" || c == "-", let p = at(i - 1), "eEpP".unicodeScalars.contains(p),
                          let n = at(i + 1), n.isASCII, n >= "0", n <= "9" {
                    i += 1
                } else {
                    break
                }
            }
            emit(.number, String(String.UnicodeScalarView(s[start..<i])), start, i)
        }

        mutating func punct() {
            let start = i
            let c = s[i]
            if c == "-", at(i + 1) == ">" {
                i += 2
            } else if c == ".", at(i + 1) == ".", at(i + 2) == "." || at(i + 2) == "<" {
                i += 3
            } else {
                i += 1
            }
            emit(.punct, String(String.UnicodeScalarView(s[start..<i])), start, i)
        }

        mutating func backtick() {
            let start = i
            var j = i + 1
            while j < s.count, s[j] != "`", s[j] != "\n" { j += 1 }
            guard j < s.count, s[j] == "`", j > i + 1 else {
                emit(.punct, "`", i, i + 1)
                i += 1
                return
            }
            var tok = Token(
                kind: .ident,
                text: String(String.UnicodeScalarView(s[(start + 1)..<j])),
                start: start,
                end: j + 1,
                nameStart: start + 1,
                nameEnd: j
            )
            tok.backticked = true
            tokens.append(tok)
            i = j + 1
        }

        mutating func dollar() {
            let start = i
            guard let n = at(i + 1), SwiftRename.isIdentStart(n) else {
                // `$0`, `$1`: anonymous closure parameters.
                i += 1
                while i < s.count, SwiftRename.isIdentContinue(s[i]) { i += 1 }
                emit(.other, String(String.UnicodeScalarView(s[start..<i])), start, i)
                return
            }
            i += 1
            while i < s.count, SwiftRename.isIdentContinue(s[i]) { i += 1 }
            var tok = Token(
                kind: .ident,
                text: String(String.UnicodeScalarView(s[(start + 1)..<i])),
                start: start,
                end: i,
                nameStart: start + 1,
                nameEnd: i
            )
            tok.dollar = true
            tokens.append(tok)
        }

        mutating func attribute() {
            let start = i
            guard let n = at(i + 1), SwiftRename.isIdentStart(n) else {
                emit(.punct, "@", i, i + 1)
                i += 1
                return
            }
            i += 1
            let nameStart = i
            while i < s.count, SwiftRename.isIdentContinue(s[i]) { i += 1 }
            let name = String(String.UnicodeScalarView(s[nameStart..<i]))
            tokens.append(Token(kind: .attribute, text: name, start: start, end: i, nameStart: nameStart, nameEnd: i))
            guard SwiftRename.opaqueAttributes.contains(name), at(i) == "(" else { return }
            let first = tokens.count
            emit(.punct, "(", i, i + 1)
            i += 1
            code(stopAtParen: true)
            if at(i) == ")" {
                emit(.punct, ")", i, i + 1)
                i += 1
            }
            for k in first..<tokens.count { tokens[k].preserved = true }
        }

        mutating func pound() {
            let start = i
            var hashes = 0
            while at(i + hashes) == "#" { hashes += 1 }
            let after = at(i + hashes)
            if after == "\"" {
                i += hashes
                string(hashes: hashes)
                return
            }
            if after == "/" {
                // Extended regex literal `#/.../#`: opaque up to `/` + the same number of `#`.
                i += hashes + 1
                while i < s.count {
                    if s[i] == "/", (0..<hashes).allSatisfy({ at(i + 1 + $0) == "#" }) {
                        i += 1 + hashes
                        break
                    }
                    i += 1
                }
                emit(.string, "regex", start, i)
                return
            }
            guard hashes == 1, let n = after, SwiftRename.isIdentStart(n) else {
                emit(.punct, "#", i, i + 1)
                i += 1
                return
            }
            i += 1
            let nameStart = i
            while i < s.count, SwiftRename.isIdentContinue(s[i]) { i += 1 }
            let name = String(String.UnicodeScalarView(s[nameStart..<i]))
            tokens.append(Token(kind: .pound, text: name, start: start, end: i, nameStart: nameStart, nameEnd: i))
            if name == "if" || name == "elseif" {
                // Compilation condition: flags, `os(...)`, `canImport(...)` are not Swift names.
                while i < s.count, s[i] != "\n" {
                    if s[i] == "/", at(i + 1) == "*" { blockComment() } else { i += 1 }
                }
            }
        }

        /// `i` is at the opening `"` (any `#` prefix already consumed).
        mutating func string(hashes: Int) {
            let start = i - hashes
            let multiline = at(i + 1) == "\"" && at(i + 2) == "\""
            let quotes = multiline ? 3 : 1
            emit(.string, "\"", start, i + quotes)
            i += quotes
            while i < s.count {
                let c = s[i]
                if c == "\\", (0..<hashes).allSatisfy({ at(i + 1 + $0) == "#" }) {
                    let j = i + 1 + hashes
                    if at(j) == "(" {
                        emit(.punct, "(", j, j + 1)
                        i = j + 1
                        code(stopAtParen: true)
                        if at(i) == ")" {
                            emit(.punct, ")", i, i + 1)
                            i += 1
                        }
                    } else {
                        i = min(j + 1, s.count)
                    }
                    continue
                }
                if c == "\"" {
                    let closesQuotes = (0..<quotes).allSatisfy { at(i + $0) == "\"" }
                    let closesHashes = (0..<hashes).allSatisfy { at(i + quotes + $0) == "#" }
                    if closesQuotes, closesHashes {
                        i += quotes + hashes
                        return
                    }
                }
                if c == "\n", !multiline { return }
                i += 1
            }
        }
    }

    // MARK: - Scope analysis

    struct Edit {
        var start: Int
        var end: Int
        var text: String
    }

    struct Renamer {
        let t: [Token]
        let old: String
        let isDefinition: Bool
        let renameMembers: Bool

        /// Matching closer for every `(`, `[`, `{` (or `t.count` when unbalanced).
        var match: [Int: Int] = [:]
        /// Innermost enclosing bracket token index (any kind), -1 at top level.
        var enclosing: [Int] = []
        /// Innermost enclosing `{` token index, -1 at top level.
        var enclosingBrace: [Int] = []
        /// Number of open brackets of any kind around each token.
        var level: [Int] = []
        /// Number of open `{` around each token.
        var braceDepth: [Int] = []

        var typeBodies: Set<Int> = []
        var funcBodies: Set<Int> = []
        var protected: Set<Int> = []
        var forced: Set<Int> = []
        var shadows: [(lo: Int, hi: Int)] = []

        struct Context {
            enum Kind { case ifWhile, guardStmt, forIn, catchClause, switchCase }
            var kind: Kind
            var level: Int
            var braceDepth: Int
            /// Binding token indices waiting for the clause end; `start` overrides the range start.
            var pending: [(binding: Int, start: Int?)] = []
        }

        var contexts: [Context] = []

        init(tokens: [Token], old: String, isDefinition: Bool, renameMembers: Bool) {
            t = tokens
            self.old = old
            self.isDefinition = isDefinition
            self.renameMembers = renameMembers
            buildStructure()
        }

        static let declKeywords: Set<String> = [
            "func", "var", "let", "init", "deinit", "subscript", "case", "struct", "class", "enum",
            "protocol", "actor", "extension", "typealias", "associatedtype", "macro", "import",
        ]

        static let statementKeywords: Set<String> = [
            "let", "var", "if", "guard", "for", "while", "return", "switch", "case", "func",
            "class", "struct", "enum", "default", "do", "try", "await", "throw", "repeat", "break",
            "continue", "defer", "import", "else", "protocol", "extension", "typealias",
        ]

        // MARK: structure

        mutating func buildStructure() {
            var stack: [Int] = []
            enclosing = Array(repeating: -1, count: t.count)
            enclosingBrace = Array(repeating: -1, count: t.count)
            level = Array(repeating: 0, count: t.count)
            braceDepth = Array(repeating: 0, count: t.count)
            for (k, tok) in t.enumerated() {
                let closer = tok.kind == .punct && (tok.text == ")" || tok.text == "]" || tok.text == "}")
                if closer {
                    let open = tok.text == ")" ? "(" : tok.text == "]" ? "[" : "{"
                    if let idx = stack.lastIndex(where: { t[$0].text == open }) {
                        for o in stack[idx...] { match[o] = k }
                        stack.removeSubrange(idx...)
                    }
                }
                enclosing[k] = stack.last ?? -1
                enclosingBrace[k] = stack.last(where: { t[$0].text == "{" }) ?? -1
                level[k] = stack.count
                braceDepth[k] = stack.reduce(0) { t[$1].text == "{" ? $0 + 1 : $0 }
                if tok.kind == .punct, tok.text == "(" || tok.text == "[" || tok.text == "{" {
                    stack.append(k)
                }
            }
            for o in stack { match[o] = t.count }
        }

        func closer(of open: Int) -> Int { match[open] ?? t.count }

        /// Last token index of the block enclosing `k` (whole body at top level).
        func blockEnd(_ k: Int) -> Int {
            let open = enclosingBrace[k]
            return open < 0 ? t.count - 1 : closer(of: open)
        }

        func blockStart(_ k: Int) -> Int {
            enclosingBrace[k] < 0 ? 0 : enclosingBrace[k]
        }

        func prevSig(_ k: Int) -> Int? {
            var j = k - 1
            while j >= 0 {
                if t[j].kind != .newline { return j }
                j -= 1
            }
            return nil
        }

        func nextSig(_ k: Int) -> Int? {
            var j = k + 1
            while j < t.count {
                if t[j].kind != .newline { return j }
                j += 1
            }
            return nil
        }

        func isOpener(_ k: Int) -> Bool {
            t[k].kind == .punct && (t[k].text == "(" || t[k].text == "[" || t[k].text == "{")
        }

        func isCloser(_ k: Int) -> Bool {
            t[k].kind == .punct && (t[k].text == ")" || t[k].text == "]" || t[k].text == "}")
        }

        /// First token after `from` at the same bracket level as `from` that satisfies `stop`,
        /// skipping balanced groups; `nil` at an unmatched closer or the end.
        func scan(from: Int, _ stop: (Int) -> Bool) -> Int? {
            var j = from + 1
            while j < t.count {
                if stop(j) { return j }
                if isOpener(j) {
                    j = closer(of: j) + 1
                    continue
                }
                if isCloser(j) { return nil }
                j += 1
            }
            return nil
        }

        /// End (exclusive bound token) of the statement containing `from`: the first `;`,
        /// unmatched closer, or newline that does not continue the expression.
        func statementEnd(from: Int) -> Int {
            var j = from + 1
            while j < t.count {
                let tok = t[j]
                if isOpener(j) {
                    j = closer(of: j) + 1
                    continue
                }
                if isCloser(j) || tok.isPunct(";") { return j }
                if tok.kind == .newline, !continues(at: j) { return j }
                j += 1
            }
            return t.count
        }

        static let continuationAfter: Set<String> = [
            ",", "=", ".", ":", "->", "+", "-", "*", "/", "%", "&", "|", "^", "<", "(", "[",
        ]
        static let continuationBefore: Set<String> = [
            ".", "=", "?", ":", "&", "|", "+", "*", "/", "%", "^", "->", "!", "<", ">",
        ]

        func continues(at newline: Int) -> Bool {
            if let p = prevSig(newline), t[p].kind == .punct, Self.continuationAfter.contains(t[p].text) {
                return true
            }
            guard let n = nextSig(newline) else { return false }
            if t[n].kind == .punct, Self.continuationBefore.contains(t[n].text) { return true }
            return ["else", "where", "as", "is", "in"].contains { t[n].isWord($0) }
        }

        func isOld(_ k: Int) -> Bool {
            t[k].kind == .ident && t[k].text == old && !t[k].dollar
        }

        mutating func shadow(_ binding: Int, from lo: Int, to hi: Int) {
            protected.insert(binding)
            if lo <= hi { shadows.append((lo, hi)) }
        }

        /// A declaration name `k` (`func oldName`, `struct oldName`, a type member ...): the
        /// renamed declaration itself at the top of a definition body, otherwise a hoisted
        /// declaration shadowing its whole enclosing block.
        mutating func declName(_ k: Int) {
            guard isOld(k) else { return }
            if braceDepth[k] == 0, isDefinition {
                forced.insert(k)
            } else {
                shadow(k, from: blockStart(k), to: blockEnd(k))
            }
        }

        // MARK: pass 1

        mutating func analyze() {
            var k = 0
            while k < t.count {
                let tok = t[k]
                if tok.kind == .punct {
                    punct(k)
                } else if tok.kind == .ident, !tok.backticked, !tok.dollar, !tok.preserved {
                    let afterDot = prevSig(k).map { t[$0].isPunct(".") } ?? false
                    if !afterDot { keyword(k) }
                }
                k += 1
            }
        }

        mutating func punct(_ k: Int) {
            switch t[k].text {
            case "{":
                closeContexts(at: k)
                if !typeBodies.contains(k), !funcBodies.contains(k) { closure(k) }
            case "}":
                contexts.removeAll { $0.braceDepth > braceDepth[k] }
            case ":":
                if let ctx = contexts.last, ctx.kind == .switchCase, ctx.level == level[k],
                   ctx.braceDepth == braceDepth[k] {
                    contexts.removeLast()
                    let end = scan(from: k) { j in
                        t[j].isWord("case") || t[j].isWord("default") || t[j].kind == .pound
                    }.map { $0 - 1 } ?? blockEnd(k)
                    for p in ctx.pending { shadow(p.binding, from: k, to: end) }
                }
            default:
                break
            }
        }

        /// `{` ending an `if` / `while` / `for` / `catch` clause (its body) or a `guard`'s `else`.
        mutating func closeContexts(at k: Int) {
            guard let ctx = contexts.last, ctx.kind != .switchCase, ctx.level == level[k],
                  ctx.braceDepth == braceDepth[k]
            else { return }
            contexts.removeLast()
            let end = ctx.kind == .guardStmt ? blockEnd(k) : closer(of: k)
            for p in ctx.pending { shadow(p.binding, from: p.start ?? k, to: end) }
        }

        mutating func keyword(_ k: Int) {
            switch t[k].text {
            case "func", "init", "subscript":
                function(k)
            case "struct", "class", "enum", "actor", "protocol", "extension":
                typeDecl(k)
            case "typealias", "associatedtype", "macro", "precedencegroup":
                if let n = nextSig(k) { declName(n) }
            case "let", "var":
                binding(k)
            case "case":
                caseKeyword(k)
            case "if", "while":
                contexts.append(Context(kind: .ifWhile, level: level[k], braceDepth: braceDepth[k]))
            case "guard":
                contexts.append(Context(kind: .guardStmt, level: level[k], braceDepth: braceDepth[k]))
            case "catch":
                contexts.append(Context(kind: .catchClause, level: level[k], braceDepth: braceDepth[k]))
            case "for":
                forIn(k)
            default:
                break
            }
        }

        mutating func typeDecl(_ k: Int) {
            guard let n = nextSig(k), t[n].kind == .ident else { return }
            if t[k].text != "extension" {
                // `class func`, `class var`, `actor.x`, ...: not a type declaration.
                guard let after = nextSig(n),
                      t[after].isPunct("{") || t[after].isPunct(":") || t[after].isPunct("<")
                      || t[after].isWord("where")
                else { return }
                if Self.declKeywords.contains(t[n].text), !t[n].backticked { return }
            }
            if let body = scan(from: k, { t[$0].isPunct("{") || t[$0].isPunct(";") }), t[body].isPunct("{") {
                typeBodies.insert(body)
            }
            if t[k].text != "extension" { declName(n) }
        }

        mutating func function(_ k: Int) {
            guard var j = nextSig(k) else { return }
            if t[k].text == "func" {
                if t[j].kind == .ident {
                    declName(j)
                    guard let n = nextSig(j) else { return }
                    j = n
                } else {
                    // Operator function `func ==(...)`: skip the operator characters.
                    while t[j].kind == .punct, !t[j].isPunct("(") {
                        guard let n = nextSig(j) else { return }
                        j = n
                    }
                }
            } else {
                while t[j].isPunct("?") || t[j].isPunct("!") {
                    guard let n = nextSig(j) else { return }
                    j = n
                }
            }
            if t[j].isPunct("<") {
                // Generic parameter clause.
                var depth = 0
                var g = j
                while g < t.count, !t[g].isPunct("{") {
                    if t[g].isPunct("<") { depth += 1 }
                    if t[g].isPunct(">") {
                        depth -= 1
                        if depth == 0 { break }
                    }
                    g += 1
                }
                guard g < t.count, let n = nextSig(g) else { return }
                j = n
            }
            guard t[j].isPunct("(") else { return }
            let open = j
            let close = closer(of: open)
            let params = parameters(open: open, close: close)
            guard close < t.count else { return }
            let body = scan(from: close) { m in
                if t[m].isPunct("{") || t[m].isPunct(";") { return true }
                if t[m].kind == .attribute, m > 0, t[m - 1].kind == .newline { return true }
                return t[m].kind == .ident && !t[m].backticked && Self.declKeywords.contains(t[m].text)
            }
            guard let b = body, t[b].isPunct("{") else {
                for p in params { protected.insert(p) }
                return
            }
            funcBodies.insert(b)
            for p in params { shadow(p, from: b, to: closer(of: b)) }
        }

        /// One parameter's leading names: `label name` (the label is protected, `name` binds) or a
        /// lone `name` (label and binding at once; for subscripts the binding only).
        mutating func parameterNames(_ names: [Int]) -> [Int] {
            if names.count >= 2 {
                if isOld(names[0]) { protected.insert(names[0]) }
                return isOld(names[1]) ? [names[1]] : []
            }
            if let only = names.first, isOld(only) { return [only] }
            return []
        }

        /// Parameter clause `(` ... `)`: protects external labels and returns the internal-name
        /// tokens equal to `old` (bindings shadowing the function body).
        mutating func parameters(open: Int, close: Int) -> [Int] {
            var out: [Int] = []
            var names: [Int] = []
            var sawColon = false
            var angle = 0
            var j = open + 1
            let end = min(close, t.count)
            while j < end {
                let tok = t[j]
                if isOpener(j) {
                    j = closer(of: j) + 1
                    continue
                }
                if tok.isPunct(",") && angle == 0 {
                    if !sawColon { out += parameterNames(names) }
                    names = []
                    sawColon = false
                } else if tok.isPunct(":") && !sawColon {
                    out += parameterNames(names)
                    sawColon = true
                } else if sawColon {
                    if tok.isPunct("<") { angle += 1 }
                    if tok.isPunct(">") { angle = max(0, angle - 1) }
                } else if tok.kind == .ident, names.count < 2 {
                    names.append(j)
                }
                j += 1
            }
            if !sawColon { out += parameterNames(names) }
            return out
        }

        /// `let` / `var` binding pattern starting after keyword `k`.
        mutating func binding(_ k: Int) {
            let names = patternBindings(after: k)
            let ctx = contexts.indices.last.flatMap { idx -> Int? in
                let c = contexts[idx]
                return c.braceDepth == braceDepth[k] && c.level <= level[k] ? idx : nil
            }
            for b in names where isOld(b) {
                if let idx = ctx {
                    let c = contexts[idx]
                    switch c.kind {
                    case .ifWhile, .guardStmt:
                        // Shorthand `if let oldName {` unwraps the renamed symbol itself.
                        if prevSig(b) == k, let n = nextSig(b),
                           t[n].isPunct("{") || t[n].isPunct(",") || t[n].isWord("else")
                        {
                            continue
                        }
                        let start = scan(from: b) { m in
                            t[m].isPunct(",") || t[m].isPunct("{") || t[m].isWord("else")
                        }
                        contexts[idx].pending.append((b, start))
                    case .forIn, .catchClause, .switchCase:
                        contexts[idx].pending.append((b, nil))
                    }
                    continue
                }
                let open = enclosingBrace[k]
                if open < 0 || typeBodies.contains(open) {
                    declName(b)
                } else {
                    shadow(b, from: statementEnd(from: b), to: blockEnd(b))
                }
            }
        }

        /// Identifiers bound by the pattern after `let` / `var` / `for` at `k`.
        func patternBindings(after k: Int) -> [Int] {
            guard var j = nextSig(k) else { return [] }
            if t[j].isWord("case") || t[j].isWord("let") || t[j].isWord("var") {
                guard let n = nextSig(j) else { return [] }
                j = n
            }
            if t[j].kind == .ident, !t[j].isWord("_") {
                if let n = nextSig(j), t[n].isPunct("(") {
                    return tupleBindings(open: n)
                }
                return [j]
            }
            if t[j].isPunct(".") {
                // `case let .some(x)`: enum case pattern.
                guard let name = nextSig(j), let n = nextSig(name), t[n].isPunct("(") else { return [] }
                return tupleBindings(open: n)
            }
            if t[j].isPunct("(") { return tupleBindings(open: j) }
            return []
        }

        func tupleBindings(open: Int) -> [Int] {
            var out: [Int] = []
            let close = closer(of: open)
            var j = open + 1
            while j < min(close, t.count) {
                if t[j].kind == .ident, !t[j].isWord("_"), !t[j].isWord("let"), !t[j].isWord("var"),
                   let p = prevSig(j), let n = nextSig(j),
                   t[p].isPunct("(") || t[p].isPunct(",") || t[p].isPunct(":") || t[p].isWord("let")
                   || t[p].isWord("var"),
                   t[n].isPunct(",") || t[n].isPunct(")")
                {
                    out.append(j)
                }
                j += 1
            }
            return out
        }

        mutating func caseKeyword(_ k: Int) {
            let open = enclosingBrace[k]
            if open < 0 || typeBodies.contains(open) {
                // Enum case declaration: `case a, oldName(Int), c = 3`.
                let end = statementEnd(from: k)
                if let n = nextSig(k), n < end { declName(n) }
                var j = k + 1
                while j < end {
                    if isOpener(j) {
                        j = closer(of: j) + 1
                        continue
                    }
                    if t[j].isPunct(","), let n = nextSig(j), n < end { declName(n) }
                    j += 1
                }
                return
            }
            if let ctx = contexts.last, ctx.braceDepth == braceDepth[k], ctx.level <= level[k],
               ctx.kind != .switchCase
            {
                return // `if case`, `for case`, `guard case`, `catch` patterns.
            }
            contexts.append(Context(kind: .switchCase, level: level[k], braceDepth: braceDepth[k]))
        }

        mutating func forIn(_ k: Int) {
            var ctx = Context(kind: .forIn, level: level[k], braceDepth: braceDepth[k])
            if let inTok = scan(from: k, { t[$0].isWord("in") || t[$0].isPunct("{") }), t[inTok].isWord("in") {
                var j = k + 1
                while j < inTok {
                    if t[j].kind == .ident, isOld(j), let p = prevSig(j), let n = nextSig(j),
                       t[p].isWord("for") || t[p].isPunct("(") || t[p].isPunct(",") || t[p].isWord("case")
                       || t[p].isWord("let") || t[p].isWord("var"),
                       t[n].isWord("in") || t[n].isPunct(",") || t[n].isPunct(")") || t[n].isPunct(":")
                    {
                        ctx.pending.append((j, nil))
                    }
                    j += 1
                }
            }
            contexts.append(ctx)
        }

        static let signatureWords: Set<String> = [
            "_", "weak", "unowned", "safe", "unsafe", "inout", "async", "throws", "rethrows", "some",
            "any", "self", "Self", "consuming", "borrowing", "sending", "isolated",
        ]

        /// Closure signature `{ [capture] (params) -> T in`: bindings shadow the closure body.
        mutating func closure(_ open: Int) {
            let close = closer(of: open)
            var j = open + 1
            var inTok: Int?
            while j < min(close, t.count) {
                let tok = t[j]
                if tok.isWord("in") {
                    inTok = j
                    break
                }
                switch tok.kind {
                case .newline, .attribute, .number:
                    break
                case .ident:
                    if !tok.backticked, Self.statementKeywords.contains(tok.text) { return }
                case .punct:
                    if tok.text == "(" || tok.text == "[" {
                        j = closer(of: j) + 1
                        continue
                    }
                    let allowed: Set<String> = [",", ":", "->", ".", "<", ">", "?", "!", "&", "...", "="]
                    if !allowed.contains(tok.text) { return }
                default:
                    return
                }
                j += 1
            }
            guard let inIdx = inTok else { return }
            var names: [Int] = []
            var p = open + 1
            while p < inIdx, t[p].kind == .newline { p += 1 }
            if p < inIdx, t[p].isPunct("[") {
                // Capture list: `x = expr` binds `x`; a bare `x` / `weak x` captures the outer x.
                let end = closer(of: p)
                var segment: [Int] = []
                var q = p + 1
                while q <= end, q < t.count {
                    if q == end || (t[q].isPunct(",") && level[q] == level[p] + 1) {
                        if let eq = segment.firstIndex(where: { t[$0].isPunct("=") }), eq > 0 {
                            let name = segment[eq - 1]
                            if t[name].kind == .ident { names.append(name) }
                        }
                        segment = []
                    } else if t[q].kind != .newline {
                        segment.append(q)
                    }
                    q += 1
                }
                p = end + 1
                while p < inIdx, t[p].kind == .newline { p += 1 }
            }
            if p < inIdx, t[p].isPunct("(") {
                let end = closer(of: p)
                var expectName = true
                var q = p + 1
                while q < min(end, inIdx) {
                    if level[q] == level[p] + 1 {
                        if t[q].isPunct(",") {
                            expectName = true
                        } else if expectName, t[q].kind == .ident {
                            names.append(q)
                            expectName = false
                        } else if t[q].kind != .newline, t[q].kind != .attribute {
                            expectName = false
                        }
                    }
                    q += 1
                }
            } else {
                var q = p
                while q < inIdx {
                    if t[q].kind == .ident, let n = nextSig(q), t[n].isPunct(",") || n == inIdx {
                        names.append(q)
                    }
                    q += 1
                }
            }
            for n in names where isOld(n) {
                shadow(n, from: inIdx, to: close)
            }
        }

        // MARK: pass 2

        func shadowed(_ k: Int) -> Bool {
            shadows.contains { $0.lo <= k && k <= $0.hi }
        }

        func edits(newName: String) -> [Edit] {
            var out: [Edit] = []
            let needsTicks = SwiftRename.reservedWords.contains(newName)
            for (k, tok) in t.enumerated() where tok.text == old && !tok.preserved {
                switch tok.kind {
                case .attribute, .pound:
                    out.append(Edit(start: tok.nameStart, end: tok.nameEnd, text: newName))
                    continue
                case .ident:
                    break
                default:
                    continue
                }
                let prev = prevSig(k)
                let afterDot = prev.map { t[$0].isPunct(".") } ?? false
                var rename: Bool
                if forced.contains(k) {
                    rename = true
                } else if protected.contains(k) {
                    rename = false
                } else if afterDot {
                    rename = renameMembers
                } else if tok.dollar {
                    // `$name` projects a property wrapper: a stored property, not a shadowing local.
                    rename = true
                } else if isLabel(k, prev: prev) {
                    rename = false
                } else {
                    rename = !shadowed(k)
                }
                guard rename else { continue }
                let ticks = needsTicks && !tok.backticked && !tok.dollar && !afterDot
                out.append(Edit(start: tok.nameStart, end: tok.nameEnd, text: ticks ? "`\(newName)`" : newName))
            }
            return out
        }

        /// Argument / tuple / compound-name label (`f(oldName: 1)`, `foo(_:oldName:)`) or a
        /// statement label (`oldName: for`, `break oldName`).
        func isLabel(_ k: Int, prev: Int?) -> Bool {
            if let p = prev, t[p].isWord("break") || t[p].isWord("continue") { return true }
            guard let n = nextSig(k), t[n].isPunct(":") else { return false }
            if let p = prev {
                let open = enclosing[k]
                if open >= 0, t[open].isPunct("("),
                   t[p].isPunct("(") || t[p].isPunct(",") || t[p].isPunct(":")
                {
                    return true
                }
            }
            guard let after = nextSig(n),
                  ["for", "while", "repeat", "do", "if", "switch"].contains(where: { t[after].isWord($0) })
            else { return false }
            // Statement label: first token of its statement.
            guard let p = prev else { return true }
            return t[p].isPunct("{") || t[p].isPunct("}") || t[p].isPunct(";") || p < k - 1

        }
    }
}
