package extract

import (
	"go/ast"
	"go/parser"
	"go/token"

	"github.com/brytoncooper/sace/adapters/go/internal/protocol"
)

// Contract is the wire `sace_model::Contract` (shared with every other package of the adapter).
type Contract = protocol.Contract

// NewContract builds a Go Contract with the same hash as sace_model::Contract::new.
func NewContract(surface string) Contract {
	return protocol.NewContract(Language, surface)
}

// SyntaxError mirrors sace_engine::SyntaxError (1-based line within the body).
type SyntaxError struct {
	Line    int    `json:"line"`
	Message string `json:"message"`
}

// ParsedSymbol is the `parse_symbol` reply (sace_engine::ParsedSymbol) plus Go extras that the
// engine ignores.
type ParsedSymbol struct {
	OK          bool         `json:"ok"`
	Kind        string       `json:"kind,omitempty"`
	Namespace   string       `json:"namespace,omitempty"`
	DisplayName string       `json:"display_name,omitempty"`
	Visibility  string       `json:"visibility,omitempty"`
	Contract    *Contract    `json:"contract,omitempty"`
	Doc         *string      `json:"doc,omitempty"`
	SyntaxError *SyntaxError `json:"syntax_error,omitempty"`
	// Go extras.
	Names        []string `json:"names,omitempty"`
	Receiver     string   `json:"receiver,omitempty"`
	ReceiverType string   `json:"receiver_type,omitempty"`
	TestKind     string   `json:"test_kind,omitempty"`
	// DeclLine is the 1-based line of the declaration keyword within body.
	DeclLine int `json:"decl_line,omitempty"`
}

// ParseSymbol parses body as exactly one top-level Go declaration (functions, methods, types,
// const/var, grouped or not; leading comments allowed) and describes it with the same rules
// ExtractFile applies on import. path (optional) is the destination file: a `*_test.go` path
// enables TestKind tagging. Package clauses and imports are rejected: they belong to the
// container header.
func ParseSymbol(body, path string) ParsedSymbol {
	const prefix = "package p\n"
	fail := func(line int, msg string) ParsedSymbol {
		if line < 1 {
			line = 1
		}
		return ParsedSymbol{OK: false, SyntaxError: &SyntaxError{Line: line, Message: msg}}
	}
	fset := token.NewFileSet()
	af, err := parser.ParseFile(fset, "symbol.go", prefix+body, parser.ParseComments|parser.SkipObjectResolution)
	if err != nil {
		pe := toParseError(err, 1)
		return fail(pe.Line, pe.Message)
	}
	switch {
	case len(af.Imports) > 0:
		return fail(fset.Position(af.Imports[0].Pos()).Line-1,
			"import declarations belong to the file header (update_container_imports), not a symbol")
	case len(af.Decls) == 0:
		return fail(1, "expected exactly one top-level declaration, found none")
	case len(af.Decls) > 1:
		return fail(fset.Position(af.Decls[1].Pos()).Line-1,
			"expected exactly one top-level declaration, found more than one")
	}
	d := af.Decls[0]
	if bad, ok := d.(*ast.BadDecl); ok {
		return fail(fset.Position(bad.Pos()).Line-1, "invalid declaration")
	}
	sym := describeDecl(fset, d, IsTestFile(path))
	c := NewContract(sym.Surface)
	doc := sym.Doc
	return ParsedSymbol{
		OK:           true,
		Kind:         sym.Kind,
		Namespace:    sym.Namespace,
		DisplayName:  sym.DisplayName,
		Visibility:   sym.Visibility,
		Contract:     &c,
		Doc:          &doc,
		Names:        sym.Names,
		Receiver:     sym.Receiver,
		ReceiverType: sym.ReceiverType,
		TestKind:     sym.TestKind,
		DeclLine:     fset.Position(d.Pos()).Line - 1,
	}
}
