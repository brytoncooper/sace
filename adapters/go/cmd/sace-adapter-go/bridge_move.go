//go:build !sace_nobackends

package main

import (
	"fmt"
	"go/ast"
	"go/parser"
	"go/token"
	"path"
	"sort"
	"strconv"
	"strings"

	"github.com/brytoncooper/sace/adapters/go/internal/extract"
	"github.com/brytoncooper/sace/adapters/go/internal/protocol"
	"github.com/brytoncooper/sace/adapters/go/internal/rename"
)

// moveBridge implements protocol.MovePlanner for Go files.
//
// A move inside one directory keeps the file in its package: it is a pure rename. A move to
// another directory moves the file's declarations to another package, so the plan also
//
//   - rewrites the moved file's package clause to the destination package (the package of the
//     destination's existing files, else the directory name);
//   - in other packages importing the source package, rewrites `src.Name` uses of moved names to
//     the destination package (adding its import, dropping the source import once unused);
//   - in the source package, qualifies unqualified uses of moved names (`Name` -> `dst.Name`);
//   - in the destination package, unqualifies `src.Name` uses (`src.Name` -> `Name`);
//   - in the moved file, qualifies uses of names that stay behind (`Name` -> `src.Name`) and
//     unqualifies uses of destination names (`dst.Name` -> `Name`).
//
// Uses are taken from the resolved `refs` edges of the snapshot, so only symbols that really
// reference a moved (or left-behind) declaration are rewritten. Unexported names cannot cross a
// package boundary: such a move is refused with an error instead of producing code that cannot
// compile. Every resulting body and header is re-validated by the core before commit.
type moveBridge struct{ st *state }

// moveWork is the evolving state of one plan: the current body of every rewritten symbol and the
// current header of every container whose imports or package clause changed.
type moveWork struct {
	snap    *protocol.Snapshot
	bodies  map[protocol.SymbolID]string
	headers map[protocol.ContainerID][]string
	paths   map[protocol.ContainerID]string // current path of every Go container
	moved   map[protocol.ContainerID]string // moved container -> original path
	cleanup map[protocol.ContainerID]map[string]bool
}

func (b moveBridge) PlanMoveContainers(snap *protocol.Snapshot, moves []protocol.ContainerMoveRequest) (*protocol.MovePlan, error) {
	w := &moveWork{
		snap:    snap,
		bodies:  map[string]string{},
		headers: map[string][]string{},
		paths:   map[string]string{},
		moved:   map[string]string{},
		cleanup: map[string]map[string]bool{},
	}
	byPath := map[string]protocol.ContainerID{}
	for id, c := range snap.Containers {
		if isGo(c) {
			w.paths[id] = c.PathMeta
			byPath[c.PathMeta] = id
		}
	}
	for _, m := range moves {
		from, to := path.Clean(m.FromPath), path.Clean(m.ToPath)
		cid, ok := byPath[from]
		if !ok {
			return nil, fmt.Errorf("plan_move_containers: no Go container at %q", m.FromPath)
		}
		if !strings.HasSuffix(to, ".go") || path.IsAbs(to) || to == ".." || strings.HasPrefix(to, "../") {
			return nil, fmt.Errorf("plan_move_containers: %q is not a repo-relative .go path", m.ToPath)
		}
		if strings.HasSuffix(from, "_test.go") != strings.HasSuffix(to, "_test.go") {
			return nil, fmt.Errorf("plan_move_containers: %s -> %s would turn test code into non-test code (or back)", from, to)
		}
		if other, taken := byPath[to]; taken && other != cid {
			return nil, fmt.Errorf("plan_move_containers: %q already exists", m.ToPath)
		}
		delete(byPath, from)
		byPath[to] = cid
		if _, seen := w.moved[cid]; !seen {
			w.moved[cid] = from
		}
		if dirOf(from) != dirOf(to) {
			if err := b.crossPackage(w, cid, from, to); err != nil {
				return nil, err
			}
		}
		w.paths[cid] = to
	}
	for cid, imports := range w.cleanup {
		for ip := range imports {
			w.dropUnusedImport(cid, ip)
		}
	}
	return w.plan(), nil
}

