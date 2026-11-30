package refs

import (
	"encoding/json"
	"go/ast"
	"go/parser"
	"go/token"
	"reflect"
	"sort"
	"strings"
	"testing"
)

const testModule = "example.com/m"

// ws builds a snapshot from path -> source. Each top-level declaration (with its doc comment)
// becomes one symbol `sym:<path>:<name>`; methods are `<Recv>.<Name>`. The header (package
// clause + imports) goes to ExternalImports exactly like internal/extract stores it.
func ws(t *testing.T, files map[string]string) *Snapshot {
	t.Helper()
	snap := &Snapshot{Symbols: map[string]SymbolVersion{}, Containers: map[string]Container{}}
	paths := make([]string, 0, len(files))
	for p := range files {
		paths = append(paths, p)
	}
	sort.Strings(paths)
	for _, p := range paths {
		src := files[p]
		fset := token.NewFileSet()
		f, err := parser.ParseFile(fset, p, src, parser.ParseComments)
		if err != nil {
			t.Fatalf("fixture %s: %v", p, err)
		}
		off := func(pos token.Pos) int { return fset.Position(pos).Offset }
		var chunks []string
		pkgStart := off(f.Package)
		if f.Doc != nil {
			pkgStart = off(f.Doc.Pos())
		}
		chunks = append(chunks, src[pkgStart:off(f.Name.End())])
		cid := "ctr:" + p
		ctr := Container{ContainerID: cid, Language: Language, Kind: "file", PathMeta: p}
		for _, d := range f.Decls {
			start, end := off(d.Pos()), off(d.End())
			if g, ok := d.(*ast.GenDecl); ok && g.Tok == token.IMPORT {
				chunks = append(chunks, src[start:end])
				continue
			}
			name := ""
			switch d := d.(type) {
			case *ast.FuncDecl:
				if d.Doc != nil {
					start = off(d.Doc.Pos())
				}
				name = d.Name.Name
				if d.Recv != nil {
					name = recvBaseName(d.Recv.List[0].Type) + "." + name
				}
			case *ast.GenDecl:
				if d.Doc != nil {
					start = off(d.Doc.Pos())
				}
				switch s := d.Specs[0].(type) {
				case *ast.TypeSpec:
					name = s.Name.Name
				case *ast.ValueSpec:
					name = s.Names[0].Name
				}
			}
			id := "sym:" + p + ":" + name
			snap.Symbols[id] = SymbolVersion{
				SymbolID: id, Alive: true, Language: Language, DisplayName: name,
				ContainerID: cid, Body: src[start:end],
			}
			ctr.Members = append(ctr.Members, id)
		}
		ctr.ExternalImports = chunks
		snap.Containers[cid] = ctr
	}
	return snap
}

func cfg() Config { return Config{Modules: []Module{{Path: testModule, Dir: ""}}} }

func sym(p, name string) string { return "sym:" + p + ":" + name }

func analyze(t *testing.T, snap *Snapshot, id string) []DependencyEdge {
	t.Helper()
	got, err := NewResolver(snap, cfg()).Analyze(id)
	if err != nil {
		t.Fatalf("Analyze(%s): %v", id, err)
	}
	return got
}

// withRefs stores freshly analyzed refs on every symbol (as an import would).
func withRefs(t *testing.T, snap *Snapshot) *Snapshot {
	t.Helper()
	edges, errs := NewResolver(snap, cfg()).AnalyzeAll()
	if len(errs) > 0 {
		t.Fatalf("AnalyzeAll errors: %v", errs)
	}
	for id, es := range edges {
		sv := snap.Symbols[id]
		sv.Refs = es
		snap.Symbols[id] = sv
	}
	return snap
}

func e(to string, k EdgeKind) DependencyEdge { return DependencyEdge{To: to, Kind: k} }

func wantEdges(t *testing.T, got []DependencyEdge, want ...DependencyEdge) {
	t.Helper()
	want = SortEdges(append([]DependencyEdge(nil), want...))
	if len(got) == 0 && len(want) == 0 {
		return
	}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("edges mismatch\n got: %v\nwant: %v", got, want)
	}
}

func hasEdge(got []DependencyEdge, want DependencyEdge) bool {
	for _, g := range got {
		if g == want {
			return true
		}
	}
	return false
}

