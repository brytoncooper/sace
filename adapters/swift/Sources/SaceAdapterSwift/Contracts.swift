// `Contracts.swift`: canonical public face (`Contract.surface`) of one Swift declaration and the
// compatibility lattice between two such faces (`classify_compat`).
//
// The surface is the declaration header re-rendered from tokens, never the implementation:
//
//   * comments, doc comments, whitespace and `#if` directive lines are dropped;
//   * function / initializer / subscript / accessor / type bodies are dropped, so body-only edits
//     keep `contract_hash` byte-identical and untouched callers are not re-checked;
//   * access control is always explicit (`internal` when omitted) and `private(set)`-style setter
//     access is kept; modifiers and attributes are sorted; implementation-only attributes
//     (`@inline`, `@_optimize`, `@_semantics`, `@_effects`, `@_specialize`) are dropped;
//   * parameters keep the EXTERNAL argument label (part of the call site), never the internal
//     name: `f(x: Int)`, `f(x y: Int)` and `f(x _: Int)` all render `f(x: Int)`; subscripts and
//     enum payloads follow their own label rules; default values render as `= _` (presence only);
//   * inline generic constraints move into the `where` clause (`<T: P>` == `<T> where T: P`) and
//     `where` requirements are sorted; conformances after the first (superclass / raw type) are
//     sorted;
//   * effects: `async` / `reasync`, `throws` / `throws(E)` / `rethrows` (`throws(any Error)` is
//     `throws`, `throws(Never)` is non-throwing); `-> Void` / `-> ()` are dropped;
//   * stored properties render their type (literal initializers infer `Int` / `Double` /
//     `String` / `Bool`) and `= _` when initialized; computed properties and subscripts render
//     their accessor set (`{ get }`, `{ get set }`, `{ get async throws }`, `nonmutating set`).
//
// The renderer is idempotent (`canonicalSurface(canonicalSurface(x)) == canonicalSurface(x)`),
// so `classifyCompat` re-parses the stored surfaces with the same parser.
//
// Compatibility is judged from use sites (callers, conformance users, pattern matches):
// `identical` (same surface), `compatible` (widened access, added defaulted trailing parameters,
// dropped `async` / `throws`, added conformances, get-only -> settable, relaxed `where`, ...), or
// `breaking` (anything else, including anything this file cannot parse).
//
// Hand-written lexer, Foundation only: identical behavior in the swift-syntax and
// `SACE_SWIFT_ZERO_DEP` builds.

import Foundation

// MARK: - Service

struct Contracts: ContractsService {
    init() {}

    /// Canonical contract of one declaration body, hashed like `sace_model::Contract::new`.
    func contract(forBody body: String) throws -> Contract {
        let tokens = CTLexer.tokenize(body)
        guard !tokens.isEmpty else {
            throw AdapterError.failed("contract: body contains no Swift declaration")
        }
        return Contract.make(surface: CTSignature.parse(tokens).render())
    }

    /// `classify_compat`. Contracts of another language are `.unknown`.
    func classifyCompat(old: Contract, new: Contract) -> CompatClass {
        guard old.language == SaceSwift.language, new.language == SaceSwift.language else {
            return old.language == new.language && old.surface == new.surface ? .identical : .unknown
        }
        return Contracts.classifySurfaces(old: old.surface, new: new.surface)
    }

    /// Canonical surface text of one declaration (no hashing).
    static func canonicalSurface(_ declaration: String) -> String {
        CTSignature.parse(CTLexer.tokenize(declaration)).render()
    }

    /// Effective access level of one declaration (`open` ... `private`; `internal` when omitted),
    /// e.g. for `SymbolVersion.visibility`.
    static func accessLevel(ofDeclaration declaration: String) -> String {
        CTSignature.parse(CTLexer.tokenize(declaration)).access
    }

    /// `classify_compat` on two Swift surfaces (or raw declarations: both are canonicalized).
    static func classifySurfaces(old: String, new: String) -> CompatClass {
        let o = CTSignature.parse(CTLexer.tokenize(old))
        let n = CTSignature.parse(CTLexer.tokenize(new))
        if o.render() == n.render() { return .identical }
        return CTCompat.classify(old: o, new: n)
    }
}

// MARK: - Tokens

fileprivate struct CTToken {
    enum Kind: Equatable {
        case word, attribute, pound, string, number
        case open, close, comma, colon, semicolon, dot, backslash, op, other
    }

    var kind: Kind
    var text: String
    var spaceBefore: Bool
    var newlineBefore: Bool
    /// `<` / `>` used as generic brackets (`kind` is then `.open` / `.close`).
    var angle = false

    func isOp(_ s: String) -> Bool { kind == .op && text == s }
    func isWord(_ s: String) -> Bool { kind == .word && text == s }
    func isOpen(_ s: String) -> Bool { kind == .open && text == s }
}

