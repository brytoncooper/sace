package refs

import (
	"errors"
	"go/ast"
	"go/parser"
	"go/token"
	"go/types"
	"sort"
	"strconv"
	"strings"
)

// checkKey selects one type-checked view of a package: with or without its internal
// `_test.go` files.
type checkKey struct {
	unit      unitKey
	withTests bool
}

// checkedPkg is the go/types result of one package view.
type checkedPkg struct {
	key   checkKey
	u     *unit
	pkg   *types.Package
	info  *types.Info
	files map[string]*ast.File // symbol id -> file actually checked (may carry synthesized imports)
	// undefined holds positions of `undefined: X` errors.
	undefined map[token.Pos]bool
}

// check type-checks one package view (cached). It returns nil on an import cycle.
func (r *Resolver) check(k checkKey) *checkedPkg {
	if cp := r.checked[k]; cp != nil {
		return cp
	}
	if r.busy[k] {
		return nil
	}
	u := r.units[k.unit]
	if u == nil {
		return nil
	}
	r.busy[k] = true
	defer delete(r.busy, k)

	var sfs []*symFile
	for _, sf := range u.files {
		if sf.file == nil || (sf.ctr.isTest && !k.withTests && !u.xtest) {
			continue
		}
		sfs = append(sfs, sf)
	}
	files := map[string]*ast.File{}
	for _, sf := range sfs {
		files[sf.sym.SymbolID] = sf.file
	}

	cp := r.runCheck(k, u, sfs, files)
	if synth := r.synthesizeImports(cp, sfs); len(synth) > 0 {
		for id, f := range synth {
			files[id] = f
		}
		cp = r.runCheck(k, u, sfs, files)
	}
	r.checked[k] = cp
	return cp
}

func (r *Resolver) runCheck(k checkKey, u *unit, sfs []*symFile, files map[string]*ast.File) *checkedPkg {
	cp := &checkedPkg{
		key: k, u: u, files: files, undefined: map[token.Pos]bool{},
		info: &types.Info{
			Types:      map[ast.Expr]types.TypeAndValue{},
			Defs:       map[*ast.Ident]types.Object{},
			Uses:       map[*ast.Ident]types.Object{},
			Selections: map[*ast.SelectorExpr]*types.Selection{},
			Implicits:  map[ast.Node]types.Object{},
			Instances:  map[*ast.Ident]types.Instance{},
		},
	}
	astFiles := make([]*ast.File, 0, len(sfs))
	for _, sf := range sfs {
		astFiles = append(astFiles, files[sf.sym.SymbolID])
	}
	conf := types.Config{
		Importer:    &wsImporter{r: r, from: k},
		FakeImportC: true,
		Error: func(err error) {
			var te types.Error
			if errors.As(err, &te) && strings.HasPrefix(te.Msg, "undefined: ") {
				cp.undefined[te.Pos] = true
			}
		},
	}
	pkg, _ := conf.Check(u.importPath, r.fset, astFiles, cp.info)
	cp.pkg = pkg
	return cp
}

