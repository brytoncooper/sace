package math

// Number is the constraint for the generic helpers.
type Number interface {
	~int | ~int64 | ~float64
}

// Sum folds values with +, starting from the zero value.
func Sum[T Number](values ...T) T {
	var total T
	for _, v := range values {
		total += v
	}
	return total
}