func TestSamePackageSiblingFilesWithoutImport(t *testing.T) {
	snap := ws(t, map[string]string{
		"svc/a.go": "package svc\n\n// Run runs.\nfunc Run() int {\n\treturn helper(limit) + len(names)\n}\n",
		"svc/b.go": "package svc\n\nconst limit = 3\n\nvar names = []string{\"x\"}\n\nfunc helper(n int) int { return n }\n",
	})
	wantEdges(t, analyze(t, snap, sym("svc/a.go", "Run")),
		e(sym("svc/b.go", "helper"), Calls),
		e(sym("svc/b.go", "limit"), References),
		e(sym("svc/b.go", "names"), References),
	)
}

func TestCrossPackageAliasedAndPlainImports(t *testing.T) {
	snap := ws(t, map[string]string{
		"util/point.go": "package util\n\ntype Point struct{ X, Y int }\n\nfunc (p *Point) Move(dx int) { p.X += dx }\n\nfunc Add(a, b int) int { return a + b }\n\nvar Origin = Point{}\n",
		"cmd/main.go":   "package main\n\nimport u \"example.com/m/util\"\n\nfunc main() {\n\tp := &u.Point{X: 1}\n\tp.Move(u.Add(1, 2))\n\t_ = u.Origin.Y\n}\n",
	})
	wantEdges(t, analyze(t, snap, sym("cmd/main.go", "main")),
		e(sym("util/point.go", "Add"), Calls),
		e(sym("util/point.go", "Point.Move"), Calls),
		e(sym("util/point.go", "Origin"), References),
		e(sym("util/point.go", "Point"), Instantiates),
	)
}

func TestDotImportOfWorkspacePackage(t *testing.T) {
	snap := ws(t, map[string]string{
		"lib/lib.go": "package lib\n\nfunc Hello() string { return \"hi\" }\n",
		"app/app.go": "package app\n\nimport . \"example.com/m/lib\"\n\nfunc Greet() string { return Hello() }\n",
	})
	wantEdges(t, analyze(t, snap, sym("app/app.go", "Greet")),
		e(sym("lib/lib.go", "Hello"), Calls))
}

func TestExternalPackagesAreHonestlyUnresolved(t *testing.T) {
	snap := ws(t, map[string]string{
		"p/p.go": "package p\n\nimport (\n\t\"fmt\"\n\t\"strings\"\n\tyaml \"gopkg.in/yaml.v3\"\n)\n\n" +
			"func Show(s string) {\n\tfmt.Println(strings.NewReader(s).Len())\n\t_ = yaml.Marshal\n}\n",
	})
	wantEdges(t, analyze(t, snap, sym("p/p.go", "Show")),
		e("*.Len", Unresolved),
		e("fmt#Println", Unresolved),
		e("gopkg.in/yaml.v3#Marshal", Unresolved),
		e("strings#NewReader", Unresolved),
	)
}

func TestUnguessablePackageNameMapsToImportPath(t *testing.T) {
	// The opaque package for `github.com/x/weird-lib` is guessed as `weird_lib`; source uses
	// its real name `weird`, which go/types reports undefined. The selector still maps to it.
	snap := ws(t, map[string]string{
		"p/p.go": "package p\n\nimport \"github.com/x/weird-lib\"\n\nfunc F() { weird.Do() }\n",
	})
	wantEdges(t, analyze(t, snap, sym("p/p.go", "F")),
		e("github.com/x/weird-lib#Do", Unresolved))
}

func TestUndefinedNamesAndMissingWorkspaceMembers(t *testing.T) {
	snap := ws(t, map[string]string{
		"lib/lib.go": "package lib\n\nfunc Exists() {}\n",
		"a/a.go":     "package a\n\nimport \"example.com/m/lib\"\n\nfunc F() {\n\tmissing()\n\tlib.Gone()\n\tlib.Exists()\n}\n",
	})
	wantEdges(t, analyze(t, snap, sym("a/a.go", "F")),
		e("#missing", Unresolved),
		e("example.com/m/lib#Gone", Unresolved),
		e(sym("lib/lib.go", "Exists"), Calls),
	)
}

