package contract

import (
	"go/ast"
	"go/constant"
	"go/token"
	"strconv"
)

// untypedKind orders untyped constant kinds as the Go spec does for mixed operands
// ("integer, rune, floating-point, complex": the later kind wins).
type untypedKind int

const (
	kBool untypedKind = iota
	kString
	kInt
	kRune
	kFloat
	kComplex
)

func (k untypedKind) numeric() bool { return k >= kInt }
func (k untypedKind) integer() bool { return k == kInt || k == kRune }

// name is the kind as shown in an untyped constant surface ("untyped int").
func (k untypedKind) name() string {
	return [...]string{"bool", "string", "int", "rune", "float", "complex"}[k]
}

// defaultType is the type a variable initialized with an untyped constant of this kind gets.
func (k untypedKind) defaultType() string {
	return [...]string{"bool", "string", "int", "int32", "float64", "complex128"}[k]
}

type cval struct {
	val  constant.Value
	kind untypedKind
}

// maxShift bounds constant shift counts so hostile input cannot allocate huge integers.
const maxShift = 1 << 12

// evalConst folds an untyped constant expression built from literals, true/false, iota (when
// iota >= 0), parentheses and operators. Anything else (identifiers, calls, conversions) is not
// folded; ok reports success.
func evalConst(e ast.Expr, iota int) (v cval, ok bool) {
	defer func() {
		// go/constant panics on operand combinations it does not support; treat as unfoldable.
		if recover() != nil {
			v, ok = cval{}, false
		}
	}()
	return eval(e, iota)
}

func eval(e ast.Expr, iota int) (cval, bool) {
	switch t := e.(type) {
	case *ast.ParenExpr:
		return eval(t.X, iota)
	case *ast.BasicLit:
		kinds := map[token.Token]untypedKind{
			token.INT: kInt, token.FLOAT: kFloat, token.IMAG: kComplex,
			token.CHAR: kRune, token.STRING: kString,
		}
		k, known := kinds[t.Kind]
		v := constant.MakeFromLiteral(t.Value, t.Kind, 0)
		if !known || v.Kind() == constant.Unknown {
			return cval{}, false
		}
		return cval{v, k}, true
	case *ast.Ident:
		switch {
		case t.Name == "iota" && iota >= 0:
			return cval{constant.MakeInt64(int64(iota)), kInt}, true
		case t.Name == "true" || t.Name == "false":
			return cval{constant.MakeBool(t.Name == "true"), kBool}, true
		}
		return cval{}, false
	case *ast.UnaryExpr:
		x, ok := eval(t.X, iota)
		if !ok {
			return cval{}, false
		}
		switch {
		case (t.Op == token.ADD || t.Op == token.SUB) && x.kind.numeric(),
			t.Op == token.XOR && x.kind.integer(),
			t.Op == token.NOT && x.kind == kBool:
			return cval{constant.UnaryOp(t.Op, x.val, 0), x.kind}, true
		}
		return cval{}, false
	case *ast.BinaryExpr:
		return evalBinary(t, iota)
	}
	return cval{}, false
}

func evalBinary(t *ast.BinaryExpr, iota int) (cval, bool) {
	x, ok := eval(t.X, iota)
	if !ok {
		return cval{}, false
	}
	y, ok := eval(t.Y, iota)
	if !ok {
		return cval{}, false
	}
	switch t.Op {
	case token.SHL, token.SHR:
		xi := constant.ToInt(x.val)
		n, exact := constant.Uint64Val(constant.ToInt(y.val))
		if !x.kind.numeric() || !y.kind.numeric() || xi.Kind() != constant.Int || !exact || n > maxShift {
			return cval{}, false
		}
		k := x.kind
		if !k.integer() {
			k = kInt // an untyped float shifted is an untyped int
		}
		return cval{constant.Shift(xi, t.Op, uint(n)), k}, true
	case token.EQL, token.NEQ, token.LSS, token.LEQ, token.GTR, token.GEQ:
		if (x.kind.numeric() != y.kind.numeric()) || (!x.kind.numeric() && x.kind != y.kind) {
			return cval{}, false
		}
		return cval{constant.MakeBool(constant.Compare(x.val, t.Op, y.val)), kBool}, true
	case token.LAND, token.LOR:
		if x.kind != kBool || y.kind != kBool {
			return cval{}, false
		}
		return cval{constant.BinaryOp(x.val, t.Op, y.val), kBool}, true
	}
	if x.kind == kString && y.kind == kString && t.Op == token.ADD {
		return cval{constant.BinaryOp(x.val, t.Op, y.val), kString}, true
	}
	if !x.kind.numeric() || !y.kind.numeric() {
		return cval{}, false
	}
	k := max(x.kind, y.kind)
	op := t.Op
	switch op {
	case token.ADD, token.SUB, token.MUL:
	case token.QUO:
		if constant.Sign(y.val) == 0 {
			return cval{}, false
		}
		if k.integer() {
			op = token.QUO_ASSIGN // integer division
		}
	case token.REM, token.AND, token.OR, token.XOR, token.AND_NOT:
		if !k.integer() || (op == token.REM && constant.Sign(y.val) == 0) {
			return cval{}, false
		}
	default:
		return cval{}, false
	}
	return cval{constant.BinaryOp(x.val, op, y.val), k}, true
}

func usesIota(e ast.Expr) bool {
	found := false
	ast.Inspect(e, func(n ast.Node) bool {
		if id, ok := n.(*ast.Ident); ok && id.Name == "iota" {
			found = true
		}
		return !found
	})
	return found
}

