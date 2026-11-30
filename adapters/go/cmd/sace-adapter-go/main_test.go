//go:build !sace_nobackends

package main

// End-to-end protocol tests of the real sidecar: every request goes through internal/server
// (JSON in, JSON out) to the backends registered by backends.go, against a copy of
// testdata/sample-mod. validate_scoped needs the `go` toolchain and is skipped without one.

import (
	"encoding/json"
	"io/fs"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"sort"
	"strings"
	"testing"

	"github.com/brytoncooper/sace/adapters/go/internal/protocol"
	"github.com/brytoncooper/sace/adapters/go/internal/server"
)

const (
	addGo     = "pkg/math/add.go"
	addID     = "go:pkg/math/add.go::Add"
	pushID    = "go:pkg/math/add.go::(*Accumulator).Push"
	mainID    = "go:cmd/app/main.go::main"
	testAddID = "go:pkg/math/add_test.go::TestAdd"
	testAccID = "go:pkg/math/add_test.go::TestAccumulator"
	testSumID = "go:pkg/math/add_test.go::TestSumAndTraps"
	numPath   = "example.com/samplemod/pkg/num"
)

type harness struct {
	t    *testing.T
	srv  *server.Server
	root string
	id   uint64
}

func newHarness(t *testing.T) *harness {
	t.Helper()
	root := t.TempDir()
	src := filepath.Join("..", "..", "testdata", "sample-mod")
	err := filepath.WalkDir(src, func(p string, d fs.DirEntry, err error) error {
		if err != nil {
			return err
		}
		rel, _ := filepath.Rel(src, p)
		dst := filepath.Join(root, rel)
		if d.IsDir() {
			return os.MkdirAll(dst, 0o755)
		}
		data, err := os.ReadFile(p)
		if err != nil {
			return err
		}
		return os.WriteFile(dst, data, 0o644)
	})
	if err != nil {
		t.Fatal(err)
	}
	st := newState()
	registerBackends(st) // a fresh state per test (the init-registered one is replaced)
	srv := server.New(protocol.Registered())
	srv.Log = nil
	return &harness{t: t, srv: srv, root: root}
}

// call sends one request line and decodes the result into out (nil to ignore it).
func (h *harness) call(method string, params, out any) {
	h.t.Helper()
	if err := h.try(method, params, out); err != "" {
		h.t.Fatalf("%s failed: %s", method, err)
	}
}

// try is call returning the error message of an `ok:false` reply instead of failing.
func (h *harness) try(method string, params, out any) string {
	h.t.Helper()
	h.id++
	line, err := json.Marshal(map[string]any{"id": h.id, "method": method, "params": params})
	if err != nil {
		h.t.Fatal(err)
	}
	resp, _ := h.srv.HandleLine(line)
	wire, err := json.Marshal(resp)
	if err != nil {
		h.t.Fatalf("%s: unserializable reply: %v", method, err)
	}
	var back struct {
		ID     uint64          `json:"id"`
		Ok     bool            `json:"ok"`
		Result json.RawMessage `json:"result"`
		Error  string          `json:"error"`
	}
	if err := json.Unmarshal(wire, &back); err != nil || back.ID != h.id {
		h.t.Fatalf("%s: bad reply %s", method, wire)
	}
	if !back.Ok {
		return back.Error
	}
	if out != nil {
		if err := json.Unmarshal(back.Result, out); err != nil {
			h.t.Fatalf("%s: decoding %s: %v", method, back.Result, err)
		}
	}
	return ""
}

func (h *harness) importRepo() protocol.Snapshot {
	h.t.Helper()
	var snap protocol.Snapshot
	h.call(protocol.MethodImportRepo, protocol.ImportRepoParams{RepoRoot: h.root}, &snap)
	return snap
}

func hasEdge(sv protocol.SymbolVersion, to string, kind protocol.EdgeKind) bool {
	for _, e := range sv.Refs {
		if e.To == to && e.Kind == kind {
			return true
		}
	}
	return false
}

func containerAt(t *testing.T, snap protocol.Snapshot, p string) protocol.Container {
	t.Helper()
	for _, c := range snap.Containers {
		if c.PathMeta == p {
			return c
		}
	}
	t.Fatalf("no container at %s", p)
	return protocol.Container{}
}

