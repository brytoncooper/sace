// Package rename implements `rename_symbol_body` for Go: an AST-aware rewrite of one
// identifier inside a declaration body (the renamed symbol's own definition, or a caller).
//
// The body is parsed with go/parser (as a top-level declaration, or failing that as a statement
// list), and only *ast.Ident nodes that denote the target are rewritten, by byte offset, so every
// other byte (formatting, comments, string / raw-string / rune literals, struct tags, `//go:`
// directives) is preserved exactly. Identifiers that do NOT denote the target are left alone:
//
//   - locals that shadow it (parameters, results, receivers, type parameters, `:=`, local
//     var / const / type, range variables, labels) and every use resolving to them;
//   - selector names `x.Name` (another package's or another type's member) unless the target is
//     a member (Options.Member) or `x` is one of Options.Qualifiers (`pkg.Name`);
//   - struct field names, interface method names, method declaration names and keyed fields of
//     composite literals of named types (`T{Name: v}`), all of which live in a member namespace.
//
// When the body does not parse at all, a go/scanner token pass is used instead: it still never
// touches comments or literals, and skips `.Name` selectors, but it cannot see shadowing.
//
// Options.Member switches to member renames (methods / struct fields): selector names, method
// declaration names (definition), struct field / interface method names and keyed fields of
// named-type composite literals are renamed; plain identifiers are not.
package rename

import (
	"errors"
	"fmt"
	"go/ast"
	"go/parser"
	"go/scanner"
	"go/token"
	"sort"
	"strings"
)

// Options selects what the rename treats as the target.
type Options struct {
	// IsDefinition is true when body is the renamed symbol's own declaration.
	IsDefinition bool
	// Member renames a method or struct field (selector namespace) instead of a package-level
	// identifier.
	Member bool
	// Qualifiers are the local import names through which body refers to the target's package
	// (e.g. "store" for `store.Open`); `q.OldName` is renamed when `q` is not shadowed.
	Qualifiers []string
}

// Result is the rewritten body.
type Result struct {
	Body         string
	Replacements int
	// Mode reports the analysis used: "decl", "stmts" (AST) or "tokens" (scanner fallback).
	Mode string
}

// Analysis modes.
const (
	ModeDecl   = "decl"
	ModeStmts  = "stmts"
	ModeTokens = "tokens"
)

// ErrCapture is returned (wrapped) when a renamed reference would be captured by a local
// declaration already named newName in its scope.
var ErrCapture = errors.New("rename would be captured by a local declaration")

// ValidIdent reports whether name is a legal, non-keyword, non-blank Go identifier.
func ValidIdent(name string) bool {
	return name != "_" && token.IsIdentifier(name)
}

// RenameSymbolBody renames identifier oldName to newName in body.
func RenameSymbolBody(body, oldName, newName string, opts Options) (Result, error) {
	if !ValidIdent(oldName) {
		return Result{}, fmt.Errorf("rename: %q is not a Go identifier", oldName)
	}
	if !ValidIdent(newName) {
		return Result{}, fmt.Errorf("rename: %q is not a Go identifier", newName)
	}
	if oldName == newName || !strings.Contains(body, oldName) {
		return Result{Body: body, Mode: ModeTokens}, nil
	}
	if r, ok, err := renameAST(body, oldName, newName, opts, ModeDecl); ok {
		return r, err
	}
	if r, ok, err := renameAST(body, oldName, newName, opts, ModeStmts); ok {
		return r, err
	}
	return renameTokens(body, oldName, newName, opts)
}

// Wrappers placing body at a known offset of a parseable file.
const (
	declPrefix  = "package p\n"
	stmtsPrefix = "package p\nfunc _() {\n"
	stmtsSuffix = "\n}\n"
)

func renameAST(body, oldName, newName string, opts Options, mode string) (Result, bool, error) {
	var src, prefix string
	if mode == ModeDecl {
		prefix = declPrefix
		src = prefix + body + "\n"
	} else {
		prefix = stmtsPrefix
		src = prefix + body + stmtsSuffix
	}
	fset := token.NewFileSet()
	file, err := parser.ParseFile(fset, "body.go", src, parser.ParseComments)
	if err != nil {
		return Result{}, false, nil
	}
	tf := fset.File(file.Pos())
	r := &renamer{old: oldName, new: newName, opts: opts, top: topLevel(file)}
	r.walk(file, nil)
	if err := r.checkCapture(); err != nil {
		return Result{}, true, err
	}
	offs := make([]int, 0, len(r.hits))
	for _, id := range r.hits {
		off := tf.Offset(id.Pos()) - len(prefix)
		if off < 0 || off+len(oldName) > len(body) || body[off:off+len(oldName)] != oldName {
			return Result{}, true, fmt.Errorf("rename: internal offset mismatch at %d", off)
		}
		offs = append(offs, off)
	}
	return Result{Body: splice(body, offs, oldName, newName), Replacements: len(offs), Mode: mode}, true, nil
}