// ValueSymbols returns the symbols of a `const` or `var` declaration (grouped or not).
//
// Constant specs without type and values repeat the previous spec's type and expressions, and
// iota is the spec's index in the group, exactly as the Go spec defines. A constant's surface
// carries its folded value, so `B` in `const ( A Kind = iota; B )` has the surface
// "const B Kind = 1" — identical to writing `const B Kind = 1` explicitly.
func ValueSymbols(gd *ast.GenDecl) []Symbol {
	if gd.Tok != token.CONST && gd.Tok != token.VAR {
		return nil
	}
	var out []Symbol
	var lastType ast.Expr
	var lastValues []ast.Expr
	for idx, s := range gd.Specs {
		vs, ok := s.(*ast.ValueSpec)
		if !ok {
			continue
		}
		typ, values := vs.Type, vs.Values
		if gd.Tok == token.CONST {
			if typ == nil && len(values) == 0 {
				typ, values = lastType, lastValues
			} else {
				lastType, lastValues = typ, values
			}
		}
		for i, n := range vs.Names {
			if n.Name == "_" {
				continue
			}
			if gd.Tok == token.CONST {
				var v ast.Expr
				if i < len(values) {
					v = values[i]
				}
				out = append(out, Symbol{Name: n.Name, Kind: KindConst, Surface: constSurface(n.Name, typ, v, idx)})
			} else {
				out = append(out, Symbol{Name: n.Name, Kind: KindVar, Surface: varSurface(n.Name, typ, values, i, len(vs.Names))})
			}
		}
	}
	return out
}

// constSurface renders
//
//	const Name T = <value>          typed constant
//	const Name untyped K = <value>  untyped constant of kind K
//	const Name T = <expr>           value not foldable syntactically (iota noted if used)
func constSurface(name string, typ, value ast.Expr, iota int) string {
	r := &renderer{}
	s := "const " + name
	if value == nil {
		if typ != nil {
			s += " " + r.typ(typ)
		}
		return s
	}
	if v, ok := evalConst(value, iota); ok {
		if typ != nil {
			return s + " " + r.typ(typ) + " = " + v.val.ExactString()
		}
		return s + " untyped " + v.kind.name() + " = " + v.val.ExactString()
	}
	if typ != nil {
		s += " " + r.typ(typ)
	}
	s += " = " + exprString(value)
	if usesIota(value) {
		s += " /* iota=" + strconv.Itoa(iota) + " */"
	}
	return s
}

// varSurface renders "var Name T", inferring T from the initializer when it is syntactically
// evident; otherwise the canonical initializer expression stands in for the type.
func varSurface(name string, typ ast.Expr, values []ast.Expr, i, nNames int) string {
	r := &renderer{}
	s := "var " + name
	switch {
	case typ != nil:
		return s + " " + r.typ(typ)
	case len(values) == nNames:
		if t, ok := inferType(r, values[i]); ok {
			return s + " " + t
		}
		return s + " = " + exprString(values[i])
	case len(values) == 1: // `var a, b = f()`: the i-th result of a multi-value expression
		return s + " = " + exprString(values[0]) + " /* result " + strconv.Itoa(i) + " */"
	default: // malformed spec; the compiler rejects it
		return s
	}
}

// predeclaredTypes are the universe-scope type names usable as conversion functions.
var predeclaredTypes = map[string]bool{
	"bool": true, "string": true, "error": true, "any": true, "uintptr": true,
	"int": true, "int8": true, "int16": true, "int32": true, "int64": true,
	"uint": true, "uint8": true, "uint16": true, "uint32": true, "uint64": true,
	"float32": true, "float64": true, "complex64": true, "complex128": true,
	"byte": true, "rune": true,
}

// inferType is the type of a variable initializer when it is evident from syntax alone.
func inferType(r *renderer, e ast.Expr) (string, bool) {
	e = unparen(e)
	if v, ok := evalConst(e, -1); ok {
		return v.kind.defaultType(), true
	}
	switch t := e.(type) {
	case *ast.FuncLit:
		return "func" + r.signature(t.Type), true
	case *ast.CompositeLit:
		if t.Type == nil {
			return "", false
		}
		if at, ok := t.Type.(*ast.ArrayType); ok {
			if _, ell := at.Len.(*ast.Ellipsis); ell {
				for _, el := range t.Elts {
					if _, keyed := el.(*ast.KeyValueExpr); keyed {
						return "", false
					}
				}
				return "[" + strconv.Itoa(len(t.Elts)) + "]" + r.typ(at.Elt), true
			}
		}
		return r.typ(t.Type), true
	case *ast.UnaryExpr:
		if t.Op == token.AND {
			if cl, ok := unparen(t.X).(*ast.CompositeLit); ok {
				if inner, ok := inferType(r, cl); ok {
					return "*" + inner, true
				}
			}
		}
	case *ast.CallExpr:
		switch fn := unparen(t.Fun).(type) {
		case *ast.Ident:
			switch {
			case fn.Name == "new" && len(t.Args) == 1:
				return "*" + r.typ(t.Args[0]), true
			case fn.Name == "make" && len(t.Args) >= 1:
				return r.typ(t.Args[0]), true
			case predeclaredTypes[fn.Name] && len(t.Args) == 1:
				return r.typ(fn), true
			}
		case *ast.ArrayType, *ast.MapType, *ast.ChanType, *ast.FuncType, *ast.StarExpr, *ast.InterfaceType:
			if len(t.Args) == 1 {
				return r.typ(fn), true
			}
		}
	}
	return "", false
}
