// Package check implements the Go adapter's `validate_scoped`: the changed containers of an
// overlay snapshot are projected into a persistent, isolated mirror of the enclosing Go module
// (or `go.work` workspace), the affected packages are type-checked, and every error is mapped
// back to a SACE `symbol_id` and 1-based symbol-relative line through the projection's
// SymbolMap. The caller's repository root is never written to.
//
// Pipeline for one [Checker.Validate] call:
//
//  1. Parse phase: every projected `.go` file is parsed with `go/parser`; any syntax error is
//     returned immediately (nothing below can be trusted on unparsable input).
//  2. Mirror sync ([mirror]): one mirror per module / workspace root, fully copied once per
//     process, then only the overlaid files are rewritten and the previous overlay restored.
//     `go.mod` / `go.sum` / `go.work` / `go.work.sum` are tracked by mtime+size, so edits to
//     them on disk invalidate every cache without restarting the adapter.
//  3. Package graph: `go list -e -json ./...` in the mirror (memoised on the module-file
//     generation plus the import headers of the overlay) gives the workspace packages; the
//     checked set is every package that owns a projected or deleted file plus all of its
//     transitive reverse dependents (test imports included), so a broken caller of a changed
//     exported signature is caught.
//  4. Engines ([Engine]):
//     - `types` (default for `auto`): every checked package (and its in-package and external
//     test variants) is type-checked from source with `go/types`; every other import (stdlib,
//     external modules, untouched workspace packages) is loaded from compiler export data that
//     `go list -export` builds into, and reuses from, `GOCACHE` / `GOMODCACHE`.
//     - `vet`: `go vet` over the checked packages (type check of package + tests, plus the vet
//     analyzers `go test` runs). `auto` falls back to it for cgo packages.
//     - `build`: `go build` over the checked packages (no tests).
//  5. Diagnostic mapping: every error position is translated mirror path -> snapshot path ->
//     ([Locate]) `symbol_id` + symbol-relative line. Errors in files that are not projected are
//     attributed to [ModuleSym] (with `path:line` in the message); toolchain or mirror faults to
//     [AdapterSym]. Anything unexpected fails closed with a diagnostic, never an empty result.
package check

import (
	"context"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"sort"
	"strings"
	"sync"
	"time"

	"github.com/brytoncooper/sace/adapters/go/internal/protocol"
)

// AdapterSym is the pseudo symbol id for adapter / toolchain faults (shared with every SACE
// adapter and with `sace-adapter-stdio`).
const AdapterSym = "__adapter__"

// ModuleSym is the pseudo symbol id for errors located in a file with no projection in the
// request (or with no position at all), the Go counterpart of the Rust adapter's `__crate__`.
const ModuleSym = "__module__"

// Diagnostic is the wire `sace_model::Diagnostic` (shared with every other package of the
// adapter).
type Diagnostic = protocol.Diagnostic

// SymbolMapEntry is the wire `SymbolMapEntry` of `sace-core`: the byte range one projected
// element (a symbol body, or an import / package clause when SymbolID is nil) occupies in the
// projected file text, separator included.
type SymbolMapEntry struct {
	StartByte  int     `json:"start_byte"`
	EndByte    int     `json:"end_byte"`
	SymbolID   *string `json:"symbol_id"`
	LineOffset uint32  `json:"line_offset"`
}

// Projection is one projected container of the overlay snapshot.
type Projection struct {
	// ContainerID receives errors that fall inside the file but outside every symbol.
	ContainerID string `json:"container_id"`
	// Path is the container's `path_meta`: slash-separated and relative to Request.Root.
	Path string `json:"path"`
	// Text is the full projected file.
	Text string `json:"text"`
	// Map is the projection's SymbolMap.
	Map []SymbolMapEntry `json:"map"`
}

// Engine selects the type-checking backend.
type Engine string