func TestInitializeReportsEveryBackendRole(t *testing.T) {
	h := newHarness(t)
	var init protocol.InitializeResult
	h.call(protocol.MethodInitialize, nil, &init)
	want := []string{"check", "contract", "derived_writes", "extract", "impacted", "move", "project", "refs", "rename"}
	if !reflect.DeepEqual(init.Backends, want) {
		t.Fatalf("backends = %v, want %v", init.Backends, want)
	}
	for _, m := range []string{"import_repo", "import_files", "parse_symbol", "analyze_symbol", "impacted",
		"classify_compat", "compute_derived_writes", "validate_scoped", "project_container",
		"plan_move_containers", "rename_symbol_body"} {
		if !strings.Contains(strings.Join(init.Methods, " "), m) {
			t.Errorf("initialize does not list %s", m)
		}
	}
}

func TestImportRepoAndImportFiles(t *testing.T) {
	h := newHarness(t)
	snap := h.importRepo()
	var paths []string
	for _, c := range snap.Containers {
		paths = append(paths, c.PathMeta)
		if c.ContainerID != containerID(c.PathMeta) || c.ContainerHash == "" {
			t.Errorf("container %s: id %s hash %q", c.PathMeta, c.ContainerID, c.ContainerHash)
		}
	}
	sort.Strings(paths)
	want := []string{"cmd/app/main.go", "pkg/math/add.go", "pkg/math/add_test.go", "pkg/math/fast_amd64.go",
		"pkg/math/fast_generic.go", "pkg/math/generic.go", "pkg/math/internal.go"}
	if !reflect.DeepEqual(paths, want) {
		t.Fatalf("containers = %v", paths)
	}
	add := snap.Symbols[addID]
	if add.Kind != "function" || add.Visibility != "public" || add.VersionHash == "" ||
		add.Contract.Surface == "" || add.Doc == "" || add.SourceLine == nil || *add.SourceLine != 7 {
		t.Fatalf("Add = %+v", add)
	}
	for _, e := range []struct {
		from, to string
		kind     protocol.EdgeKind
	}{
		{addID, "go:pkg/math/internal.go::clamp", protocol.EdgeCalls},
		{mainID, addID, protocol.EdgeCalls},
		{testAddID, addID, protocol.EdgeCalls},
		{pushID, addID, protocol.EdgeCalls},
		{testSumID, "go:pkg/math/generic.go::Sum", protocol.EdgeCalls},
	} {
		if !hasEdge(snap.Symbols[e.from], e.to, e.kind) {
			t.Errorf("missing %s -%s-> %s: %v", e.from, e.kind, e.to, snap.Symbols[e.from].Refs)
		}
	}
	// Re-import is deterministic.
	if again := h.importRepo(); again.SnapshotID != snap.SnapshotID {
		t.Fatalf("snapshot id changed: %s != %s", again.SnapshotID, snap.SnapshotID)
	}

	var part protocol.Snapshot
	h.call(protocol.MethodImportFiles, protocol.ImportFilesParams{RepoRoot: h.root, Files: []string{addGo, "go.mod"}}, &part)
	if len(part.Containers) != 1 || containerAt(t, part, addGo).ContainerID != containerID(addGo) {
		t.Fatalf("import_files containers = %v", part.Containers)
	}
	if got := part.Symbols[addID]; got.VersionHash != add.VersionHash {
		t.Fatalf("import_files Add differs from import_repo Add")
	}
	if len(part.Symbols) != 5 {
		t.Fatalf("import_files symbols = %d, want 5", len(part.Symbols))
	}
}