fileprivate struct CTLexer {
    static let opChars: Set<Unicode.Scalar> = Set("/=-+!*%<>&|^~?".unicodeScalars)
    /// Words that stay backtick-escaped when written as `` `word` `` (labels such as `` `in` ``).
    static let reserved: Set<String> = [
        "associatedtype", "class", "deinit", "enum", "extension", "fileprivate", "func", "import",
        "init", "inout", "internal", "let", "open", "operator", "private", "precedencegroup",
        "protocol", "public", "rethrows", "static", "struct", "subscript", "typealias", "var",
        "break", "case", "catch", "continue", "default", "defer", "do", "else", "fallthrough",
        "for", "guard", "if", "in", "repeat", "return", "throw", "switch", "where", "while", "Any",
        "as", "false", "is", "nil", "self", "Self", "super", "throws", "true", "try", "_",
    ]

    let s: [Unicode.Scalar]
    var i = 0
    var tokens: [CTToken] = []
    var space = true
    var newline = true

    static func tokenize(_ source: String) -> [CTToken] {
        var lexer = CTLexer(s: Array(source.unicodeScalars))
        lexer.run()
        return markAngles(lexer.tokens)
    }

    private func text(_ a: Int, _ b: Int) -> String {
        String(String.UnicodeScalarView(s[a..<min(b, s.count)]))
    }

    private func at(_ k: Int) -> Unicode.Scalar? { k < s.count ? s[k] : nil }

    private static func isIdentStart(_ c: Unicode.Scalar) -> Bool {
        (c >= "a" && c <= "z") || (c >= "A" && c <= "Z") || c == "_" || c == "$" || c.value >= 0x80
    }

    private static func isIdentContinue(_ c: Unicode.Scalar) -> Bool {
        isIdentStart(c) || (c >= "0" && c <= "9")
    }

    private static func isDigit(_ c: Unicode.Scalar) -> Bool { c >= "0" && c <= "9" }

    private mutating func push(_ kind: CTToken.Kind, _ text: String) {
        tokens.append(CTToken(kind: kind, text: text, spaceBefore: space, newlineBefore: newline))
        space = false
        newline = false
    }

    private mutating func run() {
        while i < s.count {
            let c = s[i]
            if c == " " || c == "\t" || c == "\u{0B}" || c == "\u{0C}" || c == "\u{FEFF}" {
                space = true
                i += 1
                continue
            }
            if c == "\n" || c == "\r" {
                space = true
                newline = true
                i += 1
                continue
            }
            if c == "/" && at(i + 1) == "/" {
                while i < s.count && s[i] != "\n" && s[i] != "\r" { i += 1 }
                space = true
                continue
            }
            if c == "/" && at(i + 1) == "*" {
                skipBlockComment()
                space = true
                continue
            }
            if c == "\"" || (c == "#" && isRawStringStart(i)) {
                let start = i
                skipString()
                push(.string, text(start, i))
                continue
            }
            if c == "`" {
                var j = i + 1
                while j < s.count && s[j] != "`" && s[j] != "\n" { j += 1 }
                let inner = text(i + 1, j)
                i = min(j + 1, s.count)
                push(.word, CTLexer.reserved.contains(inner) ? "`\(inner)`" : inner)
                continue
            }
            if CTLexer.isIdentStart(c) {
                let start = i
                while i < s.count && CTLexer.isIdentContinue(s[i]) { i += 1 }
                push(.word, text(start, i))
                continue
            }
            if CTLexer.isDigit(c) {
                let start = i
                i += 1
                while i < s.count {
                    let d = s[i]
                    if CTLexer.isIdentContinue(d) {
                        i += 1
                    } else if d == ".", let e = at(i + 1), CTLexer.isDigit(e) {
                        i += 2
                    } else if (d == "+" || d == "-"), let p = at(i - 1),
                              p == "e" || p == "E" || p == "p" || p == "P" {
                        i += 1
                    } else {
                        break
                    }
                }
                push(.number, text(start, i))
                continue
            }
            if c == "@" || c == "#" {
                if let n = at(i + 1), CTLexer.isIdentStart(n) {
                    let start = i
                    i += 1
                    while i < s.count && CTLexer.isIdentContinue(s[i]) { i += 1 }
                    push(c == "@" ? .attribute : .pound, text(start, i))
                } else {
                    i += 1
                    push(.other, String(Character(c)))
                }
                continue
            }
            switch c {
            case "(", "[", "{":
                i += 1
                push(.open, String(Character(c)))
                continue
            case ")", "]", "}":
                i += 1
                push(.close, String(Character(c)))
                continue
            case ",":
                i += 1
                push(.comma, ",")
                continue
            case ":":
                i += 1
                push(.colon, ":")
                continue
            case ";":
                i += 1
                push(.semicolon, ";")
                continue
            case "\\":
                i += 1
                push(.backslash, "\\")
                continue
            case ".":
                if at(i + 1) == ".", at(i + 2) == "." {
                    i += 3
                    push(.op, "...")
                } else if at(i + 1) == ".", at(i + 2) == "<" {
                    i += 3
                    push(.op, "..<")
                } else {
                    i += 1
                    push(.dot, ".")
                }
                continue
            default:
                break
            }
            if CTLexer.opChars.contains(c) {
                // Operator runs are split into single characters (so `>>` can close two generic
                // lists and `?` / `!` stay postfix); `->` is rejoined. Rendering glues a run back.
                var j = i
                while j < s.count && CTLexer.opChars.contains(s[j]) { j += 1 }
                var k = i
                while k < j {
                    if s[k] == "-" && k + 1 < j && s[k + 1] == ">" {
                        push(.op, "->")
                        k += 2
                    } else {
                        push(.op, String(Character(s[k])))
                        k += 1
                    }
                }
                i = j
                continue
            }
            i += 1
            push(.other, String(Character(c)))
        }
    }

    private func isRawStringStart(_ k: Int) -> Bool {
        var j = k
        while j < s.count && s[j] == "#" { j += 1 }
        return j > k && j < s.count && s[j] == "\""
    }

    private mutating func skipBlockComment() {
        var depth = 0
        while i < s.count {
            if s[i] == "/" && at(i + 1) == "*" {
                depth += 1
                i += 2
            } else if s[i] == "*" && at(i + 1) == "/" {
                depth -= 1
                i += 2
                if depth == 0 { return }
            } else {
                i += 1
            }
        }
    }

    /// `"..."`, `"""..."""`, `#"..."#` (any number of `#`), with nested `\(...)` interpolation.
    private mutating func skipString() {
        var hashes = 0
        while i < s.count && s[i] == "#" {
            hashes += 1
            i += 1
        }
        let multiline = at(i) == "\"" && at(i + 1) == "\"" && at(i + 2) == "\""
        i += multiline ? 3 : 1
        while i < s.count {
            let c = s[i]
            if c == "\\" {
                var j = i + 1
                var h = 0
                while h < hashes && at(j) == "#" {
                    h += 1
                    j += 1
                }
                if h == hashes {
                    if at(j) == "(" {
                        i = j + 1
                        skipInterpolation()
                    } else {
                        i = j + 1
                    }
                    continue
                }
                i += 1
                continue
            }
            if c == "\"" {
                let quoteEnd = multiline ? i + 3 : i + 1
                let closes = !multiline || (at(i + 1) == "\"" && at(i + 2) == "\"")
                if closes {
                    var h = 0
                    while h < hashes && at(quoteEnd + h) == "#" { h += 1 }
                    if h == hashes {
                        i = quoteEnd + hashes
                        return
                    }
                }
                i += 1
                continue
            }
            if !multiline && (c == "\n" || c == "\r") { return }
            i += 1
        }
    }

    private mutating func skipInterpolation() {
        var depth = 1
        while i < s.count && depth > 0 {
            let c = s[i]
            if c == "\"" || (c == "#" && isRawStringStart(i)) {
                skipString()
                continue
            }
            if c == "(" { depth += 1 }
            if c == ")" { depth -= 1 }
            i += 1
        }
    }

    /// Re-kind `<` / `>` that delimit generic parameter / argument lists.
    private static func markAngles(_ input: [CTToken]) -> [CTToken] {
        var t = input
        var depth = 0
        for k in t.indices {
            if t[k].isOp("<") && k > 0 && opensGeneric(t, k) {
                t[k].kind = .open
                t[k].angle = true
                depth += 1
            } else if t[k].isOp(">") && depth > 0 {
                t[k].kind = .close
                t[k].angle = true
                depth -= 1
            } else if depth > 0 && (t[k].isOpen("{") || t[k].kind == .semicolon) {
                depth = 0 // an unbalanced `<` comparison never swallows a body
            }
        }
        return t
    }

    private static func opensGeneric(_ t: [CTToken], _ k: Int) -> Bool {
        let prev = t[k - 1]
        if !t[k].spaceBefore && prev.kind == .word { return true }
        // `static func == <T>(...)`: the generic list after an operator function name.
        if t[k].spaceBefore && prev.kind == .op {
            var j = k - 1
            while j > 0 && t[j - 1].kind == .op && !t[j].spaceBefore { j -= 1 }
            return j > 0 && t[j - 1].isWord("func")
        }
        return false
    }
}

