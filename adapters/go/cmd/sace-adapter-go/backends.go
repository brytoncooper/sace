//go:build !sace_nobackends

package main

// The single integration point between the protocol loop (internal/server) and the backend
// packages. The backends keep their own Go-native models (internal/extract files, internal/refs
// snapshots, internal/check projections, ...); the bridge_*.go files of this command translate
// between those models and the wire types of internal/protocol, and register one implementation
// per role here:
//
//	role             protocol method(s)                          bridge          backend
//	extract          import_repo, import_files, parse_symbol     bridge_extract  extract, contract, refs
//	contract         classify_compat                             bridge_refs     contract
//	refs, impacted   analyze_symbol (+ aliases), impacted        bridge_refs     refs, contract, extract
//	check            validate_scoped                             bridge_check    check, project
//	derived_writes   compute_derived_writes                      bridge_check    (none: Go has no derived writes)
//	project          project_container                           bridge_project  project
//	rename           rename_symbol_body                          bridge_rename   rename
//	move             plan_move_containers                        bridge_move     refs, rename, extract
//
// `initialize` and `shutdown` are answered by internal/server itself.
import (
	"github.com/brytoncooper/sace/adapters/go/internal/check"
	"github.com/brytoncooper/sace/adapters/go/internal/protocol"
)

func init() {
	registerBackends(newState())
}

// registerBackends registers every bridge with internal/protocol, sharing one repository state.
func registerBackends(st *state) {
	protocol.RegisterExtractor(extractBridge{st})
	protocol.RegisterContractEngine(contractBridge{})
	protocol.RegisterRefAnalyzer(refsBridge{st})
	protocol.RegisterImpacter(refsBridge{st})
	ck := &checkBridge{st: st, ck: check.New(check.Options{})}
	protocol.RegisterChecker(ck)
	protocol.RegisterDerivedWriter(derivedWritesBridge{})
	protocol.OnShutdown(func() { _ = ck.ck.Close() })
	protocol.RegisterProjector(projectBridge{})
	protocol.RegisterRenamer(&renameBridge{st: st})
	protocol.RegisterMovePlanner(moveBridge{st})
}
