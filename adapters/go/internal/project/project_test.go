package project

import (
	"errors"
	"fmt"
	"go/ast"
	"go/format"
	"go/parser"
	"go/token"
	"math/rand"
	"strings"
	"testing"
)

// split is a test-only splitter with the `extract` package's chunking: floating header comment
// groups, the package clause with its doc, import decls, then top-level decls with their leading
// comments and same-line trailing comments; separators are the exact text between chunks.
func split(t *testing.T, path, src string) (Container, []Member) {
	t.Helper()
	fset := token.NewFileSet()
	f, err := parser.ParseFile(fset, path, src, parser.ParseComments)
	if err != nil {
		t.Fatalf("parse: %v", err)
	}
	tf := fset.File(f.Pos())
	off := func(p token.Pos) int { return tf.Offset(p) }
	lineEnd := func(p token.Pos) int {
		e := off(p)
		nl := strings.IndexByte(src[e:], '\n')
		if nl < 0 {
			return len(src)
		}
		rest := strings.TrimSpace(src[e : e+nl])
		if rest == "" || strings.HasPrefix(rest, "//") || strings.HasPrefix(rest, "/*") {
			return e + nl
		}
		return e
	}
	c := Container{ContainerID: "ctr", Path: path}
	prevEnd := 0
	add := func(start, end int) {
		c.ExternalImports = append(c.ExternalImports, src[start:end])
		c.HeaderSeparators = append(c.HeaderSeparators, src[prevEnd:start])
		prevEnd = end
	}
	pkgStart := off(f.Package)
	if f.Doc != nil {
		pkgStart = off(f.Doc.Pos())
	}
	for _, cg := range f.Comments {
		if off(cg.End()) <= pkgStart && cg != f.Doc {
			add(off(cg.Pos()), off(cg.End()))
		}
	}
	add(pkgStart, lineEnd(f.Name.End()))
	leadStart := func(declStart int) int {
		for _, cg := range f.Comments {
			if o := off(cg.Pos()); o >= prevEnd && o < declStart {
				return o
			}
		}
		return declStart
	}
	var ms []Member
	for i, d := range f.Decls {
		start := leadStart(off(d.Pos()))
		end := lineEnd(d.End())
		if gd, ok := d.(*ast.GenDecl); ok && gd.Tok == token.IMPORT {
			add(start, end)
			continue
		}
		lead := src[prevEnd:start]
		ms = append(ms, Member{
			SymbolID:  fmt.Sprintf("sym_%02d", i),
			Body:      src[start:end],
			OrderRank: uint64(len(ms)),
			Leading:   &lead,
		})
		prevEnd = end
	}
	c.Trailer = src[prevEnd:]
	return c, ms
}

func bare(c Container, ms []Member) (Container, []Member) {
	c.HeaderSeparators, c.Trailer = nil, ""
	out := make([]Member, len(ms))
	for i, m := range ms {
		m.Leading = nil
		out[i] = m
	}
	return c, out
}

func project(t *testing.T, c Container, ms []Member, opts Options) *Projection {
	t.Helper()
	p, err := ProjectContainer(c, ms, opts)
	if err != nil {
		t.Fatalf("ProjectContainer: %v", err)
	}
	checkMap(t, p, ms, opts.Normalize)
	return p
}

// checkMap verifies the SymbolMap invariants: contiguous full coverage, exact bodies, whitespace
// separators, and exact 1-based lines.
func checkMap(t *testing.T, p *Projection, ms []Member, normalized bool) {
	t.Helper()
	bodies := map[string]string{}
	for _, m := range ms {
		bodies[m.SymbolID] = m.Body
	}
	at := 0
	for _, e := range p.Map {
		if e.StartByte != at || e.BodyEnd < e.StartByte || e.EndByte < e.BodyEnd {
			t.Fatalf("non-contiguous span %+v at %d", e, at)
		}
		at = e.EndByte
		if strings.Trim(p.Text[e.BodyEnd:e.EndByte], " \t\r\n") != "" && e.EndByte != len(p.Text) {
			t.Fatalf("separator is not whitespace: %q", p.Text[e.BodyEnd:e.EndByte])
		}
		if wantLine := 1 + strings.Count(p.Text[:e.StartByte], "\n"); e.StartLine != wantLine {
			t.Fatalf("StartLine %d, want %d", e.StartLine, wantLine)
		}
		if e.BodyEnd > e.StartByte {
			if want := 1 + strings.Count(p.Text[:e.BodyEnd-1], "\n"); e.EndLine != want {
				t.Fatalf("EndLine %d, want %d", e.EndLine, want)
			}
		}
		if e.SymbolID == nil {
			if e.LineOffset != 0 {
				t.Fatalf("header span with line_offset %d", e.LineOffset)
			}
			continue
		}
		if e.LineOffset != 1 {
			t.Fatalf("symbol span with line_offset %d", e.LineOffset)
		}
		if !normalized && p.Text[e.StartByte:e.BodyEnd] != bodies[*e.SymbolID] {
			t.Fatalf("span of %s = %q, want body %q", *e.SymbolID, p.Text[e.StartByte:e.BodyEnd], bodies[*e.SymbolID])
		}
	}
	if at != len(p.Text) {
		t.Fatalf("map covers %d of %d bytes", at, len(p.Text))
	}
}