// MARK: - Token helpers & canonical rendering

fileprivate enum CT {
    /// Index of the token closing the bracket opened at `k` (or `t.count` when unbalanced).
    static func matching(_ t: [CTToken], _ k: Int) -> Int {
        var depth = 0
        var j = k
        while j < t.count {
            if t[j].kind == .open { depth += 1 }
            if t[j].kind == .close {
                depth -= 1
                if depth == 0 { return j }
            }
            j += 1
        }
        return t.count
    }

    /// First index in `from..<to` at bracket depth 0 satisfying `stop` (or `to`).
    static func scan(_ t: [CTToken], from: Int, to: Int, stop: (CTToken) -> Bool) -> Int {
        var depth = 0
        var j = from
        while j < to {
            let tok = t[j]
            if depth == 0 && stop(tok) { return j }
            if tok.kind == .open { depth += 1 }
            if tok.kind == .close {
                depth -= 1
                if depth < 0 { return j }
            }
            j += 1
        }
        return to
    }

    /// Split `t` at depth-0 commas.
    static func splitCommas(_ t: [CTToken]) -> [[CTToken]] {
        var parts: [[CTToken]] = []
        var current: [CTToken] = []
        var depth = 0
        for tok in t {
            if tok.kind == .open { depth += 1 }
            if tok.kind == .close { depth -= 1 }
            if depth == 0 && tok.kind == .comma {
                parts.append(current)
                current = []
            } else {
                current.append(tok)
            }
        }
        if !current.isEmpty || !parts.isEmpty { parts.append(current) }
        return parts.filter { !$0.isEmpty }
    }

    static func slice(_ t: [CTToken], _ a: Int, _ b: Int) -> [CTToken] {
        let lo = max(0, min(a, t.count))
        let hi = max(lo, min(b, t.count))
        return Array(t[lo..<hi])
    }

    /// Keywords after which `(` / `[` is separated by a space.
    static let spacedBeforeBracket: Set<String> = [
        "async", "reasync", "rethrows", "inout", "some", "any", "where", "in", "consuming",
        "borrowing", "sending", "isolated", "each", "repeat", "let", "var", "return", "try",
        "await", "else", "is", "as", "case",
    ]

    enum OpRole { case binary, prefix, postfix }

    /// Whitespace-insensitive rendering of a token run with canonical spacing.
    static func render(_ t: [CTToken]) -> String {
        let n = t.count
        guard n > 0 else { return "" }
        var role = [OpRole](repeating: .binary, count: n)
        var clusterStart = [Bool](repeating: false, count: n)
        var k = 0
        while k < n {
            guard t[k].kind == .op else {
                k += 1
                continue
            }
            var end = k
            if t[k].text != "->" {
                while end + 1 < n && t[end + 1].kind == .op && !t[end + 1].spaceBefore
                    && t[end + 1].text != "->" {
                    end += 1
                }
            }
            let leftBound = k > 0 && !t[k].spaceBefore
                && ![.open, .comma, .colon, .semicolon].contains(t[k - 1].kind)
            let rightBound = end + 1 < n && !t[end + 1].spaceBefore
                && ![.close, .comma, .colon, .semicolon].contains(t[end + 1].kind)
            let r: OpRole
            if t[k].text == "->" {
                r = .binary
            } else if leftBound && !rightBound {
                r = .postfix
            } else if !leftBound && rightBound {
                r = .prefix
            } else {
                r = .binary
            }
            for m in k...end { role[m] = r }
            clusterStart[k] = true
            k = end + 1
        }

        var out = ""
        for k in 0..<n {
            if k > 0 && needsSpace(t, k, role, clusterStart) { out += " " }
            out += t[k].text
        }
        return out
    }

    private static func needsSpace(
        _ t: [CTToken], _ k: Int, _ role: [OpRole], _ clusterStart: [Bool]
    ) -> Bool {
        let prev = t[k - 1]
        let cur = t[k]
        if cur.kind == .op {
            if !clusterStart[k] { return false }
            switch role[k] {
            case .binary: return !(prev.kind == .open && !prev.isOpen("{"))
            case .prefix:
                return !(prev.kind == .open && !prev.isOpen("{")) && prev.kind != .dot
                    && prev.kind != .backslash
            case .postfix: return false
            }
        }
        if prev.kind == .op {
            switch role[k - 1] {
            case .binary:
                return ![.close, .comma, .colon, .semicolon].contains(cur.kind) || cur.text == "}"
            case .prefix: return false
            case .postfix: break
            }
        }
        switch cur.kind {
        case .comma, .colon, .semicolon, .dot: return false
        case .close: return cur.text == "}"
        default: break
        }
        if prev.kind == .open { return prev.text == "{" }
        if prev.kind == .dot || prev.kind == .backslash { return false }
        if prev.kind == .comma || prev.kind == .colon || prev.kind == .semicolon { return true }
        if cur.kind == .open {
            if cur.text == "{" { return true }
            if cur.angle { return false }
            switch prev.kind {
            case .word: return spacedBeforeBracket.contains(prev.text)
            case .attribute: return cur.spaceBefore
            case .op: return true // after a binary operator (postfix handled above)
            default: return false
            }
        }
        return true
    }
}

// MARK: - Declaration signature

fileprivate enum CTThrows: Equatable {
    case none
    case any
    case typed(String)
    case rethrowing

    var rendered: String {
        switch self {
        case .none: return ""
        case .any: return " throws"
        case .typed(let e): return " throws(\(e))"
        case .rethrowing: return " rethrows"
        }
    }

    static func canonical(_ type: String) -> CTThrows {
        switch type {
        case "", "any Error", "Error", "Swift.Error", "any Swift.Error": return .any
        case "Never", "Swift.Never": return .none
        default: return .typed(type)
        }
    }
}

fileprivate struct CTParam: Equatable {
    /// External argument label (`_` when the call site passes no label).
    var label: String
    var type: String
    var hasDefault: Bool
}

fileprivate struct CTAccessors: Equatable {
    var mutatingGet = false
    var getAsync = false
    var getThrows: CTThrows = .none
    var set = false
    var nonmutatingSet = false

    var rendered: String {
        var parts = [(mutatingGet ? "mutating " : "") + "get" + (getAsync ? " async" : "")
            + getThrows.rendered]
        if set { parts.append((nonmutatingSet ? "nonmutating " : "") + "set") }
        return "{ " + parts.joined(separator: " ") + " }"
    }
}

