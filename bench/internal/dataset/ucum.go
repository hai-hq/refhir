package dataset

import (
	"fmt"
	"maps"
	"math"
	"slices"
	"strconv"
	"strings"
)

// This is the UCUM of crates/fhirpath/src/ucum.rs, which the server uses to compare quantities.
// A search in a UCUM unit matches the UCUM values of the same dimension in other units, so the
// expected counts must convert as the server does. Keep the two in step.

var ucumPrefixes = []struct {
	name string
	exp  int
}{
	{"da", 1}, {"Y", 24}, {"Z", 21}, {"E", 18}, {"P", 15}, {"T", 12}, {"G", 9}, {"M", 6}, {"k", 3}, {"h", 2},
	{"d", -1}, {"c", -2}, {"m", -3}, {"u", -6}, {"n", -9}, {"p", -12}, {"f", -15}, {"a", -18}, {"z", -21}, {"y", -24},
}

type ucumBase struct {
	dim    string
	factor float64
}

var ucumBases = map[string]ucumBase{
	"g": {"g", 1}, "m": {"m", 1}, "s": {"s", 1}, "l": {"l", 1}, "L": {"l", 1},
	"ms": {"s", 1e-3}, "min": {"s", 60}, "h": {"s", 3600}, "d": {"s", 86400},
	"mo": {"mo", 1}, "a": {"a", 1}, "1": {"1", 1},
}

var ucumCalendar = map[string]bool{
	"year": true, "years": true, "month": true, "months": true, "week": true, "weeks": true,
	"day": true, "days": true, "hour": true, "hours": true, "minute": true, "minutes": true,
	"second": true, "seconds": true, "millisecond": true, "milliseconds": true,
}

// ucumCanonical gives the canonical unit of a UCUM code and the factor to it. ok is false where
// the server keeps the code's own unit: a code it does not parse, a calendar word, "cd", and units
// whose size varies.
func ucumCanonical(code string) (unit string, factor float64, ok bool) {
	if ucumCalendar[code] || code == "cd" || code == "mo" || code == "a" {
		return "", 0, false
	}
	switch code {
	case "1":
		return "1", 1, true
	case "[lb_av]":
		return "g1", 453.59237, true
	case "[in_i]":
		return "m1", 0.0254, true
	case "wk":
		return "s1", 7 * 24 * 60 * 60, true
	}
	num, den, _ := strings.Cut(code, "/")
	dim := map[string]int{}
	factor = 1
	if !ucumSide(num, 1, &factor, dim) || (den != "" && !ucumSide(den, -1, &factor, dim)) {
		return "", 0, false
	}
	if dim["mo"] != 0 || dim["a"] != 0 {
		return "", 0, false
	}
	var parts []string
	for _, name := range slices.Sorted(maps.Keys(dim)) {
		if dim[name] != 0 {
			parts = append(parts, fmt.Sprintf("%s%d", name, dim[name]))
		}
	}
	return strings.Join(parts, "."), factor, true
}

func ucumSide(text string, sign int, factor *float64, dim map[string]int) bool {
	for rest := text; rest != ""; {
		rest = strings.TrimPrefix(rest, ".")
		var atom string
		if strings.HasPrefix(rest, "[") {
			end := strings.IndexByte(rest, ']')
			if end < 0 {
				return false
			}
			atom, rest = rest[:end+1], rest[end+1:]
		} else {
			n := 0
			for n < len(rest) && (rest[n] >= 'a' && rest[n] <= 'z' || rest[n] >= 'A' && rest[n] <= 'Z') {
				n++
			}
			if n == 0 {
				return false
			}
			atom, rest = rest[:n], rest[n:]
		}
		prefix, base := ucumPrefix(atom)
		exp := 1
		n, neg := 0, false
		if rest != "" && (rest[0] == '-' || rest[0] == '+') {
			neg, n = rest[0] == '-', 1
		}
		m := n
		for m < len(rest) && rest[m] >= '0' && rest[m] <= '9' {
			m++
		}
		if m > n {
			exp, _ = strconv.Atoi(rest[n:m])
			if neg {
				exp = -exp
			}
			rest = rest[m:]
		}
		b, ok := ucumBases[base]
		if !ok {
			return false
		}
		*factor *= math.Pow(prefix*b.factor, float64(sign*exp))
		if b.dim != "1" {
			dim[b.dim] += sign * exp
		}
	}
	return true
}

func ucumPrefix(atom string) (float64, string) {
	for _, p := range ucumPrefixes {
		if rest, found := strings.CutPrefix(atom, p.name); found && rest != "" {
			if _, ok := ucumBases[rest]; ok {
				return math.Pow10(p.exp), rest
			}
		}
	}
	return 1, atom
}

// ucumCompare gives a stored UCUM value and a search limit in one scale, as a search in want
// compares them. ok is false when the search cannot match the value: units the server does not
// convert must be the same code.
func ucumCompare(v float64, unit string, limit float64, want string) (float64, float64, bool) {
	if unit == want {
		return v, limit, true
	}
	cu, fu, ok1 := ucumCanonical(unit)
	cw, fw, ok2 := ucumCanonical(want)
	if !ok1 || !ok2 || cu != cw {
		return 0, 0, false
	}
	return v * fu, limit * fw, true
}