// crossPackage plans moving container cid from `from` to `to` (different directories).
func (b moveBridge) crossPackage(w *moveWork, cid protocol.ContainerID, from, to string) error {
	srcDir, dstDir := dirOf(from), dirOf(to)
	srcPath, dstPath := b.st.importPath(srcDir), b.st.importPath(dstDir)
	if srcPath == "" || dstPath == "" {
		return fmt.Errorf("plan_move_containers: %s -> %s crosses packages, but no go.mod under the "+
			"repository root covers both directories (import the repo through this adapter or set SACE_REPO_ROOT)", from, to)
	}
	srcPkg := packageName(w.header(cid))
	if srcPkg == "" {
		return fmt.Errorf("plan_move_containers: %s has no package clause", from)
	}
	dstPkg := w.packageIn(dstDir, cid, strings.HasSuffix(to, "_test.go"))
	if dstPkg == "" {
		dstPkg = path.Base(dstDir)
		if dstDir == "" || !token.IsIdentifier(dstPkg) || token.IsKeyword(dstPkg) {
			dstPkg = srcPkg
		}
	}
	if dstPkg != srcPkg {
		h, err := setPackageClause(w.header(cid), dstPkg)
		if err != nil {
			return err
		}
		w.headers[cid] = h
	}

	movedSyms := map[string]bool{}
	for _, sv := range liveMembers(w.snap, cid) {
		movedSyms[sv.SymbolID] = true
	}
	// Symbols of the source package that stay behind (same directory and package clause).
	stays := map[string]bool{}
	for ocid, p := range w.paths {
		if ocid != cid && dirOf(p) == srcDir && packageName(w.header(ocid)) == srcPkg {
			for _, sv := range liveMembers(w.snap, ocid) {
				stays[sv.SymbolID] = true
			}
		}
	}

	var ids []string
	for id, sv := range w.snap.Symbols {
		if sv.Alive && sv.Language == protocol.Language {
			ids = append(ids, id)
		}
	}
	sort.Strings(ids)
	for _, id := range ids {
		sv := w.snap.Symbols[id]
		ocid := sv.ContainerID
		if _, ok := w.paths[ocid]; !ok {
			continue
		}
		if ocid == cid {
			// The moved file: names that stay behind become `src.Name`, `dst.Name` becomes `Name`.
			names, unexported := w.namesReferenced(sv, stays)
			if len(unexported) > 0 {
				return fmt.Errorf("plan_move_containers: %s uses unexported %s of package %s, which cannot be "+
					"referenced from package %s after the move", sv.DisplayName, strings.Join(unexported, ", "), srcPkg, dstPkg)
			}
			if len(names) > 0 {
				q := w.ensureImport(cid, srcPath, srcPkg)
				if err := w.qualify(id, names, q); err != nil {
					return err
				}
			}
			if local := w.importName(cid, dstPath); local != "" && local != "." && local != "_" {
				w.requalify(id, local, nil, "")
				w.markCleanup(cid, dstPath)
			}
			continue
		}
		names, unexported := w.namesReferenced(sv, movedSyms)
		if len(names) == 0 && len(unexported) == 0 {
			continue
		}
		odir, opkg := dirOf(w.paths[ocid]), packageName(w.header(ocid))
		switch {
		case odir == dstDir && opkg == dstPkg:
			// Destination package: `src.Name` -> `Name`.
			if local := w.importName(ocid, srcPath); local != "" && local != "." && local != "_" {
				w.requalify(id, local, setOf(append(names, unexported...)), "")
				w.markCleanup(ocid, srcPath)
			}
		case len(unexported) > 0:
			return fmt.Errorf("plan_move_containers: %s uses unexported %s, which cannot be referenced "+
				"from package %s after the move", sv.DisplayName, strings.Join(unexported, ", "), dstPkg)
		case odir == srcDir && opkg == srcPkg:
			// Source package: `Name` -> `dst.Name`.
			q := w.ensureImport(ocid, dstPath, dstPkg)
			if err := w.qualify(id, names, q); err != nil {
				return err
			}
		default:
			// Another package: `src.Name` -> `dst.Name`.
			local := w.importName(ocid, srcPath)
			if local == "" || local == "." || local == "_" {
				continue // dot / blank import: left to validation
			}
			q := w.ensureImport(ocid, dstPath, dstPkg)
			w.requalify(id, local, setOf(names), q)
			w.markCleanup(ocid, srcPath)
		}
	}
	return nil
}

// namesReferenced are the package-level names sv references (through resolved edges) that are
// declared by a symbol in targets, split into exported and unexported, each sorted.
func (w *moveWork) namesReferenced(sv protocol.SymbolVersion, targets map[string]bool) (exported, unexported []string) {
	seen := map[string]bool{}
	for _, e := range sv.Refs {
		if e.Kind == protocol.EdgeUnresolved || !targets[e.To] {
			continue
		}
		t, ok := w.snap.Symbols[e.To]
		if !ok || !t.Alive || t.Kind == extract.KindMethod {
			continue // methods travel with their receiver's values, not by name
		}
		p := extract.ParseSymbol(t.Body, "")
		for _, n := range p.Names {
			if n == "_" || seen[n] {
				continue
			}
			seen[n] = true
			if token.IsExported(n) {
				exported = append(exported, n)
			} else {
				unexported = append(unexported, n)
			}
		}
	}
	sort.Strings(exported)
	sort.Strings(unexported)
	return exported, unexported
}

