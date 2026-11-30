package protocol

import (
	"crypto/sha256"
	"encoding/hex"
	"sort"
	"strconv"
	"strings"
)

// Content hashing, byte-identical to `sace_model` (`Contract::new`,
// `SymbolVersion::compute_body_hash` / `compute_version_hash`, `Container::rehash`,
// `Snapshot::compute_id`). encoding/json is deliberately NOT used for the canonical bytes: it
// escapes `<`, `>`, `&`, U+2028 and U+2029, which `serde_json::to_vec` does not.

// SHA256Hex returns the lowercase hex SHA-256 of s.
func SHA256Hex(s string) string {
	sum := sha256.Sum256([]byte(s))
	return hex.EncodeToString(sum[:])
}

// NewContract mirrors `Contract::new(language, surface)`.
func NewContract(language, surface string) Contract {
	return Contract{
		ContractHash: SHA256Hex(language + "\x00" + surface),
		Language:     language,
		Surface:      surface,
	}
}

// ComputeBodyHash mirrors `SymbolVersion::compute_body_hash`.
func ComputeBodyHash(language, body string) string {
	return SHA256Hex("body:" + language + "\x00" + body)
}

// ComputeVersionHash mirrors `SymbolVersion::compute_version_hash` over the current fields of
// sv (with sv.BodyHash as given).
func ComputeVersionHash(sv *SymbolVersion) string {
	parent := ""
	if sv.ParentID != nil {
		parent = *sv.ParentID
	}
	var b strings.Builder
	b.WriteString("ver:")
	for i, part := range []string{
		sv.SymbolID,
		strconv.FormatBool(sv.Alive),
		sv.BodyHash,
		sv.Kind,
		sv.DisplayName,
		sv.Namespace,
		sv.ContainerID,
		parent,
		sv.Visibility,
		sv.Doc,
		sv.Contract.ContractHash,
		strconv.FormatUint(sv.OrderRank, 10),
	} {
		if i > 0 {
			b.WriteByte(0)
		}
		b.WriteString(part)
	}
	return SHA256Hex(b.String())
}

// Rehash mirrors `SymbolVersion::rehash`: recompute BodyHash then VersionHash.
func (sv *SymbolVersion) Rehash() {
	sv.BodyHash = ComputeBodyHash(sv.Language, sv.Body)
	sv.VersionHash = ComputeVersionHash(sv)
}

// Rehash mirrors `Container::rehash`: SHA-256 of the serde_json encoding of the tuple
// (container_id, language, kind, path_meta, members, dep_order, external_imports,
// ordering_sensitive, order_ver).
func (c *Container) Rehash() {
	var b strings.Builder
	b.WriteByte('[')
	writeJSONString(&b, c.ContainerID)
	b.WriteByte(',')
	writeJSONString(&b, c.Language)
	b.WriteByte(',')
	writeJSONString(&b, c.Kind)
	b.WriteByte(',')
	writeJSONString(&b, c.PathMeta)
	b.WriteByte(',')
	writeJSONStrings(&b, c.Members)
	b.WriteString(",[")
	for i, d := range c.DepOrder {
		if i > 0 {
			b.WriteByte(',')
		}
		b.WriteString(`{"container_id":`)
		writeJSONString(&b, d.ContainerID)
		b.WriteString(`,"side_effect_only":`)
		b.WriteString(strconv.FormatBool(d.SideEffectOnly))
		b.WriteByte('}')
	}
	b.WriteString("],")
	writeJSONStrings(&b, c.ExternalImports)
	b.WriteByte(',')
	b.WriteString(strconv.FormatBool(c.OrderingSensitive))
	b.WriteByte(',')
	b.WriteString(strconv.FormatUint(c.OrderVer, 10))
	b.WriteByte(']')
	c.ContainerHash = SHA256Hex(b.String())
}

