package check

import (
	"context"
	"errors"
	"fmt"
	"go/ast"
	"go/importer"
	"go/parser"
	"go/scanner"
	"go/token"
	"go/types"
	"io"
	"os"
	"path/filepath"
	"runtime"
	"sort"
	"strings"
)

// exportEntry is the compiler export data file of one package (or why there is none).
type exportEntry struct {
	file string
	err  string
}

// exports returns export data for the given import paths, building it with
// `go list -export` (which reuses GOCACHE). Stdlib and dependency-module entries are cached
// until a module file changes; workspace packages are re-listed every call, since their export
// file follows the mirror's current contents.
func (m *mirror) exports(ctx context.Context, tool *goTool, gr *pkgGraph, paths []string) (map[string]exportEntry, error) {
	if m.exportGen != m.modGen || m.exportCache == nil {
		m.exportCache = map[string]exportEntry{}
		m.exportGen = m.modGen
	}
	out := map[string]exportEntry{}
	var query []string
	for _, p := range paths {
		if e, ok := m.exportCache[p]; ok && gr.pkgs[p] == nil {
			out[p] = e
			continue
		}
		query = append(query, p)
	}
	if len(query) == 0 {
		return out, nil
	}
	args := append([]string{"list", "-e", "-export", "-json=ImportPath,Export,Error,Standard,Module"}, query...)
	stdout, stderr, code, err := tool.run(ctx, args...)
	if err != nil {
		return nil, err
	}
	pkgs, derr := decodeList(stdout)
	if derr != nil {
		return nil, fmt.Errorf("decode go list -export output (exit %d): %v; %s", code, derr, strings.TrimSpace(string(stderr)))
	}
	seen := map[string]bool{}
	for _, p := range pkgs {
		seen[p.ImportPath] = true
		e := exportEntry{file: p.Export}
		if p.Error != nil {
			e.err = strings.TrimSpace(p.Error.Err)
		} else if e.file == "" {
			e.err = "no export data (the package failed to build)"
			if s := strings.TrimSpace(string(stderr)); s != "" {
				e.err += ": " + firstLines(s, 8)
			}
		}
		out[p.ImportPath] = e
		if e.err == "" && (p.Standard || p.Module == nil || !p.Module.Main) {
			m.exportCache[p.ImportPath] = e
		}
	}
	for _, p := range query {
		if !seen[p] {
			out[p] = exportEntry{err: "not listed by go list -export: " + firstLines(strings.TrimSpace(string(stderr)), 8)}
		}
	}
	return out, nil
}

func firstLines(s string, n int) string {
	lines := strings.SplitN(s, "\n", n+1)
	if len(lines) > n {
		lines = append(lines[:n], "...")
	}
	return strings.Join(lines, "\n")
}

// srcImporter resolves imports of one package being checked from source: `unsafe`, packages
// checked from source in this call, else compiler export data.
type srcImporter struct {
	self     *listPkg
	override map[string]*types.Package
	inSource map[string]bool
	gc       types.Importer
}

func (s *srcImporter) Import(path string) (*types.Package, error) {
	return s.ImportFrom(path, "", 0)
}

func (s *srcImporter) ImportFrom(path, _ string, _ types.ImportMode) (*types.Package, error) {
	r := s.self.resolve(path)
	if r == "unsafe" {
		return types.Unsafe, nil
	}
	if p := s.override[r]; p != nil {
		return p, nil
	}
	if s.inSource[r] {
		return nil, fmt.Errorf("package %s is part of an import cycle", r)
	}
	return s.gc.Import(r)
}

func goVersionOf(p *listPkg) string {
	if p.Module != nil && p.Module.GoVersion != "" {
		return "go" + p.Module.GoVersion
	}
	return ""
}

func targetArch() string {
	if a := os.Getenv("GOARCH"); a != "" {
		return a
	}
	return runtime.GOARCH
}

