package protocol

import (
	"encoding/json"
	"reflect"
	"strings"
	"testing"
)

// Expected hashes were computed independently (Python hashlib + json.dumps(ensure_ascii=False,
// separators=(",", ":")), which emits the same bytes as serde_json::to_vec for these values).

func TestNewContractMatchesRust(t *testing.T) {
	c := NewContract(Language, "func F(x int) string")
	if want := "55585d6c7cc8c43c7b821681141f39cbd622d759024e24d755bc61d4c0fa5130"; c.ContractHash != want {
		t.Fatalf("contract hash = %s, want %s", c.ContractHash, want)
	}
}

func TestSymbolRehashMatchesRust(t *testing.T) {
	parent := "pkg/a.go::T"
	sv := SymbolVersion{
		SymbolID:    "pkg/a.go::F",
		Alive:       true,
		Language:    "go",
		Kind:        "function",
		DisplayName: "F",
		Namespace:   "value",
		ContainerID: "pkg/a.go",
		ParentID:    &parent,
		Visibility:  "exported",
		Body:        "func F() {\n\treturn \"<a&b> \"\b\f\x01\x1f}",
		Doc:         `doc "q"`,
		Contract:    NewContract("go", "sig"),
		OrderRank:   7,
	}
	sv.Rehash()
	if want := "fab30a4e3916dd601046cc6368aeeb188d76791cec7714aedfb995513d4599dd"; sv.BodyHash != want {
		t.Fatalf("body hash = %s, want %s", sv.BodyHash, want)
	}
	if want := "460a3ad79324277769887c94540a2fc0b2b89ef80cd1a78be862bf4b2d0a1b38"; sv.VersionHash != want {
		t.Fatalf("version hash = %s, want %s", sv.VersionHash, want)
	}
}

func TestContainerRehashMatchesSerdeJSON(t *testing.T) {
	c := Container{
		ContainerID:       "pkg/a.go",
		Language:          "go",
		Kind:              "file",
		PathMeta:          "pkg/a.go\t\"x\"<>& ",
		Members:           []SymbolID{"pkg/a.go::F", "pkg/a.go::T"},
		DepOrder:          []DepOrderEntry{{ContainerID: "pkg/b.go"}},
		ExternalImports:   []string{`import "fmt"`, `package a\x`},
		OrderingSensitive: true,
		OrderVer:          3,
	}
	c.Rehash()
	if want := "3ebadbe760710689c2d882dd95c30e5d6157b0d9b5fdeeea6dbc9c2c1257ae34"; c.ContainerHash != want {
		t.Fatalf("container hash = %s, want %s", c.ContainerHash, want)
	}
}

func TestSnapshotComputeIDMatchesRust(t *testing.T) {
	s := Snapshot{
		Symbols: map[SymbolID]SymbolVersion{
			"s2": {VersionHash: "v2"},
			"s1": {VersionHash: "v1"},
		},
		Containers: map[ContainerID]Container{"c1": {ContainerHash: "h1"}},
	}
	s.ComputeID()
	if want := "b56713f2373ee3cfc99baa2989b3e0abd047a61ac695fa8f14fa6141c99f5c59"; s.SnapshotID != want {
		t.Fatalf("snapshot id = %s, want %s", s.SnapshotID, want)
	}
}

func TestWriteJSONStringEscapes(t *testing.T) {
	var b strings.Builder
	writeJSONString(&b, "a\"\\\b\t\n\f\r\x00\x1f\x7f<>& é")
	if got, want := b.String(), "\"a\\\"\\\\\\b\\t\\n\\f\\r\\u0000\\u001f\x7f<>& é\""; got != want {
		t.Fatalf("got %q, want %q", got, want)
	}
}