// ComputeID mirrors `Snapshot::compute_id`: SHA-256 of
// `[[[symbol_id, version_hash], ...], [[container_id, container_hash], ...]]`, keys in byte order.
// It hashes the stored hashes as-is; call Rehash on changed symbols/containers first.
func (s *Snapshot) ComputeID() {
	var b strings.Builder
	b.WriteString("[[")
	for i, id := range sortedKeys(s.Symbols) {
		if i > 0 {
			b.WriteByte(',')
		}
		b.WriteByte('[')
		writeJSONString(&b, id)
		b.WriteByte(',')
		writeJSONString(&b, s.Symbols[id].VersionHash)
		b.WriteByte(']')
	}
	b.WriteString("],[")
	for i, id := range sortedKeys(s.Containers) {
		if i > 0 {
			b.WriteByte(',')
		}
		b.WriteByte('[')
		writeJSONString(&b, id)
		b.WriteByte(',')
		writeJSONString(&b, s.Containers[id].ContainerHash)
		b.WriteByte(']')
	}
	b.WriteString("]]")
	s.SnapshotID = SHA256Hex(b.String())
}

// edgeRank is the Rust declaration order of EdgeKind (its derived `Ord`).
var edgeRank = map[EdgeKind]int{
	EdgeCalls: 0, EdgeReferences: 1, EdgeTypeRef: 2, EdgeInstantiates: 3, EdgeChildOf: 4,
	EdgeImplements: 5, EdgeExtends: 6, EdgeTraitImpl: 7, EdgeDerivesContract: 8,
	EdgeCrossLangContract: 9, EdgeUnresolved: 10, EdgeObservedRuntime: 11,
}

// NormalizeEdges sorts and de-duplicates edges in `BTreeSet<DependencyEdge>` order (by `to`, then
// EdgeKind declaration order) so emitted refs are deterministic. Never returns nil.
func NormalizeEdges(edges []DependencyEdge) []DependencyEdge {
	out := make([]DependencyEdge, 0, len(edges))
	out = append(out, edges...)
	sort.SliceStable(out, func(i, j int) bool {
		if out[i].To != out[j].To {
			return out[i].To < out[j].To
		}
		return edgeLess(out[i].Kind, out[j].Kind)
	})
	n := 0
	for i, e := range out {
		if i > 0 && e == out[n-1] {
			continue
		}
		out[n] = e
		n++
	}
	return out[:n]
}

func edgeLess(a, b EdgeKind) bool {
	ra, okA := edgeRank[a]
	rb, okB := edgeRank[b]
	switch {
	case okA && okB:
		return ra < rb
	case okA != okB:
		return okA // known kinds sort before unknown ones
	default:
		return a < b
	}
}

func sortedKeys[V any](m map[string]V) []string {
	keys := make([]string, 0, len(m))
	for k := range m {
		keys = append(keys, k)
	}
	sort.Strings(keys) // byte-wise, same as Rust `String` Ord
	return keys
}

func writeJSONStrings(b *strings.Builder, ss []string) {
	b.WriteByte('[')
	for i, s := range ss {
		if i > 0 {
			b.WriteByte(',')
		}
		writeJSONString(b, s)
	}
	b.WriteByte(']')
}

const lowerHex = "0123456789abcdef"

// writeJSONString writes s exactly as `serde_json` does: escape `"`, `\`, and C0 controls
// (`\b \t \n \f \r` short forms, others `\u00xx` lowercase); every other rune verbatim as UTF-8.
func writeJSONString(b *strings.Builder, s string) {
	b.WriteByte('"')
	for i := 0; i < len(s); i++ {
		c := s[i]
		switch {
		case c == '"':
			b.WriteString(`\"`)
		case c == '\\':
			b.WriteString(`\\`)
		case c == '\b':
			b.WriteString(`\b`)
		case c == '\t':
			b.WriteString(`\t`)
		case c == '\n':
			b.WriteString(`\n`)
		case c == '\f':
			b.WriteString(`\f`)
		case c == '\r':
			b.WriteString(`\r`)
		case c < 0x20:
			b.WriteString(`\u00`)
			b.WriteByte(lowerHex[c>>4])
			b.WriteByte(lowerHex[c&0xf])
		default:
			b.WriteByte(c)
		}
	}
	b.WriteByte('"')
}
