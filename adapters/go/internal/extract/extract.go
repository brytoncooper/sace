// Package extract splits Go source files into SACE containers and lossless top-level symbols
// using only the standard library (go/parser, go/ast, go/token, go/printer).
//
// Every extracted file satisfies the round-trip invariant checked by Reassemble:
//
//	JoinHeader(ExternalImports, HeaderSeparators) == Header
//	Header + Σ(sym.Leading + sym.Body) + Trailer == source   (byte for byte)
//
// so a projector can render untouched files byte-exactly.
package extract

import (
	"errors"
	"fmt"
	"go/ast"
	"go/parser"
	"go/scanner"
	"go/token"
	"strconv"
	"strings"
	"unicode"
	"unicode/utf8"

	"github.com/brytoncooper/sace/adapters/go/internal/protocol"
)

// Language is the SACE language identifier reported by this adapter.
const Language = "go"

// Symbol kinds.
const (
	KindFunction   = "function"
	KindMethod     = "method"
	KindStruct     = "struct"
	KindInterface  = "interface"
	KindType       = "type"       // defined type: `type X int`, `type X func()`, ...
	KindTypeAlias  = "type_alias" // `type X = Y`
	KindConst      = "const"
	KindVar        = "var"
	KindConstGroup = "const_group" // `const ( ... )` binding several names (kept whole: iota)
	KindVarGroup   = "var_group"
	KindTypeGroup  = "type_group"
)

// Namespaces (same convention as the Rust adapter: values vs types).
const (
	NamespaceValue = "value"
	NamespaceType  = "type"
)

// Visibilities.
const (
	VisibilityPublic   = "public"
	VisibilityInternal = "internal"
)

// Test kinds for top-level functions declared in `*_test.go` files.
const (
	TestKindTest      = "test"
	TestKindBenchmark = "benchmark"
	TestKindFuzz      = "fuzz"
	TestKindExample   = "example"
	TestKindMain      = "test_main" // func TestMain(m *testing.M): affects every test in the package
)

// Symbol is one lossless top-level declaration of a Go file.
type Symbol struct {
	Kind string `json:"kind"`
	// DisplayName is unique within the file: methods are `(*T).M` / `T.M`, repeated names
	// (`init`, `_`) get a `#2`, `#3`, ... suffix in source order.
	DisplayName string `json:"display_name"`
	// Name is the bare declared identifier (first name for groups, method name for methods).
	Name string `json:"name"`
	// Names lists every identifier the declaration binds (several for groups / `var a, b int`).
	Names []string `json:"names"`
	// Receiver is the normalized receiver type (`*Server`, `Server`) for methods, else "".
	Receiver string `json:"receiver,omitempty"`
	// ReceiverType is the receiver's base type name without `*` or type parameters.
	ReceiverType string `json:"receiver_type,omitempty"`
	Namespace    string `json:"namespace"`
	Visibility   string `json:"visibility"`
	// Doc is the cleaned doc comment (ast.CommentGroup.Text: markers and directives stripped).
	Doc string `json:"doc"`
	// Body is the exact source text: attached leading comments + the declaration + any comment
	// trailing it on its last line.
	Body string `json:"body"`
	// Leading is the exact text between the previous element (header or symbol) and Body
	// (normally just newlines).
	Leading string `json:"leading"`
	// Surface is the contract surface: the declaration without comments, function bodies, or
	// typed-var initializers, printed by go/printer.
	Surface string `json:"surface"`
	// SourceLine is the 1-based file line of the declaration keyword (`func`, `type`, ...).
	SourceLine int `json:"source_line"`
	// BodyLine is the 1-based file line of Body's first byte (a leading comment, if any).
	BodyLine int `json:"body_line"`
	// OrderRank is the 0-based position of the symbol among the file's symbols.
	OrderRank uint64 `json:"order_rank"`
	// TestKind is set for test/benchmark/fuzz/example/TestMain functions in `*_test.go` files.
	TestKind string `json:"test_kind,omitempty"`
}

