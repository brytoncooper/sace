// Package contract canonicalizes the public contract ("face") of Go declarations for SACE and
// classifies how a contract changed between two versions of a symbol.
//
// A contract surface is a deterministic, whitespace-normalized text rendering of everything a
// dependent may rely on, and nothing else:
//
//   - Functions & methods: receiver type (pointer vs value; receiver *name* dropped), name, type
//     parameters (alpha-renamed positionally to τ0, τ1, …), parameter and result *types*
//     (parameter and named-result *names* dropped — they never affect Go type identity).
//     Bodies are never part of the surface, so body-only edits keep the surface byte-identical.
//   - Structs: every field in declaration order (exported and unexported, since package-internal
//     callers depend on the latter), with its type and canonicalized tag.
//   - Interfaces: the method set and embedded elements, sorted; union terms sorted.
//   - Types: the defining (or aliased) type; generic parameters alpha-renamed.
//   - Constants: the type and the folded constant value (iota substituted), or the canonical
//     expression when it cannot be folded syntactically.
//   - Variables: the declared type, or the type inferred syntactically from the initializer
//     (so function-literal bodies and literal contents are not part of the contract).
//
// Mirroring the Rust adapter (`adapters/rs/src/bridges.rs`), surface lines starting with
// "provides " or "consumes " are cross-language boundary lines; ClassifyCompat treats changes
// confined to them as Compatible.
package contract

import (
	"errors"
	"go/ast"
	"go/parser"
	"go/token"
	"strings"

	"github.com/brytoncooper/sace/adapters/go/internal/protocol"
)

// Language is the SACE language tag of the Go adapter; it salts the contract hash.
const Language = "go"

// Contract is the wire `sace_model::Contract` (shared with every other package of the adapter).
type Contract = protocol.Contract

// New builds a Go contract for surface, hashing exactly like `sace_model::Contract::new`:
// lowercase hex SHA-256 of "<language>\x00<surface>".
func New(surface string) Contract {
	return NewForLanguage(Language, surface)
}

// NewForLanguage is New with an explicit language tag.
func NewForLanguage(language, surface string) Contract {
	return protocol.NewContract(language, surface)
}

// Symbol is one named declaration together with its canonical contract surface.
type Symbol struct {
	// Name is the declared identifier; for methods it is "<ReceiverBase>.<Method>".
	Name string
	// Kind is one of "func", "method", "type", "const", "var".
	Kind string
	// Surface is the canonical contract surface (see package doc).
	Surface string
}

// Kinds reported in Symbol.Kind.
const (
	KindFunc   = "func"
	KindMethod = "method"
	KindType   = "type"
	KindConst  = "const"
	KindVar    = "var"
)

// unitSep separates the surfaces of several symbols declared by one source fragment (e.g. a
// grouped `const ( … )` block). No single-symbol surface ever contains a blank line.
const unitSep = "\n\n"

// ErrNoDecl is returned by SurfaceOf when the source holds no declaration at all.
var ErrNoDecl = errors.New("contract: source contains no Go declaration")

// DeclSymbols returns every non-blank symbol declared by decl, with its contract surface.
// Import declarations and blank (`_`) identifiers declare no symbols.
func DeclSymbols(decl ast.Decl) []Symbol {
	switch d := decl.(type) {
	case *ast.FuncDecl:
		if d.Name == nil || d.Name.Name == "_" {
			return nil
		}
		name, kind := d.Name.Name, KindFunc
		if d.Recv != nil && len(d.Recv.List) > 0 {
			kind = KindMethod
			name = receiverBase(d.Recv.List[0].Type) + "." + name
		}
		return []Symbol{{Name: name, Kind: kind, Surface: FuncSurface(d)}}
	case *ast.GenDecl:
		switch d.Tok {
		case token.TYPE:
			var out []Symbol
			for _, s := range d.Specs {
				if ts, ok := s.(*ast.TypeSpec); ok && ts.Name != nil && ts.Name.Name != "_" {
					out = append(out, Symbol{Name: ts.Name.Name, Kind: KindType, Surface: TypeSurface(ts)})
				}
			}
			return out
		case token.CONST, token.VAR:
			return ValueSymbols(d)
		}
	}
	return nil
}

// FileSymbols returns the symbols of every top-level declaration of f, in source order.
func FileSymbols(f *ast.File) []Symbol {
	var out []Symbol
	for _, d := range f.Decls {
		out = append(out, DeclSymbols(d)...)
	}
	return out
}

// ParseDecls parses Go source holding top-level declarations. A missing package clause is
// supplied, so a SACE symbol body such as "func F() {}" parses as-is.
func ParseDecls(src string) (*ast.File, error) {
	text := src
	if !hasPackageClause(src) {
		text = "package p\n" + src
	}
	return parser.ParseFile(token.NewFileSet(), "", text, parser.SkipObjectResolution)
}

// SurfaceOf is the contract surface of a source fragment (normally one symbol body). When the
// fragment declares several symbols their surfaces are joined, in source order, by a blank line.
// A fragment with only blank or import declarations has the empty surface.
func SurfaceOf(src string) (string, error) {
	f, err := ParseDecls(src)
	if err != nil {
		return "", err
	}
	if len(f.Decls) == 0 {
		return "", ErrNoDecl
	}
	syms := FileSymbols(f)
	parts := make([]string, len(syms))
	for i, s := range syms {
		parts[i] = s.Surface
	}
	return strings.Join(parts, unitSep), nil
}

// FromSource is New(SurfaceOf(src)).
func FromSource(src string) (Contract, error) {
	s, err := SurfaceOf(src)
	if err != nil {
		return Contract{}, err
	}
	return New(s), nil
}

func hasPackageClause(src string) bool {
	f, err := parser.ParseFile(token.NewFileSet(), "", src, parser.PackageClauseOnly)
	return err == nil && f.Name != nil
}
