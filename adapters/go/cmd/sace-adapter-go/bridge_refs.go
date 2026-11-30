//go:build !sace_nobackends

package main

import (
	"fmt"
	"sort"

	"github.com/brytoncooper/sace/adapters/go/internal/contract"
	"github.com/brytoncooper/sace/adapters/go/internal/extract"
	"github.com/brytoncooper/sace/adapters/go/internal/protocol"
	"github.com/brytoncooper/sace/adapters/go/internal/refs"
)

// contractBridge implements protocol.ContractEngine with internal/contract.
type contractBridge struct{}

func (contractBridge) Surface(body, _, _ string) (string, error) {
	return contract.SurfaceOf(body)
}

func (contractBridge) ClassifyCompat(oldC, newC protocol.Contract) protocol.CompatClass {
	return protocol.CompatClass(contract.ClassifyCompat(oldC, newC).String())
}

// refsBridge implements protocol.RefAnalyzer and protocol.Impacter with internal/refs (edges,
// reverse impact), internal/contract (contract) and internal/extract (doc comment).
type refsBridge struct{ st *state }

func (b refsBridge) AnalyzeSymbol(snap *protocol.Snapshot, sid protocol.SymbolID) (*protocol.SymbolAnalysis, error) {
	sv, ok := snap.Symbols[sid]
	if !ok {
		return nil, fmt.Errorf("analyze_symbol: unknown symbol_id %q", sid)
	}
	if sv.Language != protocol.Language {
		return nil, fmt.Errorf("analyze_symbol: %q is a %q symbol, not Go", sid, sv.Language)
	}
	edges, err := refs.NewResolver(toRefsSnapshot(snap), b.st.config()).Analyze(sid)
	if err != nil {
		return nil, err
	}
	p := extract.ParseSymbol(sv.Body, snap.Containers[sv.ContainerID].PathMeta)
	surface := ""
	if p.Contract != nil {
		surface = p.Contract.Surface
	}
	return &protocol.SymbolAnalysis{
		Refs:     protocol.NormalizeEdges(edges),
		Contract: goContract(sv.Body, surface),
		Doc:      p.Doc, // nil (keep the stored doc) when the body does not parse on its own
	}, nil
}

func (b refsBridge) Impacted(snap *protocol.Snapshot, target protocol.SymbolID) ([]protocol.SymbolID, error) {
	out := refs.NewResolver(toRefsSnapshot(snap), b.st.config()).Impacted([]string{target})
	if out == nil {
		out = []string{}
	}
	sort.Strings(out)
	return out, nil
}