func TestTypeRefsConversionsGenericsAndReceivers(t *testing.T) {
	snap := ws(t, map[string]string{
		"t/types.go": "package t\n\ntype ID int\n\ntype Box[T any] struct{ V T }\n\ntype Store struct {\n\titems map[ID]*Box[string]\n}\n\n" +
			"func (s *Store) Get(raw int) *Box[string] {\n\tid := ID(raw)\n\treturn s.items[id]\n}\n\n" +
			"func Map[T, U any](xs []T, f func(T) U) []U { return nil }\n\n" +
			"func Use() []ID { return Map[int, ID]([]int{1}, func(i int) ID { return ID(i) }) }\n\n" +
			"func Make() *Store { return new(Store) }\n",
	})
	wantEdges(t, analyze(t, snap, sym("t/types.go", "Store")),
		e(sym("t/types.go", "Box"), TypeRef),
		e(sym("t/types.go", "ID"), TypeRef),
	)
	// The receiver type is a TypeRef; the field selection is subsumed by it.
	wantEdges(t, analyze(t, snap, sym("t/types.go", "Store.Get")),
		e(sym("t/types.go", "Box"), TypeRef),
		e(sym("t/types.go", "ID"), TypeRef),
		e(sym("t/types.go", "Store"), TypeRef),
	)
	wantEdges(t, analyze(t, snap, sym("t/types.go", "Use")),
		e(sym("t/types.go", "ID"), TypeRef),
		e(sym("t/types.go", "Map"), Calls),
	)
	wantEdges(t, analyze(t, snap, sym("t/types.go", "Make")),
		e(sym("t/types.go", "Store"), Instantiates),
		e(sym("t/types.go", "Store"), TypeRef),
	)
}

func TestLocalsAndShadowingProduceNoEdges(t *testing.T) {
	snap := ws(t, map[string]string{
		"s/s.go": "package s\n\nfunc helper() int { return 1 }\n\n" +
			"func F(helper func() int) int {\n\ttype local struct{ n int }\n\tv := local{n: helper()}\n\treturn v.n\n}\n",
	})
	wantEdges(t, analyze(t, snap, sym("s/s.go", "F")))
}

func TestPromotedMethodsThroughEmbedding(t *testing.T) {
	snap := ws(t, map[string]string{
		"e/e.go": "package e\n\ntype Base struct{}\n\nfunc (Base) Ping() {}\n\ntype Server struct{ Base }\n\nfunc Run(s Server) { s.Ping() }\n",
	})
	wantEdges(t, analyze(t, snap, sym("e/e.go", "Server")), e(sym("e/e.go", "Base"), TypeRef))
	wantEdges(t, analyze(t, snap, sym("e/e.go", "Run")),
		e(sym("e/e.go", "Base.Ping"), Calls),
		e(sym("e/e.go", "Server"), TypeRef),
	)
}

func TestInterfaceCallsAndImplements(t *testing.T) {
	snap := ws(t, map[string]string{
		"shape/shape.go": "package shape\n\ntype Shape interface{ Area() float64 }\n\ntype Any interface{}\n\n" +
			"func Total(xs []Shape) (t float64) {\n\tfor _, x := range xs {\n\t\tt += x.Area()\n\t}\n\treturn\n}\n",
		"sq/sq.go":     "package sq\n\nimport \"example.com/m/shape\"\n\ntype Square struct{ S float64 }\n\nfunc (q *Square) Area() float64 { return q.S * q.S }\n\nvar _ shape.Shape = (*Square)(nil)\n",
		"sq/circle.go": "package sq\n\ntype Circle struct{}\n",
	})
	wantEdges(t, analyze(t, snap, sym("sq/sq.go", "Square")),
		e(sym("shape/shape.go", "Shape"), Implements))
	wantEdges(t, analyze(t, snap, sym("sq/circle.go", "Circle"))) // implements nothing (Any is empty)
	wantEdges(t, analyze(t, snap, sym("shape/shape.go", "Total")),
		e(sym("shape/shape.go", "Shape"), Calls),   // x.Area() on the interface
		e(sym("shape/shape.go", "Shape"), TypeRef), // xs []Shape
	)
}

