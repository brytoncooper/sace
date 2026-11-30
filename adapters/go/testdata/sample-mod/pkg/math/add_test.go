package math

import "testing"

func TestAdd(t *testing.T) {
	if got := Add(2, 3); got != 5 {
		t.Fatalf("Add(2, 3) = %d, want 5", got)
	}
}

func TestClampSaturates(t *testing.T) {
	if got := clamp(5000, MinValue, MaxValue); got != MaxValue {
		t.Fatalf("clamp = %d, want %d", got, MaxValue)
	}
}

func TestAccumulator(t *testing.T) {
	var acc Accumulator
	acc.Push(999)
	acc.Push(999)
	if acc.Total != MaxValue || acc.steps != 2 {
		t.Fatalf("Total = %d after %d steps, want %d after 2", acc.Total, acc.steps, MaxValue)
	}
}

func TestSumAndTraps(t *testing.T) {
	if got := Sum(1, 2, 3); got != 6 {
		t.Fatalf("Sum = %d, want 6", got)
	}
	if braces() != "}{}" || clampDoc == "" {
		t.Fatal("trap helpers changed")
	}
}
