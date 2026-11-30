package contract

import (
	"fmt"
	"go/ast"
	"go/parser"
	"strings"
)

// Compat is the compatibility class between two versions of a symbol's contract. Its text form
// is exactly the wire name of `sace_engine::CompatClass` ("Identical", "Compatible",
// "Breaking", "Unknown").
type Compat int

// SACE compatibility classes, ordered by severity (Unknown last: nothing can be said).
const (
	Identical Compat = iota
	Compatible
	Breaking
	Unknown
)

// Descriptive aliases: no observable face change / only additive, backward-compatible change.
const (
	Unchanged          = Identical
	BackwardCompatible = Compatible
)

var compatNames = [...]string{"Identical", "Compatible", "Breaking", "Unknown"}

func (c Compat) String() string {
	if c < 0 || int(c) >= len(compatNames) {
		return fmt.Sprintf("Compat(%d)", int(c))
	}
	return compatNames[c]
}

// MarshalText encodes c as its SACE wire name.
func (c Compat) MarshalText() ([]byte, error) {
	if c < 0 || int(c) >= len(compatNames) {
		return nil, fmt.Errorf("contract: invalid Compat %d", int(c))
	}
	return []byte(compatNames[c]), nil
}

// UnmarshalText decodes a SACE wire name.
func (c *Compat) UnmarshalText(b []byte) error {
	for i, n := range compatNames {
		if n == string(b) {
			*c = Compat(i)
			return nil
		}
	}
	return fmt.Errorf("contract: unknown compat class %q", b)
}

// boundaryPrefixes mark cross-language boundary lines (see `adapters/rs/src/bridges.rs`).
var boundaryPrefixes = [...]string{"provides ", "consumes "}

// ClassifyCompat classifies a contract change the way dependents experience it:
//
//   - Identical: same surface.
//   - Compatible: only additive changes — new symbols in a multi-symbol surface, new struct
//     fields appended anywhere while existing fields keep their relative order, name, type and
//     tag (and the struct does not lose comparability), a method receiver relaxed from pointer
//     to value (the method set only grows), a pure reordering of symbols, or changes confined
//     to cross-language boundary lines.
//   - Breaking: anything else — any change to a func/method signature, interface method set,
//     defined/aliased type, constant value or variable type; a removed symbol or field.
//   - Unknown: the contracts belong to different languages.
//
// Adding a struct field follows the Go 1 compatibility promise (and `apidiff`): it is
// Compatible even though unkeyed composite literals of the struct would stop compiling.
func ClassifyCompat(oldC, newC Contract) Compat {
	if oldC.Language != newC.Language {
		return Unknown
	}
	if oldC.Surface == newC.Surface {
		return Identical
	}
	oldU, newU := units(oldC.Surface), units(newC.Surface)
	if strings.Join(oldU, unitSep) == strings.Join(newU, unitSep) {
		return Compatible // only boundary lines changed
	}
	return classifyUnits(oldU, newU)
}

// ClassifySurfaces is ClassifyCompat on two Go surfaces.
func ClassifySurfaces(oldSurface, newSurface string) Compat {
	return ClassifyCompat(New(oldSurface), New(newSurface))
}

// units splits a surface into per-symbol surfaces with boundary lines removed.
func units(surface string) []string {
	var out []string
	for _, u := range strings.Split(surface, unitSep) {
		var keep []string
		for _, l := range strings.Split(u, "\n") {
			if !isBoundary(l) && l != "" {
				keep = append(keep, l)
			}
		}
		if len(keep) > 0 {
			out = append(out, strings.Join(keep, "\n"))
		}
	}
	return out
}

func isBoundary(line string) bool {
	for _, p := range boundaryPrefixes {
		if strings.HasPrefix(line, p) {
			return true
		}
	}
	return false
}

func classifyUnits(oldU, newU []string) Compat {
	oldK, okOld := keyed(oldU)
	newK, okNew := keyed(newU)
	if !okOld || !okNew {
		if len(oldU) == 1 && len(newU) == 1 {
			return unitCompat(oldU[0], newU[0])
		}
		return Breaking
	}
	res := Identical
	for k, o := range oldK {
		n, ok := newK[k]
		if !ok {
			return Breaking // a symbol disappeared (or was renamed)
		}
		res = max(res, unitCompat(o, n))
	}
	if res == Identical {
		// Added symbols, or the same symbols in a different order.
		res = Compatible
	}
	return res
}

// keyed indexes units by symbol key; ok is false when a key is missing or repeated.
func keyed(us []string) (map[string]string, bool) {
	m := make(map[string]string, len(us))
	for _, u := range us {
		k := unitKey(u)
		if k == "" {
			return nil, false
		}
		if _, dup := m[k]; dup {
			return nil, false
		}
		m[k] = u
	}
	return m, true
}