fileprivate struct CTBinding: Equatable {
    var pattern: String
    /// Annotated type, or the type of a literal initializer.
    var type: String?
    /// `_` when the type is known (value is implementation), else the canonical expression.
    var initializer: String?
    /// `nil` = stored property (observers included).
    var accessors: CTAccessors?
}

fileprivate struct CTCase: Equatable {
    var name: String
    var params: [CTParam]?
    var rawValue: String?
}

fileprivate enum CTParamStyle { case function, subscriptStyle, enumCase }

fileprivate struct CTSignature: Equatable {
    var attributes: [String] = []
    var access = "internal"
    var setterAccess: String?
    var modifiers: [String] = []
    var kind = ""
    var name = ""
    var generics: [String] = []
    var params: [CTParam]?
    var isAsync = false
    var isReasync = false
    var throwing: CTThrows = .none
    var returnType: String?
    var bindings: [CTBinding] = []
    var accessors: CTAccessors?
    var cases: [CTCase] = []
    var inheritance: [String] = []
    var requirements: [String] = []
    var tail: String?
    var understood = true

    static let accessLevels = ["private", "fileprivate", "internal", "package", "public", "open"]
    static let modifierWords: Set<String> = [
        "static", "class", "final", "override", "mutating", "nonmutating", "convenience",
        "required", "dynamic", "lazy", "weak", "unowned", "optional", "indirect", "nonisolated",
        "distributed", "consuming", "borrowing", "__consuming", "prefix", "postfix", "infix",
        "isolated",
    ]
    static let declKinds: Set<String> = [
        "func", "init", "deinit", "subscript", "var", "let", "struct", "class", "actor", "enum",
        "protocol", "extension", "typealias", "associatedtype", "case", "macro", "operator",
        "precedencegroup",
    ]
    static let typeKinds: Set<String> = ["struct", "class", "actor", "enum", "protocol", "extension"]
    /// Attributes with no effect on callers, conformers or ABI.
    static let droppedAttributes: Set<String> = [
        "@inline", "@_optimize", "@_semantics", "@_effects", "@_specialize", "@_assemblyVision",
        "@_noAllocation", "@_noLocks",
    ]
    static let accessorWords: Set<String> = [
        "get", "set", "_read", "_modify", "read", "modify", "willSet", "didSet", "unsafeAddress",
        "unsafeMutableAddress", "init",
    ]

    // MARK: Parse

    static func parse(_ t: [CTToken]) -> CTSignature {
        var sig = CTSignature()
        let n = t.count
        var i = 0
        var explicitAccess: String?

        // Attributes, `#if` lines, access control and modifiers.
        while i < n {
            let tok = t[i]
            if tok.kind == .pound && ["#if", "#elseif", "#else", "#endif"].contains(tok.text) {
                i += 1
                if tok.text == "#if" || tok.text == "#elseif" {
                    while i < n && !t[i].newlineBefore { i += 1 }
                }
                continue
            }
            if tok.kind == .attribute {
                var end = i + 1
                if end < n && t[end].isOpen("(") && !t[end].spaceBefore {
                    end = min(CT.matching(t, end) + 1, n)
                }
                if !droppedAttributes.contains(tok.text) {
                    sig.attributes.append(CT.render(CT.slice(t, i, end)))
                }
                i = end
                continue
            }
            guard tok.kind == .word else { break }
            if accessLevels.contains(tok.text) {
                if i + 3 < n, t[i + 1].isOpen("("), !t[i + 1].spaceBefore, t[i + 2].isWord("set"),
                   t[i + 3].kind == .close {
                    sig.setterAccess = tok.text
                    i += 4
                } else {
                    explicitAccess = tok.text
                    i += 1
                }
                continue
            }
            if tok.text == "class" {
                // `class func` / `class var` / `class override ...` vs `class Name`.
                if i + 1 < n, t[i + 1].kind == .word,
                   declKinds.contains(t[i + 1].text) || modifierWords.contains(t[i + 1].text)
                    || accessLevels.contains(t[i + 1].text) {
                    sig.modifiers.append("class")
                    i += 1
                    continue
                }
                break
            }
            if modifierWords.contains(tok.text) && !declKinds.contains(tok.text) {
                // Contextual modifiers are only modifiers when a declaration follows.
                guard i + 1 < n, t[i + 1].kind == .word || t[i + 1].isOpen("(") else { break }
                var end = i + 1
                if t[end].isOpen("(") && !t[end].spaceBefore {
                    end = min(CT.matching(t, end) + 1, n)
                }
                sig.modifiers.append(CT.render(CT.slice(t, i, end)))
                i = end
                continue
            }
            break
        }
        sig.access = explicitAccess ?? "internal"

        guard i < n, t[i].kind == .word, declKinds.contains(t[i].text) else {
            sig.understood = false
            sig.kind = "?"
            let end = CT.scan(t, from: i, to: n) { $0.isOpen("{") }
            sig.tail = CT.render(CT.slice(t, i, end))
            sig.normalize()
            return sig
        }
        sig.kind = t[i].text
        i += 1

        switch sig.kind {
        case "func", "macro":
            i = sig.parseFunctionName(t, i)
            i = sig.parseGenerics(t, i)
            if i < n && t[i].isOpen("(") {
                let close = CT.matching(t, i)
                sig.params = parseParams(CT.slice(t, i + 1, close), style: .function)
                i = close + 1
            } else if sig.kind == "func" {
                sig.understood = false
            }
            i = sig.parseEffects(t, i)
            i = sig.parseReturn(t, i)
            if sig.kind == "macro" && i < n && t[i].isOp("=") {
                let end = CT.scan(t, from: i + 1, to: n) { $0.isWord("where") }
                sig.tail = CT.render(CT.slice(t, i + 1, end))
                i = end
            }
            i = sig.parseWhere(t, i)
        case "init":
            sig.name = "init"
            if i < n && (t[i].isOp("?") || t[i].isOp("!")) && !t[i].spaceBefore {
                sig.name += t[i].text
                i += 1
            }
            i = sig.parseGenerics(t, i)
            if i < n && t[i].isOpen("(") {
                let close = CT.matching(t, i)
                sig.params = parseParams(CT.slice(t, i + 1, close), style: .function)
                i = close + 1
            } else {
                sig.understood = false
            }
            i = sig.parseEffects(t, i)
            i = sig.parseWhere(t, i)
        case "deinit":
            sig.name = "deinit"
        case "subscript":
            sig.name = "subscript"
            i = sig.parseGenerics(t, i)
            if i < n && t[i].isOpen("(") {
                let close = CT.matching(t, i)
                sig.params = parseParams(CT.slice(t, i + 1, close), style: .subscriptStyle)
                i = close + 1
            } else {
                sig.understood = false
            }
            i = sig.parseReturn(t, i)
            i = sig.parseWhere(t, i)
            if i < n && t[i].isOpen("{") {
                switch parseAccessorBlock(t, i, CT.matching(t, i)) {
                case .accessors(let acc): sig.accessors = acc
                case .observers, .getterBody: sig.accessors = CTAccessors()
                }
            } else {
                sig.accessors = CTAccessors()
            }
        case "var", "let":
            sig.parseBindings(t, i)
            sig.name = sig.bindings.map(\.pattern).joined(separator: ", ")
        case "struct", "class", "actor", "enum", "protocol":
            if i < n && t[i].kind == .word {
                sig.name = t[i].text
                i += 1
            } else {
                sig.understood = false
            }
            i = sig.parseGenerics(t, i)
            i = sig.parseInheritance(t, i)
            i = sig.parseWhere(t, i)
        case "extension":
            let end = CT.scan(t, from: i, to: n) {
                $0.kind == .colon || $0.isWord("where") || $0.isOpen("{")
            }
            sig.name = CT.render(CT.slice(t, i, end))
            i = sig.parseInheritance(t, end)
            i = sig.parseWhere(t, i)
        case "typealias":
            if i < n && t[i].kind == .word {
                sig.name = t[i].text
                i += 1
            }
            i = sig.parseGenerics(t, i)
            if i < n && t[i].isOp("=") {
                let end = CT.scan(t, from: i + 1, to: n) { $0.isWord("where") || $0.kind == .semicolon }
                sig.tail = CT.render(CT.slice(t, i + 1, end))
                i = end
            } else {
                sig.understood = false
            }
            i = sig.parseWhere(t, i)
        case "associatedtype":
            if i < n && t[i].kind == .word {
                sig.name = t[i].text
                i += 1
            }
            i = sig.parseInheritance(t, i)
            if i < n && t[i].isOp("=") {
                let end = CT.scan(t, from: i + 1, to: n) { $0.isWord("where") || $0.kind == .semicolon }
                sig.tail = CT.render(CT.slice(t, i + 1, end))
                i = end
            }
            i = sig.parseWhere(t, i)
        case "case":
            let end = CT.scan(t, from: i, to: n) { $0.kind == .semicolon }
            for piece in CT.splitCommas(CT.slice(t, i, end)) {
                guard let first = piece.first, first.kind == .word else {
                    sig.understood = false
                    continue
                }
                var element = CTCase(name: first.text, params: nil, rawValue: nil)
                var j = 1
                if j < piece.count && piece[j].isOpen("(") {
                    let close = CT.matching(piece, j)
                    element.params = parseParams(CT.slice(piece, j + 1, close), style: .enumCase)
                    j = close + 1
                }
                if j < piece.count && piece[j].isOp("=") {
                    element.rawValue = CT.render(CT.slice(piece, j + 1, piece.count))
                }
                sig.cases.append(element)
            }
            sig.name = sig.cases.map(\.name).joined(separator: ", ")
        case "operator":
            var j = i
            while j < n && (t[j].kind == .op || t[j].kind == .dot || t[j].kind == .word)
                && (j == i || !t[j].spaceBefore) {
                j += 1
            }
            sig.name = t[i..<j].map(\.text).joined()
            let end = CT.scan(t, from: j, to: n) { $0.kind == .semicolon }
            let rest = CT.render(CT.slice(t, j, end))
            sig.tail = rest.isEmpty ? nil : rest
        case "precedencegroup":
            if i < n && t[i].kind == .word {
                sig.name = t[i].text
                i += 1
            }
            if i < n && t[i].isOpen("{") {
                let close = CT.matching(t, i)
                sig.tail = CT.render(CT.slice(t, i, close + 1))
            }
        default:
            sig.understood = false
        }
        sig.normalize()
        return sig
    }

    /// `func name` / `func ==` / `macro name`.
    private mutating func parseFunctionName(_ t: [CTToken], _ start: Int) -> Int {
        var i = start
        guard i < t.count else {
            understood = false
            return i
        }
        if t[i].kind == .word {
            name = t[i].text
            return i + 1
        }
        while i < t.count && (t[i].kind == .op || t[i].kind == .dot)
            && (i == start || !t[i].spaceBefore) {
            name += t[i].text
            i += 1
        }
        if name.isEmpty { understood = false }
        return i
    }

    /// `<T: P, each U, let N: Int>`: names stay in order; plain inline constraints move to `where`.
    private mutating func parseGenerics(_ t: [CTToken], _ i: Int) -> Int {
        guard i < t.count, t[i].kind == .open, t[i].angle else { return i }
        let close = CT.matching(t, i)
        for piece in CT.splitCommas(CT.slice(t, i + 1, close)) {
            let colon = CT.scan(piece, from: 0, to: piece.count) { $0.kind == .colon }
            let head = CT.slice(piece, 0, colon)
            let plain = head.count == 1 && head[0].kind == .word
            if colon < piece.count && plain {
                generics.append(head[0].text)
                requirements.append(head[0].text + ": "
                    + CT.render(CT.slice(piece, colon + 1, piece.count)))
            } else {
                generics.append(CT.render(piece))
            }
        }
        return min(close + 1, t.count)
    }

    /// `async`, `reasync`, `throws`, `throws(E)`, `rethrows` (any order).
    private mutating func parseEffects(_ t: [CTToken], _ start: Int) -> Int {
        var i = start
        while i < t.count && t[i].kind == .word {
            switch t[i].text {
            case "async":
                isAsync = true
                i += 1
            case "reasync":
                isReasync = true
                i += 1
            case "rethrows":
                throwing = .rethrowing
                i += 1
            case "throws":
                i += 1
                if i < t.count && t[i].isOpen("(") {
                    let close = CT.matching(t, i)
                    throwing = .canonical(CT.render(CT.slice(t, i + 1, close)))
                    i = close + 1
                } else {
                    throwing = .any
                }
            default:
                return i
            }
        }
        return i
    }

    private mutating func parseReturn(_ t: [CTToken], _ i: Int) -> Int {
        guard i < t.count, t[i].isOp("->") else { return i }
        let end = CT.scan(t, from: i + 1, to: t.count) {
            $0.isWord("where") || $0.isOpen("{") || $0.isOp("=") || $0.kind == .semicolon
        }
        returnType = CT.render(CT.slice(t, i + 1, end))
        return end
    }

    private mutating func parseInheritance(_ t: [CTToken], _ i: Int) -> Int {
        guard i < t.count, t[i].kind == .colon else { return i }
        let end = CT.scan(t, from: i + 1, to: t.count) {
            $0.isWord("where") || $0.isOpen("{") || $0.isOp("=") || $0.kind == .semicolon
        }
        inheritance = CT.splitCommas(CT.slice(t, i + 1, end)).map(CT.render)
        return end
    }

    private mutating func parseWhere(_ t: [CTToken], _ i: Int) -> Int {
        guard i < t.count, t[i].isWord("where") else { return i }
        let end = CT.scan(t, from: i + 1, to: t.count) { $0.isOpen("{") || $0.kind == .semicolon }
        requirements += CT.splitCommas(CT.slice(t, i + 1, end)).map(CT.render)
        return end
    }

    private static func parseParams(_ t: [CTToken], style: CTParamStyle) -> [CTParam] {
        CT.splitCommas(t).map { (piece: [CTToken]) -> CTParam in
            let colon = CT.scan(piece, from: 0, to: piece.count) { $0.kind == .colon }
            let names: [String]
            let typeStart: Int
            if colon < piece.count {
                names = piece[0..<colon].filter { $0.kind == .word }.map(\.text)
                typeStart = colon + 1
            } else {
                names = []
                typeStart = 0
            }
            let eq = CT.scan(piece, from: typeStart, to: piece.count) { $0.isOp("=") }
            let type = CT.render(CT.slice(piece, typeStart, eq))
            let label: String
            switch style {
            case .function, .enumCase: label = names.first ?? "_"
            case .subscriptStyle: label = names.count >= 2 ? names[0] : "_"
            }
            return CTParam(label: label, type: type, hasDefault: eq < piece.count)
        }
    }

    enum AccessorBlock {
        case accessors(CTAccessors)
        case observers
        case getterBody
    }

    /// Classify the `{ ... }` after a property / subscript header.
    private static func parseAccessorBlock(_ t: [CTToken], _ open: Int, _ close: Int) -> AccessorBlock {
        var acc = CTAccessors()
        var sawAccessor = false
        var sawGetterOrSetter = false
        var j = open + 1
        while j < close {
            while j < close && t[j].kind == .attribute {
                j += 1
                if j < close && t[j].isOpen("(") && !t[j].spaceBefore { j = CT.matching(t, j) + 1 }
            }
            var mods: [String] = []
            while j < close && t[j].kind == .word
                && ["mutating", "nonmutating", "__consuming", "consuming", "borrowing"].contains(t[j].text) {
                mods.append(t[j].text)
                j += 1
            }
            guard j < close, t[j].kind == .word, accessorWords.contains(t[j].text) else { break }
            let keyword = t[j].text
            j += 1
            if j < close && t[j].isOpen("(") { j = CT.matching(t, j) + 1 }
            var isAsync = false
            var throwing: CTThrows = .none
            while j < close && t[j].kind == .word {
                if t[j].text == "async" {
                    isAsync = true
                    j += 1
                } else if t[j].text == "throws" {
                    j += 1
                    if j < close && t[j].isOpen("(") {
                        let c = CT.matching(t, j)
                        throwing = .canonical(CT.render(CT.slice(t, j + 1, c)))
                        j = c + 1
                    } else {
                        throwing = .any
                    }
                } else {
                    break
                }
            }
            if j < close && t[j].isOpen("{") { j = CT.matching(t, j) + 1 }
            sawAccessor = true
            switch keyword {
            case "get", "_read", "read", "unsafeAddress":
                sawGetterOrSetter = true
                acc.mutatingGet = mods.contains("mutating")
                acc.getAsync = isAsync
                acc.getThrows = throwing
            case "set", "_modify", "modify", "unsafeMutableAddress":
                sawGetterOrSetter = true
                acc.set = true
                acc.nonmutatingSet = acc.nonmutatingSet || mods.contains("nonmutating")
            default:
                break // willSet / didSet / init accessors
            }
        }
        if !sawAccessor { return .getterBody }
        return sawGetterOrSetter ? .accessors(acc) : .observers
    }

    private mutating func parseBindings(_ t: [CTToken], _ start: Int) {
        let n = t.count
        var i = start
        while i < n {
            let patternEnd = CT.scan(t, from: i, to: n) {
                $0.kind == .colon || $0.isOp("=") || $0.isOpen("{") || $0.kind == .comma
                    || $0.kind == .semicolon
            }
            var binding = CTBinding(pattern: CT.render(CT.slice(t, i, patternEnd)))
            if binding.pattern.isEmpty { understood = false }
            i = patternEnd
            if i < n && t[i].kind == .colon {
                let end = CT.scan(t, from: i + 1, to: n) {
                    $0.isOp("=") || $0.isOpen("{") || $0.kind == .comma || $0.kind == .semicolon
                }
                binding.type = CT.render(CT.slice(t, i + 1, end))
                i = end
            }
            if i < n && t[i].isOp("=") {
                // The initializer runs to a depth-0 `,` / `;`, or an observer block
                // (`{ willSet` / `{ didSet`); other braces are trailing closures.
                var depth = 0
                var j = i + 1
                while j < n {
                    let tok = t[j]
                    if depth == 0 && (tok.kind == .comma || tok.kind == .semicolon) { break }
                    if depth == 0 && tok.isOpen("{"),
                       case .observers = CTSignature.parseAccessorBlock(t, j, CT.matching(t, j)) {
                        break
                    }
                    if tok.kind == .open { depth += 1 }
                    if tok.kind == .close { depth -= 1 }
                    j += 1
                }
                let expr = CT.slice(t, i + 1, j)
                if binding.type == nil { binding.type = CTSignature.literalType(expr) }
                binding.initializer = binding.type == nil ? CT.render(expr) : "_"
                i = j
            }
            if i < n && t[i].isOpen("{") {
                let close = CT.matching(t, i)
                switch CTSignature.parseAccessorBlock(t, i, close) {
                case .accessors(let acc): binding.accessors = acc
                case .getterBody: binding.accessors = CTAccessors()
                case .observers: break
                }
                i = close + 1
            }
            bindings.append(binding)
            if i < n && t[i].kind == .comma {
                i += 1
                continue
            }
            break
        }
    }

    /// Type of a bare literal initializer (`0`, `-1.5`, `"x"`, `true`), else `nil`.
    private static func literalType(_ expr: [CTToken]) -> String? {
        var e = expr
        if e.count == 2 && e[0].isOp("-") && e[1].kind == .number { e.removeFirst() }
        guard e.count == 1 else { return nil }
        let tok = e[0]
        switch tok.kind {
        case .string: return "String"
        case .word where tok.text == "true" || tok.text == "false": return "Bool"
        case .number:
            let lower = tok.text.lowercased()
            if lower.hasPrefix("0x") { return lower.contains("p") || lower.contains(".") ? "Double" : "Int" }
            if lower.hasPrefix("0b") || lower.hasPrefix("0o") { return "Int" }
            return lower.contains(".") || lower.contains("e") ? "Double" : "Int"
        default: return nil
        }
    }

    private mutating func normalize() {
        attributes = Array(Set(attributes)).sorted()
        // `class` must stay ahead of the declaration keyword; the rest sort.
        modifiers = Array(Set(modifiers)).sorted()
        requirements = Array(Set(requirements)).sorted()
        if let r = returnType, ["Void", "()", "Swift.Void"].contains(r) { returnType = nil }
        if case .typed(let e) = throwing { throwing = CTThrows.canonical(e) }
        if var acc = accessors, case .typed(let e) = acc.getThrows {
            acc.getThrows = CTThrows.canonical(e)
            accessors = acc
        }
        for k in bindings.indices {
            if var acc = bindings[k].accessors, case .typed(let e) = acc.getThrows {
                acc.getThrows = CTThrows.canonical(e)
                bindings[k].accessors = acc
            }
        }
        // Superclass / raw type stays first for classes and enums; other conformances sort.
        if kind == "class" || kind == "enum", let first = inheritance.first {
            inheritance = [first] + Set(inheritance.dropFirst()).subtracting([first]).sorted()
        } else {
            inheritance = Array(Set(inheritance)).sorted()
        }
    }

    // MARK: Render

    func render() -> String {
        var head: [String] = attributes
        if kind != "case" && kind != "deinit" && kind != "?" { head.append(access) }
        if let setter = setterAccess { head.append("\(setter)(set)") }
        head += modifiers
        if kind != "?" { head.append(kind) }

        var body = ""
        switch kind {
        case "func", "macro":
            let isOperator = name.unicodeScalars.first.map { !Self.identStart($0) } ?? false
            body = name + (isOperator ? " " : "") + renderGenerics() + renderParams(.function)
                + renderEffects() + (returnType.map { " -> " + $0 } ?? "")
                + (tail.map { " = " + $0 } ?? "") + renderWhere()
        case "init":
            head.removeLast()
            body = name + renderGenerics() + renderParams(.function) + renderEffects() + renderWhere()
        case "deinit":
            head.removeLast()
            body = "deinit"
        case "subscript":
            head.removeLast()
            body = "subscript" + renderGenerics() + renderParams(.subscriptStyle)
                + (returnType.map { " -> " + $0 } ?? "") + renderWhere()
                + (accessors.map { " " + $0.rendered } ?? "")
        case "var", "let":
            body = bindings.map { b in
                b.pattern + (b.type.map { ": " + $0 } ?? "") + (b.initializer.map { " = " + $0 } ?? "")
                    + (b.accessors.map { " " + $0.rendered } ?? "")
            }.joined(separator: ", ")
        case "struct", "class", "actor", "enum", "protocol", "extension":
            body = name + (kind == "extension" ? "" : renderGenerics())
                + (inheritance.isEmpty ? "" : ": " + inheritance.joined(separator: ", "))
                + renderWhere()
        case "typealias":
            body = name + renderGenerics() + " = " + (tail ?? "") + renderWhere()
        case "associatedtype":
            body = name + (inheritance.isEmpty ? "" : ": " + inheritance.joined(separator: ", "))
                + (tail.map { " = " + $0 } ?? "") + renderWhere()
        case "case":
            body = cases.map { c in
                c.name + (c.params.map { _ in renderParamList(c.params ?? [], .enumCase) } ?? "")
                    + (c.rawValue.map { " = " + $0 } ?? "")
            }.joined(separator: ", ")
        case "operator", "precedencegroup":
            body = name + (tail.map { " " + $0 } ?? "")
        default:
            body = tail ?? ""
        }
        return (head + [body]).filter { !$0.isEmpty }.joined(separator: " ")
    }

    private static func identStart(_ c: Unicode.Scalar) -> Bool {
        (c >= "a" && c <= "z") || (c >= "A" && c <= "Z") || c == "_" || c == "`" || c.value >= 0x80
    }

    private func renderGenerics() -> String {
        generics.isEmpty ? "" : "<" + generics.joined(separator: ", ") + ">"
    }

    private func renderParams(_ style: CTParamStyle) -> String {
        renderParamList(params ?? [], style)
    }

    private func renderParamList(_ list: [CTParam], _ style: CTParamStyle) -> String {
        let rendered = list.map { p -> String in
            let value = p.hasDefault ? " = _" : ""
            switch style {
            case .function:
                return "\(p.label): \(p.type)\(value)"
            case .subscriptStyle:
                return (p.label == "_" ? "_" : "\(p.label) _") + ": \(p.type)\(value)"
            case .enumCase:
                return (p.label == "_" ? "" : "\(p.label): ") + p.type + value
            }
        }
        return "(" + rendered.joined(separator: ", ") + ")"
    }

    private func renderEffects() -> String {
        (isAsync ? " async" : "") + (isReasync ? " reasync" : "") + throwing.rendered
    }

    private func renderWhere() -> String {
        requirements.isEmpty ? "" : " where " + requirements.joined(separator: ", ")
    }
}