const (
	// EngineAuto is EngineTypes, falling back to EngineVet when a checked package uses cgo.
	EngineAuto Engine = "auto"
	// EngineTypes type-checks with `go/types` against `go list -export` export data.
	EngineTypes Engine = "types"
	// EngineVet runs `go vet` (type check incl. tests + vet analyzers) in the mirror.
	EngineVet Engine = "vet"
	// EngineBuild runs `go build` in the mirror (no test files).
	EngineBuild Engine = "build"
)

// ParseEngine parses an engine name (`""` = auto; `go/types` and `gotypes` alias `types`).
func ParseEngine(s string) (Engine, error) {
	switch strings.ToLower(strings.TrimSpace(s)) {
	case "", "auto":
		return EngineAuto, nil
	case "types", "go/types", "gotypes":
		return EngineTypes, nil
	case "vet", "go-vet":
		return EngineVet, nil
	case "build", "go-build":
		return EngineBuild, nil
	}
	return "", fmt.Errorf("unknown Go validation engine %q (expected auto|types|vet|build)", s)
}

// SelectEngine returns the per-request engine param if non-empty, else `SACE_GO_ENGINE`, else
// auto.
func SelectEngine(param string) (Engine, error) {
	if strings.TrimSpace(param) == "" {
		param = os.Getenv("SACE_GO_ENGINE")
	}
	return ParseEngine(param)
}

// Request is one `validate_scoped` call.
type Request struct {
	// Root is the import root of the repository (never written to).
	Root string
	// Projections are the projected containers of the overlay snapshot (every drifted / to-check
	// container, not just `.go` files: a projected `go.mod` or embedded asset is overlaid too).
	Projections []Projection
	// Deleted are snapshot paths (relative to Root) of containers deleted by the change; they
	// are removed from the mirror and their packages and dependents re-checked.
	Deleted []string
	// Engine is the backend; empty means [SelectEngine]("").
	Engine Engine
	// SkipTests excludes `_test.go` files (in-package and external test packages).
	SkipTests bool
}

// Result is the verdict plus what produced it.
type Result struct {
	// Diagnostics is empty iff the overlay validates. Sorted by (symbol_id, line, message).
	Diagnostics []Diagnostic `json:"diagnostics"`
	// Engine is the engine requested (after resolving auto).
	Engine Engine `json:"engine"`
	// Backend is what produced the verdict: `parse`, `go/types`, `go-vet`, `go-build`, or a
	// `+`-joined list when several module groups used different backends.
	Backend string `json:"backend"`
	// Soundness is always `StaticSound`: go/types is the reference Go type checker.
	Soundness string `json:"soundness"`
	// BackendMs is the wall time of the whole validation.
	BackendMs int64 `json:"backend_ms"`
	// Packages are the import paths that were checked from source, sorted.
	Packages []string `json:"packages"`
	// Mirrors are the mirror roots used, one per module / workspace group.
	Mirrors []string `json:"mirrors"`
	// Note explains fallbacks (e.g. cgo -> go vet).
	Note string `json:"note,omitempty"`
}

// Options configure a [Checker].
type Options struct {
	// GoBin is the `go` command. Default: `SACE_GO_BIN`, else `go` on PATH, else
	// `$GOROOT/bin/go` of the running binary.
	GoBin string
	// ScratchDir is a persistent parent for mirrors (default `SACE_GO_SCRATCH_DIR`). When
	// empty, a per-process temporary directory is created and removed by [Checker.Close].
	ScratchDir string
	// Timeout bounds every `go` subprocess (default 10 minutes, `SACE_GO_TIMEOUT_SECS`).
	Timeout time.Duration
	// Env overrides / extends the subprocess environment (`KEY=VALUE`), applied last.
	Env []string
}

// Checker owns the persistent mirrors and caches. It is safe for concurrent use; calls are
// serialised.
type Checker struct {
	mu      sync.Mutex
	opts    Options
	scratch string
	owned   bool
	mirrors map[string]*mirror // keyed by canonical base dir
	closed  bool
}

