package rename

import (
	"errors"
	"go/parser"
	"go/token"
	"strings"
	"testing"
)

func mustRename(t *testing.T, body, old, new string, opts Options) Result {
	t.Helper()
	r, err := RenameSymbolBody(body, old, new, opts)
	if err != nil {
		t.Fatalf("RenameSymbolBody: %v\n%s", err, body)
	}
	return r
}

func check(t *testing.T, got Result, want string, n int) {
	t.Helper()
	if got.Body != want {
		t.Fatalf("body mismatch (mode %s)\n--- got\n%s\n--- want\n%s", got.Mode, got.Body, want)
	}
	if got.Replacements != n {
		t.Fatalf("replacements = %d, want %d (mode %s)", got.Replacements, n, got.Mode)
	}
}

func TestDefinitionLeavesStringsCommentsTagsAndDirectives(t *testing.T) {
	body := "// Load loads. See Load in the docs.\n" +
		"//go:noinline\n" +
		"func Load(path string) (*Config, error) {\n" +
		"\ts := \"Load\" + `Load raw` + string('L') /* Load */\n" +
		"\t_ = s\n" +
		"\treturn Load(path) // recursive Load\n" +
		"}"
	want := strings.Replace(body, "func Load(", "func Read(", 1)
	want = strings.Replace(want, "return Load(path)", "return Read(path)", 1)
	got := mustRename(t, body, "Load", "Read", Options{IsDefinition: true})
	check(t, got, want, 2)
	if got.Mode != ModeDecl {
		t.Fatalf("mode = %s", got.Mode)
	}
}

func TestStructTagsAndFieldNamesAreUntouched(t *testing.T) {
	body := "type Config struct {\n" +
		"\tName  string `json:\"Name\" yaml:\"Name\"`\n" +
		"\tInner Name\n" +
		"\tName2 []Name\n" +
		"}"
	// Renaming the package-level type `Name`: field `Name` and the tags stay; type uses change.
	want := "type Config struct {\n" +
		"\tName  string `json:\"Name\" yaml:\"Name\"`\n" +
		"\tInner Label\n" +
		"\tName2 []Label\n" +
		"}"
	check(t, mustRename(t, body, "Name", "Label", Options{}), want, 2)
}

func TestShadowedLocalsAreUntouched(t *testing.T) {
	body := "func use(n int) int {\n" +
		"\ttotal := helper(n)\n" +
		"\tif helper := 3; helper > 0 {\n" +
		"\t\ttotal += helper\n" +
		"\t}\n" +
		"\tfor _, helper := range []int{1} {\n" +
		"\t\ttotal += helper\n" +
		"\t}\n" +
		"\tf := func(helper int) int { return helper }\n" +
		"\thelper:\n" +
		"\tfor {\n" +
		"\t\tbreak helper\n" +
		"\t}\n" +
		"\treturn total + f(helper(1))\n" +
		"}"
	want := strings.Replace(body, "total := helper(n)", "total := assist(n)", 1)
	want = strings.Replace(want, "f(helper(1))", "f(assist(1))", 1)
	check(t, mustRename(t, body, "helper", "assist", Options{}), want, 2)
}

func TestSelfShadowingShortVarDecl(t *testing.T) {
	body := "func run() {\n\tcfg := cfg()\n\t_ = cfg\n}"
	want := "func run() {\n\tcfg := load()\n\t_ = cfg\n}"
	check(t, mustRename(t, body, "cfg", "load", Options{}), want, 1)
}

func TestReceiverParamsResultsAndTypeParamsShadow(t *testing.T) {
	body := "func (Item *Box) Get(Item2 Item) (Item3 Item) {\n\treturn Item.v\n}"
	// Receiver and parameter scopes start at the body: the signature's TYPE `Item` is the
	// package-level type, the body's `Item.v` is the receiver variable.
	check(t, mustRename(t, body, "Item", "Elem", Options{}),
		"func (Item *Box) Get(Item2 Elem) (Item3 Elem) {\n\treturn Item.v\n}", 2)
	gen := "func Map[T any](xs []T, f func(T) T) []T {\n\tvar T2 T\n\t_ = T2\n\treturn xs\n}"
	check(t, mustRename(t, gen, "T", "U", Options{}), gen, 0)
}