func TestImportSynthesizedWhenProjectorDropsWorkspaceImports(t *testing.T) {
	snap := ws(t, map[string]string{
		"util/u.go": "package util\n\nfunc Add(a, b int) int { return a + b }\n",
		"a/a.go":    "package a\n\nfunc F() int { return util.Add(1, 2) }\n",
	})
	wantEdges(t, analyze(t, snap, sym("a/a.go", "F")), e(sym("util/u.go", "Add"), Calls))
}

func TestAmbiguousSynthesisStaysUnresolvedUnlessPreviousRefsDisambiguate(t *testing.T) {
	files := map[string]string{
		"x/util/u.go": "package util\n\nfunc Add() {}\n",
		"y/util/u.go": "package util\n\nfunc Add() {}\n",
		"a/a.go":      "package a\n\nfunc F() { util.Add() }\n",
	}
	snap := ws(t, files)
	wantEdges(t, analyze(t, snap, sym("a/a.go", "F")), e("util#Add", Unresolved))

	sv := snap.Symbols[sym("a/a.go", "F")]
	sv.Refs = []DependencyEdge{e(sym("y/util/u.go", "Add"), Calls)}
	snap.Symbols[sv.SymbolID] = sv
	wantEdges(t, analyze(t, snap, sym("a/a.go", "F")), e(sym("y/util/u.go", "Add"), Calls))
}

func TestTestFilesInternalAndExternal(t *testing.T) {
	snap := ws(t, map[string]string{
		"k/k.go":           "package k\n\nfunc secret() int { return 1 }\n\nfunc Public() int { return secret() }\n",
		"k/k_test.go":      "package k\n\nimport \"testing\"\n\nfunc TestSecret(t *testing.T) { _ = secret() + exported() }\n",
		"k/export_test.go": "package k\n\nfunc exported() int { return secret() }\n\nvar Secret = secret\n",
		"k/x_test.go":      "package k_test\n\nimport (\n\t\"testing\"\n\n\t\"example.com/m/k\"\n)\n\nfunc TestPublic(t *testing.T) { _ = k.Public() + k.Secret() }\n",
	})
	wantEdges(t, analyze(t, snap, sym("k/k_test.go", "TestSecret")),
		e(sym("k/export_test.go", "exported"), Calls),
		e(sym("k/k.go", "secret"), Calls),
		e("testing#T", Unresolved),
	)
	wantEdges(t, analyze(t, snap, sym("k/x_test.go", "TestPublic")),
		e(sym("k/export_test.go", "Secret"), Calls),
		e(sym("k/k.go", "Public"), Calls),
		e("testing#T", Unresolved),
	)
}

func TestBuildConstrainedDuplicatesTargetEveryDeclaration(t *testing.T) {
	snap := ws(t, map[string]string{
		"o/os_linux.go":   "//go:build linux\n\npackage o\n\nfunc osName() string { return \"linux\" }\n",
		"o/os_windows.go": "//go:build windows\n\npackage o\n\nfunc osName() string { return \"windows\" }\n",
		"o/o.go":          "package o\n\nfunc Name() string { return osName() }\n",
	})
	wantEdges(t, analyze(t, snap, sym("o/o.go", "Name")),
		e(sym("o/os_linux.go", "osName"), Calls),
		e(sym("o/os_windows.go", "osName"), Calls),
	)
}

func TestMemberChildSymbolsReceiveFieldEdges(t *testing.T) {
	snap := ws(t, map[string]string{
		"c/c.go": "package c\n\ntype Config struct{ Port int }\n\nfunc P(c Config) int { return c.Port }\n",
	})
	parent := sym("c/c.go", "Config")
	child := "sym:c/c.go:Config.Port"
	snap.Symbols[child] = SymbolVersion{SymbolID: child, Alive: true, Language: Language,
		DisplayName: "Config.Port", ContainerID: "ctr:c/c.go", ParentID: &parent, Body: "Port int"}
	wantEdges(t, analyze(t, snap, sym("c/c.go", "P")),
		e(sym("c/c.go", "Config"), TypeRef),
		e(child, References),
	)
}

