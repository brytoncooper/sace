package extract

import (
	"bytes"
	"go/ast"
	"go/printer"
	"go/token"
)

// surface renders a declaration's contract surface: no comments, no function bodies, and no
// initializers on explicitly typed vars (an untyped var keeps its initializer, which carries its
// type). Constant values stay: they are part of the compile-time contract.
func surface(fset *token.FileSet, d ast.Decl) string {
	// Struct / interface / parameter comments hang off *ast.Field; the decl is not used for
	// anything else after describeDecl, so clearing them in place is safe.
	ast.Inspect(d, func(n ast.Node) bool {
		if f, ok := n.(*ast.Field); ok {
			f.Doc, f.Comment = nil, nil
		}
		return true
	})
	var node ast.Node
	switch d := d.(type) {
	case *ast.FuncDecl:
		c := *d
		c.Doc = nil
		c.Body = nil
		node = &c
	case *ast.GenDecl:
		c := *d
		c.Doc = nil
		c.Specs = make([]ast.Spec, len(d.Specs))
		for i, s := range d.Specs {
			switch s := s.(type) {
			case *ast.ValueSpec:
				vs := *s
				vs.Doc, vs.Comment = nil, nil
				if d.Tok == token.VAR && vs.Type != nil {
					vs.Values = nil
				}
				c.Specs[i] = &vs
			case *ast.TypeSpec:
				ts := *s
				ts.Doc, ts.Comment = nil, nil
				c.Specs[i] = &ts
			default:
				c.Specs[i] = s
			}
		}
		node = &c
	default:
		return ""
	}
	var buf bytes.Buffer
	cfg := printer.Config{Mode: printer.UseSpaces | printer.TabIndent, Tabwidth: 8}
	if err := cfg.Fprint(&buf, fset, node); err != nil {
		return ""
	}
	return buf.String()
}