func (w *moveWork) body(id protocol.SymbolID) string {
	if b, ok := w.bodies[id]; ok {
		return b
	}
	return w.snap.Symbols[id].Body
}

func (w *moveWork) header(cid protocol.ContainerID) []string {
	if h, ok := w.headers[cid]; ok {
		return h
	}
	return w.snap.Containers[cid].ExternalImports
}

// packageIn is the package clause of an existing Go file in dir (other than skip), preferring
// files of the same test-ness, or "".
func (w *moveWork) packageIn(dir string, skip protocol.ContainerID, test bool) string {
	var same, other []string
	for cid, p := range w.paths {
		if cid == skip || dirOf(p) != dir {
			continue
		}
		if name := packageName(w.header(cid)); name != "" {
			if strings.HasSuffix(p, "_test.go") == test {
				same = append(same, name)
			} else if !strings.HasSuffix(name, "_test") {
				other = append(other, name)
			}
		}
	}
	sort.Strings(same)
	sort.Strings(other)
	if len(same) > 0 {
		return same[0]
	}
	if len(other) > 0 {
		return other[0]
	}
	return ""
}

// qualify rewrites unqualified uses of names in symbol id to `q.Name` (AST-aware: locals that
// shadow a name, selectors and literals are left alone).
func (w *moveWork) qualify(id protocol.SymbolID, names []string, q string) error {
	body := w.body(id)
	for _, n := range names {
		ph := "saceMovePlaceholder_" + n
		for strings.Contains(body, ph) {
			ph += "_"
		}
		res, err := rename.RenameSymbolBody(body, n, ph, rename.Options{})
		if err != nil {
			return fmt.Errorf("plan_move_containers: qualifying %s in %s: %w", n, w.snap.Symbols[id].DisplayName, err)
		}
		body = strings.ReplaceAll(res.Body, ph, q+"."+n)
	}
	w.bodies[id] = body
	return nil
}

// requalify rewrites `local.Name` selectors in symbol id (every Name, or only those in names) to
// `q.Name`, or to plain `Name` when q is "".
func (w *moveWork) requalify(id protocol.SymbolID, local string, names map[string]bool, q string) {
	body := w.body(id)
	var b strings.Builder
	last := 0
	for _, u := range qualifiedUses(body, names) {
		if u.base != local {
			continue
		}
		b.WriteString(body[last:u.start])
		if q != "" {
			b.WriteString(q + ".")
		}
		b.WriteString(u.name)
		last = u.end
	}
	if last == 0 {
		return
	}
	b.WriteString(body[last:])
	w.bodies[id] = b.String()
}

func (w *moveWork) markCleanup(cid protocol.ContainerID, importPath string) {
	if w.cleanup[cid] == nil {
		w.cleanup[cid] = map[string]bool{}
	}
	w.cleanup[cid][importPath] = true
}

// headerImport is one import spec of a container header.
type headerImport struct {
	chunk      int
	local      string // explicit name, else the last path element
	explicit   bool
	path       string
	start, end int // byte span of the spec within the chunk
	specs      int // number of specs in the chunk's import declaration
}

func headerImports(header []string) []headerImport {
	var out []headerImport
	const prefix = "package p\n"
	for i, chunk := range header {
		if !strings.Contains(chunk, "import") {
			continue
		}
		fset := token.NewFileSet()
		f, err := parser.ParseFile(fset, "", prefix+chunk, parser.ImportsOnly|parser.ParseComments)
		if err != nil {
			continue
		}
		for _, d := range f.Decls {
			gd, ok := d.(*ast.GenDecl)
			if !ok || gd.Tok != token.IMPORT {
				continue
			}
			for _, s := range gd.Specs {
				is := s.(*ast.ImportSpec)
				p, err := strconv.Unquote(is.Path.Value)
				if err != nil {
					continue
				}
				hi := headerImport{
					chunk: i, path: p, local: path.Base(p), specs: len(gd.Specs),
					start: fset.Position(is.Pos()).Offset - len(prefix),
					end:   fset.Position(is.End()).Offset - len(prefix),
				}
				if is.Name != nil {
					hi.local, hi.explicit = is.Name.Name, true
				}
				out = append(out, hi)
			}
		}
	}
	return out
}

// importName is the local name under which container cid imports importPath, or "".
func (w *moveWork) importName(cid protocol.ContainerID, importPath string) string {
	for _, hi := range headerImports(w.header(cid)) {
		if hi.path == importPath {
			return hi.local
		}
	}
	return ""
}

