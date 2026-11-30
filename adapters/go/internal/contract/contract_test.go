package contract

import (
	"encoding/json"
	"strings"
	"testing"
)

func mustSurface(t *testing.T, src string) string {
	t.Helper()
	s, err := SurfaceOf(src)
	if err != nil {
		t.Fatalf("SurfaceOf(%q): %v", src, err)
	}
	return s
}

func TestSurfaces(t *testing.T) {
	cases := []struct{ name, src, want string }{
		{"func", "func Add(a, b int) int { return a + b }", "func Add(int, int) int"},
		{"func no results", "func Log(msg string, args ...any) {}", "func Log(string, ...any)"},
		{"func multi results", "func Div(a, b float64) (q float64, err error) { return }", "func Div(float64, float64) (float64, error)"},
		{"generic func", "func Map[T, U any](xs []T, f func(T) U) []U { return nil }", "func Map[τ0 any, τ1 any]([]τ0, func(τ0) τ1) []τ1"},
		{"constraint union sorted", "func Sum[N ~int | ~float64 | ~int8](xs ...N) N { var s N; return s }", "func Sum[τ0 ~float64 | ~int | ~int8](...τ0) τ0"},
		{"pointer method", "func (s *Server) Serve(ctx context.Context) error { return nil }", "func (*Server) Serve(context.Context) error"},
		{"value method", "func (p Point) Len() float64 { return 0 }", "func (Point) Len() float64"},
		{"generic receiver", "func (l *List[E]) Push(v E) { }", "func (*List[τ0]) Push(τ0)"},
		{"generic receiver 2", "func (m Map[K, V]) Get(k K) (V, bool) { var v V; return v, false }", "func (Map[τ0, τ1]) Get(τ0) (τ1, bool)"},
		{"aliases", "func B(b []byte, r rune, e interface{}) {}", "func B([]uint8, int32, any)"},
		{"chans", "func C(a chan<- int, b <-chan int, c chan (<-chan int)) {}", "func C(chan<- int, <-chan int, chan (<-chan int))"},
		{"struct", "type S struct {\n\tA, B int `json:\"a\"`\n\tc string\n\t*Embedded\n\tio.Reader\n}",
			"type S struct {\n\tA int `json:\"a\"`\n\tB int `json:\"a\"`\n\tc string\n\t*Embedded\n\tio.Reader\n}"},
		{"struct tag requote", "type S struct { A int \"json:\\\"a\\\"\" }", "type S struct {\n\tA int `json:\"a\"`\n}"},
		{"empty struct", "type E struct{}", "type E struct{}"},
		{"generic struct", "type Pair[K comparable, V any] struct { Key K; Val V }", "type Pair[τ0 comparable, τ1 any] struct {\n\tKey τ0\n\tVal τ1\n}"},
		{"nested struct inline", "type S struct { Inner struct { X int; y []string } }", "type S struct {\n\tInner struct{ X int; y []string }\n}"},
		{"interface sorted", "type I interface {\n\tWrite(p []byte) (n int, err error)\n\tio.Closer\n\tFlush() error\n}",
			"type I interface {\n\tFlush() error\n\tWrite([]uint8) (int, error)\n\tio.Closer\n}"},
		{"constraint iface", "type Number interface { ~int64 | ~int }", "type Number interface {\n\t~int | ~int64\n}"},
		{"empty iface", "type Any interface{}", "type Any interface{}"},
		{"defined", "type ID int64", "type ID int64"},
		{"alias", "type Ctx = context.Context", "type Ctx = context.Context"},
		{"func type", "type Handler func(w http.ResponseWriter, r *http.Request)", "type Handler func(http.ResponseWriter, *http.Request)"},
		{"array len folded", "type Buf [2 * 8]byte", "type Buf [16]uint8"},
		{"typed const", "const Max int = 1 << 10", "const Max int = 1024"},
		{"untyped const", "const Pi = 3.14", "const Pi untyped float = 157/50"},
		{"untyped string", `const Name = "sa" + "ce"`, `const Name untyped string = "sace"`},
		{"untyped rune", "const R = 'a'", "const R untyped rune = 97"},
		{"int division", "const H = 7 / 2", "const H untyped int = 3"},
		{"unfoldable const", "const D = time.Second * 2", "const D = time.Second * 2"},
		{"typed var", "var ErrX error = errors.New(\"x\")", "var ErrX error"},
		{"inferred var lit", "var n = 42", "var n int"},
		{"inferred var composite", "var m = map[string]int{\"a\": 1}", "var m map[string]int"},
		{"inferred var ptr", "var c = &Config{Port: 80}", "var c *Config"},
		{"inferred var funclit", "var h = func(x int) error { return nil }", "var h func(int) error"},
		{"inferred var array", "var a = [...]string{\"x\", \"y\"}", "var a [2]string"},
		{"inferred var make", "var ch = make(chan int, 4)", "var ch chan int"},
		{"inferred var conv", "var b = []byte(\"x\")", "var b []uint8"},
		{"opaque var", "var r = strings.NewReplacer(\"a\", \"b\")", `var r = strings.NewReplacer("a", "b")`},
		{"multi-result var", "var a, b = f()", "var a = f() /* result 0 */\n\nvar b = f() /* result 1 */"},
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			if got := mustSurface(t, c.src); got != c.want {
				t.Errorf("surface of %q\n got: %q\nwant: %q", c.src, got, c.want)
			}
		})
	}
}

