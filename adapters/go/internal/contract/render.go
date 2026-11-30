package contract

import (
	"bytes"
	"go/ast"
	"go/printer"
	"go/token"
	"sort"
	"strconv"
	"strings"
)

// renderer prints type expressions canonically: parentheses dropped, one space after commas,
// interface elements and union terms sorted, nested struct/interface types on one line, and
// type-parameter identifiers alpha-renamed through subst.
type renderer struct {
	subst map[string]string
}

// typeParamName is the canonical, position-based name of the i-th type parameter. "τ" is a
// valid Go identifier letter, so surfaces stay parseable, yet never collides in practice.
func typeParamName(i int) string { return "τ" + strconv.Itoa(i) }

func (r *renderer) ident(name string) string {
	if s, ok := r.subst[name]; ok {
		return s
	}
	// Universe aliases render as the type they denote.
	switch name {
	case "byte":
		return "uint8"
	case "rune":
		return "int32"
	}
	return name
}

// typ renders a type (or constraint) expression.
func (r *renderer) typ(e ast.Expr) string {
	switch t := e.(type) {
	case nil:
		return ""
	case *ast.Ident:
		return r.ident(t.Name)
	case *ast.ParenExpr:
		return r.typ(t.X)
	case *ast.SelectorExpr:
		// Package-qualified name: a type parameter can never be the qualifier.
		return exprString(t.X) + "." + t.Sel.Name
	case *ast.StarExpr:
		return "*" + r.typ(t.X)
	case *ast.UnaryExpr: // ~T in constraints
		return t.Op.String() + r.typ(t.X)
	case *ast.BinaryExpr:
		if t.Op == token.OR {
			return strings.Join(r.unionTerms(t), " | ")
		}
		return exprString(t)
	case *ast.ArrayType:
		switch {
		case t.Len == nil:
			return "[]" + r.typ(t.Elt)
		default:
			if _, ok := t.Len.(*ast.Ellipsis); ok {
				return "[...]" + r.typ(t.Elt)
			}
			return "[" + constExprString(t.Len) + "]" + r.typ(t.Elt)
		}
	case *ast.Ellipsis:
		return "..." + r.typ(t.Elt)
	case *ast.MapType:
		return "map[" + r.typ(t.Key) + "]" + r.typ(t.Value)
	case *ast.ChanType:
		val := r.typ(t.Value)
		switch t.Dir {
		case ast.SEND:
			return "chan<- " + val
		case ast.RECV:
			return "<-chan " + val
		default:
			if inner, ok := unparen(t.Value).(*ast.ChanType); ok && inner.Dir == ast.RECV {
				return "chan (" + val + ")"
			}
			return "chan " + val
		}
	case *ast.FuncType:
		return "func" + r.signature(t)
	case *ast.StructType:
		fields := r.structFields(t)
		if len(fields) == 0 {
			return "struct{}"
		}
		return "struct{ " + strings.Join(fields, "; ") + " }"
	case *ast.InterfaceType:
		elems := r.interfaceElems(t)
		if len(elems) == 0 {
			return "any"
		}
		return "interface{ " + strings.Join(elems, "; ") + " }"
	case *ast.IndexExpr:
		return r.typ(t.X) + "[" + r.typ(t.Index) + "]"
	case *ast.IndexListExpr:
		args := make([]string, len(t.Indices))
		for i, a := range t.Indices {
			args[i] = r.typ(a)
		}
		return r.typ(t.X) + "[" + strings.Join(args, ", ") + "]"
	default:
		return exprString(e)
	}
}

// unionTerms flattens a `A | B | C` constraint into sorted, deduplicated terms.
func (r *renderer) unionTerms(e ast.Expr) []string {
	var terms []string
	var walk func(ast.Expr)
	walk = func(x ast.Expr) {
		x = unparen(x)
		if b, ok := x.(*ast.BinaryExpr); ok && b.Op == token.OR {
			walk(b.X)
			walk(b.Y)
			return
		}
		terms = append(terms, r.typ(x))
	}
	walk(e)
	return sortedUnique(terms)
}