// Import is one import spec of a file.
type Import struct {
	Name string `json:"name,omitempty"` // explicit local name (`.`, `_`, `foo`), else ""
	Path string `json:"path"`           // unquoted import path
	Line int    `json:"line"`
}

// File is the container-level result for one `.go` file.
type File struct {
	Path        string `json:"path"` // repo-relative, slash-separated
	Package     string `json:"package"`
	IsTestFile  bool   `json:"is_test_file"`
	PackageLine int    `json:"package_line"`
	// BuildConstraints lists `//go:build` and `// +build` lines (verbatim) from the file header.
	BuildConstraints []string `json:"build_constraints"`
	Imports          []Import `json:"imports"`
	// ExternalImports are the header chunks, verbatim and in order: floating comment groups
	// (license, build tags), the package clause with its doc comment, then each import
	// declaration (with its doc comment, e.g. a cgo preamble).
	ExternalImports []string `json:"external_imports"`
	// HeaderSeparators[i] is the exact text before ExternalImports[i].
	HeaderSeparators []string `json:"header_separators"`
	// Header is the exact source prefix through the end of the last import (or package clause).
	Header  string    `json:"header"`
	Symbols []*Symbol `json:"symbols"`
	// Trailer is the exact text after the last symbol (or header).
	Trailer string `json:"trailer"`
}

// ParseError is a Go syntax error at a 1-based line/column of the parsed text.
type ParseError struct {
	Line    int
	Column  int
	Message string
}

func (e *ParseError) Error() string {
	return fmt.Sprintf("%d:%d: %s", e.Line, e.Column, e.Message)
}

// IsTestFile reports whether path names a Go test file.
func IsTestFile(path string) bool {
	return strings.HasSuffix(path, "_test.go")
}

// IsExported reports whether name is an exported Go identifier.
func IsExported(name string) bool {
	return token.IsExported(name)
}

// JoinHeader rebuilds a header from its chunks. With len(seps) == len(chunks) the result is
// exact; otherwise chunks are joined gofmt-style with one blank line between them.
func JoinHeader(chunks, seps []string) string {
	var b strings.Builder
	for i, c := range chunks {
		switch {
		case len(seps) == len(chunks):
			b.WriteString(seps[i])
		case i > 0:
			b.WriteString("\n\n")
		}
		b.WriteString(c)
	}
	return b.String()
}

// Reassemble renders f back into source text; it equals the original source byte for byte.
func Reassemble(f *File) string {
	var b strings.Builder
	b.WriteString(f.Header)
	for _, s := range f.Symbols {
		b.WriteString(s.Leading)
		b.WriteString(s.Body)
	}
	b.WriteString(f.Trailer)
	return b.String()
}

// ExtractFile parses one Go file (path is used for naming and test detection only).
func ExtractFile(path string, src []byte) (*File, error) {
	fset := token.NewFileSet()
	af, err := parser.ParseFile(fset, path, src, parser.ParseComments|parser.SkipObjectResolution)
	if err != nil {
		return nil, toParseError(err, 0)
	}
	tf := fset.File(af.Pos())
	x := &extractor{fset: fset, tf: tf, file: af, src: src}
	return x.run(path), nil
}

type extractor struct {
	fset *token.FileSet
	tf   *token.File
	file *ast.File
	src  []byte
}

func (x *extractor) off(p token.Pos) int { return x.tf.Offset(p) }
func (x *extractor) line(p token.Pos) int {
	return x.tf.Line(p)
}

// lineEnd extends end over comments that start on the same line as end (e.g. `x := 1 // note`).
func (x *extractor) lineEnd(end token.Pos) token.Pos {
	for _, cg := range x.file.Comments {
		for _, c := range cg.List {
			if c.Pos() >= end && x.line(c.Pos()) == x.line(end) && onlySpace(x.src[x.off(end):x.off(c.Pos())]) {
				end = c.End()
			}
		}
	}
	return end
}