// New creates a Checker. No directory is created until the first validation.
func New(opts Options) *Checker {
	if opts.GoBin == "" {
		opts.GoBin = defaultGoBin()
	}
	if opts.Timeout <= 0 {
		opts.Timeout = 10 * time.Minute
		if s := os.Getenv("SACE_GO_TIMEOUT_SECS"); s != "" {
			var secs int
			if _, err := fmt.Sscanf(s, "%d", &secs); err == nil && secs > 0 {
				opts.Timeout = time.Duration(secs) * time.Second
			}
		}
	}
	if opts.ScratchDir == "" {
		opts.ScratchDir = os.Getenv("SACE_GO_SCRATCH_DIR")
	}
	return &Checker{opts: opts, mirrors: map[string]*mirror{}}
}

func defaultGoBin() string {
	if b := os.Getenv("SACE_GO_BIN"); b != "" {
		return b
	}
	if p, err := exec.LookPath("go"); err == nil {
		return p
	}
	//nolint:staticcheck // fallback only: the toolchain this adapter was built with
	if g := runtime.GOROOT(); g != "" {
		p := filepath.Join(g, "bin", "go")
		if st, err := os.Stat(p); err == nil && !st.IsDir() {
			return p
		}
	}
	return "go"
}

// Close removes per-process mirrors (never an explicit ScratchDir). Idempotent.
func (c *Checker) Close() error {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.closed = true
	c.mirrors = map[string]*mirror{}
	if c.owned && c.scratch != "" {
		err := os.RemoveAll(c.scratch)
		c.scratch = ""
		return err
	}
	return nil
}

func (c *Checker) scratchParent() (string, error) {
	if c.scratch != "" {
		return c.scratch, nil
	}
	if c.opts.ScratchDir != "" {
		if err := os.MkdirAll(c.opts.ScratchDir, 0o755); err != nil {
			return "", err
		}
		c.scratch = canonical(c.opts.ScratchDir)
		return c.scratch, nil
	}
	dir, err := os.MkdirTemp("", fmt.Sprintf("sace-go-check-p%d-", os.Getpid()))
	if err != nil {
		return "", err
	}
	c.scratch, c.owned = canonical(dir), true
	return c.scratch, nil
}

func diag(sid string, line int, msg string, suggestion string) Diagnostic {
	if line < 1 {
		line = 1
	}
	d := Diagnostic{SymbolID: sid, Line: uint32(line), Message: msg}
	if suggestion != "" {
		s := suggestion
		d.Suggestion = &s
	}
	return d
}

func adapterDiag(format string, args ...any) Diagnostic {
	return diag(AdapterSym, 1, fmt.Sprintf(format, args...), "")
}