func TestNoModuleConfigFallsBackToUniqueDirectorySuffix(t *testing.T) {
	snap := ws(t, map[string]string{
		"pkg/lib/lib.go": "package lib\n\nfunc Hello() {}\n",
		"app/app.go":     "package app\n\nimport \"github.com/whoever/repo/pkg/lib\"\n\nfunc F() { lib.Hello() }\n",
	})
	got, err := NewResolver(snap, Config{}).Analyze(sym("app/app.go", "F"))
	if err != nil {
		t.Fatal(err)
	}
	wantEdges(t, got, e(sym("pkg/lib/lib.go", "Hello"), Calls))
}

func TestNestedModulesLongestDirWins(t *testing.T) {
	snap := ws(t, map[string]string{
		"tools/gen/gen.go": "package gen\n\nfunc Gen() {}\n",
		"app/app.go":       "package app\n\nimport \"example.com/tools/gen\"\n\nfunc F() { gen.Gen() }\n",
	})
	c := Config{Modules: []Module{{Path: testModule, Dir: ""}, {Path: "example.com/tools", Dir: "tools"}}}
	got, err := NewResolver(snap, c).Analyze(sym("app/app.go", "F"))
	if err != nil {
		t.Fatal(err)
	}
	wantEdges(t, got, e(sym("tools/gen/gen.go", "Gen"), Calls))
}

func TestAnalyzeFailsClosed(t *testing.T) {
	snap := ws(t, map[string]string{"b/b.go": "package b\n\nfunc OK() {}\n"})
	bad := "sym:b/b.go:Bad"
	snap.Symbols[bad] = SymbolVersion{SymbolID: bad, Alive: true, Language: Language,
		DisplayName: "Bad", ContainerID: "ctr:b/b.go", Body: "func Bad( {"}
	r := NewResolver(snap, cfg())
	if _, err := r.Analyze(bad); err == nil {
		t.Fatal("unparseable body must fail")
	}
	if _, err := r.Analyze("nope"); err == nil {
		t.Fatal("unknown symbol must fail")
	}
	// A broken sibling does not break analysis of the others.
	if _, err := r.Analyze(sym("b/b.go", "OK")); err != nil {
		t.Fatalf("sibling analysis failed: %v", err)
	}
}

func TestImportCycleDoesNotHang(t *testing.T) {
	snap := ws(t, map[string]string{
		"a/a.go": "package a\n\nimport \"example.com/m/b\"\n\nfunc A() { b.B() }\n",
		"b/b.go": "package b\n\nimport \"example.com/m/a\"\n\nfunc B() { a.A() }\n",
	})
	if _, err := NewResolver(snap, cfg()).Analyze(sym("a/a.go", "A")); err != nil {
		t.Fatal(err)
	}
}

// ---------------------------------------------------------------------------------------------
// ComputeImpacted
// ---------------------------------------------------------------------------------------------

func impacted(t *testing.T, snap *Snapshot, changed ...string) []string {
	t.Helper()
	return ComputeImpactedWith(changed, snap, cfg())
}

func wantSet(t *testing.T, got []string, want ...string) {
	t.Helper()
	sort.Strings(want)
	if len(got) == 0 && len(want) == 0 {
		return
	}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("impacted mismatch\n got: %v\nwant: %v", got, want)
	}
}

func TestImpactedPackageSiblingAndCrossPackageCallers(t *testing.T) {
	snap := withRefs(t, ws(t, map[string]string{
		"svc/a.go": "package svc\n\nfunc Run() int { return helper() }\n",
		"svc/b.go": "package svc\n\nfunc helper() int { return 1 }\n\nfunc Other() {}\n",
		"cmd/m.go": "package main\n\nimport \"example.com/m/svc\"\n\nfunc main() { svc.Run() }\n",
		"cmd/n.go": "package main\n\nfunc unrelated() {}\n",
	}))
	wantSet(t, impacted(t, snap, sym("svc/b.go", "helper")), sym("svc/a.go", "Run"))
	wantSet(t, impacted(t, snap, sym("svc/a.go", "Run")), sym("cmd/m.go", "main"))
	// Union over several changed symbols; a changed symbol impacted by another one is kept.
	wantSet(t, impacted(t, snap, sym("svc/b.go", "helper"), sym("svc/a.go", "Run")),
		sym("svc/a.go", "Run"), sym("cmd/m.go", "main"))
}

