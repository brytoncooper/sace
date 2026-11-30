// Package project renders one SACE Go container (a `.go` file) back into source text plus a
// byte- and line-exact SymbolMap, deterministically and without touching the filesystem.
//
// Layout of a projected file:
//
//	preamble entries   floating comment groups: license headers, `//go:build` / `// +build`
//	package entry      the package doc comment + `package name` clause
//	import entries     each `import` declaration (with its doc comment, e.g. a cgo preamble)
//	members            every live member body in (OrderRank, SymbolID) order; bodies carry
//	                   their own doc comments and `//go:embed` / `//go:generate` directives
//	trailer            the text after the last element (default "\n")
//
// External-import entries are classified by content, so a list whose entries were appended out
// of place (e.g. an `update_container_imports` edit) still projects as a valid Go file: preamble
// first, then the package clause, then the imports, each group in list order.
//
// Separators. When the caller supplies the exact separators recorded at import time
// (Container.HeaderSeparators, Member.Leading, Container.Trailer: the `extract` package's
// `HeaderSeparators`, `Symbol.Leading` and `Trailer`) and the element order is unchanged, they are
// used verbatim, so an untouched file round-trips byte for byte. Otherwise separators follow
// gofmt's own top-level rule (go/printer declList): elements are separated by one blank line,
// except two consecutive single-line declarations of the same keyword whose second one has no
// leading comment, which stay on adjacent lines. Either way the projection of gofmt-clean bodies
// is itself gofmt-clean.
//
// Options.Normalize additionally runs every chunk through go/format (falling back to the verbatim
// chunk when it does not parse or when formatting would drop or alter a `//go:` directive), and
// synthesizes the `//go:build` line gofmt adds for legacy `// +build`-only files, so the whole
// projection is go/format-stable while the SymbolMap stays exact.
package project

import (
	"bytes"
	"errors"
	"fmt"
	"go/build/constraint"
	"go/format"
	"go/scanner"
	"go/token"
	"sort"
	"strings"
)

// Container is the projection input for one Go file container.
type Container struct {
	ContainerID string `json:"container_id"`
	// Path is the container's repo-relative file path (`path_meta`).
	Path string `json:"path_meta"`
	// ExternalImports are the verbatim header chunks (see the package doc).
	ExternalImports []string `json:"external_imports"`
	// HeaderSeparators optionally gives, per ExternalImports entry, the exact text that preceded
	// it in the imported file (same length as ExternalImports). Ignored when the length differs.
	HeaderSeparators []string `json:"header_separators,omitempty"`
	// Trailer optionally gives the exact text after the last element. Empty means "\n".
	Trailer string `json:"trailer,omitempty"`
	// Package is the fallback package name used to synthesize `package <Package>` when
	// ExternalImports holds no package clause.
	Package string `json:"package,omitempty"`
}

// Member is one live symbol of the container.
type Member struct {
	SymbolID  string `json:"symbol_id"`
	Body      string `json:"body"`
	OrderRank uint64 `json:"order_rank"`
	// Leading optionally gives the exact text that preceded Body in the imported file
	// (`extract.Symbol.Leading`). Nil means "derive it from the layout rules".
	Leading *string `json:"leading,omitempty"`
}

// Options tunes a projection.
type Options struct {
	// Normalize formats every chunk with go/format (see the package doc).
	Normalize bool
}

// SymbolMapEntry is one span of the projected file. It mirrors `sace_model::SymbolMapEntry`
// (snake_case JSON) plus Go-only line metadata.
//
// Spans are contiguous and cover the whole text: an element's span is its text followed by the
// separator that comes after it, so `Text[StartByte:BodyEnd]` is exactly the element (member
// body or header chunk) and `Text[BodyEnd:EndByte]` is whitespace (or the trailer).
type SymbolMapEntry struct {
	StartByte int `json:"start_byte"`
	EndByte   int `json:"end_byte"`
	// SymbolID is nil for generated / header spans.
	SymbolID *string `json:"symbol_id"`
	// LineOffset follows the shared adapter convention: 1 for symbol spans, 0 otherwise.
	LineOffset uint32 `json:"line_offset"`
	// BodyEnd is the byte offset where the element ends and its trailing separator begins.
	BodyEnd int `json:"-"`
	// StartLine is the 1-based line of StartByte.
	StartLine int `json:"-"`
	// EndLine is the 1-based line holding the element's last byte (== StartLine when empty).
	EndLine int `json:"-"`
}