func splice(body string, offs []int, oldName, newName string) string {
	sort.Ints(offs)
	var b strings.Builder
	b.Grow(len(body) + len(offs)*(len(newName)-len(oldName)))
	last := 0
	for _, o := range offs {
		if o < last {
			continue // duplicate
		}
		b.WriteString(body[last:o])
		b.WriteString(newName)
		last = o + len(oldName)
	}
	b.WriteString(body[last:])
	return b.String()
}

// topLevel collects the declaring nodes of package-level objects (what ast.Object.Decl points
// to for the file scope): non-method FuncDecls and the specs of top-level GenDecls.
func topLevel(f *ast.File) map[any]bool {
	m := map[any]bool{}
	for _, d := range f.Decls {
		switch d := d.(type) {
		case *ast.FuncDecl:
			if d.Recv == nil {
				m[d] = true
			}
		case *ast.GenDecl:
			for _, s := range d.Specs {
				m[s] = true
			}
		}
	}
	return m
}

type renamer struct {
	old, new string
	opts     Options
	top      map[any]bool
	hits     []*ast.Ident
	// locals of newName: declaring ident and the node bounding its scope.
	captures []scopeSpan
	stack    []ast.Node
	// paramScope, when set, is where the scope of the parameters / results / receiver currently
	// being declared begins (the function body): signature types are outside it.
	paramScope token.Pos
}

type scopeSpan struct{ from, to token.Pos }

// local reports whether id resolves to a non-package-level declaration of the body.
func (r *renamer) local(id *ast.Ident) bool {
	return id.Obj != nil && !r.top[id.Obj.Decl]
}

func (r *renamer) hit(id *ast.Ident) {
	if id != nil && id.Name == r.old {
		r.hits = append(r.hits, id)
	}
}

// ident handles a plain identifier in expression / type position.
func (r *renamer) ident(id *ast.Ident) {
	if id.Name == r.new && r.local(id) && id.Obj.Pos() == id.Pos() {
		r.recordCapture(id)
	}
	if r.opts.Member || id.Name != r.old || r.local(id) {
		return
	}
	r.hit(id)
}

func (r *renamer) recordCapture(id *ast.Ident) {
	// Scope of a local: from its declaration to the end of the innermost enclosing block-like node.
	for i := len(r.stack) - 1; i >= 0; i-- {
		switch n := r.stack[i].(type) {
		case *ast.BlockStmt, *ast.IfStmt, *ast.ForStmt, *ast.RangeStmt, *ast.SwitchStmt,
			*ast.TypeSwitchStmt, *ast.CaseClause, *ast.CommClause, *ast.FuncDecl, *ast.FuncLit,
			*ast.TypeSpec:
			from := id.Pos()
			if r.paramScope > from {
				from = r.paramScope
			}
			r.captures = append(r.captures, scopeSpan{from: from, to: n.End()})
			return
		}
	}
}

func (r *renamer) checkCapture() error {
	if r.opts.Member {
		return nil
	}
	for _, h := range r.hits {
		for _, c := range r.captures {
			if h.Pos() >= c.from && h.Pos() < c.to {
				return fmt.Errorf("%w: `%s` is declared locally in the scope of a renamed reference", ErrCapture, r.new)
			}
		}
	}
	return nil
}

func (r *renamer) qualifier(x ast.Expr) bool {
	id, ok := x.(*ast.Ident)
	if !ok || id.Obj != nil {
		return false
	}
	for _, q := range r.opts.Qualifiers {
		if q == id.Name {
			return true
		}
	}
	return false
}