// ensureImport makes container cid import importPath and returns its local name. A new import
// is named pkg, aliased when pkg is already taken by another import of the file.
func (w *moveWork) ensureImport(cid protocol.ContainerID, importPath, pkg string) string {
	imps := headerImports(w.header(cid))
	taken := map[string]bool{}
	for _, hi := range imps {
		if hi.path == importPath && hi.local != "_" && hi.local != "." {
			return hi.local
		}
		taken[hi.local] = true
	}
	local, spec := pkg, strconv.Quote(importPath)
	if taken[local] || path.Base(importPath) != pkg {
		for n := 2; taken[local]; n++ {
			local = pkg + strconv.Itoa(n)
		}
		spec = local + " " + spec
	}
	w.headers[cid] = append(append([]string{}, w.header(cid)...), "import "+spec)
	return local
}

// dropUnusedImport removes importPath from container cid when no live member still selects
// through its local name.
func (w *moveWork) dropUnusedImport(cid protocol.ContainerID, importPath string) {
	header := w.header(cid)
	for _, hi := range headerImports(header) {
		if hi.path != importPath || hi.local == "_" || hi.local == "." || hi.path == "C" {
			continue
		}
		for _, sv := range liveMembers(w.snap, cid) {
			for _, u := range qualifiedUses(w.body(sv.SymbolID), nil) {
				if u.base == hi.local {
					return
				}
			}
		}
		next := append([]string{}, header...)
		if hi.specs == 1 {
			next = append(next[:hi.chunk], next[hi.chunk+1:]...)
		} else {
			next[hi.chunk] = removeSpanLine(next[hi.chunk], hi.start, hi.end)
		}
		w.headers[cid] = next
		return
	}
}

// removeSpanLine removes text[start:end] and, when that leaves its line blank, the whole line.
func removeSpanLine(text string, start, end int) string {
	ls := strings.LastIndexByte(text[:start], '\n') + 1
	le := strings.IndexByte(text[end:], '\n')
	if le < 0 {
		le = len(text)
	} else {
		le += end
	}
	if strings.TrimSpace(text[ls:start]) == "" && strings.TrimSpace(stripLineComment(text[end:le])) == "" {
		if le < len(text) {
			le++
		}
		return text[:ls] + text[le:]
	}
	return text[:start] + text[end:]
}

func stripLineComment(s string) string {
	if i := strings.Index(s, "//"); i >= 0 {
		return s[:i]
	}
	return s
}

// setPackageClause renames the package clause among header chunks to name.
func setPackageClause(header []string, name string) ([]string, error) {
	out := append([]string{}, header...)
	for i, chunk := range out {
		fset := token.NewFileSet()
		f, err := parser.ParseFile(fset, "", chunk, parser.PackageClauseOnly)
		if err != nil || f.Name == nil {
			continue
		}
		start := fset.Position(f.Name.Pos()).Offset
		out[i] = chunk[:start] + name + chunk[start+len(f.Name.Name):]
		return out, nil
	}
	return nil, fmt.Errorf("plan_move_containers: no package clause to rewrite")
}

// plan renders the accumulated rewrites as a protocol.MovePlan.
func (w *moveWork) plan() *protocol.MovePlan {
	plan := &protocol.MovePlan{}
	rewrites := map[protocol.ContainerID][]protocol.SymbolRewrite{}
	for id, body := range w.bodies {
		if body == w.snap.Symbols[id].Body {
			continue
		}
		cid := w.snap.Symbols[id].ContainerID
		rewrites[cid] = append(rewrites[cid], protocol.SymbolRewrite{SymbolID: id, Body: body})
	}
	headerOf := func(cid protocol.ContainerID) []string {
		h, ok := w.headers[cid]
		if !ok || strings.Join(h, "\x00") == strings.Join(w.snap.Containers[cid].ExternalImports, "\x00") {
			return nil
		}
		return h
	}
	cids := make([]string, 0, len(w.paths))
	for cid := range w.paths {
		cids = append(cids, cid)
	}
	sort.Slice(cids, func(i, j int) bool { return w.snap.Containers[cids[i]].PathMeta < w.snap.Containers[cids[j]].PathMeta })
	for _, cid := range cids {
		rs := rewrites[cid]
		sort.Slice(rs, func(i, j int) bool { return rs[i].SymbolID < rs[j].SymbolID })
		if from, ok := w.moved[cid]; ok {
			if from != w.paths[cid] {
				plan.ContainerRenames = append(plan.ContainerRenames, protocol.ContainerRename{
					FromPath: from, ToPath: w.paths[cid], ExternalImports: headerOf(cid), SymbolRewrites: rs,
				})
			}
			continue
		}
		if h := headerOf(cid); h != nil || len(rs) > 0 {
			plan.FileRewrites = append(plan.FileRewrites, protocol.FileRewrite{
				Path: w.paths[cid], ExternalImports: h, SymbolRewrites: rs,
			})
		}
	}
	return plan
}

func setOf(names []string) map[string]bool {
	out := make(map[string]bool, len(names))
	for _, n := range names {
		out[n] = true
	}
	return out
}