// fieldTypes repeats each field's type once per declared name (once if unnamed).
func (r *renderer) fieldTypes(fl *ast.FieldList) []string {
	if fl == nil {
		return nil
	}
	var out []string
	for _, f := range fl.List {
		t := r.typ(f.Type)
		n := len(f.Names)
		if n == 0 {
			n = 1
		}
		for range n {
			out = append(out, t)
		}
	}
	return out
}

// signature renders "(params) results" with names dropped.
func (r *renderer) signature(ft *ast.FuncType) string {
	s := "(" + strings.Join(r.fieldTypes(ft.Params), ", ") + ")"
	res := r.fieldTypes(ft.Results)
	switch len(res) {
	case 0:
	case 1:
		s += " " + res[0]
	default:
		s += " (" + strings.Join(res, ", ") + ")"
	}
	return s
}

// structFields renders one entry per field (multi-name fields expanded), in declaration order.
func (r *renderer) structFields(st *ast.StructType) []string {
	if st.Fields == nil {
		return nil
	}
	var out []string
	for _, f := range st.Fields.List {
		t := r.typ(f.Type)
		tag := ""
		if f.Tag != nil {
			tag = " " + canonicalTag(f.Tag.Value)
		}
		if len(f.Names) == 0 {
			out = append(out, t+tag)
			continue
		}
		for _, n := range f.Names {
			out = append(out, n.Name+" "+t+tag)
		}
	}
	return out
}

// interfaceElems renders methods as "Name(params) results" and embedded elements as types,
// sorted so that member reordering never changes the surface.
func (r *renderer) interfaceElems(it *ast.InterfaceType) []string {
	if it.Methods == nil {
		return nil
	}
	var out []string
	for _, f := range it.Methods.List {
		if ft, ok := f.Type.(*ast.FuncType); ok && len(f.Names) > 0 {
			for _, n := range f.Names {
				out = append(out, n.Name+r.signature(ft))
			}
			continue
		}
		out = append(out, r.typ(f.Type))
	}
	return sortedUnique(out)
}

// bindTypeParams assigns canonical names to the type parameters of fl (in order, starting at
// the current size of subst) and returns the rendered "[τ0 C0, τ1 C1]" list.
func (r *renderer) bindTypeParams(fl *ast.FieldList) string {
	if fl == nil || len(fl.List) == 0 {
		return ""
	}
	if r.subst == nil {
		r.subst = map[string]string{}
	}
	type param struct {
		name       string
		constraint ast.Expr
	}
	var ps []param
	for _, f := range fl.List {
		for _, n := range f.Names {
			ps = append(ps, param{n.Name, f.Type})
		}
	}
	// Bind every name first: constraints may refer to any parameter of the list.
	for i, p := range ps {
		if p.name != "_" {
			r.subst[p.name] = typeParamName(i)
		}
	}
	parts := make([]string, len(ps))
	for i, p := range ps {
		parts[i] = typeParamName(i) + " " + r.typ(p.constraint)
	}
	return "[" + strings.Join(parts, ", ") + "]"
}

// FuncSurface is the contract surface of a function or method declaration:
//
//	func Name[τ0 C](T1, T2) R
//	func (*Recv[τ0]) Name(T1) (R1, R2)
func FuncSurface(fd *ast.FuncDecl) string {
	r := &renderer{subst: map[string]string{}}
	var b strings.Builder
	b.WriteString("func ")
	if fd.Recv != nil && len(fd.Recv.List) > 0 {
		b.WriteString("(" + r.receiver(fd.Recv.List[0].Type) + ") ")
	}
	b.WriteString(fd.Name.Name)
	b.WriteString(r.bindTypeParams(fd.Type.TypeParams))
	b.WriteString(r.signature(fd.Type))
	return b.String()
}

// receiver binds the receiver's type parameters ("*List[E]" → "*List[τ0]") and renders it.
func (r *renderer) receiver(e ast.Expr) string {
	e = unparen(e)
	ptr := ""
	if s, ok := e.(*ast.StarExpr); ok {
		ptr = "*"
		e = unparen(s.X)
	}
	var base ast.Expr
	var params []ast.Expr
	switch t := e.(type) {
	case *ast.IndexExpr:
		base, params = t.X, []ast.Expr{t.Index}
	case *ast.IndexListExpr:
		base, params = t.X, t.Indices
	default:
		return ptr + r.typ(e)
	}
	names := make([]string, len(params))
	for i, p := range params {
		names[i] = typeParamName(i)
		if id, ok := p.(*ast.Ident); ok && id.Name != "_" {
			r.subst[id.Name] = names[i]
		}
	}
	return ptr + r.typ(base) + "[" + strings.Join(names, ", ") + "]"
}

