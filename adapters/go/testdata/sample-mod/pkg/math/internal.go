package math

// clampDoc is a raw-string trap: the lines inside it look like top-level Go declarations
// and mention clamp, but they are string data that must never be split, parsed or renamed.
var clampDoc = `clamp(v, lo, hi) bounds v:
func clamp(v, lo, hi int) int {
}`

// MinValue is the smallest value the toolkit produces.
const MinValue = -1000

// MaxValue is the largest value the toolkit produces.
const MaxValue = 1000

// clamp bounds v to [lo, hi]; unexported, called from add.go and add_test.go (same package).
func clamp(v, lo, hi int) int {
	if v < lo {
		return lo
	}
	if v > hi {
		return hi
	}
	return v
}

// braces is a rune/string trap for naive brace counters: '}' "{" `}`.
func braces() string {
	return string('}') + "{" + `}`
}