func TestParseSymbolAcceptsOneDeclarationAndRejectsHostileInput(t *testing.T) {
	h := newHarness(t)
	var ok protocol.ParsedSymbol
	h.call(protocol.MethodParseSymbol, protocol.ParseSymbolParams{Body: "// Mul multiplies.\nfunc Mul(a, b int) int { return a * b }"}, &ok)
	if !ok.Ok || *ok.DisplayName != "Mul" || *ok.Kind != "function" || *ok.Doc != "Mul multiplies." || ok.Contract == nil {
		t.Fatalf("parse_symbol(Mul) = %+v", ok)
	}
	var method protocol.ParsedSymbol
	h.call(protocol.MethodParseSymbol, protocol.ParseSymbolParams{Body: "func (a *Acc) Reset() { a.n = 0 }"}, &method)
	if !method.Ok || *method.Kind != "method" || *method.DisplayName != "(*Acc).Reset" {
		t.Fatalf("parse_symbol(method) = %+v", method)
	}
	hostile, err := filepath.Glob(filepath.Join("..", "..", "testdata", "hostile", "*.go"))
	if err != nil || len(hostile) == 0 {
		t.Fatalf("no hostile fixtures: %v", err)
	}
	for _, p := range hostile {
		src, err := os.ReadFile(p)
		if err != nil {
			t.Fatal(err)
		}
		var bad protocol.ParsedSymbol
		h.call(protocol.MethodParseSymbol, protocol.ParseSymbolParams{Body: string(src)}, &bad)
		if filepath.Base(p) == "missing_package.go" {
			// A file-level defect only: as a symbol body it is one valid declaration.
			if !bad.Ok || *bad.DisplayName != "NoPackage" {
				t.Errorf("%s: parse_symbol = %+v", filepath.Base(p), bad)
			}
			continue
		}
		if bad.Ok || bad.SyntaxError == nil || bad.SyntaxError.Line < 1 {
			t.Errorf("%s: parse_symbol = %+v", filepath.Base(p), bad)
		}
	}
	for _, body := range []string{"func A() {}\nfunc B() {}", "import \"fmt\"", ""} {
		var bad protocol.ParsedSymbol
		h.call(protocol.MethodParseSymbol, protocol.ParseSymbolParams{Body: body}, &bad)
		if bad.Ok {
			t.Errorf("parse_symbol(%q) accepted", body)
		}
	}
}

func TestAnalyzeImpactedAndClassifyCompat(t *testing.T) {
	h := newHarness(t)
	snap := h.importRepo()

	edited := snap.Symbols[mainID]
	edited.Body = strings.Replace(edited.Body, "math.Add(2, 3)", "math.Sub(2, 3)", 1)
	snap.Symbols[mainID] = edited
	var a protocol.SymbolAnalysis
	h.call(protocol.MethodAnalyzeSymbol, protocol.AnalyzeSymbolParams{Snapshot: snap, SymbolID: mainID}, &a)
	got := protocol.SymbolVersion{Refs: a.Refs}
	if !hasEdge(got, "go:pkg/math/add.go::Sub", protocol.EdgeCalls) || hasEdge(got, addID, protocol.EdgeCalls) {
		t.Fatalf("analyze_symbol(main) refs = %v", a.Refs)
	}
	if a.Contract.Surface == "" || a.Doc == nil {
		t.Fatalf("analyze_symbol(main) = %+v", a)
	}
	var c protocol.ExtractContractResult
	h.call(protocol.MethodExtractContract, protocol.AnalyzeSymbolParams{Snapshot: snap, SymbolID: addID}, &c)
	if c.Contract != snap.Symbols[addID].Contract {
		t.Fatalf("extract_contract(Add) = %+v, import had %+v", c.Contract, snap.Symbols[addID].Contract)
	}

	snap = h.importRepo()
	var imp protocol.ImpactedResult
	h.call(protocol.MethodImpacted, protocol.ImpactedParams{Snapshot: snap, Target: addID}, &imp)
	for _, want := range []string{mainID, pushID, testAddID} {
		if !strings.Contains(strings.Join(imp.Impacted, "\n"), want) {
			t.Errorf("impacted(Add) = %v, missing %s", imp.Impacted, want)
		}
	}

	parse := func(body string) protocol.Contract {
		var p protocol.ParsedSymbol
		h.call(protocol.MethodParseSymbol, protocol.ParseSymbolParams{Body: body}, &p)
		if !p.Ok {
			t.Fatalf("parse_symbol(%q): %+v", body, p.SyntaxError)
		}
		return *p.Contract
	}
	base := snap.Symbols[addID]
	for _, tc := range []struct {
		body string
		want protocol.CompatClass
	}{
		{strings.Replace(base.Body, "fastAdd(a, b)", "fastAdd(b, a)", 1), protocol.CompatIdentical},
		{"func Add(a, b, c int) int { return a + b + c }", protocol.CompatBreaking},
		{"func Add(x, y int) int { return x + y }", protocol.CompatIdentical},
	} {
		var r protocol.ClassifyCompatResult
		h.call(protocol.MethodClassifyCompat, protocol.ClassifyCompatParams{Old: base.Contract, New: parse(tc.body)}, &r)
		if r.Compat != tc.want {
			t.Errorf("classify_compat(%q) = %s, want %s", tc.body, r.Compat, tc.want)
		}
	}
	var r protocol.ClassifyCompatResult
	h.call(protocol.MethodClassifyCompat, protocol.ClassifyCompatParams{Old: base.Contract,
		New: protocol.NewContract("rust", base.Contract.Surface)}, &r)
	if r.Compat != protocol.CompatUnknown {
		t.Errorf("cross-language classify_compat = %s", r.Compat)
	}

	var dw protocol.ComputeDerivedWritesResult
	h.call(protocol.MethodComputeDerivedWrites, protocol.ComputeDerivedWritesParams{Snapshot: snap,
		Writes: map[string]protocol.SymbolVersion{addID: base}}, &dw)
	if len(dw.DerivedWrites) != 0 {
		t.Fatalf("compute_derived_writes = %v", dw.DerivedWrites)
	}
}