// synthesizeImports adds imports for undefined selector bases `X.Sel` that name exactly one
// workspace package (a projector may regenerate workspace imports from edges rather than
// store them in the header). Previous `refs` of the symbol break ties between same-named
// packages. Returns the re-parsed files that changed.
func (r *Resolver) synthesizeImports(cp *checkedPkg, sfs []*symFile) map[string]*ast.File {
	out := map[string]*ast.File{}
	for _, sf := range sfs {
		f := cp.files[sf.sym.SymbolID]
		need := map[string]string{} // local name -> import path
		ast.Inspect(f, func(n ast.Node) bool {
			sel, ok := n.(*ast.SelectorExpr)
			if !ok {
				return true
			}
			x, ok := sel.X.(*ast.Ident)
			if !ok || !cp.undefined[x.Pos()] {
				return true
			}
			if _, done := need[x.Name]; done {
				return true
			}
			if u := r.pickWorkspacePackage(x.Name, cp.u, sf.sym); u != nil {
				need[x.Name] = u.importPath
			}
			return true
		})
		if len(need) == 0 {
			continue
		}
		names := make([]string, 0, len(need))
		for n := range need {
			names = append(names, n)
		}
		sort.Strings(names)
		var b strings.Builder
		b.WriteString(sf.ctr.header)
		for _, n := range names {
			b.WriteString("\nimport " + n + " " + strconv.Quote(need[n]))
		}
		b.WriteString("\n\n")
		b.WriteString(sf.sym.Body)
		b.WriteString("\n")
		nf, err := parser.ParseFile(r.fset, sf.sym.SymbolID, b.String(), parser.AllErrors|parser.SkipObjectResolution)
		if err != nil {
			continue
		}
		out[sf.sym.SymbolID] = nf
	}
	return out
}

// pickWorkspacePackage chooses the unique non-test workspace package named name (other than
// self); with several, the one holding a target of sym's previous refs.
func (r *Resolver) pickWorkspacePackage(name string, self *unit, sym *SymbolVersion) *unit {
	var cands []*unit
	for _, u := range r.units {
		if u.xtest || u == self || u.key.name != name || u.key.name == "main" {
			continue
		}
		cands = append(cands, u)
	}
	if len(cands) == 1 {
		return cands[0]
	}
	if len(cands) == 0 {
		return nil
	}
	var hit *unit
	for _, e := range sym.Refs {
		sf := r.files[e.To]
		if sf == nil {
			continue
		}
		for _, u := range cands {
			if sf.ctr.unit == u {
				if hit != nil && hit != u {
					return nil
				}
				hit = u
			}
		}
	}
	return hit
}

// wsImporter resolves imports of one package view: workspace packages are type-checked from
// the snapshot, everything else is the configured external importer or an opaque package.
type wsImporter struct {
	r    *Resolver
	from checkKey
}

func (im *wsImporter) Import(ip string) (*types.Package, error) {
	r := im.r
	if u := r.unitForImport(ip); u != nil {
		fromUnit := r.units[im.from.unit]
		withTests := fromUnit != nil && fromUnit.xtest && fromUnit.key.dir == u.key.dir
		cp := r.check(checkKey{unit: u.key, withTests: withTests})
		if cp == nil || cp.pkg == nil {
			return nil, errors.New("import cycle through " + ip)
		}
		return cp.pkg, nil
	}
	if r.cfg.ExternalImporter != nil {
		if p, err := r.cfg.ExternalImporter.Import(ip); err == nil && p != nil {
			return p, nil
		}
	}
	return r.opaque(ip), nil
}

// opaque returns the empty, complete stand-in for a package outside the workspace.
func (r *Resolver) opaque(ip string) *types.Package {
	if p := r.fakes[ip]; p != nil {
		return p
	}
	p := types.NewPackage(ip, guessPkgName(ip))
	p.MarkComplete()
	r.fakes[ip] = p
	return p
}

// isWorkspacePkg reports whether p was type-checked from the snapshot.
func (r *Resolver) isWorkspacePkg(p *types.Package) bool {
	if p == nil {
		return false
	}
	if r.fakes[p.Path()] == p {
		return false
	}
	return r.wsPaths[p.Path()]
}

// symbolOf maps a workspace object to its declaring symbol id via the virtual file name.
func (r *Resolver) symbolOf(obj types.Object) string {
	if !obj.Pos().IsValid() {
		return ""
	}
	id := r.fset.Position(obj.Pos()).Filename
	if _, ok := r.files[id]; !ok {
		return ""
	}
	return id
}

// unitKeyFor returns the package view used to analyze sf.
func unitKeyFor(sf *symFile) checkKey {
	return checkKey{unit: sf.ctr.unit.key, withTests: sf.ctr.isTest}
}
