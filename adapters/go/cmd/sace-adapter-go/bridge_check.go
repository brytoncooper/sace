//go:build !sace_nobackends

package main

import (
	"context"
	"sort"
	"strings"

	"github.com/brytoncooper/sace/adapters/go/internal/check"
	"github.com/brytoncooper/sace/adapters/go/internal/protocol"
)

// checkBridge implements protocol.Checker with internal/check: every Go container of the
// (sliced) overlay snapshot is projected with internal/project and type-checked in an isolated
// mirror of the repository root, which is never written to.
type checkBridge struct {
	st *state
	ck *check.Checker
}

func (b *checkBridge) ValidateScoped(snap *protocol.Snapshot, _ []protocol.SymbolID) ([]protocol.Diagnostic, error) {
	root := b.st.repoRoot()
	if root == "" {
		return []protocol.Diagnostic{{
			SymbolID: check.AdapterSym,
			Line:     1,
			Message: "validate_scoped: unknown repository root: import the repo through this " +
				"adapter process or set SACE_REPO_ROOT",
		}}, nil
	}
	ids := make([]string, 0, len(snap.Containers))
	for id, c := range snap.Containers {
		if isGo(c) {
			ids = append(ids, id)
		}
	}
	sort.Strings(ids)
	var diags []protocol.Diagnostic
	req := check.Request{Root: root}
	for _, cid := range ids {
		p, err := projectGo(snap, cid)
		if err != nil {
			// Fail closed: a container that cannot be rendered cannot be validated.
			diags = append(diags, protocol.Diagnostic{SymbolID: firstMember(snap, cid), Line: 1, Message: err.Error()})
			continue
		}
		proj := check.Projection{ContainerID: cid, Path: p.Path, Text: p.Text}
		for _, e := range p.Map {
			proj.Map = append(proj.Map, check.SymbolMapEntry{
				StartByte:  e.StartByte,
				EndByte:    e.EndByte,
				SymbolID:   e.SymbolID,
				LineOffset: e.LineOffset,
			})
		}
		req.Projections = append(req.Projections, proj)
	}
	if len(diags) > 0 {
		return diags, nil
	}
	req.Deleted = movedAwayPaths(snap)
	res := b.ck.Validate(context.Background(), req)
	if res.Diagnostics == nil {
		return []protocol.Diagnostic{}, nil
	}
	return res.Diagnostics, nil
}

// movedAwayPaths are the imported paths the overlay no longer has a file at, so the checker
// removes them from its mirror (a moved file must not keep declaring its symbols in the old
// package). Ids minted at import time record the original path: a container whose id is
// containerID(p), or a live symbol whose id is symbolID(p, ...), now living at another path, means
// p was moved away, unless some container of the snapshot is at p again.
func movedAwayPaths(snap *protocol.Snapshot) []string {
	current := map[string]bool{}
	byID := map[string]string{}
	for id, c := range snap.Containers {
		if isGo(c) {
			current[c.PathMeta] = true
			byID[id] = c.PathMeta
		}
	}
	gone := map[string]bool{}
	for id, p := range byID {
		for orig := range originalPaths(id, snap) {
			if orig != p && containerID(orig) == id {
				gone[orig] = true
			}
		}
	}
	for id, sv := range snap.Symbols {
		p, ok := byID[sv.ContainerID]
		if !sv.Alive || !ok || !strings.HasPrefix(id, "go:") {
			continue
		}
		if i := strings.Index(id, "::"); i > len("go:") {
			if orig := id[len("go:"):i]; orig != p && strings.HasSuffix(orig, ".go") {
				gone[orig] = true
			}
		}
	}
	out := make([]string, 0, len(gone))
	for p := range gone {
		if !current[p] {
			out = append(out, p)
		}
	}
	sort.Strings(out)
	return out
}

// originalPaths are the import-time paths recorded in the ids of cid's members.
func originalPaths(cid protocol.ContainerID, snap *protocol.Snapshot) map[string]bool {
	out := map[string]bool{}
	for _, id := range snap.Containers[cid].Members {
		if i := strings.Index(id, "::"); strings.HasPrefix(id, "go:") && i > len("go:") {
			out[id[len("go:"):i]] = true
		}
	}
	return out
}

// firstMember is the first live member of cid (the symbol a container-level error is reported
// on), or cid itself when it has none.
func firstMember(snap *protocol.Snapshot, cid protocol.ContainerID) string {
	if live := liveMembers(snap, cid); len(live) > 0 {
		return live[0].SymbolID
	}
	return cid
}

// derivedWritesBridge implements protocol.DerivedWriter. A Go edit never implies an edit of
// another symbol (no header / implementation pairs, no generated declarations), so the answer is
// always empty; callers are re-validated through `impacted` instead.
type derivedWritesBridge struct{}

func (derivedWritesBridge) ComputeDerivedWrites(_ *protocol.Snapshot, _ map[protocol.SymbolID]protocol.SymbolVersion) (map[protocol.SymbolID]protocol.SymbolVersion, error) {
	return map[protocol.SymbolID]protocol.SymbolVersion{}, nil
}
