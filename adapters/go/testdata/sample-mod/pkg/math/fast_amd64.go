//go:build amd64

package math

// fastAdd is the amd64 build of the raw addition (same semantics as the portable one).
func fastAdd(a, b int) int {
	return b + a
}