// walk visits n; it handles every node whose identifiers need context and delegates the rest to
// ast.Inspect-style generic traversal.
func (r *renamer) walk(n ast.Node, _ ast.Node) {
	if n == nil {
		return
	}
	r.stack = append(r.stack, n)
	defer func() { r.stack = r.stack[:len(r.stack)-1] }()
	switch n := n.(type) {
	case *ast.File:
		// The `package p` name is synthetic.
		for _, d := range n.Decls {
			r.walk(d, n)
		}
		return
	case *ast.Ident:
		r.ident(n)
		return
	case *ast.SelectorExpr:
		r.walk(n.X, n)
		if n.Sel.Name == r.old && (r.opts.Member || r.qualifier(n.X)) {
			r.hit(n.Sel)
		}
		return
	case *ast.FuncDecl:
		if n.Recv != nil {
			r.signature(n.Body, func() { r.fieldList(n.Recv, false) })
			if r.opts.Member && r.opts.IsDefinition {
				r.hit(n.Name) // the renamed method's own declaration
			}
		} else {
			r.ident(n.Name)
		}
		r.funcType(n.Type, n.Body)
		if n.Body != nil {
			r.walk(n.Body, n)
		}
		return
	case *ast.FuncLit:
		r.funcType(n.Type, n.Body)
		r.walk(n.Body, n)
		return
	case *ast.FuncType:
		r.funcType(n, nil)
		return
	case *ast.TypeSpec:
		r.ident(n.Name)
		if n.TypeParams != nil {
			r.fieldList(n.TypeParams, false)
		}
		r.walk(n.Type, n)
		return
	case *ast.StructType:
		r.fieldList(n.Fields, true)
		return
	case *ast.InterfaceType:
		r.fieldList(n.Methods, true)
		return
	case *ast.CompositeLit:
		if n.Type != nil {
			r.walk(n.Type, n)
		}
		keyed := memberKeyed(n.Type)
		for _, e := range n.Elts {
			kv, ok := e.(*ast.KeyValueExpr)
			if !ok {
				r.walk(e, n)
				continue
			}
			if k, ok := kv.Key.(*ast.Ident); ok && keyed {
				if r.opts.Member {
					r.hit(k) // struct field key
				}
			} else {
				r.walk(kv.Key, kv)
			}
			r.walk(kv.Value, kv)
		}
		return
	case *ast.LabeledStmt:
		r.walk(n.Stmt, n) // label names live in their own namespace
		return
	case *ast.BranchStmt:
		return
	}
	ast.Inspect(n, func(c ast.Node) bool {
		if c == n {
			return true
		}
		if c != nil {
			r.walk(c, n)
		}
		return false
	})
}

// funcType visits a signature. Type parameters are in scope from their own declaration (they
// may constrain each other); parameters and results only from the body on.
func (r *renamer) funcType(ft *ast.FuncType, body *ast.BlockStmt) {
	if ft == nil {
		return
	}
	if ft.TypeParams != nil {
		r.fieldList(ft.TypeParams, false)
	}
	r.signature(body, func() {
		r.fieldList(ft.Params, false)
		if ft.Results != nil {
			r.fieldList(ft.Results, false)
		}
	})
}

func (r *renamer) signature(body *ast.BlockStmt, visit func()) {
	saved := r.paramScope
	if body != nil {
		r.paramScope = body.Lbrace
	}
	visit()
	r.paramScope = saved
}

// fieldList visits a field list. In member namespaces (struct fields, interface methods) the
// field names are member names; elsewhere (params, results, receivers, type params) they are
// local declarations, handled by ident (they shadow the target and never match it).
func (r *renamer) fieldList(fl *ast.FieldList, memberNames bool) {
	if fl == nil {
		return
	}
	r.stack = append(r.stack, fl)
	defer func() { r.stack = r.stack[:len(r.stack)-1] }()
	for _, f := range fl.List {
		for _, name := range f.Names {
			if memberNames {
				if r.opts.Member && r.opts.IsDefinition {
					r.hit(name)
				}
			} else {
				r.ident(name)
			}
		}
		if f.Type != nil {
			r.walk(f.Type, f)
		}
	}
}

// memberKeyed reports whether the keys of a composite literal of type t are field names (struct
// literals: named / qualified / struct types, or unknown elided types) rather than expressions
// (map keys, array / slice indices).
func memberKeyed(t ast.Expr) bool {
	switch t := t.(type) {
	case *ast.MapType, *ast.ArrayType:
		return false
	case *ast.ParenExpr:
		return memberKeyed(t.X)
	default:
		return true
	}
}

// renameTokens is the scanner-only fallback for bodies that do not parse.
func renameTokens(body, oldName, newName string, opts Options) (Result, error) {
	fset := token.NewFileSet()
	f := fset.AddFile("body.go", -1, len(body))
	var s scanner.Scanner
	s.Init(f, []byte(body), nil, 0)
	var offs []int
	prevPeriod := false
	var prevIdent string
	for {
		pos, tok, lit := s.Scan()
		if tok == token.EOF {
			break
		}
		if tok == token.IDENT && lit == oldName {
			member := prevPeriod
			qualified := false
			if member {
				for _, q := range opts.Qualifiers {
					if q == prevIdent {
						qualified = true
					}
				}
			}
			if (opts.Member && member) || (!opts.Member && (!member || qualified)) {
				offs = append(offs, f.Offset(pos))
			}
		}
		if tok == token.PERIOD {
			prevPeriod = true
		} else {
			if tok == token.IDENT {
				prevIdent = lit
			} else {
				prevIdent = ""
			}
			prevPeriod = false
		}
	}
	return Result{Body: splice(body, offs, oldName, newName), Replacements: len(offs), Mode: ModeTokens}, nil
}