// unitKey identifies the symbol a single-symbol surface describes, e.g. "func F",
// "method List.Push", "type S", "const A", "var V". Receiver pointer-ness is not part of it.
func unitKey(u string) string {
	line, _, _ := strings.Cut(u, "\n")
	kw, rest, ok := strings.Cut(line, " ")
	if !ok {
		return ""
	}
	if kw == "func" && strings.HasPrefix(rest, "(") {
		recv, after, ok := cutBalanced(rest)
		if !ok {
			return ""
		}
		base := strings.TrimPrefix(recv, "*")
		if i := strings.IndexByte(base, '['); i >= 0 {
			base = base[:i]
		}
		name := identPrefix(strings.TrimPrefix(after, " "))
		if name == "" || base == "" {
			return ""
		}
		return "method " + base + "." + name
	}
	switch kw {
	case "func", "type", "const", "var":
		if name := identPrefix(rest); name != "" {
			return kw + " " + name
		}
	}
	return ""
}

// cutBalanced splits "(inner) rest" at the parenthesis matching the leading '('.
func cutBalanced(s string) (inner, rest string, ok bool) {
	depth := 0
	for i, c := range s {
		switch c {
		case '(':
			depth++
		case ')':
			depth--
			if depth == 0 {
				return s[1:i], s[i+1:], true
			}
		}
	}
	return "", "", false
}

func identPrefix(s string) string {
	end := strings.IndexAny(s, " [(=")
	if end < 0 {
		return s
	}
	return s[:end]
}

// unitCompat classifies two surfaces of the same symbol.
func unitCompat(o, n string) Compat {
	if o == n {
		return Identical
	}
	// Pointer → value receiver: every caller of the old method set still type-checks.
	if strings.HasPrefix(o, "func (*") && n == "func ("+strings.TrimPrefix(o, "func (*") {
		return Compatible
	}
	if c, ok := structCompat(o, n); ok {
		return c
	}
	return Breaking
}

// structFieldsOf splits a struct type surface into its header ("type S[τ0 any]") and field
// lines; ok is false for non-struct surfaces.
func structFieldsOf(u string) (header string, fields []string, ok bool) {
	lines := strings.Split(u, "\n")
	first := lines[0]
	switch {
	case len(lines) == 1 && strings.HasPrefix(first, "type ") && strings.HasSuffix(first, " struct{}"):
		return strings.TrimSuffix(first, " struct{}"), nil, true
	case len(lines) >= 3 && strings.HasPrefix(first, "type ") && strings.HasSuffix(first, " struct {") &&
		lines[len(lines)-1] == "}":
		fs := make([]string, 0, len(lines)-2)
		for _, l := range lines[1 : len(lines)-1] {
			fs = append(fs, strings.TrimPrefix(l, "\t"))
		}
		return strings.TrimSuffix(first, " struct {"), fs, true
	}
	return "", nil, false
}

func structCompat(o, n string) (Compat, bool) {
	oh, of, ok1 := structFieldsOf(o)
	nh, nf, ok2 := structFieldsOf(n)
	if !ok1 || !ok2 || oh != nh {
		return 0, false
	}
	// Old fields must survive unchanged, in the same relative order.
	added := make([]string, 0, len(nf))
	j := 0
	for _, f := range nf {
		if j < len(of) && of[j] == f {
			j++
			continue
		}
		added = append(added, f)
	}
	if j != len(of) {
		return Breaking, true
	}
	// A struct that was comparable must stay comparable (== and map keys in callers).
	oldComparable := true
	for _, f := range of {
		if !fieldComparable(f) {
			oldComparable = false
			break
		}
	}
	if oldComparable {
		for _, f := range added {
			if !fieldComparable(f) {
				return Breaking, true
			}
		}
	}
	return Compatible, true
}

// fieldComparable reports whether a rendered struct field line is syntactically known to be
// comparable. Unparseable lines are conservatively treated as incomparable.
func fieldComparable(line string) bool {
	e, err := parser.ParseExpr("struct{ " + line + " }")
	if err != nil {
		return false
	}
	st, ok := e.(*ast.StructType)
	if !ok || st.Fields == nil || len(st.Fields.List) != 1 {
		return false
	}
	return typeComparable(st.Fields.List[0].Type)
}

func typeComparable(e ast.Expr) bool {
	switch t := unparen(e).(type) {
	case *ast.MapType, *ast.FuncType:
		return false
	case *ast.ArrayType:
		return t.Len != nil && typeComparable(t.Elt)
	case *ast.StructType:
		for _, f := range t.Fields.List {
			if !typeComparable(f.Type) {
				return false
			}
		}
	}
	return true
}