func TestImpactedResolvesPendingUnresolvedSiblingName(t *testing.T) {
	// `Run` was written before `helper` existed: its stored edge is `#helper`.
	before := withRefs(t, ws(t, map[string]string{
		"svc/a.go": "package svc\n\nfunc Run() int { return helper() }\n",
		"oth/o.go": "package oth\n\nfunc X() int { return helper() }\n",
	}))
	if !hasEdge(before.Symbols[sym("svc/a.go", "Run")].Refs, e("#helper", Unresolved)) {
		t.Fatalf("expected #helper edge, got %v", before.Symbols[sym("svc/a.go", "Run")].Refs)
	}
	after := ws(t, map[string]string{"svc/b.go": "package svc\n\nfunc helper() int { return 1 }\n"})
	for id, sv := range after.Symbols {
		before.Symbols[id] = sv
	}
	for id, c := range after.Containers {
		before.Containers[id] = c
	}
	// Only the package sibling is impacted, not the same name in another package.
	wantSet(t, impacted(t, before, sym("svc/b.go", "helper")), sym("svc/a.go", "Run"))
}

func TestImpactedAmbiguousReceiverAndMissingQualifiedName(t *testing.T) {
	snap := withRefs(t, ws(t, map[string]string{
		"lib/lib.go": "package lib\n\ntype T struct{}\n\nfunc (T) Close() {}\n",
		"a/a.go":     "package a\n\nimport \"example.com/m/lib\"\n\nfunc F(x interface{ Close() }) { x.Close(); lib.Later() }\n",
		"b/b.go":     "package b\n\nfunc G(v any) { v.(interface{ Open() }).Open() }\n",
	}))
	// `x.Close()` resolves to an anonymous interface method (local) -> no edge; but the
	// pending `example.com/m/lib#Later` is reached when lib gains `Later`.
	later := ws(t, map[string]string{"lib/later.go": "package lib\n\nfunc Later() {}\n"})
	for id, sv := range later.Symbols {
		snap.Symbols[id] = sv
	}
	for id, c := range later.Containers {
		snap.Containers[id] = c
	}
	wantSet(t, impacted(t, snap, sym("lib/later.go", "Later")), sym("a/a.go", "F"))

	// `*.Open` (unknown receiver) is reached by any changed method named Open.
	open := ws(t, map[string]string{"lib/open.go": "package lib\n\nfunc (T) Open() {}\n"})
	for id, sv := range open.Symbols {
		snap.Symbols[id] = sv
	}
	for id, c := range open.Containers {
		snap.Containers[id] = c
	}
	snap.Symbols[sym("b/b.go", "G")] = func() SymbolVersion {
		sv := snap.Symbols[sym("b/b.go", "G")]
		sv.Refs = []DependencyEdge{e("*.Open", Unresolved)}
		return sv
	}()
	got := impacted(t, snap, sym("lib/open.go", "T.Open"))
	if !contains(got, sym("b/b.go", "G")) || !contains(got, sym("lib/lib.go", "T")) {
		t.Fatalf("want G (ambiguous receiver) and T (method set) in %v", got)
	}
}

func TestImpactedMethodChangeReachesReceiverTypeUsers(t *testing.T) {
	snap := withRefs(t, ws(t, map[string]string{
		"s/s.go":     "package s\n\ntype Square struct{}\n\nfunc (Square) Area() float64 { return 0 }\n",
		"s/iface.go": "package s\n\ntype Shape interface{ Area() float64 }\n\nvar _ Shape = Square{}\n",
	}))
	wantSet(t, impacted(t, snap, sym("s/s.go", "Square.Area")),
		sym("s/s.go", "Square"), sym("s/iface.go", "_"))
}

