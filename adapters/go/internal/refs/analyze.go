package refs

import (
	"fmt"
	"go/ast"
	"go/types"
	"sort"
	"strings"
)

// Analyze returns the outgoing dependency edges of one live, top-level Go symbol, sorted in
// `sace_model::DependencyEdge` order. It fails (rather than guess) when the symbol is unknown,
// not Go, or its body does not parse as Go declarations.
func (r *Resolver) Analyze(symbolID string) ([]DependencyEdge, error) {
	sf := r.files[symbolID]
	if sf == nil {
		sv, ok := r.snap.Symbols[symbolID]
		switch {
		case !ok:
			return nil, fmt.Errorf("refs: unknown symbol %q", symbolID)
		case !sv.Alive:
			return nil, fmt.Errorf("refs: symbol %q is not alive", symbolID)
		case sv.ParentID != nil:
			return nil, fmt.Errorf("refs: symbol %q is a member, not a top-level Go declaration", symbolID)
		default:
			return nil, fmt.Errorf("refs: symbol %q is not in a Go container", symbolID)
		}
	}
	if sf.parseErr != nil {
		return nil, fmt.Errorf("refs: symbol %q does not parse: %w", symbolID, sf.parseErr)
	}
	cp := r.check(unitKeyFor(sf))
	if cp == nil || cp.pkg == nil {
		return nil, fmt.Errorf("refs: package of %q could not be type-checked", symbolID)
	}
	f := cp.files[symbolID]
	if f == nil {
		return nil, fmt.Errorf("refs: symbol %q missing from its package view", symbolID)
	}
	w := &walker{r: r, cp: cp, sf: sf, file: f, self: symbolID, edges: map[DependencyEdge]bool{}}
	w.run()
	w.implements()
	return w.result(), nil
}

// AnalyzeAll analyzes every live top-level Go symbol. Symbols that fail are reported in errs
// and omitted from edges.
func (r *Resolver) AnalyzeAll() (edges map[string][]DependencyEdge, errs map[string]error) {
	edges, errs = map[string][]DependencyEdge{}, map[string]error{}
	ids := make([]string, 0, len(r.files))
	for id := range r.files {
		ids = append(ids, id)
	}
	sort.Strings(ids)
	for _, id := range ids {
		es, err := r.Analyze(id)
		if err != nil {
			errs[id] = err
			continue
		}
		edges[id] = es
	}
	return edges, errs
}

type walker struct {
	r     *Resolver
	cp    *checkedPkg
	sf    *symFile
	file  *ast.File
	self  string
	edges map[DependencyEdge]bool
	// kindOf overrides the default edge kind of a head identifier (callee, instantiated type).
	kindOf map[*ast.Ident]EdgeKind
	done   map[*ast.Ident]bool
}

func (w *walker) add(to string, k EdgeKind) {
	if to == "" || to == w.self {
		return
	}
	w.edges[DependencyEdge{To: to, Kind: k}] = true
}

func (w *walker) result() []DependencyEdge {
	strong := map[string]bool{}
	for e := range w.edges {
		if e.Kind != References && e.Kind != Unresolved {
			strong[e.To] = true
		}
	}
	out := make([]DependencyEdge, 0, len(w.edges))
	for e := range w.edges {
		if e.Kind == References && strong[e.To] {
			continue // a stronger resolved edge to the same symbol subsumes the plain reference
		}
		out = append(out, e)
	}
	return SortEdges(out)
}

// head strips parens and generic instantiation from a callee / type expression and returns
// the identifier naming it (`f`, `pkg.F` -> F, `x.M` -> M, `F[int]` -> F).
func head(e ast.Expr) *ast.Ident {
	for {
		switch t := e.(type) {
		case *ast.ParenExpr:
			e = t.X
		case *ast.IndexExpr:
			e = t.X
		case *ast.IndexListExpr:
			e = t.X
		case *ast.Ident:
			return t
		case *ast.SelectorExpr:
			return t.Sel
		default:
			return nil
		}
	}
}

func (w *walker) run() {
	info := w.cp.info
	w.kindOf = map[*ast.Ident]EdgeKind{}
	w.done = map[*ast.Ident]bool{}
	decls := bodyDecls(w.file)

	// Pass 1: classify callee / instantiated-type heads.
	for _, d := range decls {
		ast.Inspect(d, func(n ast.Node) bool {
			switch n := n.(type) {
			case *ast.CallExpr:
				h := head(n.Fun)
				if h == nil {
					return true
				}
				if tv, ok := info.Types[n.Fun]; ok && tv.IsType() {
					w.kindOf[h] = TypeRef // conversion T(x)
					return true
				}
				if b, ok := info.Uses[h].(*types.Builtin); ok && b.Name() == "new" && len(n.Args) == 1 {
					if th := head(n.Args[0]); th != nil {
						w.kindOf[th] = Instantiates
					}
					return true
				}
				w.kindOf[h] = Calls
			case *ast.CompositeLit:
				if n.Type != nil {
					if th := head(n.Type); th != nil {
						w.kindOf[th] = Instantiates
					}
				}
			}
			return true
		})
	}

	// Pass 2: resolve every use.
	for _, d := range decls {
		ast.Inspect(d, func(n ast.Node) bool {
			switch n := n.(type) {
			case *ast.SelectorExpr:
				w.selector(n)
			case *ast.Ident:
				w.ident(n)
			}
			return true
		})
	}
}