// Validate runs one scoped validation. It never returns an empty Diagnostics slice for a
// validation it could not complete.
func (c *Checker) Validate(ctx context.Context, req Request) Result {
	start := time.Now()
	res := Result{Soundness: "StaticSound", Backend: "parse"}
	finish := func() Result {
		res.Diagnostics = sortDiags(dedupe(res.Diagnostics))
		sort.Strings(res.Packages)
		res.BackendMs = time.Since(start).Milliseconds()
		if res.Diagnostics == nil {
			res.Diagnostics = []Diagnostic{}
		}
		return res
	}
	engine := req.Engine
	if engine == "" {
		e, err := SelectEngine("")
		if err != nil {
			res.Diagnostics = append(res.Diagnostics, adapterDiag("%v", err))
			return finish()
		}
		engine = e
	} else if e, err := ParseEngine(string(engine)); err != nil {
		res.Diagnostics = append(res.Diagnostics, adapterDiag("%v", err))
		return finish()
	} else {
		engine = e
	}
	res.Engine = engine

	c.mu.Lock()
	defer c.mu.Unlock()
	if c.closed {
		res.Diagnostics = append(res.Diagnostics, adapterDiag("go checker is closed"))
		return finish()
	}
	root, err := filepath.Abs(req.Root)
	if err != nil || req.Root == "" {
		res.Diagnostics = append(res.Diagnostics, adapterDiag("invalid repository root %q: %v", req.Root, err))
		return finish()
	}
	root = canonical(root)

	// Phase 1: parse every projected Go file.
	byPath := map[string]*Projection{}
	for i := range req.Projections {
		p := &req.Projections[i]
		clean, ok := cleanRel(p.Path)
		if !ok {
			res.Diagnostics = append(res.Diagnostics, diag(nonEmpty(p.ContainerID, AdapterSym), 1,
				fmt.Sprintf("projected path %q escapes the repository root", p.Path), ""))
			continue
		}
		if prev, dup := byPath[clean]; dup && prev.Text != p.Text {
			res.Diagnostics = append(res.Diagnostics, adapterDiag("two projections for %s", clean))
			continue
		}
		byPath[clean] = p
	}
	res.Diagnostics = append(res.Diagnostics, parseProjections(byPath)...)
	if len(res.Diagnostics) > 0 {
		return finish()
	}
	deleted := map[string]bool{}
	for _, d := range req.Deleted {
		clean, ok := cleanRel(d)
		if !ok {
			res.Diagnostics = append(res.Diagnostics, adapterDiag("deleted path %q escapes the repository root", d))
			continue
		}
		if _, live := byPath[clean]; !live {
			deleted[clean] = true
		}
	}
	if len(res.Diagnostics) > 0 {
		return finish()
	}

	// Phase 2+: group by module / workspace base, then check each group.
	groups, gdiags := groupByBase(root, byPath, deleted)
	res.Diagnostics = append(res.Diagnostics, gdiags...)
	scratch, err := c.scratchParent()
	if err != nil {
		res.Diagnostics = append(res.Diagnostics, adapterDiag("create scratch dir: %v", err))
		return finish()
	}
	backends := map[string]bool{}
	var notes []string
	for _, g := range sortedGroups(groups) {
		m, ok := c.mirrors[g.base.dir]
		if !ok || m.base != g.base {
			m = newMirror(scratch, g.base)
			c.mirrors[g.base.dir] = m
		}
		r := c.checkGroup(ctx, m, root, g, engine, !req.SkipTests)
		res.Diagnostics = append(res.Diagnostics, r.diags...)
		res.Packages = append(res.Packages, r.packages...)
		res.Mirrors = append(res.Mirrors, m.dir)
		if r.backend != "" {
			backends[r.backend] = true
		}
		if r.note != "" {
			notes = append(notes, r.note)
		}
	}
	if len(backends) > 0 {
		res.Backend = strings.Join(sortedKeys(backends), "+")
	}
	res.Note = strings.Join(notes, "; ")
	return finish()
}

type groupResult struct {
	diags    []Diagnostic
	packages []string
	backend  string
	note     string
}

// checkGroup syncs one mirror and runs the engine on it.
func (c *Checker) checkGroup(ctx context.Context, m *mirror, root string, g *group, engine Engine, tests bool) groupResult {
	var out groupResult
	mp := &pathMap{root: root, base: g.base.dir, mirror: m.dir}
	if err := m.sync(g, mp); err != nil {
		out.diags = append(out.diags, adapterDiag("go mirror sync for %s: %v", g.base.dir, err))
		return out
	}
	tool := &goTool{bin: c.opts.GoBin, dir: m.dir, env: c.env(m), timeout: c.opts.Timeout}
	mapper := newMapper(mp, g.projections)

	graph, err := m.packageGraph(ctx, tool, g)
	if err != nil {
		out.diags = append(out.diags, adapterDiag("go list in mirror of %s: %v", g.base.dir, err))
		return out
	}
	seeds := graph.seeds(g, mp)
	closure := graph.reverseClosure(seeds, tests)
	for _, p := range closure {
		out.packages = append(out.packages, p.ImportPath)
	}
	// go list errors of checked packages (missing imports, import cycles, bad build tags, ...).
	out.diags = append(out.diags, graph.listErrors(closure, mapper)...)
	if len(closure) == 0 {
		if len(g.goFiles) > 0 && len(out.diags) == 0 {
			// Projected Go files that belong to no package `go list` can see (e.g. excluded by
			// build constraints for this platform): nothing to type check, say so.
			out.note = fmt.Sprintf("no buildable package owns the projected files in %s", g.base.dir)
		}
		out.backend = "go/types"
		return out
	}

	run := engine
	if run == EngineAuto {
		run = EngineTypes
		for _, p := range closure {
			if len(p.CgoFiles) > 0 {
				run = EngineVet
				out.note = fmt.Sprintf("%s uses cgo: checked with go vet", p.ImportPath)
				break
			}
		}
	}
	switch run {
	case EngineTypes:
		out.backend = "go/types"
		out.diags = append(out.diags, typecheck(ctx, tool, m, graph, closure, mapper, tests)...)
	case EngineVet, EngineBuild:
		args := []string{"vet"}
		out.backend = "go-vet"
		if run == EngineBuild {
			args = []string{"build"}
			out.backend = "go-build"
			for _, p := range closure {
				if p.Name == "main" {
					// Binaries of main packages land next to (never inside) the mirror.
					args = append(args, "-o", filepath.Join(filepath.Dir(m.dir), "bin")+string(filepath.Separator))
					break
				}
			}
		}
		for _, p := range closure {
			args = append(args, p.ImportPath)
		}
		out.diags = append(out.diags, runCompilerTool(ctx, tool, args, mapper)...)
	default:
		out.diags = append(out.diags, adapterDiag("unsupported engine %q", run))
	}
	return out
}

