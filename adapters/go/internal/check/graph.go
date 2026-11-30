package check

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"go/parser"
	"go/token"
	"io"
	"os/exec"
	"path"
	"path/filepath"
	"sort"
	"strings"
	"time"
)

// goTool runs the go command in a mirror.
type goTool struct {
	bin     string
	dir     string
	env     []string
	timeout time.Duration
}

// run executes `go args...`; err is non-nil only when the command could not run or was
// killed (a non-zero exit is reported through exitCode).
func (t *goTool) run(ctx context.Context, args ...string) (stdout, stderr []byte, exitCode int, err error) {
	ctx, cancel := context.WithTimeout(ctx, t.timeout)
	defer cancel()
	cmd := exec.CommandContext(ctx, t.bin, args...)
	cmd.Dir = t.dir
	cmd.Env = t.env
	cmd.WaitDelay = 5 * time.Second
	var out, errb bytes.Buffer
	cmd.Stdout, cmd.Stderr = &out, &errb
	err = cmd.Run()
	if ctx.Err() != nil {
		return out.Bytes(), errb.Bytes(), -1, fmt.Errorf("go %s: %w after %s", strings.Join(args[:1], " "), ctx.Err(), t.timeout)
	}
	if err != nil {
		if ee, ok := err.(*exec.ExitError); ok {
			return out.Bytes(), errb.Bytes(), ee.ExitCode(), nil
		}
		return out.Bytes(), errb.Bytes(), -1, fmt.Errorf("run %s: %w", t.bin, err)
	}
	return out.Bytes(), errb.Bytes(), 0, nil
}

// listPkg is the subset of `go list -json` used here.
type listPkg struct {
	ImportPath     string
	Dir            string
	Name           string
	Standard       bool
	Export         string
	GoFiles        []string
	CgoFiles       []string
	TestGoFiles    []string
	XTestGoFiles   []string
	Imports        []string
	TestImports    []string
	XTestImports   []string
	ImportMap      map[string]string
	EmbedFiles     []string
	TestEmbedFiles []string
	Module         *struct {
		Path      string
		Dir       string
		Main      bool
		GoVersion string
	}
	Error *struct {
		Pos string
		Err string
	}
	DepsErrors []*struct {
		ImportStack []string
		Pos         string
		Err         string
	}
}

const listFields = "ImportPath,Dir,Name,Standard,GoFiles,CgoFiles,TestGoFiles,XTestGoFiles,Imports," +
	"TestImports,XTestImports,ImportMap,EmbedFiles,TestEmbedFiles,Module,Error,DepsErrors"

// decodeList decodes a stream of `go list -json` objects.
func decodeList(b []byte) ([]*listPkg, error) {
	dec := json.NewDecoder(bytes.NewReader(b))
	var out []*listPkg
	for {
		p := new(listPkg)
		if err := dec.Decode(p); err == io.EOF {
			return out, nil
		} else if err != nil {
			return nil, err
		}
		out = append(out, p)
	}
}

// pkgGraph is the workspace package graph of one mirror state.
type pkgGraph struct {
	pkgs   map[string]*listPkg // import path -> package (workspace modules only)
	byDir  map[string]*listPkg // mirror dir -> package
	rdeps  map[string][]string // import path -> workspace importers (all import kinds)
	rdepsN map[string][]string // import path -> workspace importers (non-test imports)
	mods   map[string]string   // module dir -> module path
}

// resolve maps an import as written in p to the package import path.
func (p *listPkg) resolve(imp string) string {
	if r, ok := p.ImportMap[imp]; ok {
		return r
	}
	return imp
}