// Projection is the rendered file.
type Projection struct {
	Path string
	Text string
	Map  []SymbolMapEntry
	// Formatted reports whether Text is go/format-stable. Only computed with Options.Normalize;
	// false otherwise.
	Formatted bool
}

// Entry classes of ExternalImports.
const (
	ClassPreamble = "preamble" // floating comment group (license, build constraints, ...)
	ClassPackage  = "package"  // package clause (with its doc comment)
	ClassImport   = "import"   // import declaration
)

// ErrNoPackage is returned when neither ExternalImports nor Container.Package names the package.
var ErrNoPackage = errors.New("go projection: container has no package clause")

// ClassifyEntry reports the class of one ExternalImports entry, or an error for text that is
// none of a comment group, a package clause, or an import declaration.
func ClassifyEntry(entry string) (string, error) {
	core := stripLeadingComments(entry)
	switch {
	case core == "":
		return ClassPreamble, nil
	case hasKeyword(core, "package"):
		return ClassPackage, nil
	case hasKeyword(core, "import"):
		return ClassImport, nil
	default:
		return "", fmt.Errorf("go projection: unrecognized header entry %q", firstLine(entry))
	}
}

type element struct {
	text      string
	symbolID  *string
	explicit  *string // exact separator before this element, if known and usable
	singleKey string  // leading keyword when the element is a single-line declaration w/o comment
	keyword   string  // leading keyword after comments ("func", "var", "import", ...)
	leadDoc   bool    // starts with a comment
	isPrelude bool
}