func TestIotaGroup(t *testing.T) {
	src := `const (
	A Kind = iota
	B
	_
	D
	E = "e"
	F
	G, H = iota * 10, 1 << iota
	I, J
)`
	f, err := ParseDecls(src)
	if err != nil {
		t.Fatal(err)
	}
	got := map[string]string{}
	for _, s := range FileSymbols(f) {
		if s.Kind != KindConst {
			t.Errorf("%s: kind %q", s.Name, s.Kind)
		}
		got[s.Name] = s.Surface
	}
	want := map[string]string{
		"A": "const A Kind = 0",
		"B": "const B Kind = 1",
		"D": "const D Kind = 3",
		"E": `const E untyped string = "e"`,
		"F": `const F untyped string = "e"`,
		"G": "const G untyped int = 60",
		"H": "const H untyped int = 64",
		"I": "const I untyped int = 70",
		"J": "const J untyped int = 128",
	}
	if len(got) != len(want) {
		t.Fatalf("got %d symbols %v, want %d", len(got), got, len(want))
	}
	for k, w := range want {
		if got[k] != w {
			t.Errorf("%s: got %q want %q", k, got[k], w)
		}
	}
	// Implicit iota and an explicit literal are the same contract.
	if mustSurface(t, "const B Kind = 1") != got["B"] {
		t.Errorf("explicit literal differs from iota-derived contract")
	}
}

func TestUnfoldableIotaNoted(t *testing.T) {
	f, err := ParseDecls("const (\n\tA = Kind(iota)\n\tB\n)")
	if err != nil {
		t.Fatal(err)
	}
	syms := FileSymbols(f)
	if len(syms) != 2 || syms[1].Surface != "const B = Kind(iota) /* iota=1 */" {
		t.Fatalf("got %+v", syms)
	}
}

func TestSymbolNamesAndKinds(t *testing.T) {
	f, err := ParseDecls(`
import "fmt"
func F() {}
func (s *S[T]) M() {}
func _() {}
type (
	S[T any] struct{}
	_ int
)
var _ fmt.Stringer = (*S[int])(nil)
var V int
`)
	if err != nil {
		t.Fatal(err)
	}
	var got []string
	for _, s := range FileSymbols(f) {
		got = append(got, s.Kind+":"+s.Name)
	}
	want := "func:F method:S.M type:S var:V"
	if strings.Join(got, " ") != want {
		t.Errorf("got %v want %s", got, want)
	}
}

// Body-only and naming-only edits must keep the contract byte-identical.
func TestBodyOnlyEditsKeepSurface(t *testing.T) {
	pairs := [][2]string{
		{"func F(a int) int { return a }", "// Doc changed.\nfunc F(x int) int {\n\tif x > 0 {\n\t\treturn x * 2\n\t}\n\treturn 0\n}"},
		{"func (s *S) M(ctx context.Context) (n int, err error) { return }", "func (srv *S) M(c context.Context) (int, error) { return 1, nil }"},
		{"func G[T any](v T) T { return v }", "func G[Elem any](value Elem) Elem { var z Elem; _ = z; return value }"},
		{"func (l *List[T]) Len() int { return 0 }", "func (lst *List[E]) Len() int { return len(lst.items) }"},
		{"func H(a, b string) {}", "func H(a string, b string) {}"},
		{"func K(x (int)) {}", "func K(x int) {}"},
		{"var h = func() { println(1) }", "var h = func() { println(2); println(3) }"},
		{"var cfg = &Config{Port: 80}", "var cfg = &Config{\n\tPort: 8080,\n\tHost: \"x\",\n}"},
		{"var ErrX error = errors.New(\"a\")", "var ErrX error = fmt.Errorf(\"b\")"},
		{"type I interface { A(); B() }", "type I interface {\n\t// b first\n\tB()\n\tA()\n}"},
		{"type S struct { A int `json:\"a\"` }", "type S struct {\n\t// doc\n\tA int \"json:\\\"a\\\"\" // trailing\n}"},
		{"const X = 1 + 2", "const X = 3"},
		{"type U interface{ ~int | ~string }", "type U interface{ ~string | ~int }"},
	}
	for _, p := range pairs {
		a, b := mustSurface(t, p[0]), mustSurface(t, p[1])
		if a != b {
			t.Errorf("surface changed:\n  %q -> %q\n  %q\n  %q", p[0], p[1], a, b)
		}
		ca, _ := FromSource(p[0])
		cb, _ := FromSource(p[1])
		if ca.ContractHash != cb.ContractHash {
			t.Errorf("contract hash changed for %q", p[0])
		}
		if got := ClassifyCompat(ca, cb); got != Identical {
			t.Errorf("ClassifyCompat(%q, %q) = %v, want Identical", p[0], p[1], got)
		}
	}
}

