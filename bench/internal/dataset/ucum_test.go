package dataset

import (
	"math"
	"testing"
)

func TestUCUMCanonicalMatchesTheServer(t *testing.T) {
	for _, c := range []struct {
		code, unit string
		factor     float64
	}{
		{"kg", "g1", 1000}, {"[lb_av]", "g1", 453.59237}, {"mg/dL", "g1.l-1", 0.01}, {"g/dL", "g1.l-1", 10},
		{"g/L", "g1.l-1", 1}, {"/min", "s-1", 1.0 / 60}, {"cm", "m1", 0.01}, {"kg/m2", "g1.m-2", 1000},
	} {
		unit, factor, ok := ucumCanonical(c.code)
		if !ok || unit != c.unit || math.Abs(factor-c.factor) > 1e-12*c.factor {
			t.Errorf("%s: got %q %v %v, want %q %v", c.code, unit, factor, ok, c.unit, c.factor)
		}
	}
	for _, code := range []string{"mm[Hg]", "mmol/L", "Cel", "%", "{score}", "cd", "mo", "a", "days", "10*3/uL", "{beats}/min", "Pa"} {
		if unit, _, ok := ucumCanonical(code); ok {
			t.Errorf("%s: converts to %q, and the server keeps its own unit", code, unit)
		}
	}
}

func TestUCUMCompareAcrossUnits(t *testing.T) {
	// 14 g/dL is 14000 mg/dL, so a search for more than 417 mg/dL matches it.
	if v, limit, ok := ucumCompare(14, "g/dL", 417.005, "mg/dL"); !ok || v <= limit {
		t.Errorf("14 g/dL against gt417.005 mg/dL: %v %v %v", v, limit, ok)
	}
	if _, _, ok := ucumCompare(5, "mmol/L", 4, "mg/dL"); ok {
		t.Error("mmol/L does not convert to mg/dL")
	}
	if v, limit, ok := ucumCompare(5, "mmol/L", 4, "mmol/L"); !ok || v != 5 || limit != 4 {
		t.Error("the same code compares as it is")
	}
}