// ProjectContainer renders container `c` with its live `members`.
func ProjectContainer(c Container, members []Member, opts Options) (*Projection, error) {
	var pre, pkg, imps []int
	for i, e := range c.ExternalImports {
		class, err := ClassifyEntry(e)
		if err != nil {
			return nil, err
		}
		switch class {
		case ClassPreamble:
			pre = append(pre, i)
		case ClassPackage:
			pkg = append(pkg, i)
		default:
			imps = append(imps, i)
		}
	}
	if len(pkg) > 1 {
		return nil, fmt.Errorf("go projection: container %s has %d package clauses", c.ContainerID, len(pkg))
	}
	order := make([]int, 0, len(c.ExternalImports))
	order = append(order, pre...)
	order = append(order, pkg...)
	order = append(order, imps...)
	sepsOK := len(c.HeaderSeparators) == len(c.ExternalImports)
	for k, i := range order {
		if k != i {
			sepsOK = false // reordered: recorded separators no longer describe the layout
		}
	}

	var els []element
	headerText := func(i int) string { return c.ExternalImports[i] }
	if opts.Normalize {
		normPre := normalizePreamble(c.ExternalImports, pre)
		headerText = func(i int) string {
			if t, ok := normPre[i]; ok {
				return t
			}
			return normalizeChunk(c.ExternalImports[i], true)
		}
	}
	for _, i := range pre {
		els = append(els, newElement(headerText(i), nil, sepAt(c.HeaderSeparators, i, sepsOK), true))
	}
	if len(pkg) == 0 {
		if c.Package == "" || !token.IsIdentifier(c.Package) {
			return nil, ErrNoPackage
		}
		els = append(els, newElement("package "+c.Package, nil, nil, false))
		sepsOK = false
	} else {
		els = append(els, newElement(headerText(pkg[0]), nil, sepAt(c.HeaderSeparators, pkg[0], sepsOK), false))
	}
	for _, i := range imps {
		els = append(els, newElement(headerText(i), nil, sepAt(c.HeaderSeparators, i, sepsOK), false))
	}

	ms := append([]Member(nil), members...)
	sort.SliceStable(ms, func(a, b int) bool {
		if ms[a].OrderRank != ms[b].OrderRank {
			return ms[a].OrderRank < ms[b].OrderRank
		}
		return ms[a].SymbolID < ms[b].SymbolID
	})
	seen := make(map[string]bool, len(ms))
	for k := range ms {
		m := &ms[k]
		if seen[m.SymbolID] {
			return nil, fmt.Errorf("go projection: duplicate member %s", m.SymbolID)
		}
		seen[m.SymbolID] = true
		body := m.Body
		if opts.Normalize {
			body = normalizeChunk(body, false)
		}
		id := m.SymbolID
		var lead *string
		if m.Leading != nil && validSeparator(*m.Leading, false) {
			lead = m.Leading
		}
		els = append(els, newElement(body, &id, lead, false))
	}

	trailer := c.Trailer
	if trailer == "" || strings.TrimLeft(trailer, " \t\r\n") == trailer {
		trailer = "\n" // empty, or not starting with whitespace: fall back to the canonical end
	}

	var b strings.Builder
	p := &Projection{Path: c.Path}
	// A non-empty separator before the very first element gets its own generated span.
	if len(els) > 0 && els[0].explicit != nil && *els[0].explicit != "" {
		lead := *els[0].explicit
		p.Map = append(p.Map, SymbolMapEntry{StartByte: 0, EndByte: len(lead), BodyEnd: len(lead)})
		b.WriteString(lead)
	}
	for k := range els {
		el := &els[k]
		start := b.Len()
		b.WriteString(el.text)
		bodyEnd := b.Len()
		var sep string
		if k+1 < len(els) {
			sep = separator(el, &els[k+1])
		} else {
			sep = trailerFor(el.text, trailer, c.Trailer != "")
		}
		b.WriteString(sep)
		var off uint32
		if el.symbolID != nil {
			off = 1
		}
		p.Map = append(p.Map, SymbolMapEntry{
			StartByte:  start,
			EndByte:    b.Len(),
			SymbolID:   el.symbolID,
			LineOffset: off,
			BodyEnd:    bodyEnd,
		})
	}
	p.Text = b.String()
	fillLines(p)
	if opts.Normalize {
		if out, err := format.Source([]byte(p.Text)); err == nil {
			p.Formatted = bytes.Equal(out, []byte(p.Text))
		}
	}
	return p, nil
}

func sepAt(seps []string, i int, ok bool) *string {
	if !ok || i >= len(seps) || !validSeparator(seps[i], i == 0) {
		return nil
	}
	s := seps[i]
	return &s
}

// validSeparator: whitespace only, and (except before the first element) at least one newline.
func validSeparator(s string, first bool) bool {
	if strings.Trim(s, " \t\r\n") != "" {
		return false
	}
	return first || strings.Contains(s, "\n")
}

func newElement(text string, id *string, explicit *string, prelude bool) element {
	el := element{text: text, symbolID: id, explicit: explicit, isPrelude: prelude}
	core := stripLeadingComments(text)
	el.leadDoc = core != strings.TrimLeft(text, " \t\r\n")
	el.keyword = firstWord(core)
	if !el.leadDoc && !strings.Contains(strings.TrimRight(text, "\n"), "\n") {
		el.singleKey = el.keyword
	}
	return el
}

// separator returns the text between a and b.
func separator(a, b *element) string {
	if b.explicit != nil {
		return *b.explicit
	}
	want := 2 // one blank line
	if a.singleKey != "" && a.singleKey == b.singleKey && !a.isPrelude && !b.isPrelude &&
		a.keyword != "package" {
		want = 1
	}
	return newlines(want - trailingNewlines(a.text))
}

func trailerFor(text, trailer string, explicit bool) string {
	if explicit {
		return trailer
	}
	return newlines(1 - trailingNewlines(text))
}

func newlines(n int) string {
	if n <= 0 {
		return ""
	}
	return strings.Repeat("\n", n)
}