// serde rejects `null` for non-Option Vec/BTreeSet/BTreeMap fields.
func TestMarshalNeverEmitsNullCollections(t *testing.T) {
	snap := Snapshot{
		Symbols:    map[SymbolID]SymbolVersion{"s": {SymbolID: "s"}},
		Containers: map[ContainerID]Container{"c": {ContainerID: "c"}},
	}
	for name, v := range map[string]any{
		"snapshot":       snap,
		"empty snapshot": Snapshot{},
		"projected":      ProjectedContainer{Maps: map[string][]SymbolMapEntry{"a.go": nil}},
		"analysis":       SymbolAnalysis{},
		"validate":       ValidateScopedResult{},
		"impacted":       ImpactedResult{},
		"derived":        ComputeDerivedWritesResult{},
		"pointer":        &snap,
	} {
		out, err := json.Marshal(v)
		if err != nil {
			t.Fatalf("%s: %v", name, err)
		}
		if strings.Contains(string(out), ":null") && !allowedNull(string(out)) {
			t.Fatalf("%s: unexpected null collection in %s", name, out)
		}
	}
}

// Only Option<..> fields may be null.
func allowedNull(s string) bool {
	for _, f := range []string{`"parent_id":null`, `"symbol_id":null`, `"suggestion":null`} {
		s = strings.ReplaceAll(s, f, "")
	}
	return !strings.Contains(s, ":null")
}

func TestSymbolVersionRoundTrip(t *testing.T) {
	line := uint32(12)
	in := SymbolVersion{
		SymbolID: "a.go::F", Alive: true, Language: "go", Kind: "function",
		Refs:       []DependencyEdge{{To: "b.go::G", Kind: EdgeCalls}},
		SourceLine: &line, SymVer: 2,
	}
	raw, err := json.Marshal(in)
	if err != nil {
		t.Fatal(err)
	}
	var out SymbolVersion
	if err := json.Unmarshal(raw, &out); err != nil {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(in, out) {
		t.Fatalf("round trip mismatch:\n in=%+v\nout=%+v", in, out)
	}
	// source_line is omitted when absent (legacy records), never null.
	in.SourceLine = nil
	raw, _ = json.Marshal(in)
	if strings.Contains(string(raw), "source_line") {
		t.Fatalf("source_line should be omitted: %s", raw)
	}
}

func TestNormalizeEdges(t *testing.T) {
	got := NormalizeEdges([]DependencyEdge{
		{To: "b", Kind: EdgeUnresolved},
		{To: "a", Kind: EdgeTypeRef},
		{To: "b", Kind: EdgeCalls},
		{To: "a", Kind: EdgeCalls},
		{To: "a", Kind: EdgeTypeRef},
	})
	want := []DependencyEdge{
		{To: "a", Kind: EdgeCalls},
		{To: "a", Kind: EdgeTypeRef},
		{To: "b", Kind: EdgeCalls},
		{To: "b", Kind: EdgeUnresolved},
	}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("got %v, want %v", got, want)
	}
	if NormalizeEdges(nil) == nil {
		t.Fatal("NormalizeEdges(nil) must be non-nil")
	}
}

type fakeRenamer struct{}

func (fakeRenamer) RenameSymbolBody(body, _, _ string, _ bool) (string, uint64, error) {
	return body, 0, nil
}

func (fakeRenamer) PlanMoveContainers(*Snapshot, []ContainerMoveRequest) (*MovePlan, error) {
	return &MovePlan{}, nil
}

func TestWithFallbacksPromotesOptionalRoles(t *testing.T) {
	b := Backends{Renamer: fakeRenamer{}}.WithFallbacks()
	if b.MovePlanner == nil {
		t.Fatal("a Renamer implementing MovePlanner should fill MovePlanner")
	}
	if got := b.Names(); !reflect.DeepEqual(got, []string{"move", "rename"}) {
		t.Fatalf("Names() = %v", got)
	}
}

func TestShutdownHooksRunOnceInReverse(t *testing.T) {
	var order []int
	OnShutdown(func() { order = append(order, 1) })
	OnShutdown(func() { panic("hook failure must not stop the others") })
	OnShutdown(func() { order = append(order, 3) })
	RunShutdownHooks()
	RunShutdownHooks()
	if !reflect.DeepEqual(order, []int{3, 1}) {
		t.Fatalf("order = %v", order)
	}
}