// attachStart is where an element's text begins: right after the line on which the previous
// element ended (prevEnd), at the first non-space byte — so comments between two declarations
// stay with the following one and re-import is a fixed point.
func (x *extractor) attachStart(prevEnd, declStart int) int {
	gap := x.src[prevEnd:declStart]
	from := 0
	if prevEnd > 0 {
		nl := strings.IndexByte(string(gap), '\n')
		if nl < 0 {
			return declStart
		}
		from = nl + 1
	}
	for i := from; i < len(gap); i++ {
		if !isSpace(gap[i]) {
			return prevEnd + i
		}
	}
	return declStart
}

func (x *extractor) run(path string) *File {
	af := x.file
	out := &File{
		Path:             path,
		Package:          af.Name.Name,
		IsTestFile:       IsTestFile(path),
		PackageLine:      x.line(af.Package),
		BuildConstraints: []string{},
		Imports:          []Import{},
		ExternalImports:  []string{},
		HeaderSeparators: []string{},
		Symbols:          []*Symbol{},
	}

	// ---- header chunks ----
	type span struct{ start, end int }
	var chunks []span
	pkgStart := af.Package
	if af.Doc != nil {
		pkgStart = af.Doc.Pos()
	}
	// Floating comment groups before the package clause (license, build constraints).
	for _, cg := range af.Comments {
		if cg.Pos() >= pkgStart {
			break
		}
		chunks = append(chunks, span{x.off(cg.Pos()), x.off(cg.End())})
		for _, c := range cg.List {
			if strings.HasPrefix(c.Text, "//go:build") || strings.HasPrefix(c.Text, "// +build") {
				out.BuildConstraints = append(out.BuildConstraints, c.Text)
			}
		}
	}
	pkgEnd := x.lineEnd(af.Name.End())
	chunks = append(chunks, span{x.off(pkgStart), x.off(pkgEnd)})
	headerEnd := x.off(pkgEnd)

	firstDecl := 0
	for ; firstDecl < len(af.Decls); firstDecl++ {
		gd, ok := af.Decls[firstDecl].(*ast.GenDecl)
		if !ok || gd.Tok != token.IMPORT {
			break
		}
		start := gd.Pos()
		if gd.Doc != nil {
			start = gd.Doc.Pos()
		}
		// Floating comments between the previous header chunk and this import.
		for _, cg := range af.Comments {
			if x.off(cg.Pos()) >= headerEnd && cg.End() <= start && (gd.Doc == nil || cg != gd.Doc) {
				chunks = append(chunks, span{x.off(cg.Pos()), x.off(cg.End())})
			}
		}
		end := x.lineEnd(gd.End())
		chunks = append(chunks, span{x.off(start), x.off(end)})
		headerEnd = x.off(end)
		for _, s := range gd.Specs {
			is := s.(*ast.ImportSpec)
			imp := Import{Line: x.line(is.Pos())}
			if p, err := strconv.Unquote(is.Path.Value); err == nil {
				imp.Path = p
			} else {
				imp.Path = is.Path.Value
			}
			if is.Name != nil {
				imp.Name = is.Name.Name
			}
			out.Imports = append(out.Imports, imp)
		}
	}
	prev := 0
	for _, c := range chunks {
		out.HeaderSeparators = append(out.HeaderSeparators, string(x.src[prev:c.start]))
		out.ExternalImports = append(out.ExternalImports, string(x.src[c.start:c.end]))
		prev = c.end
	}
	out.Header = string(x.src[:headerEnd])

	// ---- symbols ----
	prevEnd := headerEnd
	seen := map[string]int{}
	for _, d := range af.Decls[firstDecl:] {
		sym := describeDecl(x.fset, d, out.IsTestFile)
		declStart := d.Pos()
		if doc := declDoc(d); doc != nil {
			declStart = doc.Pos()
		}
		start := x.attachStart(prevEnd, x.off(declStart))
		end := x.off(x.lineEnd(d.End()))
		sym.Leading = string(x.src[prevEnd:start])
		sym.Body = string(x.src[start:end])
		sym.SourceLine = x.line(d.Pos())
		sym.BodyLine = x.tf.Line(x.tf.Pos(start))
		sym.OrderRank = uint64(len(out.Symbols))
		seen[sym.DisplayName]++
		if n := seen[sym.DisplayName]; n > 1 {
			sym.DisplayName = fmt.Sprintf("%s#%d", sym.DisplayName, n)
		}
		out.Symbols = append(out.Symbols, sym)
		prevEnd = end
	}
	out.Trailer = string(x.src[prevEnd:])
	return out
}

