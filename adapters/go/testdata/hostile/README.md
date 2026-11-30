# Hostile Go inputs

Malformed Go sources fed to the Go adapter by `crates/sace-sim/tests/it/go_adapter_e2e.rs`.
Every file must be rejected cleanly (an error or diagnostics, never a panic, hang or a
partially-imported container). They live OUTSIDE `sample-mod/` so `go test ./...` and a real
module import of the sample module never see them.