// receiverBase is the bare receiver type name: "*List[T]" → "List".
func receiverBase(e ast.Expr) string {
	for {
		switch t := e.(type) {
		case *ast.ParenExpr:
			e = t.X
		case *ast.StarExpr:
			e = t.X
		case *ast.IndexExpr:
			e = t.X
		case *ast.IndexListExpr:
			e = t.X
		case *ast.Ident:
			return t.Name
		default:
			return exprString(e)
		}
	}
}

// TypeSurface is the contract surface of a type spec. Struct and interface definitions are
// rendered one member per line (struct fields in declaration order, interface members sorted):
//
//	type Name[τ0 any] struct {
//		A int `json:"a"`
//		b string
//	}
//	type Alias = other.T
//	type ID int
func TypeSurface(ts *ast.TypeSpec) string {
	r := &renderer{subst: map[string]string{}}
	head := "type " + ts.Name.Name + r.bindTypeParams(ts.TypeParams) + " "
	if ts.Assign.IsValid() {
		return head + "= " + r.typ(ts.Type)
	}
	var members []string
	var kw string
	switch t := unparen(ts.Type).(type) {
	case *ast.StructType:
		kw, members = "struct", r.structFields(t)
	case *ast.InterfaceType:
		kw, members = "interface", r.interfaceElems(t)
	default:
		return head + r.typ(ts.Type)
	}
	if len(members) == 0 {
		return head + kw + "{}"
	}
	return head + kw + " {\n\t" + strings.Join(members, "\n\t") + "\n}"
}

// canonicalTag re-quotes a struct tag literal: backquoted when possible, else double-quoted.
func canonicalTag(lit string) string {
	s, err := strconv.Unquote(lit)
	if err != nil {
		return lit
	}
	if strconv.CanBackquote(s) {
		return "`" + s + "`"
	}
	return strconv.Quote(s)
}

func unparen(e ast.Expr) ast.Expr {
	for {
		p, ok := e.(*ast.ParenExpr)
		if !ok {
			return e
		}
		e = p.X
	}
}

func sortedUnique(in []string) []string {
	sort.Strings(in)
	out := in[:0]
	for i, s := range in {
		if i == 0 || s != in[i-1] {
			out = append(out, s)
		}
	}
	return out
}

// exprString prints an expression with go/printer on a fresh FileSet, so source positions (and
// hence the original line breaks) cannot influence the output; whitespace runs outside
// literals are then collapsed to single spaces.
func exprString(e ast.Expr) string {
	var buf bytes.Buffer
	if err := printer.Fprint(&buf, token.NewFileSet(), e); err != nil {
		return ""
	}
	return collapseSpace(buf.String())
}

// constExprString renders a constant expression (array length, constant value): folded when
// possible, printed canonically otherwise.
func constExprString(e ast.Expr) string {
	if v, ok := evalConst(e, -1); ok {
		return v.val.ExactString()
	}
	return exprString(e)
}

// collapseSpace replaces every whitespace run outside string/rune literals by one space.
func collapseSpace(s string) string {
	var b strings.Builder
	var quote byte
	space := false
	for i := 0; i < len(s); i++ {
		c := s[i]
		if quote != 0 {
			b.WriteByte(c)
			switch {
			case c == '\\' && quote != '`' && i+1 < len(s):
				i++
				b.WriteByte(s[i])
			case c == quote:
				quote = 0
			}
			continue
		}
		switch c {
		case ' ', '\t', '\n', '\r':
			space = true
			continue
		case '"', '\'', '`':
			quote = c
		}
		if space && b.Len() > 0 {
			b.WriteByte(' ')
		}
		space = false
		b.WriteByte(c)
	}
	return b.String()
}