func declDoc(d ast.Decl) *ast.CommentGroup {
	switch d := d.(type) {
	case *ast.FuncDecl:
		return d.Doc
	case *ast.GenDecl:
		return d.Doc
	}
	return nil
}

// describeDecl fills every Symbol field that does not depend on the surrounding file text.
func describeDecl(fset *token.FileSet, d ast.Decl, testFile bool) *Symbol {
	sym := &Symbol{Namespace: NamespaceValue, Names: []string{}}
	switch d := d.(type) {
	case *ast.FuncDecl:
		sym.Name = d.Name.Name
		sym.Names = []string{d.Name.Name}
		sym.Doc = docText(d.Doc)
		if d.Recv != nil && len(d.Recv.List) > 0 {
			sym.Kind = KindMethod
			sym.Receiver, sym.ReceiverType = receiverName(d.Recv.List[0].Type)
			if strings.HasPrefix(sym.Receiver, "*") {
				sym.DisplayName = "(" + sym.Receiver + ")." + sym.Name
			} else {
				sym.DisplayName = sym.Receiver + "." + sym.Name
			}
			sym.Visibility = visibility(IsExported(sym.Name) && IsExported(sym.ReceiverType))
		} else {
			sym.Kind = KindFunction
			sym.DisplayName = sym.Name
			sym.Visibility = visibility(IsExported(sym.Name))
			if testFile {
				sym.TestKind = testKind(d)
			}
		}
	case *ast.GenDecl:
		sym.Doc = docText(d.Doc)
		for _, s := range d.Specs {
			switch s := s.(type) {
			case *ast.TypeSpec:
				sym.Names = append(sym.Names, s.Name.Name)
			case *ast.ValueSpec:
				for _, n := range s.Names {
					sym.Names = append(sym.Names, n.Name)
				}
			}
		}
		if len(sym.Names) > 0 {
			sym.Name = sym.Names[0]
		} else {
			sym.Name = "_"
		}
		sym.DisplayName = sym.Name
		anyExported := false
		for _, n := range sym.Names {
			anyExported = anyExported || IsExported(n)
		}
		sym.Visibility = visibility(anyExported)
		group := len(sym.Names) > 1 || len(d.Specs) > 1
		if d.Doc == nil && len(d.Specs) == 1 {
			sym.Doc = docText(specDoc(d.Specs[0]))
		}
		switch d.Tok {
		case token.TYPE:
			sym.Namespace = NamespaceType
			if group {
				sym.Kind = KindTypeGroup
			} else if len(d.Specs) == 1 {
				sym.Kind = typeKind(d.Specs[0].(*ast.TypeSpec))
			} else {
				sym.Kind = KindTypeGroup // empty `type ()`
			}
		case token.CONST:
			sym.Kind = pick(group, KindConstGroup, KindConst)
		case token.VAR:
			sym.Kind = pick(group, KindVarGroup, KindVar)
		default: // a stray import after other declarations is a syntax error; keep it generic
			sym.Kind = strings.ToLower(d.Tok.String())
		}
	}
	sym.Surface = surface(fset, d)
	return sym
}

func pick(c bool, a, b string) string {
	if c {
		return a
	}
	return b
}

func specDoc(s ast.Spec) *ast.CommentGroup {
	switch s := s.(type) {
	case *ast.TypeSpec:
		return s.Doc
	case *ast.ValueSpec:
		return s.Doc
	}
	return nil
}

func typeKind(ts *ast.TypeSpec) string {
	if ts.Assign.IsValid() {
		return KindTypeAlias
	}
	switch ts.Type.(type) {
	case *ast.StructType:
		return KindStruct
	case *ast.InterfaceType:
		return KindInterface
	}
	return KindType
}

