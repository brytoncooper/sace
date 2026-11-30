package protocol

import (
	"sort"
	"sync"
)

// Backends is the set of implementations the server dispatches to. A nil field means "not
// registered": required roles then fail closed with an error reply, optional roles (Impacter,
// DerivedWriter, MovePlanner, ContractEngine) fall back to the server's conservative defaults.
type Backends struct {
	Extractor     Extractor
	Contracts     ContractEngine
	Refs          RefAnalyzer
	Impacter      Impacter
	Checker       Checker
	DerivedWriter DerivedWriter
	Projector     Projector
	Renamer       Renamer
	MovePlanner   MovePlanner
}

// Names returns the registered roles, sorted (reported by `initialize`).
func (b Backends) Names() []string {
	var out []string
	add := func(present bool, name string) {
		if present {
			out = append(out, name)
		}
	}
	add(b.Extractor != nil, "extract")
	add(b.Contracts != nil, "contract")
	add(b.Refs != nil, "refs")
	add(b.Impacter != nil, "impacted")
	add(b.Checker != nil, "check")
	add(b.DerivedWriter != nil, "derived_writes")
	add(b.Projector != nil, "project")
	add(b.Renamer != nil, "rename")
	add(b.MovePlanner != nil, "move")
	sort.Strings(out)
	return out
}

var (
	regMu         sync.Mutex
	registered    Backends
	shutdownHooks []func()
)

// Sibling packages register from `init`, e.g. in internal/extract:
//
//	func init() { protocol.RegisterExtractor(New()) }
//
// and the command blank-imports them (cmd/sace-adapter-go/backends.go). Registering the same
// role twice replaces the earlier value.

// RegisterExtractor registers the `internal/extract` backend.
func RegisterExtractor(e Extractor) { withLock(func() { registered.Extractor = e }) }

// RegisterContractEngine registers the `internal/contract` backend.
func RegisterContractEngine(c ContractEngine) { withLock(func() { registered.Contracts = c }) }

// RegisterRefAnalyzer registers the `internal/refs` backend. If it also implements Impacter it
// is used for `impacted` unless an Impacter is registered explicitly.
func RegisterRefAnalyzer(r RefAnalyzer) { withLock(func() { registered.Refs = r }) }

// RegisterImpacter registers an explicit reverse-impact override.
func RegisterImpacter(i Impacter) { withLock(func() { registered.Impacter = i }) }

// RegisterChecker registers the `internal/check` backend. If it also implements DerivedWriter it
// is used for `compute_derived_writes` unless a DerivedWriter is registered explicitly.
func RegisterChecker(c Checker) { withLock(func() { registered.Checker = c }) }

// RegisterDerivedWriter registers an explicit `compute_derived_writes` implementation.
func RegisterDerivedWriter(d DerivedWriter) { withLock(func() { registered.DerivedWriter = d }) }

// RegisterProjector registers the `internal/project` backend.
func RegisterProjector(p Projector) { withLock(func() { registered.Projector = p }) }

// RegisterRenamer registers the `internal/rename` backend. If it also implements MovePlanner it
// is used for `plan_move_containers` unless a MovePlanner is registered explicitly.
func RegisterRenamer(r Renamer) { withLock(func() { registered.Renamer = r }) }

// RegisterMovePlanner registers an explicit `plan_move_containers` implementation.
func RegisterMovePlanner(m MovePlanner) { withLock(func() { registered.MovePlanner = m }) }

// OnShutdown registers a cleanup hook (e.g. removing `internal/check` temp mirrors or killing a
// child `go` process). Hooks run once, in reverse registration order, on stdin EOF, `shutdown`,
// SIGTERM or SIGINT.
func OnShutdown(fn func()) { withLock(func() { shutdownHooks = append(shutdownHooks, fn) }) }

// Registered returns the registered backends with optional roles filled from the required ones
// that also implement them (see the Register* docs).
func Registered() Backends {
	regMu.Lock()
	b := registered
	regMu.Unlock()
	return b.WithFallbacks()
}

// WithFallbacks fills Impacter / DerivedWriter / MovePlanner from Refs / Checker / Renamer when
// those implement the optional interface and no explicit implementation is set.
func (b Backends) WithFallbacks() Backends {
	if b.Impacter == nil {
		if i, ok := b.Refs.(Impacter); ok {
			b.Impacter = i
		}
	}
	if b.DerivedWriter == nil {
		if d, ok := b.Checker.(DerivedWriter); ok {
			b.DerivedWriter = d
		}
	}
	if b.MovePlanner == nil {
		if m, ok := b.Renamer.(MovePlanner); ok {
			b.MovePlanner = m
		}
	}
	return b
}

// RunShutdownHooks runs every registered hook once (later calls are no-ops). A panicking hook
// does not stop the others.
func RunShutdownHooks() {
	regMu.Lock()
	hooks := shutdownHooks
	shutdownHooks = nil
	regMu.Unlock()
	for i := len(hooks) - 1; i >= 0; i-- {
		runHook(hooks[i])
	}
}

func runHook(fn func()) {
	defer func() { _ = recover() }()
	fn()
}

func withLock(fn func()) {
	regMu.Lock()
	defer regMu.Unlock()
	fn()
}