// MARK: - Compatibility lattice

fileprivate struct CTCompat {
    private var compatibleChange = false
    private var breaking = false

    static let accessRank: [String: Int] = [
        "private": 0, "fileprivate": 1, "internal": 2, "package": 3, "public": 4, "open": 5,
    ]
    /// Attributes callers never notice being added.
    static let addableAttributes: Set<String> = [
        "@discardableResult", "@inlinable", "@usableFromInline", "@preconcurrency", "@objc",
        "@frozen", "@_alwaysEmitIntoClient",
    ]
    /// Attributes whose removal only relaxes use sites.
    static let removableAttributes: Set<String> = [
        "@available", "@MainActor", "@warn_unqualified_access", "@_disfavoredOverload",
        "@inlinable", "@_alwaysEmitIntoClient",
    ]
    static let addableModifiers: Set<String> = ["nonisolated", "override", "dynamic"]
    static let removableModifiers: Set<String> = [
        "final", "mutating", "override", "dynamic", "lazy", "indirect", "convenience",
    ]

    static func classify(old o: CTSignature, new n: CTSignature) -> CompatClass {
        var c = CTCompat()
        c.compare(o, n)
        if c.breaking || !c.compatibleChange { return .breaking }
        return .compatible
    }

    private mutating func compat() { compatibleChange = true }
    private mutating func breaks() { breaking = true }

    private mutating func compare(_ o: CTSignature, _ n: CTSignature) {
        guard o.understood, n.understood else { return breaks() }
        let kindsMatch = o.kind == n.kind || (o.kind == "let" && n.kind == "var")
        guard kindsMatch, o.name == n.name else { return breaks() }
        if o.kind != n.kind { compat() }

        compareAccess(o.access, n.access)
        compareSets(
            old: o.attributes, new: n.attributes,
            addable: CTCompat.addableAttributes, removable: CTCompat.removableAttributes
        )
        compareSets(
            old: o.modifiers, new: n.modifiers,
            addable: CTCompat.addableModifiers, removable: CTCompat.removableModifiers
        )
        if o.generics != n.generics { breaks() }
        compareRequirements(o.requirements, n.requirements)
        if o.tail != n.tail { breaks() }

        switch o.kind {
        case "func", "macro", "init", "subscript":
            compareParams(o.params ?? [], n.params ?? [])
            compareEffects(o, n)
            compareReturn(o, n)
            if let oa = o.accessors, let na = n.accessors {
                compareAccessors(oa, na, oldSetter: o.setterAccess ?? o.access,
                                 newSetter: n.setterAccess ?? n.access)
            }
        case "var", "let":
            compareBindings(o, n)
        case "struct", "class", "actor", "enum", "extension":
            compareInheritance(o, n)
        case "protocol":
            // New refinements or lost ones both break somebody (conformers vs users).
            if o.inheritance != n.inheritance { breaks() }
        case "case":
            compareCases(o.cases, n.cases)
        default:
            if o.inheritance != n.inheritance { breaks() }
        }
    }

    /// `@available(iOS 15, *)` -> `@available`, `nonisolated(unsafe)` -> `nonisolated`.
    private static func baseName(_ text: String) -> String {
        String(text.prefix { $0 != "(" })
    }

    private mutating func compareAccess(_ o: String, _ n: String) {
        guard o != n else { return }
        let ro = CTCompat.accessRank[o] ?? 2
        let rn = CTCompat.accessRank[n] ?? 2
        if rn < ro { breaks() } else { compat() }
    }

    private mutating func compareSets(
        old: [String], new: [String], addable: Set<String>, removable: Set<String>
    ) {
        let o = Set(old)
        let n = Set(new)
        for added in n.subtracting(o) {
            if addable.contains(CTCompat.baseName(added)) { compat() } else { breaks() }
        }
        for removed in o.subtracting(n) {
            if removable.contains(CTCompat.baseName(removed)) { compat() } else { breaks() }
        }
    }

    /// Dropping `where` requirements relaxes use sites; adding any breaks.
    private mutating func compareRequirements(_ o: [String], _ n: [String]) {
        let os = Set(o)
        let ns = Set(n)
        if os == ns { return }
        if ns.isSubset(of: os) { compat() } else { breaks() }
    }

    private mutating func compareParams(_ o: [CTParam], _ n: [CTParam]) {
        guard n.count >= o.count else { return breaks() }
        for (op, np) in zip(o, n) {
            if op.label != np.label || op.type != np.type { return breaks() }
            if op.hasDefault && !np.hasDefault { return breaks() }
            if !op.hasDefault && np.hasDefault { compat() }
        }
        for extra in n.dropFirst(o.count) {
            if extra.hasDefault { compat() } else { return breaks() }
        }
    }

    private mutating func compareEffects(_ o: CTSignature, _ n: CTSignature) {
        // async: removal is source compatible (`await` on a sync call only warns).
        let oAsync = o.isAsync ? 2 : (o.isReasync ? 1 : 0)
        let nAsync = n.isAsync ? 2 : (n.isReasync ? 1 : 0)
        if nAsync > oAsync { breaks() } else if nAsync < oAsync { compat() }
        compareThrows(o.throwing, n.throwing)
    }

    private mutating func compareThrows(_ o: CTThrows, _ n: CTThrows) {
        guard o != n else { return }
        switch (o, n) {
        case (_, .none): compat() // `try` on a non-throwing call only warns
        case (.none, _): breaks()
        case (.any, .typed), (.any, .rethrowing): compat()
        default: breaks()
        }
    }

    private mutating func compareReturn(_ o: CTSignature, _ n: CTSignature) {
        guard o.returnType != n.returnType else { return }
        // `Void` -> `T` is invisible to statement calls when the result is discardable.
        if o.returnType == nil && n.attributes.contains("@discardableResult") && o.kind != "subscript" {
            compat()
        } else {
            breaks()
        }
    }

    private mutating func compareAccessors(
        _ o: CTAccessors, _ n: CTAccessors, oldSetter: String, newSetter: String
    ) {
        if o.set && !n.set { return breaks() }
        if !o.set && n.set { compat() }
        if o.set && n.set { compareAccess(oldSetter, newSetter) }
        if o.nonmutatingSet && !n.nonmutatingSet { breaks() }
        if !o.nonmutatingSet && n.nonmutatingSet && o.set { compat() }
        if !o.mutatingGet && n.mutatingGet { breaks() }
        if o.mutatingGet && !n.mutatingGet { compat() }
        if n.getAsync && !o.getAsync { breaks() }
        if o.getAsync && !n.getAsync { compat() }
        compareThrows(o.getThrows, n.getThrows)
    }

    private mutating func compareBindings(_ o: CTSignature, _ n: CTSignature) {
        guard o.bindings.count == n.bindings.count else { return breaks() }
        for (ob, nb) in zip(o.bindings, n.bindings) {
            if ob.pattern != nb.pattern || ob.type != nb.type { return breaks() }
            // Untyped, non-literal initializers carry the inferred type: any edit may change it.
            if ob.type == nil && ob.initializer != nb.initializer { return breaks() }
            let oStored = ob.accessors == nil
            let nStored = nb.accessors == nil
            let oAcc = ob.accessors ?? CTAccessors(set: o.kind == "var")
            let nAcc = nb.accessors ?? CTAccessors(set: n.kind == "var")
            compareAccessors(oAcc, nAcc, oldSetter: o.setterAccess ?? o.access,
                             newSetter: n.setterAccess ?? n.access)
            if oStored != nStored { compat() }
            // Stored properties: an initial value changes the memberwise initializer.
            if oStored && nStored {
                let oInit = ob.initializer != nil
                let nInit = nb.initializer != nil
                if oInit && !nInit { breaks() }
                if !oInit && nInit {
                    // `let x: T = v` leaves the memberwise init; `var` turns it into a default.
                    if n.kind == "let" { breaks() } else { compat() }
                }
            }
        }
    }

    private mutating func compareInheritance(_ o: CTSignature, _ n: CTSignature) {
        // The first entry of a class / enum may be its superclass / raw type: it must stay put.
        if o.kind == "class" || o.kind == "enum", let first = o.inheritance.first,
           n.inheritance.first != first {
            return breaks()
        }
        let os = Set(o.inheritance)
        let ns = Set(n.inheritance)
        if os == ns { return }
        if os.isSubset(of: ns) { compat() } else { breaks() }
    }

    private mutating func compareCases(_ o: [CTCase], _ n: [CTCase]) {
        guard o.count == n.count else { return breaks() }
        for (oc, nc) in zip(o, n) {
            if oc.name != nc.name || oc.rawValue != nc.rawValue { return breaks() }
            let op = oc.params ?? []
            let np = nc.params ?? []
            guard op.count == np.count, (oc.params == nil) == (nc.params == nil) else { return breaks() }
            for (a, b) in zip(op, np) {
                if a.label != b.label || a.type != b.type { return breaks() }
                if a.hasDefault && !b.hasDefault { return breaks() }
                if !a.hasDefault && b.hasDefault { compat() }
            }
        }
    }
}