func visibility(exported bool) string {
	if exported {
		return VisibilityPublic
	}
	return VisibilityInternal
}

func docText(cg *ast.CommentGroup) string {
	if cg == nil {
		return ""
	}
	return strings.TrimRight(cg.Text(), "\n")
}

// receiverName normalizes a receiver type expression: `*List[T]` -> ("*List", "List").
func receiverName(e ast.Expr) (string, string) {
	star := false
	for {
		switch t := e.(type) {
		case *ast.ParenExpr:
			e = t.X
			continue
		case *ast.StarExpr:
			star = true
			e = t.X
			continue
		case *ast.IndexExpr:
			e = t.X
			continue
		case *ast.IndexListExpr:
			e = t.X
			continue
		}
		break
	}
	base := "?"
	if id, ok := e.(*ast.Ident); ok {
		base = id.Name
	}
	if star {
		return "*" + base, base
	}
	return base, base
}

// testKind applies `go test`'s naming rules to a top-level function of a `*_test.go` file.
func testKind(fd *ast.FuncDecl) string {
	name := fd.Name.Name
	params := 0
	if fd.Type.Params != nil {
		params = fd.Type.Params.NumFields()
	}
	results := 0
	if fd.Type.Results != nil {
		results = fd.Type.Results.NumFields()
	}
	if fd.Type.TypeParams != nil && fd.Type.TypeParams.NumFields() > 0 {
		return ""
	}
	switch {
	case name == "TestMain" && params == 1 && isTestingParam(fd, "M"):
		return TestKindMain
	case isTestName(name, "Test") && params == 1 && results == 0 && isTestingParam(fd, "T"):
		return TestKindTest
	case isTestName(name, "Benchmark") && params == 1 && results == 0 && isTestingParam(fd, "B"):
		return TestKindBenchmark
	case isTestName(name, "Fuzz") && params == 1 && results == 0 && isTestingParam(fd, "F"):
		return TestKindFuzz
	case isTestName(name, "Example") && params == 0 && results == 0:
		return TestKindExample
	}
	return ""
}

// isTestingParam reports whether the single parameter is `*<pkg>.<typ>` (any import name for
// package testing is accepted, since the import may be renamed).
func isTestingParam(fd *ast.FuncDecl, typ string) bool {
	star, ok := fd.Type.Params.List[0].Type.(*ast.StarExpr)
	if !ok {
		return false
	}
	switch t := star.X.(type) {
	case *ast.SelectorExpr:
		return t.Sel.Name == typ
	case *ast.Ident: // dot-imported testing
		return t.Name == typ
	}
	return false
}

// isTestName mirrors cmd/go: name has prefix and the next rune (if any) is not lower case.
func isTestName(name, prefix string) bool {
	if !strings.HasPrefix(name, prefix) {
		return false
	}
	if len(name) == len(prefix) {
		return true
	}
	r, _ := utf8.DecodeRuneInString(name[len(prefix):])
	return !unicode.IsLower(r)
}

func onlySpace(b []byte) bool {
	for _, c := range b {
		if !isSpace(c) {
			return false
		}
	}
	return true
}

func isSpace(c byte) bool { return c == ' ' || c == '\t' || c == '\n' || c == '\r' }

// toParseError converts a go/parser error to a ParseError, shifting lines by lineShift.
func toParseError(err error, lineShift int) *ParseError {
	var list scanner.ErrorList
	if errors.As(err, &list) && len(list) > 0 {
		line := list[0].Pos.Line - lineShift
		if line < 1 {
			line = 1
		}
		return &ParseError{Line: line, Column: list[0].Pos.Column, Message: list[0].Msg}
	}
	return &ParseError{Line: 1, Column: 1, Message: err.Error()}
}

// ContractHash mirrors sace_model::Contract::new: sha256(language \0 surface), hex.
func ContractHash(language, surface string) string {
	return protocol.NewContract(language, surface).ContractHash
}