func (w *walker) kind(id *ast.Ident, obj types.Object) (EdgeKind, bool) {
	if k, ok := w.kindOf[id]; ok {
		if _, isType := obj.(*types.TypeName); !isType && k == Instantiates {
			return References, true
		}
		return k, true
	}
	switch obj.(type) {
	case *types.TypeName:
		return TypeRef, true
	case *types.Func, *types.Var, *types.Const:
		return References, true
	default:
		return "", false // PkgName, Label, Builtin, Nil
	}
}

func (w *walker) selector(n *ast.SelectorExpr) {
	info := w.cp.info
	if w.done[n.Sel] {
		return
	}
	w.done[n.Sel] = true
	if sel, ok := info.Selections[n]; ok {
		w.use(n.Sel, sel.Obj(), sel.Recv())
		return
	}
	if obj := info.Uses[n.Sel]; obj != nil {
		w.use(n.Sel, obj, nil) // qualified identifier pkg.Name
		return
	}
	// Unresolved selection.
	if x, ok := n.X.(*ast.Ident); ok {
		if pn, ok := info.Uses[x].(*types.PkgName); ok {
			w.add(pn.Imported().Path()+"#"+n.Sel.Name, Unresolved)
			return
		}
		if info.Uses[x] == nil && info.Defs[x] == nil && w.cp.undefined[x.Pos()] {
			w.done[x] = true
			w.add(w.guessExternal(x.Name)+"#"+n.Sel.Name, Unresolved)
			return
		}
	}
	if tv, ok := info.Types[n.X]; ok && tv.Type != nil {
		if named := namedOf(tv.Type); named != nil && named.Obj().Pkg() != nil && !w.r.isWorkspacePkg(named.Obj().Pkg()) {
			w.add(named.Obj().Pkg().Path()+"#"+named.Obj().Name()+"."+n.Sel.Name, Unresolved)
			return
		}
	}
	w.add("*."+n.Sel.Name, Unresolved)
}

// guessExternal maps an unimported selector base to the unique unaliased outside import of
// the file whose path names it (the opaque package name guess may differ from the real one),
// else returns the bare local name.
func (w *walker) guessExternal(local string) string {
	want := normalizedName(local)
	found := ""
	for _, is := range w.sf.ctr.imports {
		if is.name != "" || w.r.unitForImport(is.path) != nil {
			continue
		}
		last := is.path[strings.LastIndex(is.path, "/")+1:]
		if strings.Contains(normalizedName(last), want) || normalizedName(guessPkgName(is.path)) == want {
			if found != "" {
				return local
			}
			found = is.path
		}
	}
	if found == "" {
		return local
	}
	return found
}

func (w *walker) ident(id *ast.Ident) {
	if w.done[id] || id.Name == "_" {
		return
	}
	w.done[id] = true
	info := w.cp.info
	if obj := info.Uses[id]; obj != nil {
		w.use(id, obj, nil)
		return
	}
	if info.Defs[id] != nil || !w.cp.undefined[id.Pos()] {
		return
	}
	var dots []string
	for _, is := range w.sf.ctr.imports {
		if is.name == "." && w.r.unitForImport(is.path) == nil {
			dots = append(dots, is.path)
		}
	}
	if len(dots) == 0 {
		w.add("#"+id.Name, Unresolved)
		return
	}
	for _, p := range dots {
		w.add(p+"#"+id.Name, Unresolved)
	}
}

// use records the edge for one resolved identifier.
func (w *walker) use(id *ast.Ident, obj types.Object, recv types.Type) {
	k, ok := w.kind(id, obj)
	if !ok || obj.Pkg() == nil {
		return
	}
	switch o := obj.(type) {
	case *types.Func:
		obj = o.Origin()
	case *types.Var:
		obj = o.Origin()
	}
	if !w.r.isWorkspacePkg(obj.Pkg()) {
		w.add(externalKey(obj, recv), Unresolved)
		return
	}
	for _, t := range w.r.targets(obj) {
		w.add(t, k)
	}
}

// externalKey names an object of a package outside the workspace.
func externalKey(obj types.Object, recv types.Type) string {
	p := obj.Pkg().Path()
	if f, ok := obj.(*types.Func); ok {
		if sig, ok := f.Type().(*types.Signature); ok && sig.Recv() != nil {
			if n := namedOf(sig.Recv().Type()); n != nil {
				return p + "#" + n.Obj().Name() + "." + f.Name()
			}
		}
	}
	if v, ok := obj.(*types.Var); ok && v.IsField() && recv != nil {
		if n := namedOf(recv); n != nil {
			return p + "#" + n.Obj().Name() + "." + v.Name()
		}
	}
	return p + "#" + obj.Name()
}