func trailingNewlines(s string) int {
	return len(s) - len(strings.TrimRight(s, "\n"))
}

func fillLines(p *Projection) {
	// lineAt(off) = 1 + number of '\n' strictly before off.
	nl := make([]int, 0, strings.Count(p.Text, "\n"))
	for i := 0; i < len(p.Text); i++ {
		if p.Text[i] == '\n' {
			nl = append(nl, i)
		}
	}
	lineAt := func(off int) int { return 1 + sort.SearchInts(nl, off) }
	for k := range p.Map {
		e := &p.Map[k]
		e.StartLine = lineAt(e.StartByte)
		if e.BodyEnd > e.StartByte {
			e.EndLine = lineAt(e.BodyEnd - 1)
		} else {
			e.EndLine = e.StartLine
		}
	}
}

// Locate maps a 1-based line of the projected file to the symbol owning it and the 1-based line
// within that symbol's body. Lines in header / generated spans (or separators) report ok=false.
func (p *Projection) Locate(line int) (symbolID string, lineInSymbol int, ok bool) {
	for _, e := range p.Map {
		if e.SymbolID != nil && line >= e.StartLine && line <= e.EndLine {
			return *e.SymbolID, line - e.StartLine + 1, true
		}
	}
	return "", 0, false
}

// SpanOf returns the map entry of symbolID.
func (p *Projection) SpanOf(symbolID string) (SymbolMapEntry, bool) {
	for _, e := range p.Map {
		if e.SymbolID != nil && *e.SymbolID == symbolID {
			return e, true
		}
	}
	return SymbolMapEntry{}, false
}

// ---------------------------------------------------------------------------------------------
// Lexical helpers.

// stripLeadingComments drops leading whitespace, `//` line comments and `/* */` block comments.
func stripLeadingComments(s string) string {
	for {
		s = strings.TrimLeft(s, " \t\r\n")
		switch {
		case strings.HasPrefix(s, "//"):
			if i := strings.IndexByte(s, '\n'); i >= 0 {
				s = s[i+1:]
			} else {
				return ""
			}
		case strings.HasPrefix(s, "/*"):
			if i := strings.Index(s[2:], "*/"); i >= 0 {
				s = s[i+4:]
			} else {
				return ""
			}
		default:
			return s
		}
	}
}

func hasKeyword(s, kw string) bool {
	if !strings.HasPrefix(s, kw) {
		return false
	}
	rest := s[len(kw):]
	return rest == "" || strings.ContainsRune(" \t\r\n(\"`", rune(rest[0]))
}

func firstWord(s string) string {
	end := strings.IndexFunc(s, func(r rune) bool {
		return !(r == '_' || r >= 'a' && r <= 'z' || r >= 'A' && r <= 'Z' || r >= '0' && r <= '9')
	})
	if end < 0 {
		return s
	}
	return s[:end]
}

func firstLine(s string) string {
	if i := strings.IndexByte(s, '\n'); i >= 0 {
		return s[:i]
	}
	return s
}

// ---------------------------------------------------------------------------------------------
// Normalization.

const normPrefix = "package p\n\n"

// normalizeChunk gofmt-formats one header chunk (isHeader) or member body. It returns `text`
// unchanged when the chunk does not parse or when formatting would change its `//go:` directives.
func normalizeChunk(text string, isHeader bool) string {
	var src string
	trimPkg := false
	switch {
	case isHeader && hasKeyword(stripLeadingComments(text), "package"):
		src = text + "\n"
	case isHeader && stripLeadingComments(text) == "":
		return text // preamble comments: handled by normalizePreamble
	default:
		src = normPrefix + text + "\n"
		trimPkg = true
	}
	out, err := format.Source([]byte(src))
	if err != nil {
		return text
	}
	res := string(out)
	if trimPkg {
		if !strings.HasPrefix(res, normPrefix) {
			return text
		}
		res = res[len(normPrefix):]
	}
	res = strings.TrimRight(res, "\n")
	if !sameDirectives(text, res) {
		return text
	}
	return res
}

