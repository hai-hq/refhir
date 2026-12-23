package main

import (
	"math"
	"testing"
)

func TestWilsonInterval(t *testing.T) {
	// Values from the published formula: 0 of 10, and 5 of 10.
	for _, c := range []struct {
		s         share
		low, high float64
	}{{share{0, 10}, 0, 0.2775}, {share{5, 10}, 0.2366, 0.7634}, {share{10, 10}, 0.7225, 1}} {
		low, high := c.s.interval()
		if math.Abs(low-c.low) > 1e-3 || math.Abs(high-c.high) > 1e-3 {
			t.Errorf("%d of %d: %.4f to %.4f, want %.4f to %.4f", c.s.hits, c.s.n, low, high, c.low, c.high)
		}
	}
}

func TestPassAll(t *testing.T) {
	for _, c := range []struct {
		passed, n, k int
		want         float64
	}{{10, 10, 8, 1}, {9, 10, 1, 0.9}, {9, 10, 4, 0.6}, {3, 10, 4, 0}} {
		if got := passAll(c.passed, c.n, c.k); math.Abs(got-c.want) > 1e-9 {
			t.Errorf("pass^%d of %d in %d is %v, want %v", c.k, c.passed, c.n, got, c.want)
		}
	}
}