// namedOf returns the named (or alias-resolved named) type behind t and one pointer.
func namedOf(t types.Type) *types.Named {
	t = types.Unalias(t)
	if p, ok := t.(*types.Pointer); ok {
		t = types.Unalias(p.Elem())
	}
	n, _ := t.(*types.Named)
	return n
}

// targets maps a workspace object to the symbol ids an edge to it must point at: the
// declaring symbol (or the member symbol for fields / interface methods when members are
// modeled as children), plus every other symbol declaring the same package-level name
// (mutually exclusive build-constrained files). Local objects yield nothing.
func (r *Resolver) targets(obj types.Object) []string {
	owner := r.symbolOf(obj)
	if owner == "" {
		return nil
	}
	sf := r.files[owner]
	u := sf.ctr.unit
	pkgLevel := obj.Pkg() != nil && obj.Parent() == obj.Pkg().Scope()
	switch o := obj.(type) {
	case *types.Func:
		sig, _ := o.Type().(*types.Signature)
		if sig == nil || sig.Recv() == nil {
			if !pkgLevel {
				return nil
			}
			return dupTargets(u, o.Name(), owner)
		}
		if types.IsInterface(sig.Recv().Type()) {
			return []string{r.member(owner, o.Name())}
		}
		if n := namedOf(sig.Recv().Type()); n != nil {
			return dupTargets(u, n.Obj().Name()+"."+o.Name(), owner)
		}
		return []string{owner}
	case *types.Var:
		if o.IsField() {
			return []string{r.member(owner, o.Name())}
		}
	}
	if !pkgLevel {
		return nil
	}
	return dupTargets(u, obj.Name(), owner)
}

func dupTargets(u *unit, key, owner string) []string {
	out := []string{owner}
	for _, id := range u.decls[key] {
		if id != owner {
			out = append(out, id)
		}
	}
	return out
}

// member returns the child symbol of owner named name, else owner itself.
func (r *Resolver) member(owner, name string) string {
	for _, c := range r.children[owner] {
		if trailingIdent(r.snap.Symbols[c].DisplayName) == name {
			return c
		}
	}
	return owner
}

func trailingIdent(s string) string {
	if i := strings.Index(s, "#"); i >= 0 {
		s = s[:i]
	}
	i := len(s)
	for i > 0 {
		c := s[i-1]
		if c == '_' || c >= '0' && c <= '9' || c >= 'a' && c <= 'z' || c >= 'A' && c <= 'Z' || c >= 0x80 {
			i--
			continue
		}
		break
	}
	return s[i:]
}

// implements adds `Implements` edges from every concrete type declared by the symbol to each
// non-empty, non-generic interface of its own package or of a workspace package it imports
// that the type (or a pointer to it) implements.
func (w *walker) implements() {
	info := w.cp.info
	for _, d := range bodyDecls(w.file) {
		g, ok := d.(*ast.GenDecl)
		if !ok {
			continue
		}
		for _, s := range g.Specs {
			ts, ok := s.(*ast.TypeSpec)
			if !ok || ts.Assign.IsValid() || ts.TypeParams != nil {
				continue
			}
			tn, ok := info.Defs[ts.Name].(*types.TypeName)
			if !ok || types.IsInterface(tn.Type()) {
				continue
			}
			for _, iface := range w.r.visibleInterfaces(w.cp) {
				if iface == tn {
					continue
				}
				if implementsIface(tn.Type(), iface) {
					for _, t := range w.r.targets(iface) {
						w.add(t, Implements)
					}
				}
			}
		}
	}
}

// visibleInterfaces lists the package-level interface types of cp's package and of every
// workspace package it imports.
func (r *Resolver) visibleInterfaces(cp *checkedPkg) []*types.TypeName {
	pkgs := []*types.Package{cp.pkg}
	for _, p := range cp.pkg.Imports() {
		if r.isWorkspacePkg(p) {
			pkgs = append(pkgs, p)
		}
	}
	var out []*types.TypeName
	for _, p := range pkgs {
		out = append(out, interfacesOf(p)...)
	}
	return out
}

func interfacesOf(p *types.Package) []*types.TypeName {
	var out []*types.TypeName
	sc := p.Scope()
	for _, name := range sc.Names() {
		tn, ok := sc.Lookup(name).(*types.TypeName)
		if !ok || tn.IsAlias() {
			continue
		}
		n, ok := tn.Type().(*types.Named)
		if !ok || n.TypeParams().Len() > 0 {
			continue
		}
		it, ok := n.Underlying().(*types.Interface)
		if !ok || it.NumMethods() == 0 || !it.IsMethodSet() {
			continue
		}
		out = append(out, tn)
	}
	return out
}

func implementsIface(t types.Type, iface *types.TypeName) bool {
	it, ok := iface.Type().Underlying().(*types.Interface)
	if !ok {
		return false
	}
	if types.Implements(t, it) {
		return true
	}
	if _, isPtr := t.(*types.Pointer); isPtr {
		return false
	}
	return types.Implements(types.NewPointer(t), it)
}