func TestProjectContainerRoundTripsEveryFixtureFile(t *testing.T) {
	h := newHarness(t)
	snap := h.importRepo()
	for _, c := range snap.Containers {
		var pc protocol.ProjectedContainer
		h.call(protocol.MethodProjectContainer, protocol.ProjectContainerParams{Snapshot: snap, ContainerID: c.ContainerID}, &pc)
		disk, err := os.ReadFile(filepath.Join(h.root, filepath.FromSlash(c.PathMeta)))
		if err != nil {
			t.Fatal(err)
		}
		if pc.Files[c.PathMeta] != string(disk) {
			t.Errorf("%s does not round-trip:\n--- projected\n%s\n--- disk\n%s", c.PathMeta, pc.Files[c.PathMeta], disk)
		}
		spans := map[string]bool{}
		for _, e := range pc.Maps[c.PathMeta] {
			if e.SymbolID != nil {
				spans[*e.SymbolID] = true
			}
		}
		if len(spans) != len(c.Members) {
			t.Errorf("%s: map covers %d of %d members", c.PathMeta, len(spans), len(c.Members))
		}
	}
	if msg := h.try(protocol.MethodProjectContainer, protocol.ProjectContainerParams{Snapshot: snap, ContainerID: "nope"}, nil); msg == "" {
		t.Fatal("project_container of an unknown container succeeded")
	}
}

func TestRenameSymbolBodyDefinitionCallersAndMembers(t *testing.T) {
	h := newHarness(t)
	snap := h.importRepo()
	rename := func(body, oldName, newName string, def bool) protocol.RenameSymbolBodyResult {
		var r protocol.RenameSymbolBodyResult
		h.call(protocol.MethodRenameSymbolBody, protocol.RenameSymbolBodyParams{Body: body, OldName: oldName,
			NewName: newName, IsDefinition: def}, &r)
		return r
	}
	if r := rename(snap.Symbols[addID].Body, "Add", "Plus", true); r.Replacements != 1 || !strings.Contains(r.Body, "func Plus(a, b int)") {
		t.Fatalf("definition rename = %+v", r)
	}
	if r := rename(snap.Symbols[mainID].Body, "Add", "Plus", false); r.Replacements != 1 || !strings.Contains(r.Body, "math.Plus(2, 3)") {
		t.Fatalf("cross-package caller rename = %+v", r)
	}
	if r := rename(snap.Symbols[pushID].Body, "Add", "Plus", false); r.Replacements != 1 || !strings.Contains(r.Body, "a.Total = Plus(a.Total, v)") {
		t.Fatalf("same-package caller rename = %+v", r)
	}
	// clampDoc's raw string mentions clamp: never touched.
	clampDoc := snap.Symbols["go:pkg/math/internal.go::clampDoc"].Body
	if r := rename(clampDoc, "clamp", "bound", false); r.Replacements != 0 || r.Body != clampDoc {
		t.Fatalf("rename touched a raw string: %+v", r)
	}
	// Methods: the display name selects a member rename, for the definition and its callers.
	if r := rename(snap.Symbols[pushID].Body, "(*Accumulator).Push", "Append", true); r.Replacements != 1 ||
		!strings.Contains(r.Body, "func (a *Accumulator) Append(v int)") {
		t.Fatalf("method definition rename = %+v", r)
	}
	if r := rename(snap.Symbols[testAccID].Body, "(*Accumulator).Push", "Append", false); r.Replacements != 2 ||
		!strings.Contains(r.Body, "acc.Append(999)") {
		t.Fatalf("method caller rename = %+v", r)
	}
	if msg := h.try(protocol.MethodRenameSymbolBody, protocol.RenameSymbolBodyParams{Body: "func F() {}", OldName: "F",
		NewName: "func", IsDefinition: true}, nil); msg == "" {
		t.Fatal("renaming to a keyword succeeded")
	}
}