// packageGraph lists the workspace packages (memoised on module state + overlay headers).
func (m *mirror) packageGraph(ctx context.Context, tool *goTool, g *group) (*pkgGraph, error) {
	key := m.graphKeyFor(g)
	if m.graph != nil && m.graphKey == key {
		return m.graph, nil
	}
	// Workspace modules: the main module, or every `use` of go.work. `./...` cannot be used:
	// it matches nothing from a go.work directory that is not itself a module.
	mout, merr, mcode, err := tool.run(ctx, "list", "-m", "-f", "{{.Path}}\t{{.Dir}}")
	if err != nil {
		return nil, err
	}
	if mcode != 0 {
		return nil, fmt.Errorf("go list -m: exit %d: %s", mcode, strings.TrimSpace(string(merr)))
	}
	patterns := []string{"list", "-e", "-json=" + listFields}
	mods := map[string]string{}
	for _, line := range strings.Split(strings.TrimSpace(string(mout)), "\n") {
		mp, dir, ok := strings.Cut(strings.TrimSpace(line), "\t")
		if !ok || mp == "" || dir == "" {
			continue
		}
		mods[canonical(dir)] = mp
		patterns = append(patterns, mp+"/...")
	}
	if len(mods) == 0 {
		return nil, fmt.Errorf("go list -m found no workspace module: %s", strings.TrimSpace(string(mout)))
	}
	stdout, stderr, code, err := tool.run(ctx, patterns...)
	if err != nil {
		return nil, err
	}
	pkgs, derr := decodeList(stdout)
	if derr != nil || (code != 0 && len(pkgs) == 0) {
		msg := strings.TrimSpace(string(stderr))
		if derr != nil {
			msg = fmt.Sprintf("decode go list output: %v; %s", derr, msg)
		}
		if strings.Contains(msg, "matched no packages") || strings.Contains(msg, "no packages to") {
			pkgs = nil
		} else {
			return nil, fmt.Errorf("exit %d: %s", code, msg)
		}
	}
	gr := &pkgGraph{
		pkgs: map[string]*listPkg{}, byDir: map[string]*listPkg{},
		rdeps: map[string][]string{}, rdepsN: map[string][]string{}, mods: mods,
	}
	for _, p := range pkgs {
		if p.Standard || p.Module == nil || !p.Module.Main {
			continue
		}
		gr.pkgs[p.ImportPath] = p
		if p.Dir != "" {
			gr.byDir[canonical(p.Dir)] = p
		}
	}
	for _, ip := range sortedPkgKeys(gr.pkgs) {
		p := gr.pkgs[ip]
		seen := map[string]bool{}
		for _, imp := range p.Imports {
			r := p.resolve(imp)
			gr.rdepsN[r] = appendUnique(gr.rdepsN[r], ip)
			gr.rdeps[r] = appendUnique(gr.rdeps[r], ip)
			seen[r] = true
		}
		for _, imp := range append(append([]string{}, p.TestImports...), p.XTestImports...) {
			r := p.resolve(imp)
			if r == ip {
				continue // the external test package imports its own package
			}
			gr.rdeps[r] = appendUnique(gr.rdeps[r], ip)
		}
	}
	m.graph, m.graphKey = gr, key
	return gr, nil
}

// graphKeyFor fingerprints everything that can change the package graph: module files, the
// overlay's paths and Go headers (build constraints, package clause, imports) and deletions.
func (m *mirror) graphKeyFor(g *group) string {
	h := sha256.New()
	fmt.Fprintf(h, "gen:%d\x00", m.modGen)
	for _, p := range sortedProjPaths(g.overlay) {
		fmt.Fprintf(h, "f:%s\x00", p)
		if strings.HasSuffix(p, ".go") {
			fmt.Fprintf(h, "%s\x00", goHeader(g.overlay[p].Text))
		}
	}
	for _, d := range g.allDeleted {
		fmt.Fprintf(h, "d:%s\x00", d)
	}
	return hex.EncodeToString(h.Sum(nil))
}

// goHeader is the text up to the end of the import declarations.
func goHeader(src string) string {
	fset := token.NewFileSet()
	f, err := parser.ParseFile(fset, "h.go", src, parser.ImportsOnly|parser.ParseComments)
	if err != nil || f == nil {
		return src
	}
	end := f.Name.End()
	for _, d := range f.Decls {
		if d.End() > end {
			end = d.End()
		}
	}
	off := fset.Position(end).Offset
	if off > len(src) {
		off = len(src)
	}
	return src[:off]
}