func TestSelectorsAndQualifiers(t *testing.T) {
	body := "func call(s *Server) {\n" +
		"\ts.Open()\n" +
		"\tstore.Open()\n" +
		"\tOpen()\n" +
		"\tother.Open()\n" +
		"}"
	// Package-level rename without qualifiers: only the bare call.
	want := strings.Replace(body, "\tOpen()", "\tStart()", 1)
	check(t, mustRename(t, body, "Open", "Start", Options{}), want, 1)
	// Cross-package rename through the `store` import.
	want2 := strings.Replace(body, "store.Open()", "store.Start()", 1)
	want2 = strings.Replace(want2, "\tOpen()", "\tStart()", 1)
	check(t, mustRename(t, body, "Open", "Start", Options{Qualifiers: []string{"store"}}), want2, 2)
	// A local variable named like the qualifier shadows the package.
	shadow := "func call() {\n\tstore := x()\n\tstore.Open()\n}"
	check(t, mustRename(t, shadow, "Open", "Start", Options{Qualifiers: []string{"store"}}), shadow, 0)
}

func TestMemberRename(t *testing.T) {
	def := "// Close closes; Close is idempotent.\nfunc (s *Server) Close() error {\n\treturn s.conn.Close()\n}"
	want := "// Close closes; Close is idempotent.\nfunc (s *Server) Shutdown() error {\n\treturn s.conn.Shutdown()\n}"
	check(t, mustRename(t, def, "Close", "Shutdown", Options{Member: true, IsDefinition: true}), want, 2)

	caller := "func stop(srv *Server, Close bool) {\n\tif Close {\n\t\tsrv.Close()\n\t}\n\t_ = Server{Close: 1}\n\t_ = map[string]int{\"Close\": 1}\n}"
	wantCaller := strings.Replace(caller, "srv.Close()", "srv.Shutdown()", 1)
	wantCaller = strings.Replace(wantCaller, "Server{Close: 1}", "Server{Shutdown: 1}", 1)
	check(t, mustRename(t, caller, "Close", "Shutdown", Options{Member: true}), wantCaller, 2)

	field := "type Server struct {\n\tAddr string `json:\"Addr\"`\n}"
	check(t, mustRename(t, field, "Addr", "Address", Options{Member: true, IsDefinition: true}),
		"type Server struct {\n\tAddress string `json:\"Addr\"`\n}", 1)
}

func TestCompositeLiteralKeys(t *testing.T) {
	body := "var table = map[Kind]int{Alpha: 1}\nvar arr = [...]string{Alpha: \"a\"}\nvar s = T{Alpha: Alpha}"
	want := "var table = map[Kind]int{Beta: 1}\nvar arr = [...]string{Beta: \"a\"}\nvar s = T{Alpha: Beta}"
	check(t, mustRename(t, body, "Alpha", "Beta", Options{}), want, 3)
}

func TestEmbedDirectiveVar(t *testing.T) {
	body := "//go:embed assets/*\nvar assets embed.FS"
	want := "//go:embed assets/*\nvar files embed.FS"
	check(t, mustRename(t, body, "assets", "files", Options{IsDefinition: true}), want, 1)
}

func TestGroupedDeclAndGenerics(t *testing.T) {
	body := "const (\n\tModeA Mode = iota // ModeA\n\tModeB\n)"
	want := "const (\n\tModeA Kind = iota // ModeA\n\tModeB\n)"
	check(t, mustRename(t, body, "Mode", "Kind", Options{}), want, 1)
	gen := "type List[T any] struct{ next *List[T] }\nfunc (l *List[T]) Len() int { return 0 }"
	wantGen := "type Seq[T any] struct{ next *Seq[T] }\nfunc (l *Seq[T]) Len() int { return 0 }"
	check(t, mustRename(t, gen, "List", "Seq", Options{IsDefinition: true}), wantGen, 3)
}