// applyPlan applies a move plan to snap the way the core does: renamed containers get their new
// path (and header), rewritten symbols their new body.
func applyPlan(t *testing.T, snap *protocol.Snapshot, plan protocol.MovePlan) {
	t.Helper()
	byPath := map[string]string{}
	for id, c := range snap.Containers {
		byPath[c.PathMeta] = id
	}
	rewrite := func(cid string, header []string, rs []protocol.SymbolRewrite) {
		c := snap.Containers[cid]
		if header != nil {
			c.ExternalImports = header
		}
		snap.Containers[cid] = c
		for _, r := range rs {
			sv := snap.Symbols[r.SymbolID]
			sv.Body = r.Body
			snap.Symbols[r.SymbolID] = sv
		}
	}
	for _, r := range plan.ContainerRenames {
		cid, ok := byPath[r.FromPath]
		if !ok {
			t.Fatalf("plan renames unknown %s", r.FromPath)
		}
		c := snap.Containers[cid]
		c.PathMeta = r.ToPath
		snap.Containers[cid] = c
		rewrite(cid, r.ExternalImports, r.SymbolRewrites)
	}
	for _, r := range plan.FileRewrites {
		cid, ok := byPath[r.Path]
		if !ok {
			t.Fatalf("plan rewrites unknown %s", r.Path)
		}
		rewrite(cid, r.ExternalImports, r.SymbolRewrites)
	}
}

func TestPlanMoveContainers(t *testing.T) {
	h := newHarness(t)
	snap := h.importRepo()

	var same protocol.MovePlan
	h.call(protocol.MethodPlanMoveContainers, protocol.PlanMoveContainersParams{Snapshot: snap,
		Moves: []protocol.ContainerMoveRequest{{FromPath: "pkg/math/generic.go", ToPath: "pkg/math/sum.go"}}}, &same)
	if len(same.ContainerRenames) != 1 || same.ContainerRenames[0].ExternalImports != nil ||
		len(same.ContainerRenames[0].SymbolRewrites) != 0 || len(same.FileRewrites) != 0 {
		t.Fatalf("same-package move plan = %+v", same)
	}

	var cross protocol.MovePlan
	h.call(protocol.MethodPlanMoveContainers, protocol.PlanMoveContainersParams{Snapshot: snap,
		Moves: []protocol.ContainerMoveRequest{{FromPath: "pkg/math/generic.go", ToPath: "pkg/num/generic.go"}}}, &cross)
	if len(cross.ContainerRenames) != 1 || !strings.Contains(strings.Join(cross.ContainerRenames[0].ExternalImports, "\n"), "package num") {
		t.Fatalf("cross-package rename = %+v", cross.ContainerRenames)
	}
	if len(cross.FileRewrites) != 1 || cross.FileRewrites[0].Path != "pkg/math/add_test.go" {
		t.Fatalf("cross-package file rewrites = %+v", cross.FileRewrites)
	}
	fr := cross.FileRewrites[0]
	if !strings.Contains(strings.Join(fr.ExternalImports, "\n"), `"`+numPath+`"`) ||
		len(fr.SymbolRewrites) != 1 || fr.SymbolRewrites[0].SymbolID != testSumID ||
		!strings.Contains(fr.SymbolRewrites[0].Body, "num.Sum(1, 2, 3)") {
		t.Fatalf("add_test.go rewrite = %+v", fr)
	}

	// Moving the unexported clamp away from its same-package callers cannot compile: refused.
	msg := h.try(protocol.MethodPlanMoveContainers, protocol.PlanMoveContainersParams{Snapshot: snap,
		Moves: []protocol.ContainerMoveRequest{{FromPath: "pkg/math/internal.go", ToPath: "pkg/limits/internal.go"}}}, nil)
	if !strings.Contains(msg, "unexported") {
		t.Fatalf("unexported cross-package move: %q", msg)
	}
	if msg := h.try(protocol.MethodPlanMoveContainers, protocol.PlanMoveContainersParams{Snapshot: snap,
		Moves: []protocol.ContainerMoveRequest{{FromPath: "pkg/math/add.go", ToPath: "pkg/math/generic.go"}}}, nil); msg == "" {
		t.Fatal("moving onto an existing file succeeded")
	}

	// The planned cross-package move type-checks.
	if _, err := exec.LookPath("go"); err != nil {
		t.Skip("SKIP: `go` is not on PATH; validate_scoped of the planned move not run")
	}
	applyPlan(t, &snap, cross)
	var res protocol.ValidateScopedResult
	h.call(protocol.MethodValidateScoped, protocol.ValidateScopedParams{Snapshot: snap, ToCheck: []string{testSumID}}, &res)
	if len(res.Diagnostics) != 0 {
		t.Fatalf("planned move does not type-check: %+v", res.Diagnostics)
	}
}