// typecheck checks every closure package (and its test variants) from source with go/types.
func typecheck(ctx context.Context, tool *goTool, m *mirror, gr *pkgGraph, closure []*listPkg, mp *mapper, tests bool) []Diagnostic {
	var diags []Diagnostic
	inSource := map[string]bool{}
	for _, p := range closure {
		inSource[p.ImportPath] = true
	}
	// Packages go/types cannot check faithfully here go through `go vet` instead.
	var viaVet []string
	vet := map[string]bool{}
	for _, p := range closure {
		if len(p.CgoFiles) > 0 || (tests && testVariantNeedsRecompile(p, gr, inSource)) {
			vet[p.ImportPath] = true
			viaVet = append(viaVet, p.ImportPath)
		}
	}

	needSet := map[string]bool{}
	for _, p := range closure {
		imps := append([]string{}, p.Imports...)
		if tests {
			imps = append(append(imps, p.TestImports...), p.XTestImports...)
		}
		for _, imp := range imps {
			r := p.resolve(imp)
			if r == "unsafe" || r == "C" || inSource[r] {
				continue
			}
			needSet[r] = true
		}
	}
	exports, err := m.exports(ctx, tool, gr, sortedBoolKeys(needSet))
	if err != nil {
		return append(diags, adapterDiag("go list -export in mirror: %v", err))
	}
	fset := token.NewFileSet()
	lookup := func(path string) (io.ReadCloser, error) {
		e, ok := exports[path]
		if !ok {
			return nil, fmt.Errorf("package %s was not resolved by go list", path)
		}
		if e.err != "" {
			return nil, errors.New(e.err)
		}
		return os.Open(e.file)
	}
	gc := importer.ForCompiler(fset, "gc", lookup)
	sizes := types.SizesFor("gc", targetArch())

	checked := map[string]*types.Package{}
	parseFiles := func(dir string, names []string) []*ast.File {
		var files []*ast.File
		for _, n := range names {
			abs := filepath.Join(dir, n)
			src, err := os.ReadFile(abs)
			if err != nil {
				diags = append(diags, mp.at("go/types", abs, 1, 0, fmt.Sprintf("read: %v", err)))
				continue
			}
			f, err := parser.ParseFile(fset, abs, src, parser.AllErrors|parser.ParseComments|parser.SkipObjectResolution)
			if err != nil {
				var el scanner.ErrorList
				if errors.As(err, &el) {
					for _, e := range el {
						diags = append(diags, mp.at("go/parser", e.Pos.Filename, e.Pos.Line, e.Pos.Column, "syntax error: "+e.Msg))
					}
				} else {
					diags = append(diags, mp.at("go/parser", abs, 1, 0, "syntax error: "+err.Error()))
				}
			}
			if f != nil {
				files = append(files, f)
			}
		}
		return files
	}
	check := func(p *listPkg, path string, names []string, override map[string]*types.Package) *types.Package {
		files := parseFiles(p.Dir, names)
		conf := types.Config{
			Importer:  &srcImporter{self: p, override: override, inSource: inSource, gc: gc},
			GoVersion: goVersionOf(p),
			Sizes:     sizes,
			Error: func(err error) {
				var te types.Error
				if !errors.As(err, &te) {
					diags = append(diags, mp.unpositioned("go/types", err.Error()))
					return
				}
				if !te.Pos.IsValid() {
					diags = append(diags, mp.unpositioned("go/types", fmt.Sprintf("package %s: %s", path, te.Msg)))
					return
				}
				pos := te.Fset.Position(te.Pos)
				diags = append(diags, mp.at("go/types", pos.Filename, pos.Line, pos.Column, te.Msg))
			},
		}
		pkg, _ := conf.Check(path, fset, files, nil)
		return pkg
	}

	for _, p := range topoOrder(closure, inSource) {
		if ctx.Err() != nil {
			return append(diags, adapterDiag("go/types check cancelled: %v", ctx.Err()))
		}
		if vet[p.ImportPath] && len(p.CgoFiles) > 0 {
			// Still provide a (cgo-faked) package to importers; its own errors come from go vet.
			continue
		}
		checked[p.ImportPath] = check(p, p.ImportPath, p.GoFiles, checked)
	}
	if tests {
		for _, p := range closure {
			if vet[p.ImportPath] || (len(p.TestGoFiles) == 0 && len(p.XTestGoFiles) == 0) {
				continue
			}
			self := checked[p.ImportPath]
			if len(p.TestGoFiles) > 0 {
				names := append(append([]string{}, p.GoFiles...), p.TestGoFiles...)
				self = check(p, p.ImportPath, names, checked)
			}
			if len(p.XTestGoFiles) > 0 {
				ov := make(map[string]*types.Package, len(checked)+1)
				for k, v := range checked {
					ov[k] = v
				}
				ov[p.ImportPath] = self
				check(p, p.ImportPath+"_test", p.XTestGoFiles, ov)
			}
		}
	}
	if len(viaVet) > 0 {
		args := append([]string{"vet"}, viaVet...)
		diags = append(diags, runCompilerTool(ctx, tool, args, mp)...)
	}
	return diags
}