func gofmtStable(t *testing.T, text string) {
	t.Helper()
	out, err := format.Source([]byte(text))
	if err != nil {
		t.Fatalf("projection does not parse: %v\n%s", err, text)
	}
	if string(out) != text {
		t.Fatalf("projection is not gofmt-stable\n--- got\n%s\n--- gofmt\n%s", text, out)
	}
}

const rich = `// Copyright 2026 The SACE Authors.
// SPDX-License-Identifier: Apache-2.0

//go:build linux && !race
// +build linux,!race

// Package store persists things.
//
// It keeps "strings" and ` + "`raw`" + ` text intact.
package store // trailing package comment

// #include <stdlib.h>
import "C"

import (
	"embed"
	"fmt" // formatting

	"example.com/x/y"
)

import "os"

//go:embed assets/*
var assets embed.FS

const A = 1
const B = 2

// Section header: floating comment.

// Store is a store.
type Store struct {
	Name string ` + "`json:\"name\" yaml:\"Name\"`" + `
	path string
}

//go:generate stringer -type=Mode
type Mode int

const (
	ModeA Mode = iota
	ModeB
)

// Open opens.
//
//go:noinline
func Open(path string) (*Store, error) {
	_ = fmt.Sprint(os.Args, y.Z, C.free)
	return &Store{path: path}, nil
}

func (s *Store) Path() string { return s.path } // accessor
func (s *Store) Name2() string {
	return s.Name
}

var x, z = 1, 2

// trailing file comment
`

func TestRoundTripIsByteExact(t *testing.T) {
	gofmtStable(t, rich)
	c, ms := split(t, "store/store_linux.go", rich)
	p := project(t, c, ms, Options{})
	if p.Text != rich {
		t.Fatalf("round trip differs\n--- got\n%s\n--- want\n%s", p.Text, rich)
	}
	if p.Path != "store/store_linux.go" {
		t.Fatalf("path %q", p.Path)
	}
	// Directives are kept with their declarations.
	for _, m := range ms {
		if strings.Contains(m.Body, "var assets") && !strings.HasPrefix(m.Body, "//go:embed assets/*\n") {
			t.Fatalf("embed directive detached: %q", m.Body)
		}
	}
	// Shuffled input order projects identically (deterministic sort by rank, id).
	r := rand.New(rand.NewSource(1))
	shuffled := append([]Member(nil), ms...)
	r.Shuffle(len(shuffled), func(i, j int) { shuffled[i], shuffled[j] = shuffled[j], shuffled[i] })
	if q := project(t, c, shuffled, Options{}); q.Text != p.Text {
		t.Fatal("projection depends on input order")
	}
}

func TestRuleSeparatorsAreGofmtStable(t *testing.T) {
	c, ms := split(t, "store.go", rich)
	bc, bms := bare(c, ms)
	p := project(t, bc, bms, Options{})
	gofmtStable(t, p.Text)
	for _, want := range []string{
		"//go:build linux && !race\n// +build linux,!race\n\n// Package store",
		"const A = 1\nconst B = 2\n",
		"//go:embed assets/*\nvar assets embed.FS\n",
		"package store // trailing package comment\n\n// #include <stdlib.h>\nimport \"C\"\n\nimport (",
	} {
		if !strings.Contains(p.Text, want) {
			t.Fatalf("missing %q in\n%s", want, p.Text)
		}
	}
	// Re-splitting the rule-based projection is a fixed point.
	c2, ms2 := split(t, "store.go", p.Text)
	if q := project(t, c2, ms2, Options{}); q.Text != p.Text {
		t.Fatal("not a fixed point")
	}
	if len(ms2) != len(ms) || len(c2.ExternalImports) != len(c.ExternalImports) {
		t.Fatalf("re-split changed shape: %d/%d members, %d/%d header chunks",
			len(ms2), len(ms), len(c2.ExternalImports), len(c.ExternalImports))
	}
}

