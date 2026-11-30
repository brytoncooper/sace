package check

import (
	"context"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"testing"
	"time"
)

// ---------- helpers ----------

type sym struct{ id, body string }

// project lays a container out like the adapter's projector: header (package clause + imports)
// as a non-symbol element, then every symbol body, separated by blank lines.
func project(cid, path, header string, syms ...sym) Projection {
	p := Projection{ContainerID: cid, Path: path}
	add := func(text string, sid *string, last bool) {
		start := len(p.Text)
		p.Text += text
		if last {
			p.Text += "\n"
		} else {
			p.Text += "\n\n"
		}
		p.Map = append(p.Map, SymbolMapEntry{StartByte: start, EndByte: len(p.Text), SymbolID: sid, LineOffset: boolU32(sid != nil)})
	}
	add(header, nil, len(syms) == 0)
	for i, s := range syms {
		id := s.id
		add(s.body, &id, i == len(syms)-1)
	}
	return p
}

func boolU32(b bool) uint32 {
	if b {
		return 1
	}
	return 0
}

func writeTree(t *testing.T, root string, files map[string]string) {
	t.Helper()
	for rel, text := range files {
		p := filepath.Join(root, filepath.FromSlash(rel))
		if err := os.MkdirAll(filepath.Dir(p), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(p, []byte(text), 0o644); err != nil {
			t.Fatal(err)
		}
	}
}

func needGo(t *testing.T) {
	t.Helper()
	if _, err := exec.LookPath(defaultGoBin()); err != nil {
		t.Skip("go toolchain not available")
	}
	if testing.Short() {
		t.Skip("toolchain test skipped in -short mode")
	}
}

func newChecker(t *testing.T) *Checker {
	t.Helper()
	c := New(Options{ScratchDir: t.TempDir(), Timeout: 5 * time.Minute})
	t.Cleanup(func() { _ = c.Close() })
	return c
}

func validate(t *testing.T, c *Checker, root string, engine Engine, projs ...Projection) Result {
	t.Helper()
	return c.Validate(context.Background(), Request{Root: root, Projections: projs, Engine: engine})
}

func findDiag(res Result, sid, substr string) *Diagnostic {
	for i, d := range res.Diagnostics {
		if d.SymbolID == sid && strings.Contains(d.Message, substr) {
			return &res.Diagnostics[i]
		}
	}
	return nil
}

func dump(res Result) string {
	var b strings.Builder
	for _, d := range res.Diagnostics {
		b.WriteString("  ")
		b.WriteString(d.SymbolID)
		b.WriteString(":")
		b.WriteString(strconv.Itoa(int(d.Line)))
		b.WriteString(" ")
		b.WriteString(d.Message)
		b.WriteString("\n")
	}
	return "backend=" + res.Backend + " note=" + res.Note + "\n" + b.String()
}

const modFile = "module example.com/m\n\ngo 1.22\n"

// baseRepo: package a (F, I/T), package b calling a.F, plus a test in b.
func baseRepo(t *testing.T) string {
	root := t.TempDir()
	writeTree(t, root, map[string]string{
		"go.mod": modFile,
		"a/a.go": "package a\n\nfunc F() int {\n\treturn 1\n}\n\ntype I interface{ M() }\n\ntype T struct{}\n\nfunc (T) M() {}\n",
		"b/b.go": "package b\n\nimport \"example.com/m/a\"\n\nfunc G() int {\n\treturn a.F() + 1\n}\n\nvar _ a.I = a.T{}\n",
		"b/b_test.go": "package b\n\nimport (\n\t\"testing\"\n\n\t\"example.com/m/a\"\n)\n\n" +
			"func TestG(t *testing.T) {\n\tif a.F() != 1 {\n\t\tt.Fatal()\n\t}\n}\n",
	})
	return root
}

func projA(f, extra string) Projection {
	syms := []sym{
		{"a.F", f},
		{"a.I", "type I interface{ M() }"},
		{"a.T", "type T struct{}"},
	}
	if extra != "" {
		syms = append(syms, sym{"a.T.M", extra})
	}
	return project("ctr:a", "a/a.go", "package a", syms...)
}

// ---------- pure unit tests ----------

func TestLocateMapsLinesToSymbolsAndContainer(t *testing.T) {
	p := project("ctr", "x.go", "package x\n\nimport \"fmt\"",
		sym{"s1", "func A() {\n\tfmt.Println()\n}"},
		sym{"s2", "func B() {}"})
	cases := []struct {
		line    int
		sid     string
		relLine int
	}{
		{1, "ctr", 1}, {3, "ctr", 3}, {4, "ctr", 4},
		{5, "s1", 1}, {6, "s1", 2}, {7, "s1", 3},
		{9, "s2", 1}, {42, "ctr", 42},
	}
	for _, c := range cases {
		sid, l := Locate(&p, c.line)
		if sid != c.sid || l != c.relLine {
			t.Errorf("line %d: got %s:%d want %s:%d\n%s", c.line, sid, l, c.sid, c.relLine, p.Text)
		}
	}
}

func TestParseErrorsFailClosedWithExactSymbolLine(t *testing.T) {
	c := New(Options{ScratchDir: t.TempDir()})
	defer c.Close()
	root := t.TempDir()
	bad := projA("func F() int {\n\treturn 1 +\n}", "")
	res := validate(t, c, root, EngineAuto, bad)
	d := findDiag(res, "a.F", "syntax error")
	if d == nil || d.Line != 3 || res.Backend != "parse" {
		t.Fatalf("want syntax error on a.F:3 from parse phase, got\n%s", dump(res))
	}
}

func TestEngineParsing(t *testing.T) {
	for in, want := range map[string]Engine{"": EngineAuto, "Auto": EngineAuto, "go/types": EngineTypes, "vet": EngineVet, "build": EngineBuild} {
		if got, err := ParseEngine(in); err != nil || got != want {
			t.Errorf("ParseEngine(%q) = %v, %v", in, got, err)
		}
	}
	if _, err := ParseEngine("gopls"); err == nil {
		t.Error("unknown engine accepted")
	}
	c := New(Options{ScratchDir: t.TempDir()})
	defer c.Close()
	res := c.Validate(context.Background(), Request{Root: t.TempDir(), Engine: "nope"})
	if findDiag(res, AdapterSym, "unknown Go validation engine") == nil {
		t.Fatalf("bad engine must fail closed:\n%s", dump(res))
	}
}

func TestRewriteLocalPaths(t *testing.T) {
	base := filepath.FromSlash("/r/m")
	in := "module x\n\nreplace example.com/in => ./sub\nreplace example.com/out v1.0.0 => ../lib // keep\n" +
		"replace (\n\texample.com/o2 => ../../o2\n\texample.com/v => example.com/v2 v2.0.0\n)\n"
	got := rewriteLocalPaths(in, base, base)
	if !strings.Contains(got, "=> ./sub\n") {
		t.Errorf("in-base path rewritten:\n%s", got)
	}
	if !strings.Contains(got, `=> "`+filepath.FromSlash("/r/lib")+`" // keep`) {
		t.Errorf("escaping path not absolutised:\n%s", got)
	}
	if !strings.Contains(got, `example.com/o2 => "`+filepath.FromSlash("/o2")+`"`) {
		t.Errorf("block path not absolutised:\n%s", got)
	}
	if !strings.Contains(got, "example.com/v => example.com/v2 v2.0.0") {
		t.Errorf("module replacement touched:\n%s", got)
	}
	work := "go 1.22\n\nuse (\n\t./a\n\t../b\n)\nuse ./c\n"
	if u := workUses(work); strings.Join(u, ",") != "./a,../b,./c" {
		t.Errorf("workUses = %v", u)
	}
	if w := rewriteLocalPaths(work, base, base); !strings.Contains(w, `"`+filepath.FromSlash("/r/b")+`"`) || !strings.Contains(w, "\t./a\n") {
		t.Errorf("go.work use not rewritten:\n%s", w)
	}
}

func TestToolOutputParsing(t *testing.T) {
	pm := &pathMap{root: "/r", base: "/r", mirror: "/s"}
	p := project("ctr", "a/a.go", "package a", sym{"a.F", "func F() {\n\tx := 1\n}"})
	m := newMapper(pm, map[string]*Projection{"a/a.go": &p})
	out := "# example.com/m/a\nvet: a/a.go:4:2: declared and not used: x\n./b/b.go:3:8: \"fmt\" imported and not used\n" +
		"/s/a/a.go:3:1: cannot use x (variable of type int) as string value\n\thave int\ngo: something odd\n"
	diags, other := m.parseToolOutput("go vet", out)
	if len(diags) != 3 {
		t.Fatalf("diags = %+v other=%v", diags, other)
	}
	if diags[0].SymbolID != "a.F" || diags[0].Line != 2 || diags[0].Suggestion == nil {
		t.Errorf("vet line not mapped: %+v", diags[0])
	}
	if diags[1].SymbolID != ModuleSym || !strings.Contains(diags[1].Message, "b/b.go:3:8") {
		t.Errorf("unprojected file not attributed to module: %+v", diags[1])
	}
	if diags[2].SymbolID != "a.F" || diags[2].Line != 1 || !strings.Contains(diags[2].Message, "have int") {
		t.Errorf("absolute path / continuation not handled: %+v", diags[2])
	}
	if len(other) != 1 || other[0] != "go: something odd" {
		t.Errorf("other = %v", other)
	}
}

// ---------- toolchain-backed tests ----------

func TestTypeErrorsUnusedAndImportsMapToSymbols(t *testing.T) {
	needGo(t)
	root := baseRepo(t)
	c := newChecker(t)
	p := project("ctr:a", "a/a.go", "package a\n\nimport \"fmt\"",
		sym{"a.F", "func F() int {\n\tvar x int\n\treturn \"s\"\n}"},
		sym{"a.I", "type I interface{ M() }"},
		sym{"a.T", "type T struct{}"},
		sym{"a.T.M", "func (T) M() {}"})
	res := validate(t, c, root, EngineAuto, p)
	if res.Backend != "go/types" {
		t.Fatalf("backend = %s\n%s", res.Backend, dump(res))
	}
	if d := findDiag(res, "ctr:a", `"fmt" imported and not used`); d == nil || d.Line != 3 {
		t.Errorf("unused import not on container line 3:\n%s", dump(res))
	}
	if d := findDiag(res, "a.F", "declared and not used: x"); d == nil || d.Line != 2 || d.Suggestion == nil {
		t.Errorf("unused var not on a.F:2:\n%s", dump(res))
	}
	if d := findDiag(res, "a.F", "cannot use \"s\""); d == nil || d.Line != 3 {
		t.Errorf("type mismatch not on a.F:3:\n%s", dump(res))
	}
	// The repository root is never written.
	if b, _ := os.ReadFile(filepath.Join(root, "a/a.go")); strings.Contains(string(b), "fmt") {
		t.Fatal("repo root mutated")
	}
}

func TestBreakingSignatureRejectedInDependentsAndTests(t *testing.T) {
	needGo(t)
	root := baseRepo(t)
	c := newChecker(t)
	res := validate(t, c, root, EngineAuto, projA("func F(n int) int {\n\treturn n\n}", "func (T) M() {}"))
	// b.go (not projected) and b_test.go both call a.F() with the old arity.
	if findDiag(res, ModuleSym, "b/b.go:6") == nil {
		t.Errorf("caller in b/b.go not reported:\n%s", dump(res))
	}
	if findDiag(res, ModuleSym, "b/b_test.go:10") == nil {
		t.Errorf("caller in b/b_test.go not reported:\n%s", dump(res))
	}
	if strings.Join(res.Packages, ",") != "example.com/m/a,example.com/m/b" {
		t.Errorf("packages = %v", res.Packages)
	}
	// With b projected too, the caller error lands on b's symbol.
	pb := project("ctr:b", "b/b.go", "package b\n\nimport \"example.com/m/a\"",
		sym{"b.G", "func G() int {\n\treturn a.F() + 1\n}"},
		sym{"b._", "var _ a.I = a.T{}"})
	res = validate(t, c, root, EngineAuto, projA("func F(n int) int {\n\treturn n\n}", "func (T) M() {}"), pb)
	if d := findDiag(res, "b.G", "not enough arguments"); d == nil || d.Line != 2 || d.Suggestion == nil {
		t.Errorf("caller error not on b.G:2:\n%s", dump(res))
	}
}

func TestMissingInterfaceMethod(t *testing.T) {
	needGo(t)
	root := baseRepo(t)
	c := newChecker(t)
	pb := project("ctr:b", "b/b.go", "package b\n\nimport \"example.com/m/a\"",
		sym{"b.G", "func G() int {\n\treturn a.F() + 1\n}"},
		sym{"b._", "var _ a.I = a.T{}"})
	// Drop T.M: T no longer implements I.
	res := validate(t, c, root, EngineAuto, projA("func F() int {\n\treturn 1\n}", ""), pb)
	d := findDiag(res, "b._", "missing method M")
	if d == nil || d.Line != 1 || d.Suggestion == nil || !strings.Contains(*d.Suggestion, "M") {
		t.Fatalf("missing method not on b._:1:\n%s", dump(res))
	}
}

func TestCleanOverlayAndMirrorRestore(t *testing.T) {
	needGo(t)
	root := baseRepo(t)
	c := newChecker(t)
	bad := validate(t, c, root, EngineAuto, projA("func F() int {\n\treturn \"x\"\n}", "func (T) M() {}"))
	if len(bad.Diagnostics) == 0 {
		t.Fatal("bad overlay accepted")
	}
	// Next call overlays only b: a must be restored from base, so everything validates.
	pb := project("ctr:b", "b/b.go", "package b\n\nimport \"example.com/m/a\"",
		sym{"b.G", "func G() int {\n\treturn a.F() + 2\n}"},
		sym{"b._", "var _ a.I = a.T{}"})
	good := validate(t, c, root, EngineAuto, pb)
	if len(good.Diagnostics) != 0 {
		t.Fatalf("restored mirror still broken:\n%s", dump(good))
	}
	if len(good.Mirrors) != 1 || len(bad.Mirrors) != 1 || good.Mirrors[0] != bad.Mirrors[0] {
		t.Errorf("mirror not reused: %v vs %v", bad.Mirrors, good.Mirrors)
	}
	if strings.Join(good.Packages, ",") != "example.com/m/b" {
		t.Errorf("scope not limited to b: %v", good.Packages)
	}
}

func TestGoModMtimeInvalidatesCaches(t *testing.T) {
	needGo(t)
	root := t.TempDir()
	writeTree(t, root, map[string]string{
		"go.mod": "module example.com/m\n\ngo 1.21\n",
		"a/a.go": "package a\n\nfunc F() int { return 0 }\n",
	})
	c := newChecker(t)
	p := project("ctr:a", "a/a.go", "package a", sym{"a.F", "func F() int {\n\tn := 0\n\tfor i := range 10 {\n\t\tn += i\n\t}\n\treturn n\n}"})
	res := validate(t, c, root, EngineAuto, p)
	if d := findDiag(res, "a.F", "range over"); d == nil || d.Line != 3 {
		t.Fatalf("go 1.21 must reject range-over-int on a.F:3:\n%s", dump(res))
	}
	// Edit go.mod on disk (new mtime): no restart needed.
	gm := filepath.Join(root, "go.mod")
	if err := os.WriteFile(gm, []byte("module example.com/m\n\ngo 1.22\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	future := time.Now().Add(2 * time.Second)
	_ = os.Chtimes(gm, future, future)
	res = validate(t, c, root, EngineAuto, p)
	if len(res.Diagnostics) != 0 {
		t.Fatalf("go.mod edit not picked up:\n%s", dump(res))
	}
}

func TestVetAndBuildEnginesMapErrors(t *testing.T) {
	needGo(t)
	root := baseRepo(t)
	c := newChecker(t)
	bad := projA("func F() int {\n\tvar unused int\n\treturn 1\n}", "func (T) M() {}")
	for _, e := range []Engine{EngineVet, EngineBuild} {
		res := validate(t, c, root, e, bad)
		if d := findDiag(res, "a.F", "declared and not used"); d == nil || d.Line != 2 {
			t.Errorf("%s: unused var not on a.F:2:\n%s", e, dump(res))
		}
	}
	ok := validate(t, c, root, EngineVet, projA("func F() int {\n\treturn 1\n}", "func (T) M() {}"))
	if len(ok.Diagnostics) != 0 || ok.Backend != "go-vet" {
		t.Fatalf("vet rejected a clean overlay:\n%s", dump(ok))
	}
}

func TestDeletedContainerBreaksImporters(t *testing.T) {
	needGo(t)
	root := baseRepo(t)
	c := newChecker(t)
	res := c.Validate(context.Background(), Request{Root: root, Deleted: []string{"a/a.go"}})
	if len(res.Diagnostics) == 0 {
		t.Fatalf("deleting package a must break b:\n%s", dump(res))
	}
	found := false
	for _, d := range res.Diagnostics {
		if strings.Contains(d.Message, "b/b.go") || strings.Contains(d.Message, "example.com/m/a") {
			found = true
		}
	}
	if !found {
		t.Fatalf("no diagnostic names the broken importer:\n%s", dump(res))
	}
	if testing.Verbose() {
		t.Log(dump(res))
	}
}

func TestWorkspaceAndOutOfTreeReplace(t *testing.T) {
	needGo(t)
	outer := t.TempDir()
	root := filepath.Join(outer, "repo")
	writeTree(t, outer, map[string]string{
		// lib lives outside the repository root and is reached through `replace ../lib`.
		"lib/go.mod":        "module example.com/lib\n\ngo 1.22\n",
		"lib/lib.go":        "package lib\n\nfunc L() string { return \"l\" }\n",
		"repo/go.work":      "go 1.22\n\nuse (\n\t./app\n\t./core\n)\n",
		"repo/core/go.mod":  "module example.com/core\n\ngo 1.22\n",
		"repo/core/core.go": "package core\n\nfunc C() int { return 1 }\n",
		"repo/app/go.mod":   "module example.com/app\n\ngo 1.22\n\nrequire example.com/lib v0.0.0\n\nreplace example.com/lib => ../../lib\n",
		"repo/app/app.go":   "package app\n\nimport (\n\t\"example.com/core\"\n\t\"example.com/lib\"\n)\n\nfunc A() string { return lib.L() + string(rune(core.C())) }\n",
	})
	c := newChecker(t)
	// Changing core's signature in one workspace module breaks the other.
	pc := project("ctr:core", "core/core.go", "package core", sym{"core.C", "func C() string {\n\treturn \"c\"\n}"})
	res := validate(t, c, root, EngineAuto, pc)
	if findDiag(res, ModuleSym, "app/app.go:8") == nil {
		t.Fatalf("cross-module break not reported:\n%s", dump(res))
	}
	pa := project("ctr:app", "app/app.go", "package app\n\nimport (\n\t\"example.com/core\"\n\t\"example.com/lib\"\n)",
		sym{"app.A", "func A() string {\n\treturn lib.L() + core.C()\n}"})
	res = validate(t, c, root, EngineAuto, pc, pa)
	if len(res.Diagnostics) != 0 {
		t.Fatalf("consistent workspace change rejected:\n%s", dump(res))
	}
}

func TestNoModuleAndCloseCleansScratch(t *testing.T) {
	root := t.TempDir()
	c := New(Options{})
	p := project("ctr:x", "x.go", "package x", sym{"x.F", "func F() {}"})
	res := c.Validate(context.Background(), Request{Root: root, Projections: []Projection{p}})
	if findDiag(res, "ctr:x", "not inside a Go module") == nil {
		t.Fatalf("module-less file accepted:\n%s", dump(res))
	}
	scratch := c.scratch
	if scratch == "" || !c.owned {
		t.Fatalf("per-process scratch not created/owned: %q", scratch)
	}
	if err := c.Close(); err != nil {
		t.Fatal(err)
	}
	if _, err := os.Stat(scratch); !os.IsNotExist(err) {
		t.Fatalf("scratch %s not removed: %v", scratch, err)
	}
	res = c.Validate(context.Background(), Request{Root: root, Projections: []Projection{p}})
	if findDiag(res, AdapterSym, "closed") == nil {
		t.Fatal("closed checker must fail closed")
	}
}