// testVariantNeedsRecompile: p's tests import a checked package that itself imports p. `go
// test` recompiles that importer against p's test variant; checking it here against plain p
// could report false type mismatches, so such packages go through `go vet`.
func testVariantNeedsRecompile(p *listPkg, gr *pkgGraph, inSource map[string]bool) bool {
	for _, imp := range append(append([]string{}, p.TestImports...), p.XTestImports...) {
		r := p.resolve(imp)
		if r == p.ImportPath || !inSource[r] {
			continue
		}
		if dependsOn(gr, r, p.ImportPath, map[string]bool{}) {
			return true
		}
	}
	return false
}

func dependsOn(gr *pkgGraph, from, target string, seen map[string]bool) bool {
	if seen[from] {
		return false
	}
	seen[from] = true
	p := gr.pkgs[from]
	if p == nil {
		return false
	}
	for _, imp := range p.Imports {
		r := p.resolve(imp)
		if r == target || dependsOn(gr, r, target, seen) {
			return true
		}
	}
	return false
}

// topoOrder sorts closure packages so each comes after the closure packages it imports
// (deterministic; members of an import cycle are emitted in import-path order).
func topoOrder(closure []*listPkg, inSource map[string]bool) []*listPkg {
	byPath := map[string]*listPkg{}
	for _, p := range closure {
		byPath[p.ImportPath] = p
	}
	state := map[string]int{} // 0 new, 1 visiting, 2 done
	var out []*listPkg
	var visit func(p *listPkg)
	visit = func(p *listPkg) {
		if state[p.ImportPath] != 0 {
			return
		}
		state[p.ImportPath] = 1
		deps := make([]string, 0, len(p.Imports))
		for _, imp := range p.Imports {
			if r := p.resolve(imp); inSource[r] {
				deps = append(deps, r)
			}
		}
		sort.Strings(deps)
		for _, d := range deps {
			if q := byPath[d]; q != nil {
				visit(q)
			}
		}
		state[p.ImportPath] = 2
		out = append(out, p)
	}
	for _, p := range closure {
		visit(p)
	}
	return out
}

// runCompilerTool runs `go vet` / `go build` and maps its output. Fails closed: a non-zero exit
// with no mapped diagnostic becomes a diagnostic carrying the raw output.
func runCompilerTool(ctx context.Context, tool *goTool, args []string, mp *mapper) []Diagnostic {
	name := "go " + args[0]
	stdout, stderr, code, err := tool.run(ctx, args...)
	if err != nil {
		return []Diagnostic{adapterDiag("%s: %v", name, err)}
	}
	diags, other := mp.parseToolOutput(name, string(stderr)+"\n"+string(stdout))
	if code != 0 && len(diags) == 0 {
		msg := strings.Join(other, "\n")
		if msg == "" {
			msg = fmt.Sprintf("exited with status %d and no output", code)
		}
		return []Diagnostic{mp.unpositioned(name, firstLines(msg, 20))}
	}
	if code == 0 {
		// Exit 0 means the toolchain accepted the packages; any positioned lines are warnings
		// printed by `go vet` analyzers only on failure, so there should be none.
		return nil
	}
	return diags
}