const canonical = `//go:build ignore

// Package demo is canonical.
package demo

import "fmt"

const one = 1
const two = 2

var v = one + two

func main() {
	fmt.Println(v)
}

func helper() {}
func other()  {}
`

func TestCanonicalFileRoundTripsWithoutRecordedSeparators(t *testing.T) {
	gofmtStable(t, canonical)
	c, ms := bare(split(t, "demo.go", canonical))
	p := project(t, c, ms, Options{})
	// `func other()  {}` alignment is gofmt's: single-line funcs stay adjacent.
	if p.Text != canonical {
		t.Fatalf("\n--- got\n%s\n--- want\n%s", p.Text, canonical)
	}
}

func TestEditsKeepAValidLayout(t *testing.T) {
	c, ms := split(t, "store.go", rich)
	// Reorder: move the last member first. Its recorded Leading no longer applies verbatim, but
	// every separator stays whitespace with a newline, and the file stays valid Go.
	ms[len(ms)-1].OrderRank = 0
	for i := 0; i < len(ms)-1; i++ {
		ms[i].OrderRank = uint64(i + 1)
	}
	p := project(t, c, ms, Options{})
	if _, err := parser.ParseFile(token.NewFileSet(), "", p.Text, parser.ParseComments); err != nil {
		t.Fatalf("%v\n%s", err, p.Text)
	}
	// Delete a member and add one with a fresh rank: rule separators, still gofmt-stable.
	bc, bms := bare(c, ms)
	bms = append(bms[:3], bms[4:]...)
	bms = append(bms, Member{SymbolID: "sym_new", Body: "func Added() {}", OrderRank: 99})
	gofmtStable(t, project(t, bc, bms, Options{}).Text)
	// An import appended to the END of the list by update_container_imports and a license
	// comment appended after it are both projected where Go requires them.
	bc.ExternalImports = append(append([]string(nil), bc.ExternalImports...), `import "strings"`, "// Late license.")
	p = project(t, bc, bms, Options{})
	gofmtStable(t, p.Text)
	if strings.Index(p.Text, "// Late license.") > strings.Index(p.Text, "package store") {
		t.Fatalf("preamble projected after package clause\n%s", p.Text)
	}
	if strings.Index(p.Text, `import "strings"`) > strings.Index(p.Text, "var assets") {
		t.Fatalf("import projected after members\n%s", p.Text)
	}
	// Recorded separators are ignored once entries are reordered: still gofmt-stable.
	c.ExternalImports = append(append([]string(nil), c.ExternalImports...), "// Late license.")
	c.HeaderSeparators = append(append([]string(nil), c.HeaderSeparators...), "\n\n")
	gofmtStable(t, project(t, c, bms, Options{}).Text)
}

func TestHeaderOnlyAndPackageFallback(t *testing.T) {
	p := project(t, Container{Path: "doc.go", ExternalImports: []string{"// Package d docs.\npackage d"}}, nil, Options{})
	if p.Text != "// Package d docs.\npackage d\n" {
		t.Fatalf("%q", p.Text)
	}
	p = project(t, Container{Path: "a.go", Package: "a"}, []Member{{SymbolID: "s", Body: "func F() {}"}}, Options{})
	if p.Text != "package a\n\nfunc F() {}\n" {
		t.Fatalf("%q", p.Text)
	}
	gofmtStable(t, p.Text)
	if _, err := ProjectContainer(Container{Path: "a.go"}, nil, Options{}); !errors.Is(err, ErrNoPackage) {
		t.Fatalf("want ErrNoPackage, got %v", err)
	}
}