// seeds returns the import paths whose package owns a changed file of g: projected or deleted
// Go files, embedded files, and every package of a module whose go.mod / go.work is overlaid.
func (gr *pkgGraph) seeds(g *group, pm *pathMap) []string {
	set := map[string]bool{}
	addDir := func(mrel string) {
		dir := filepath.Join(pm.mirror, filepath.FromSlash(path.Dir(mrel)))
		if p := gr.byDir[dir]; p != nil {
			set[p.ImportPath] = true
			return
		}
		// A package that no longer exists (all files deleted, or excluded by build tags): seed
		// its would-be import path so its importers are re-checked and fail.
		best := ""
		for mdir := range gr.mods {
			if under(mdir, dir) && len(mdir) > len(best) {
				best = mdir
			}
		}
		if best != "" {
			rel, _ := filepath.Rel(best, dir)
			ip := gr.mods[best]
			if rel != "." {
				ip += "/" + filepath.ToSlash(rel)
			}
			set[ip] = true
		}
	}
	modDirs := map[string]bool{}
	var owned []string
	owned = append(owned, sortedProjPaths(g.projections)...)
	owned = append(owned, g.deleted...)
	for _, snap := range owned {
		mrel, ok := pm.toMirror(snap)
		if !ok {
			continue
		}
		switch base := path.Base(mrel); {
		case strings.HasSuffix(base, ".go"):
			addDir(mrel)
		case base == "go.mod" || base == "go.sum":
			modDirs[filepath.Join(pm.mirror, filepath.FromSlash(path.Dir(mrel)))] = true
		case base == "go.work" || base == "go.work.sum":
			modDirs[""] = true // every workspace module
		default:
			abs := filepath.Join(pm.mirror, filepath.FromSlash(mrel))
			for _, p := range gr.pkgs {
				for _, ef := range append(append([]string{}, p.EmbedFiles...), p.TestEmbedFiles...) {
					if filepath.Join(p.Dir, filepath.FromSlash(ef)) == abs {
						set[p.ImportPath] = true
					}
				}
			}
		}
	}
	if len(modDirs) > 0 {
		for ip, p := range gr.pkgs {
			if modDirs[""] || (p.Module != nil && modDirs[canonical(p.Module.Dir)]) {
				set[ip] = true
			}
		}
	}
	return sortedBoolKeys(set)
}

// reverseClosure is seeds plus every workspace package that transitively imports one of them
// (test imports included when tests is true). It is upward closed under import, so every
// package outside it can be loaded from export data built against the mirror.
func (gr *pkgGraph) reverseClosure(seeds []string, tests bool) []*listPkg {
	rd := gr.rdepsN
	if tests {
		rd = gr.rdeps
	}
	seen := map[string]bool{}
	queue := append([]string{}, seeds...)
	for len(queue) > 0 {
		ip := queue[0]
		queue = queue[1:]
		if seen[ip] {
			continue
		}
		seen[ip] = true
		queue = append(queue, rd[ip]...)
		// Non-test importers too, so the closure stays upward closed under plain imports.
		queue = append(queue, gr.rdepsN[ip]...)
	}
	var out []*listPkg
	for _, ip := range sortedBoolKeys(seen) {
		if p := gr.pkgs[ip]; p != nil {
			out = append(out, p)
		}
	}
	return out
}

// listErrors reports `go list` package errors of the checked packages.
func (gr *pkgGraph) listErrors(closure []*listPkg, mp *mapper) []Diagnostic {
	var out []Diagnostic
	for _, p := range closure {
		if p.Error != nil {
			out = append(out, listErrDiag(mp, p.Dir, p.Error.Pos, p.Error.Err, p.ImportPath))
		}
		for _, de := range p.DepsErrors {
			if de == nil {
				continue
			}
			// Import cycles only: a missing or broken dependency surfaces as a positioned
			// "could not import" from the type checker / compiler at the importing spec.
			if !strings.Contains(de.Err, "import cycle") {
				continue
			}
			out = append(out, listErrDiag(mp, p.Dir, de.Pos, de.Err, p.ImportPath))
		}
	}
	return out
}

func listErrDiag(mp *mapper, dir, pos, msg, ip string) Diagnostic {
	msg = strings.TrimSpace(msg)
	if file, line, col, ok := splitPos(pos); ok && file != "" {
		if !filepath.IsAbs(file) && dir != "" {
			if strings.HasPrefix(file, "./") || strings.HasPrefix(file, "../") || !strings.Contains(file, "/") {
				file = filepath.Join(dir, filepath.FromSlash(file))
			}
		}
		// Messages from go list often repeat the position as a prefix.
		msg = strings.TrimPrefix(msg, pos+": ")
		return mp.at("go list", file, line, col, msg)
	}
	// Unpositioned: still name the package. Errors like "no Go files" carry no position.
	if file, line, col, ok := splitPos(firstField(msg)); ok && strings.HasSuffix(file, ".go") {
		rest := strings.TrimSpace(strings.TrimPrefix(msg, firstField(msg)))
		return mp.at("go list", file, line, col, rest)
	}
	return mp.unpositioned("go list", fmt.Sprintf("package %s: %s", ip, msg))
}

func firstField(s string) string {
	if i := strings.IndexAny(s, " \t"); i >= 0 {
		return strings.TrimSuffix(s[:i], ":")
	}
	return s
}

func appendUnique(xs []string, x string) []string {
	for _, y := range xs {
		if y == x {
			return xs
		}
	}
	return append(xs, x)
}

func sortedPkgKeys(m map[string]*listPkg) []string {
	out := make([]string, 0, len(m))
	for k := range m {
		out = append(out, k)
	}
	sort.Strings(out)
	return out
}
