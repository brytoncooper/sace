package refs

import (
	"go/types"
	"sort"
	"strings"
)

// ComputeImpacted returns every live symbol of snapshot whose validity can be invalidated when
// the public face of any symbol in changedSymbols changes (resolved with a default [Config]).
// See [ComputeImpactedWith].
func ComputeImpacted(changedSymbols []string, snapshot *Snapshot) []string {
	return ComputeImpactedWith(changedSymbols, snapshot, Config{})
}

// ComputeImpactedWith is the exact one-hop reverse-impact query of the Go adapter
// (`LanguageAdapter::impacted`, generalized to a set). For each changed symbol C it collects:
//
//  1. Direct dependents: every live symbol with a resolved (non-`Unresolved`) edge to C, in
//     any package — including package siblings in other files that use C without an import.
//  2. Structural members: live symbols whose parent is C.
//  3. Pending resolutions: live symbols whose `Unresolved` edges name what C declares — `#N`
//     from the same package directory (an undefined sibling name C now provides), `<C's
//     import path>#N`, `<C's package name>#N`, and `*.N` for C's methods / fields / interface
//     methods (an ambiguous receiver may now resolve to C).
//  4. Method-set changes: when C is a method of T, the symbols declaring T plus their direct
//     dependents (an `var _ I = T{}` assertion or an assignment to an interface may break).
//  5. Interface implementors: when C declares an interface I, every workspace type that
//     implements I in the current snapshot plus its methods named like I's methods (types
//     that implemented I before the change are already reached by their `Implements` edges).
//
// C itself is only included when another changed symbol impacts it. The result is sorted.
// Changed symbols that are dead (deleted) still impact their dependents.
func ComputeImpactedWith(changedSymbols []string, snapshot *Snapshot, cfg Config) []string {
	r := NewResolver(snapshot, cfg)
	return r.Impacted(changedSymbols)
}

// Impacted is [ComputeImpactedWith] on the resolver's snapshot.
func (r *Resolver) Impacted(changedSymbols []string) []string {
	rev := map[string][]string{}   // target -> live referrers (resolved edges)
	unres := map[string][]string{} // unresolved key -> live referrers
	ids := make([]string, 0, len(r.snap.Symbols))
	for id := range r.snap.Symbols {
		ids = append(ids, id)
	}
	sort.Strings(ids)
	for _, id := range ids {
		sv := r.snap.Symbols[id]
		if !sv.Alive {
			continue
		}
		for _, e := range sv.Refs {
			if e.Kind == Unresolved {
				unres[e.To] = append(unres[e.To], id)
			} else {
				rev[e.To] = append(rev[e.To], id)
			}
		}
	}

	out := map[string]bool{}
	for _, c := range changedSymbols {
		hit := func(id string) {
			if id == c {
				return
			}
			if sv, ok := r.snap.Symbols[id]; ok && sv.Alive {
				out[id] = true
			}
		}
		// 1. direct dependents.
		for _, id := range rev[c] {
			hit(id)
		}
		// 2. members.
		for _, id := range r.children[c] {
			hit(id)
		}

		sv, ok := r.snap.Symbols[c]
		if !ok {
			continue
		}
		di, u, dir := r.declInfoAny(&sv)

		// 3. pending resolutions.
		var plain, selected []string
		plain = append(plain, di.names...)
		for _, m := range di.methods {
			selected = append(selected, m[strings.LastIndex(m, ".")+1:])
		}
		for _, ms := range di.members {
			selected = append(selected, ms...)
		}
		if sv.ParentID != nil {
			selected = append(selected, trailingIdent(sv.DisplayName))
		}
		for _, n := range plain {
			for _, id := range unres["#"+n] {
				if rs, ok := r.snap.Symbols[id]; ok && r.dirOf(&rs) == dir {
					hit(id)
				}
			}
			if u != nil {
				for _, id := range unres[u.importPath+"#"+n] {
					hit(id)
				}
				for _, id := range unres[u.key.name+"#"+n] {
					hit(id)
				}
			}
		}
		for _, n := range selected {
			for _, id := range unres["*."+n] {
				hit(id)
			}
		}

		// 4. method-set changes of the receiver type.
		if di.isMethod && u != nil && di.recvBase != "" {
			for _, t := range u.decls[di.recvBase] {
				hit(t)
				for _, id := range rev[t] {
					hit(id)
				}
			}
		}

		// 5. implementors of a changed interface.
		if len(di.interfaces) > 0 && u != nil {
			for _, id := range r.implementorsOf(c, di.interfaces) {
				hit(id)
			}
		}
	}

	res := make([]string, 0, len(out))
	for id := range out {
		res = append(res, id)
	}
	sort.Strings(res)
	return res
}