func TestClassifyCompat(t *testing.T) {
	cases := []struct {
		name, old, new string
		want           Compat
	}{
		{"param type", "func F(a int) {}", "func F(a int64) {}", Breaking},
		{"param added", "func F(a int) {}", "func F(a, b int) {}", Breaking},
		{"variadic added", "func F(a int) {}", "func F(a int, opts ...Opt) {}", Breaking},
		{"result added", "func F() int { return 0 }", "func F() (int, error) { return 0, nil }", Breaking},
		{"type param constraint", "func F[T any](T) {}", "func F[T comparable](T) {}", Breaking},
		{"ptr to value recv", "func (s *S) M() {}", "func (s S) M() {}", Compatible},
		{"value to ptr recv", "func (s S) M() {}", "func (s *S) M() {}", Breaking},
		{"struct field appended", "type S struct { A int }", "type S struct { A int; B string }", Compatible},
		{"struct field inserted", "type S struct { A int; C bool }", "type S struct { A int; B string; C bool }", Compatible},
		{"empty struct grows", "type S struct{}", "type S struct { a int }", Compatible},
		{"struct field removed", "type S struct { A int; B string }", "type S struct { A int }", Breaking},
		{"struct field retyped", "type S struct { A int }", "type S struct { A int64 }", Breaking},
		{"struct field reordered", "type S struct { A int; B int }", "type S struct { B int; A int }", Breaking},
		{"struct tag changed", "type S struct { A int `json:\"a\"` }", "type S struct { A int `json:\"b\"` }", Breaking},
		{"struct loses comparability", "type S struct { A int }", "type S struct { A int; B []int }", Breaking},
		{"incomparable struct grows", "type S struct { A map[string]int }", "type S struct { A map[string]int; B func() }", Compatible},
		{"struct type params", "type S[T any] struct { A T }", "type S[T comparable] struct { A T; B int }", Breaking},
		{"interface method added", "type I interface { A() }", "type I interface { A(); B() }", Breaking},
		{"interface method removed", "type I interface { A(); B() }", "type I interface { A() }", Breaking},
		{"defined type changed", "type ID int", "type ID string", Breaking},
		{"alias to defined", "type A = B", "type A B", Breaking},
		{"const value changed", "const X = 1", "const X = 2", Breaking},
		{"const kind changed", "const X = 1", "const X = 1.0", Breaking},
		{"var type changed", "var V int", "var V int64", Breaking},
		{"kind changed", "type T int", "var T int", Breaking},
		{"renamed", "func F() {}", "func G() {}", Breaking},
		{"group const added", "const (\n\tA = 1\n\tB = 2\n)", "const (\n\tA = 1\n\tB = 2\n\tC = 3\n)", Compatible},
		{"group reordered", "const (\n\tA = 1\n\tB = 2\n)", "const (\n\tB = 2\n\tA = 1\n)", Compatible},
		{"group const removed", "const (\n\tA = 1\n\tB = 2\n)", "const (\n\tA = 1\n)", Breaking},
		{"group iota shift", "const (\n\tA = iota\n\tB\n)", "const (\n\tZ = iota\n\tA\n\tB\n)", Breaking},
		{"group mixed", "var (\n\tA int\n\tB = struct{}{}\n)", "var (\n\tA int\n\tB = struct{}{}\n\tC string\n)", Compatible},
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			o, err := FromSource(c.old)
			if err != nil {
				t.Fatal(err)
			}
			n, err := FromSource(c.new)
			if err != nil {
				t.Fatal(err)
			}
			if got := ClassifyCompat(o, n); got != c.want {
				t.Errorf("got %v want %v\n old: %q\n new: %q", got, c.want, o.Surface, n.Surface)
			}
		})
	}
}