func TestCaptureIsRejected(t *testing.T) {
	body := "func f() {\n\tbar := 1\n\t_ = bar\n\tfoo()\n}"
	_, err := RenameSymbolBody(body, "foo", "bar", Options{})
	if !errors.Is(err, ErrCapture) {
		t.Fatalf("want ErrCapture, got %v", err)
	}
	// A parameter named newName does not capture a reference in the signature's types.
	check(t, mustRename(t, "func f(bar foo) { _ = bar }", "foo", "bar", Options{}),
		"func f(bar bar) { _ = bar }", 1)
	if _, err := RenameSymbolBody("func f(bar int) { foo() }", "foo", "bar", Options{}); !errors.Is(err, ErrCapture) {
		t.Fatalf("param capture not detected: %v", err)
	}
	// The same local in a sibling scope that does not enclose the reference is fine.
	ok := "func f() {\n\t{\n\t\tbar := 1\n\t\t_ = bar\n\t}\n\tfoo()\n}"
	check(t, mustRename(t, ok, "foo", "bar", Options{}),
		"func f() {\n\t{\n\t\tbar := 1\n\t\t_ = bar\n\t}\n\tbar()\n}", 1)
}

func TestStatementBodyAndTokenFallback(t *testing.T) {
	stmts := "x := old()\nfmt.Println(\"old\", x.old)"
	got := mustRename(t, stmts, "old", "fresh", Options{})
	check(t, got, "x := fresh()\nfmt.Println(\"old\", x.old)", 1)
	if got.Mode != ModeStmts {
		t.Fatalf("mode = %s", got.Mode)
	}
	broken := "func f( {\n\told() // old\n\ts := `old` + p.old\n"
	got = mustRename(t, broken, "old", "fresh", Options{})
	check(t, got, "func f( {\n\tfresh() // old\n\ts := `old` + p.old\n", 1)
	if got.Mode != ModeTokens {
		t.Fatalf("mode = %s", got.Mode)
	}
	got = mustRename(t, broken, "old", "fresh", Options{Qualifiers: []string{"p"}})
	check(t, got, "func f( {\n\tfresh() // old\n\ts := `old` + p.fresh\n", 2)
}

func TestInvalidNamesAndNoop(t *testing.T) {
	for _, bad := range []string{"", "1x", "func", "_", "a-b"} {
		if _, err := RenameSymbolBody("var a = 1", "a", bad, Options{}); err == nil {
			t.Fatalf("new name %q accepted", bad)
		}
	}
	check(t, mustRename(t, "var a = 1", "a", "a", Options{}), "var a = 1", 0)
	check(t, mustRename(t, "var a = 1", "zz", "yy", Options{}), "var a = 1", 0)
	check(t, mustRename(t, "var ab = a", "a", "b", Options{}), "var ab = b", 1)
}

func TestUnicodeOffsets(t *testing.T) {
	body := "// héllo wörld\nfunc f() string {\n\treturn \"ü\" + g()\n}"
	check(t, mustRename(t, body, "g", "ğ", Options{}), "// héllo wörld\nfunc f() string {\n\treturn \"ü\" + ğ()\n}", 1)
}

// The rewritten body of every successful AST-mode rename still parses.
func TestRenamedBodiesParse(t *testing.T) {
	bodies := []string{
		"func a() { b(); var c = b; _ = c }",
		"type T struct{ b int }\nfunc (t T) M() int { return t.b + b }",
		"var x = func(b int) int { return b }(b)",
	}
	for _, body := range bodies {
		got := mustRename(t, body, "b", "renamed", Options{})
		if _, err := parser.ParseFile(token.NewFileSet(), "", "package p\n"+got.Body, 0); err != nil {
			t.Fatalf("%v\n%s", err, got.Body)
		}
	}
}