func TestValidateScopedTypeChecksTheOverlay(t *testing.T) {
	if _, err := exec.LookPath("go"); err != nil {
		t.Skip("SKIP: `go` is not on PATH")
	}
	h := newHarness(t)
	snap := h.importRepo()
	all := make([]string, 0, len(snap.Symbols))
	for id := range snap.Symbols {
		all = append(all, id)
	}
	sort.Strings(all)
	var res protocol.ValidateScopedResult
	h.call(protocol.MethodValidateScoped, protocol.ValidateScopedParams{Snapshot: snap, ToCheck: all}, &res)
	if len(res.Diagnostics) != 0 || res.Engine != "go/types" || res.Soundness != protocol.StaticSound {
		t.Fatalf("clean fixture: %+v", res)
	}

	// A breaking signature change is reported on every caller, at the call's body line.
	add := snap.Symbols[addID]
	add.Body = strings.Replace(add.Body, "func Add(a, b int) int {", "func Add(a, b, c int) int {", 1)
	snap.Symbols[addID] = add
	h.call(protocol.MethodValidateScoped, protocol.ValidateScopedParams{Snapshot: snap, ToCheck: []string{addID}}, &res)
	lines := map[string]uint32{}
	for _, d := range res.Diagnostics {
		lines[d.SymbolID] = d.Line
	}
	for id, line := range map[string]uint32{mainID: 3, pushID: 3, testAddID: 2} {
		if lines[id] != line {
			t.Errorf("diagnostic for %s at line %d, want %d (all: %+v)", id, lines[id], line, res.Diagnostics)
		}
	}
	// The repository itself was never written to.
	disk, err := os.ReadFile(filepath.Join(h.root, addGo))
	if err != nil || strings.Contains(string(disk), "c int") {
		t.Fatalf("validate_scoped wrote to the repository root")
	}

	// Without a known repository root, validation fails closed.
	t.Setenv("SACE_REPO_ROOT", "")
	fresh := server.New(func() protocol.Backends { registerBackends(newState()); return protocol.Registered() }())
	fresh.Log = nil
	line, _ := json.Marshal(map[string]any{"id": 1, "method": "validate_scoped",
		"params": protocol.ValidateScopedParams{Snapshot: snap, ToCheck: []string{addID}}})
	resp, _ := fresh.HandleLine(line)
	out, _ := json.Marshal(resp.Result)
	if !resp.Ok || !strings.Contains(string(out), "__adapter__") {
		t.Fatalf("validate_scoped without a root: %s", out)
	}
}
