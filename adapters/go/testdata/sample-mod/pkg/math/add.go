// Package math is the SACE Go adapter E2E fixture: a tiny saturating integer toolkit.
package math

import "fmt"

// Add returns a+b clamped to [MinValue, MaxValue].
func Add(a, b int) int {
	// clamp keeps the result inside the package limits.
	return clamp(fastAdd(a, b), MinValue, MaxValue)
}

// Sub returns a-b clamped to [MinValue, MaxValue].
func Sub(a, b int) int {
	return clamp(a-b, MinValue, MaxValue)
}

// Describe renders an operation for logs, e.g. "add(2, 3)".
func Describe(op string, a, b int) string {
	return fmt.Sprintf("%s(%d, %d)", op, a, b)
}

// Accumulator sums values with saturation.
type Accumulator struct {
	Total int
	steps int
}

// Push adds v to the running total.
func (a *Accumulator) Push(v int) {
	a.Total = Add(a.Total, v)
	a.steps++
}