// declInfoAny summarizes a symbol's declarations even when it is dead or a member, along with
// its package (nil when unknown) and directory.
func (r *Resolver) declInfoAny(sv *SymbolVersion) (declInfo, *unit, string) {
	if sf := r.files[sv.SymbolID]; sf != nil {
		return sf.info, sf.ctr.unit, sf.ctr.dir
	}
	ci := r.ctrs[sv.ContainerID]
	if ci == nil {
		return declInfoFromName(sv), nil, ""
	}
	if sv.ParentID != nil {
		return declInfo{members: map[string][]string{}}, ci.unit, ci.dir
	}
	tmp := &symFile{sym: sv, ctr: ci}
	r.parse(tmp)
	return tmp.info, ci.unit, ci.dir
}

func (r *Resolver) dirOf(sv *SymbolVersion) string {
	if ci := r.ctrs[sv.ContainerID]; ci != nil {
		return ci.dir
	}
	return "\x00"
}

// implementorsOf returns every workspace symbol declaring a concrete type that implements one
// of the interfaces named names declared by symbol c, plus those types' methods named like the
// interface's methods. Each package view resolves the interface through its own imports, so
// identical named types in signatures compare equal.
func (r *Resolver) implementorsOf(c string, names []string) []string {
	sf := r.files[c]
	if sf == nil {
		return nil
	}
	home := sf.ctr.unit
	keys := make([]unitKey, 0, len(r.units))
	for k := range r.units {
		keys = append(keys, k)
	}
	sort.Slice(keys, func(i, j int) bool {
		if keys[i].dir != keys[j].dir {
			return keys[i].dir < keys[j].dir
		}
		return keys[i].name < keys[j].name
	})
	var out []string
	for _, k := range keys {
		u := r.units[k]
		view := r.check(checkKey{unit: k, withTests: true})
		if view == nil || view.pkg == nil {
			continue
		}
		var src *types.Package
		if u == home {
			src = view.pkg
		} else {
			for _, p := range view.pkg.Imports() {
				if p.Path() == home.importPath {
					src = p
				}
			}
		}
		if src == nil {
			continue // a package that cannot name the interface cannot rely on implementing it
		}
		var ifaces []*types.Interface
		var methodNames []string
		for _, n := range names {
			tn, ok := src.Scope().Lookup(n).(*types.TypeName)
			if !ok || r.symbolOf(tn) != c {
				continue
			}
			it, ok := tn.Type().Underlying().(*types.Interface)
			if !ok || it.NumMethods() == 0 || !it.IsMethodSet() {
				continue
			}
			ifaces = append(ifaces, it)
			for i := 0; i < it.NumMethods(); i++ {
				methodNames = append(methodNames, it.Method(i).Name())
			}
		}
		sc := view.pkg.Scope()
		for _, name := range sc.Names() {
			tn, ok := sc.Lookup(name).(*types.TypeName)
			if !ok || tn.IsAlias() || types.IsInterface(tn.Type()) {
				continue
			}
			if n, ok := tn.Type().(*types.Named); ok && n.TypeParams().Len() > 0 {
				continue
			}
			for _, it := range ifaces {
				if !types.Implements(tn.Type(), it) && !types.Implements(types.NewPointer(tn.Type()), it) {
					continue
				}
				if id := r.symbolOf(tn); id != "" {
					out = append(out, dupTargets(u, tn.Name(), id)...)
				}
				for _, m := range methodNames {
					out = append(out, u.decls[tn.Name()+"."+m]...)
				}
			}
		}
	}
	return out
}