func TestErrors(t *testing.T) {
	c := Container{ExternalImports: []string{"package a"}}
	if _, err := ProjectContainer(c, []Member{{SymbolID: "x", Body: "var a int"}, {SymbolID: "x", Body: "var b int"}}, Options{}); err == nil {
		t.Fatal("duplicate member accepted")
	}
	c.ExternalImports = append(c.ExternalImports, "func oops() {}")
	if _, err := ProjectContainer(c, nil, Options{}); err == nil {
		t.Fatal("non-header entry accepted")
	}
	c.ExternalImports = []string{"package a", "package b"}
	if _, err := ProjectContainer(c, nil, Options{}); err == nil {
		t.Fatal("two package clauses accepted")
	}
}

func TestLocate(t *testing.T) {
	c, ms := split(t, "store.go", rich)
	p := project(t, c, ms, Options{})
	lines := strings.Split(p.Text, "\n")
	for i, l := range lines {
		if strings.HasPrefix(l, "func Open(") {
			id, within, ok := p.Locate(i + 1)
			span, _ := p.SpanOf(id)
			body := p.Text[span.StartByte:span.BodyEnd]
			if !ok || strings.Split(body, "\n")[within-1] != l {
				t.Fatalf("Locate(%d) = %s:%d, %v", i+1, id, within, ok)
			}
			if within != 4 { // "// Open opens.", "//", "//go:noinline", "func Open("
				t.Fatalf("line within symbol = %d", within)
			}
		}
	}
	if _, _, ok := p.Locate(1); ok {
		t.Fatal("license line attributed to a symbol")
	}
}

func TestNormalize(t *testing.T) {
	c := Container{
		Path: "n.go",
		ExternalImports: []string{
			"// +build linux",
			"package n",
			"import   \"fmt\"",
		},
	}
	ms := []Member{
		{SymbolID: "a", OrderRank: 0, Body: "//go:embed x.txt\nvar   data string"},
		{SymbolID: "b", OrderRank: 1, Body: "func  F( )  {fmt.Println( data )}"},
		{SymbolID: "c", OrderRank: 2, Body: "func broken( {"}, // does not parse: kept verbatim
	}
	p := project(t, c, ms[:2], Options{Normalize: true})
	if !p.Formatted {
		t.Fatalf("not formatted:\n%s", p.Text)
	}
	gofmtStable(t, p.Text)
	for _, want := range []string{"//go:build linux\n// +build linux\n", "//go:embed x.txt\nvar data string", "func F() { fmt.Println(data) }"} {
		if !strings.Contains(p.Text, want) {
			t.Fatalf("missing %q in\n%s", want, p.Text)
		}
	}
	span, _ := p.SpanOf("b")
	if got := p.Text[span.StartByte:span.BodyEnd]; got != "func F() { fmt.Println(data) }" {
		t.Fatalf("normalized span %q", got)
	}
	p = project(t, c, ms, Options{Normalize: true})
	if p.Formatted || !strings.Contains(p.Text, "func broken( {") {
		t.Fatalf("broken body:\n%s", p.Text)
	}
	// Normalizing an already gofmt-clean file changes nothing.
	rc, rms := split(t, "store.go", rich)
	if q := project(t, rc, rms, Options{Normalize: true}); q.Text != rich || !q.Formatted {
		t.Fatalf("normalize changed a clean file\n%s", q.Text)
	}
}

func TestClassifyAndDirectives(t *testing.T) {
	for entry, want := range map[string]string{
		"// license":                      ClassPreamble,
		"/* block */":                     ClassPreamble,
		"//go:build x":                    ClassPreamble,
		"// Package p.\npackage p":        ClassPackage,
		"package p // c":                  ClassPackage,
		"import \"fmt\"":                  ClassImport,
		"import (\n\t\"a\"\n)":            ClassImport,
		"// #include <x.h>\nimport \"C\"": ClassImport,
	} {
		if got, err := ClassifyEntry(entry); err != nil || got != want {
			t.Errorf("ClassifyEntry(%q) = %q, %v; want %q", entry, got, err, want)
		}
	}
	for _, bad := range []string{"var x int", "packages p", "importer"} {
		if _, err := ClassifyEntry(bad); err == nil {
			t.Errorf("ClassifyEntry(%q) accepted", bad)
		}
	}
	for c, want := range map[string]bool{
		"//go:embed a": true, "//go:generate x": true, "// +build linux": true, "//line a.go:1": true,
		"//export F": true, "//nolint:all": true, "// go:embed a": false, "// plain": false, "//TODO: x": false,
	} {
		if IsDirective(c) != want {
			t.Errorf("IsDirective(%q) != %v", c, want)
		}
	}
}