func TestClassifyCompatBoundaryAndLanguage(t *testing.T) {
	base := "func Handle(http.ResponseWriter, *http.Request)"
	withLine := base + "\nprovides http:GET:/orders"
	if got := ClassifySurfaces(base, withLine); got != Compatible {
		t.Errorf("boundary-only change: got %v", got)
	}
	if got := ClassifySurfaces(withLine, withLine); got != Identical {
		t.Errorf("same: got %v", got)
	}
	if got := ClassifySurfaces(withLine, "func Handle(int)\nprovides http:GET:/orders"); got != Breaking {
		t.Errorf("native change: got %v", got)
	}
	if got := ClassifyCompat(New(base), NewForLanguage("rust", base)); got != Unknown {
		t.Errorf("cross-language: got %v", got)
	}
}

func TestContractHashMatchesModel(t *testing.T) {
	// sace_model::Contract::new("go", "func F()") — sha256("go\0func F()") in lowercase hex.
	c := New("func F()")
	if c.Language != "go" || c.Surface != "func F()" || len(c.ContractHash) != 64 ||
		strings.ToLower(c.ContractHash) != c.ContractHash {
		t.Fatalf("bad contract %+v", c)
	}
	// printf 'go\0func F()' | sha256sum
	if c.ContractHash != "59f3fe7cfc1c63cb797b0540ddee1b413db138f516512a3142ab89d6dec93a89" {
		t.Errorf("hash %s", c.ContractHash)
	}
	b, err := json.Marshal(c)
	if err != nil {
		t.Fatal(err)
	}
	var m map[string]string
	if err := json.Unmarshal(b, &m); err != nil {
		t.Fatal(err)
	}
	for _, k := range []string{"contract_hash", "language", "surface"} {
		if _, ok := m[k]; !ok {
			t.Errorf("JSON lacks %q: %s", k, b)
		}
	}
}

func TestCompatText(t *testing.T) {
	for _, c := range []Compat{Identical, Compatible, Breaking, Unknown} {
		b, err := c.MarshalText()
		if err != nil {
			t.Fatal(err)
		}
		var back Compat
		if err := back.UnmarshalText(b); err != nil || back != c || c.String() != string(b) {
			t.Errorf("round trip %v: %q %v %v", c, b, back, err)
		}
	}
	if Unchanged != Identical || BackwardCompatible != Compatible {
		t.Error("aliases")
	}
	var c Compat
	if err := c.UnmarshalText([]byte("Nope")); err == nil {
		t.Error("expected error")
	}
	if _, err := Compat(9).MarshalText(); err == nil {
		t.Error("expected error")
	}
}

func TestErrorsAndHostileInput(t *testing.T) {
	if _, err := SurfaceOf("func ("); err == nil {
		t.Error("expected parse error")
	}
	if _, err := SurfaceOf(""); err != ErrNoDecl {
		t.Errorf("empty: %v", err)
	}
	if s, err := SurfaceOf("package q\n\nfunc F() {}"); err != nil || s != "func F()" {
		t.Errorf("with package clause: %q %v", s, err)
	}
	// Must not panic or blow up.
	for _, src := range []string{
		"const X = 1 << 100000000",
		"const X = 1 / 0",
		"const X = 1 % 0",
		"const X = \"a\" + 1",
		"const X = 1.5 % 2",
		"const X = ^1.5",
		"const X = 1 << -1",
		"const X = true + 1",
		"const X = 1 < \"a\"",
		"type T [1 << 99999]int",
	} {
		if _, err := SurfaceOf(src); err != nil {
			t.Errorf("%q: %v", src, err)
		}
	}
}

// FuzzSurfaceOf checks that arbitrary source never panics and that classification is total.
func FuzzSurfaceOf(f *testing.F) {
	for _, s := range []string{
		"func F(a int) int { return a }",
		"const (\n\tA = iota\n\tB\n)",
		"type S[T any] struct { A T `json:\"a\"` }",
		"type I interface{ ~int | ~string; M() }",
		"var x = [...]int{1, 2}",
		"const X = 1 << 100000000",
	} {
		f.Add(s, "func F()")
	}
	f.Fuzz(func(t *testing.T, a, b string) {
		sa, errA := SurfaceOf(a)
		sb, errB := SurfaceOf(b)
		if errA == nil && errB == nil {
			if ClassifySurfaces(sa, sa) != Identical {
				t.Fatalf("self-compat of %q not Identical", sa)
			}
			_ = ClassifySurfaces(sa, sb)
		}
		_ = ClassifySurfaces(a, b)
	})
}