// env is the subprocess environment for one mirror: inherited (so GOCACHE / GOMODCACHE /
// GOPROXY / GOFLAGS are reused), with the workspace pinned to the mirror's go.work (or off) and
// toolchain auto-download disabled unless the user chose a GOTOOLCHAIN.
func (c *Checker) env(m *mirror) []string {
	env := os.Environ()
	set := func(k, v string) {
		prefix := k + "="
		for i, kv := range env {
			if strings.HasPrefix(kv, prefix) {
				env[i] = prefix + v
				return
			}
		}
		env = append(env, prefix+v)
	}
	if m.base.work != "" {
		set("GOWORK", filepath.Join(m.dir, "go.work"))
	} else {
		set("GOWORK", "off")
	}
	if os.Getenv("GOTOOLCHAIN") == "" {
		set("GOTOOLCHAIN", "local")
	}
	set("GO111MODULE", "on")
	for _, kv := range c.opts.Env {
		if k, v, ok := strings.Cut(kv, "="); ok {
			set(k, v)
		}
	}
	return env
}

func sortDiags(ds []Diagnostic) []Diagnostic {
	sort.SliceStable(ds, func(i, j int) bool {
		a, b := ds[i], ds[j]
		if a.SymbolID != b.SymbolID {
			return a.SymbolID < b.SymbolID
		}
		if a.Line != b.Line {
			return a.Line < b.Line
		}
		return a.Message < b.Message
	})
	return ds
}

func dedupe(ds []Diagnostic) []Diagnostic {
	seen := map[[3]string]bool{}
	out := ds[:0]
	for _, d := range ds {
		k := [3]string{d.SymbolID, fmt.Sprint(d.Line), d.Message}
		if seen[k] {
			continue
		}
		seen[k] = true
		out = append(out, d)
	}
	return out
}

func sortedKeys(m map[string]bool) []string {
	out := make([]string, 0, len(m))
	for k := range m {
		out = append(out, k)
	}
	sort.Strings(out)
	return out
}

func nonEmpty(s, fallback string) string {
	if s == "" {
		return fallback
	}
	return s
}

// cleanRel normalises a snapshot path; false when it is absolute or escapes the root.
func cleanRel(p string) (string, bool) {
	p = strings.ReplaceAll(p, "\\", "/")
	if p == "" || strings.HasPrefix(p, "/") || filepath.IsAbs(p) {
		return "", false
	}
	c := filepath.ToSlash(filepath.Clean(filepath.FromSlash(p)))
	if c == "." || c == ".." || strings.HasPrefix(c, "../") {
		return "", false
	}
	return c, true
}

func canonical(p string) string {
	if r, err := filepath.EvalSymlinks(p); err == nil {
		return r
	}
	return filepath.Clean(p)
}

var errNoModule = errors.New("no go.mod")
