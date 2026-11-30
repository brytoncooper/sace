//go:build !amd64

package math

// fastAdd is the portable build of the raw addition.
func fastAdd(a, b int) int {
	return a + b
}