func TestImpactedInterfaceImplementorsAcrossPackages(t *testing.T) {
	snap := withRefs(t, ws(t, map[string]string{
		"shape/shape.go": "package shape\n\ntype Shape interface{ Area() float64 }\n",
		"sq/sq.go":       "package sq\n\nimport \"example.com/m/shape\"\n\ntype Square struct{}\n\nfunc (Square) Area() float64 { return 0 }\n\nfunc Use(s shape.Shape) {}\n",
		"tri/tri.go":     "package tri\n\nimport _ \"example.com/m/shape\"\n\ntype Tri struct{}\n\nfunc (*Tri) Area() float64 { return 0 }\n",
		"no/no.go":       "package no\n\ntype Blob struct{}\n\nfunc (Blob) Area() float64 { return 0 }\n",
	}))
	wantSet(t, impacted(t, snap, sym("shape/shape.go", "Shape")),
		sym("sq/sq.go", "Square"), sym("sq/sq.go", "Square.Area"), sym("sq/sq.go", "Use"),
		sym("tri/tri.go", "Tri"), sym("tri/tri.go", "Tri.Area"),
	)
}

func TestImpactedDeletedSymbolAndChildren(t *testing.T) {
	snap := withRefs(t, ws(t, map[string]string{
		"d/d.go": "package d\n\ntype Cfg struct{ N int }\n\nfunc gone() {}\n\nfunc F() { gone(); _ = Cfg{} }\n",
	}))
	parent := sym("d/d.go", "Cfg")
	child := "sym:d/d.go:Cfg.N"
	snap.Symbols[child] = SymbolVersion{SymbolID: child, Alive: true, Language: Language,
		DisplayName: "Cfg.N", ContainerID: "ctr:d/d.go", ParentID: &parent}
	wantSet(t, impacted(t, snap, parent), sym("d/d.go", "F"), child)

	sv := snap.Symbols[sym("d/d.go", "gone")]
	sv.Alive = false
	snap.Symbols[sv.SymbolID] = sv
	wantSet(t, ComputeImpacted([]string{sv.SymbolID}, snap), sym("d/d.go", "F"))
}

func contains(xs []string, x string) bool {
	for _, y := range xs {
		if y == x {
			return true
		}
	}
	return false
}

// ---------------------------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------------------------

func TestParseModulePath(t *testing.T) {
	for in, want := range map[string]string{
		"module example.com/m\n\ngo 1.22\n":            "example.com/m",
		"// c\nmodule \"example.com/q\" // trailing\n": "example.com/q",
		"go 1.22\nmodule\texample.com/t\n":             "example.com/t",
	} {
		got, err := ParseModulePath([]byte(in))
		if err != nil || got != want {
			t.Fatalf("ParseModulePath(%q) = %q, %v; want %q", in, got, err, want)
		}
	}
	if _, err := ParseModulePath([]byte("go 1.22\nmodulex foo\n")); err == nil {
		t.Fatal("missing module directive must error")
	}
}

func TestGuessPkgName(t *testing.T) {
	for in, want := range map[string]string{
		"fmt": "fmt", "net/http": "http", "gopkg.in/yaml.v3": "yaml",
		"github.com/mattn/go-sqlite3": "sqlite3", "github.com/x/y/v2": "y", "k8s.io/client-go": "client",
	} {
		if got := guessPkgName(in); got != want {
			t.Fatalf("guessPkgName(%q) = %q, want %q", in, got, want)
		}
	}
}

func TestSnapshotDecodesFromWireJSON(t *testing.T) {
	wire := `{"snapshot_id":"s","symbols":{"x":{"symbol_id":"x","alive":true,"language":"go",
	"kind":"function","display_name":"F","namespace":"value","container_id":"c","parent_id":null,
	"visibility":"public","body":"func F() { g() }","doc":"","contract":{},"refs":[{"to":"#g","kind":"Unresolved"}],
	"order_rank":0,"body_hash":"","version_hash":""}},
	"containers":{"c":{"container_id":"c","language":"go","kind":"file","path_meta":"p/f.go",
	"members":["x"],"dep_order":[],"external_imports":["package p"],"ordering_sensitive":false,"order_ver":0,"container_hash":""}}}`
	var snap Snapshot
	if err := json.Unmarshal([]byte(wire), &snap); err != nil {
		t.Fatal(err)
	}
	got, err := NewResolver(&snap, Config{}).Analyze("x")
	if err != nil {
		t.Fatal(err)
	}
	wantEdges(t, got, e("#g", Unresolved))
	out, _ := json.Marshal(got)
	if !strings.Contains(string(out), `{"to":"#g","kind":"Unresolved"}`) {
		t.Fatalf("wire encoding: %s", out)
	}
}