// normalizePreamble returns gofmt-formatted replacements for the preamble entries. gofmt
// rewrites build constraints (it inserts the `//go:build` line equivalent to legacy `// +build`
// lines and regenerates `// +build` lines from `//go:build`), so the single preamble entry that
// holds constraint lines is formatted as the header of a stub file. Entries are left verbatim
// when constraints are spread over several entries or formatting would drop a directive.
func normalizePreamble(entries []string, pre []int) map[int]string {
	out := map[int]string{}
	holder := -1
	for _, i := range pre {
		if hasBuildLine(entries[i]) {
			if holder >= 0 {
				return out
			}
			holder = i
		}
	}
	if holder < 0 {
		return out
	}
	const stub = "\n\npackage p\n"
	res, err := format.Source([]byte(entries[holder] + stub))
	if err != nil || !strings.HasSuffix(string(res), stub) {
		return out
	}
	text := strings.TrimSuffix(string(res), stub)
	if keepsDirectives(entries[holder], text) {
		out[holder] = text
	}
	return out
}

func hasBuildLine(entry string) bool {
	for _, l := range strings.Split(entry, "\n") {
		l = strings.TrimSpace(l)
		if constraint.IsGoBuild(l) || constraint.IsPlusBuild(l) {
			return true
		}
	}
	return false
}

// keepsDirectives reports whether every directive of a survives in b.
func keepsDirectives(a, b string) bool {
	da, ea := directives(a)
	db, eb := directives(b)
	if ea != nil || eb != nil {
		return false
	}
	have := map[string]int{}
	for _, d := range db {
		have[d]++
	}
	for _, d := range da {
		if have[d] == 0 {
			return false
		}
		have[d]--
	}
	return true
}

// sameDirectives reports whether a and b hold the same multiset of `//go:` / `//line` /
// `//export` / `// +build` directive comments (gofmt may move directives within a doc comment,
// but must never drop or rewrite one).
func sameDirectives(a, b string) bool {
	da, ea := directives(a)
	db, eb := directives(b)
	if ea != nil || eb != nil {
		return false
	}
	if len(da) != len(db) {
		return false
	}
	sort.Strings(da)
	sort.Strings(db)
	for i := range da {
		if da[i] != db[i] {
			return false
		}
	}
	return true
}

// directives lists the directive comments of src (by scanning, so directive-looking text inside
// string literals is ignored).
func directives(src string) ([]string, error) {
	var s scanner.Scanner
	fset := token.NewFileSet()
	f := fset.AddFile("", -1, len(src))
	var errs int
	s.Init(f, []byte(src), func(token.Position, string) { errs++ }, scanner.ScanComments)
	var out []string
	for {
		_, tok, lit := s.Scan()
		if tok == token.EOF {
			break
		}
		if tok != token.COMMENT {
			continue
		}
		if IsDirective(lit) {
			out = append(out, strings.TrimRight(lit, " \t\r"))
		}
	}
	if errs > 0 {
		return nil, errors.New("scan error")
	}
	return out, nil
}

// IsDirective reports whether one `//` comment is a Go directive: `//go:...`, `//line `,
// `//export `, `//extern `, `//sys`, or a legacy `// +build` constraint.
func IsDirective(comment string) bool {
	if constraint.IsPlusBuild(comment) {
		return true
	}
	if !strings.HasPrefix(comment, "//") {
		return false
	}
	c := comment[2:]
	for _, p := range []string{"line ", "extern ", "export ", "sys"} {
		if strings.HasPrefix(c, p) {
			return true
		}
	}
	// `//[a-z0-9]+:[a-z0-9]` (go:embed, go:generate, go:linkname, nolint-style tool directives).
	colon := strings.IndexByte(c, ':')
	if colon <= 0 || colon+1 >= len(c) {
		return false
	}
	for _, r := range c[:colon] {
		if !(r >= 'a' && r <= 'z' || r >= '0' && r <= '9') {
			return false
		}
	}
	r := c[colon+1]
	return r >= 'a' && r <= 'z' || r >= '0' && r <= '9'
}
