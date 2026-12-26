package dataset

import (
	"cmp"
	"fmt"
	"maps"
	"math"
	"net/url"
	"slices"
	"strings"
	"time"
	"unicode"

	"golang.org/x/text/unicode/norm"
)

// perKind is how many values each kind of search gets. They are spread from rare to common, since
// a search with ten matches and one with a million are different work.
const perKind = 5

// tally is what one pass over the data counts, to choose search values from.
type tally struct {
	codes, conditions, families map[string]int
	days                        map[string]int
	// values counts each quantity by code and unit. A value is rounded to three digits, which keeps
	// the map small.
	values map[string]map[float64]int
}

func newTally() *tally {
	return &tally{map[string]int{}, map[string]int{}, map[string]int{}, map[string]int{}, map[string]map[float64]int{}}
}

func (t *tally) add(o *tally) {
	for _, pair := range [][2]map[string]int{{t.codes, o.codes}, {t.conditions, o.conditions}, {t.families, o.families}, {t.days, o.days}} {
		for key, n := range pair[1] {
			pair[0][key] += n
		}
	}
	for key, values := range o.values {
		for v, n := range values {
			t.value(key, v, n)
		}
	}
}

func (t *tally) value(key string, v float64, n int) {
	if t.values[key] == nil {
		t.values[key] = map[float64]int{}
	}
	t.values[key][v] += n
}

// quantile is the value that a share p of the quantities is at or below.
func quantile(values map[float64]int, p float64) float64 {
	total := 0
	for _, n := range values {
		total += n
	}
	left := int(p * float64(total))
	at := 0.0
	for _, v := range slices.Sorted(maps.Keys(values)) {
		at = v
		if left -= values[v]; left < 0 {
			break
		}
	}
	return at
}

func round3(v float64) float64 {
	if v == 0 {
		return 0
	}
	scale := math.Pow(10, 2-math.Floor(math.Log10(math.Abs(v))))
	return math.Round(v*scale) / scale
}

func count(b *bundle) *tally {
	t := newTally()
	for _, o := range b.byType["Observation"] {
		for _, code := range codings(o, "code") {
			t.codes[code]++
			if v, unit, ok := quantity(o); ok {
				t.value(code+" "+unit, round3(v), 1)
			}
		}
		if at, ok := effective(o); ok {
			t.days[at.UTC().Format(time.DateOnly)]++
		}
	}
	for _, c := range b.byType["Condition"] {
		for _, code := range codings(c, "code") {
			t.conditions[code]++
		}
	}
	for family := range families(b.byType["Patient"][0]) {
		t.families[family]++
	}
	return t
}

func families(patient object) map[string]bool {
	out := map[string]bool{}
	for _, name := range list(patient, "name") {
		out[str(name, "family")] = true
	}
	return out
}

// spread picks up to n keys from rare to common, evenly over the ranks.
func spread(counts map[string]int, n int) []string {
	keys := make([]string, 0, len(counts))
	for key := range counts {
		keys = append(keys, key)
	}
	slices.SortFunc(keys, func(a, b string) int {
		return cmp.Or(cmp.Compare(counts[a], counts[b]), strings.Compare(a, b))
	})
	if len(keys) <= n {
		return keys
	}
	out := make([]string, n)
	for i := range n {
		out[i] = keys[i*(len(keys)-1)/(n-1)]
	}
	return out
}

// fold is how FHIR compares strings in a search: no case and no accents.
func fold(s string) string {
	return strings.Map(func(r rune) rune {
		if unicode.Is(unicode.Mn, r) {
			return -1
		}
		return unicode.ToLower(r)
	}, norm.NFD.String(s))
}

// counted is a case with the function that counts its matches in one patient's Bundle.
type counted struct {
	Case
	matches func(*bundle) int
}

func where(resources []object, keep func(object) bool) int {
	n := 0
	for _, r := range resources {
		if keep(r) {
			n++
		}
	}
	return n
}

func coded(code string) func(object) bool {
	return func(o object) bool { return slices.Contains(codings(o, "code"), code) }
}

// choose makes the cases from what the first pass counted. ids are the patients to ask about.
func choose(t *tally, ids []string) []counted {
	var out []counted
	add := func(name, resource, path, check string, matches func(*bundle) int) {
		out = append(out, counted{Case{Name: name, Type: resource, Path: path, Check: check}, matches})
	}
	forPatient := func(id, name, resource, path, check string, matches func(*bundle) int) {
		out = append(out, counted{Case{Name: name, Type: resource, Path: path, Patient: id, Check: check}, func(b *bundle) int {
			if b.id != id {
				return 0
			}
			return matches(b)
		}})
	}
	q := url.QueryEscape

	for _, code := range spread(t.codes, perKind) {
		is := coded(code)
		observations := func(b *bundle) int { return where(b.byType["Observation"], is) }
		add("token", "Observation", "/Observation?code="+q(code)+"&_count=20", "", observations)
		add("total-accurate", "Observation", "/Observation?code="+q(code)+"&_total=accurate&_count=20", "", observations)
	}
	names := spread(t.families, perKind)
	for _, family := range names {
		want := fold(family)
		add("string", "Patient", "/Patient?family="+q(family)+"&_count=20", "", func(b *bundle) int {
			for name := range families(b.byType["Patient"][0]) {
				if strings.HasPrefix(fold(name), want) {
					return 1
				}
			}
			return 0
		})
	}
	for _, day := range spread(t.days, perKind) {
		start, _ := time.Parse(time.DateOnly, day)
		end := start.AddDate(0, 0, 1)
		path := fmt.Sprintf("/Observation?date=ge%s&date=lt%s&_count=20", start.Format(time.RFC3339), end.Format(time.RFC3339))
		add("date", "Observation", path, "", func(b *bundle) int {
			return where(b.byType["Observation"], func(o object) bool {
				at, ok := effective(o)
				return ok && !at.Before(start) && at.Before(end)
			})
		})
	}
	// Quantities: above a value that from half to a tenth of its code's quantities are above.
	common := map[string]int{}
	for key, values := range t.values {
		n := 0
		for _, times := range values {
			n += times
		}
		if n >= 20 {
			common[key] = n
		}
	}
	for i, key := range spread(common, perKind) {
		code, unit, _ := strings.Cut(key, " ")
		// Half of a step off any value Synthea writes, so that rounding cannot decide a match.
		at := quantile(t.values[key], 0.5+0.1*float64(i))
		limit := math.Floor(at*100)/100 + 0.005
		text := fmt.Sprintf("%.3f", limit)
		above := func(o object) bool { v, _, ok := quantity(o); return ok && v > limit }
		add("quantity", "Observation", "/Observation?value-quantity="+q("gt"+text+"|http://unitsofmeasure.org|"+unit)+"&_count=20", "", func(b *bundle) int {
			return where(b.byType["Observation"], func(o object) bool {
				v, u, ok := quantity(o)
				value, bound, same := ucumCompare(v, u, limit, unit)
				return ok && same && value > bound
			})
		})
		add("composite", "Observation", "/Observation?code-value-quantity="+q(code+"$gt"+text)+"&_count=20", "", func(b *bundle) int {
			return where(b.byType["Observation"], func(o object) bool { return coded(code)(o) && above(o) })
		})
	}
	top := spread(t.codes, 2)
	commonest := top[len(top)-1]
	for _, family := range names {
		want := fold(family)
		add("chain", "Observation", "/Observation?subject:Patient.family="+q(family)+"&code="+q(commonest)+"&_count=20", "", func(b *bundle) int {
			for name := range families(b.byType["Patient"][0]) {
				if strings.HasPrefix(fold(name), want) {
					return where(b.byType["Observation"], coded(commonest))
				}
			}
			return 0
		})
	}
	for _, code := range spread(t.conditions, perKind) {
		add("has", "Patient", "/Patient?_has:Condition:patient:code="+q(code)+"&_count=20", "", func(b *bundle) int {
			return min(1, where(b.byType["Condition"], coded(code)))
		})
	}
	for _, gender := range []string{"female", "male"} {
		add("sort", "Patient", "/Patient?gender="+gender+"&_sort=birthdate&_count=20", "sorted:birthDate", func(b *bundle) int {
			return where(b.byType["Patient"], func(o object) bool { return str(o, "gender") == gender })
		})
	}
	size := func(resource string) func(*bundle) int {
		return func(b *bundle) int { return len(b.byType[resource]) }
	}
	for _, id := range ids {
		forPatient(id, "reference", "Observation", "/Observation?subject=Patient/{patient}&_count=20", "", size("Observation"))
		forPatient(id, "include", "MedicationRequest", "/MedicationRequest?patient=Patient/{patient}&_include=MedicationRequest:encounter&_count=20", "includes:encounter", size("MedicationRequest"))
		forPatient(id, "revinclude", "Encounter", "/Encounter?patient=Patient/{patient}&_revinclude=Condition:encounter&_count=20", "revincludes:encounter", size("Encounter"))
		forPatient(id, "include-iterate", "MedicationRequest", "/MedicationRequest?patient=Patient/{patient}&_include=MedicationRequest:encounter&_include:iterate=Encounter:service-provider&_count=20", "includes:encounter,serviceProvider", size("MedicationRequest"))
		forPatient(id, "compartment", "Condition", "/Patient/{patient}/Condition?_count=20", "", size("Condition"))
		forPatient(id, "everything", "Patient", "/Patient/{patient}/$everything", "everything", func(*bundle) int { return 0 })
	}
	return out
}

// everythingTypes are the types whose every resource in a patient's file is in the patient's
// compartment, so an $everything must return all of them.
var everythingTypes = []string{"Patient", "Observation", "Condition", "Encounter", "Procedure", "Immunization", "MedicationRequest", "DiagnosticReport", "AllergyIntolerance"}

// Describe reads every file and makes the manifest.
func Describe(dir string, settings Settings) (*Manifest, error) {
	shared, patients, err := Files(dir)
	if err != nil {
		return nil, err
	}
	return describe(shared, patients, settings)
}

func describe(shared, patients []string, settings Settings) (*Manifest, error) {
	m := &Manifest{Version: ManifestVersion, Settings: settings, Resources: map[string]int{}, Files: len(shared) + len(patients)}
	once := map[string]bool{}
	for _, path := range shared {
		_, requests, size, err := readBundle(path)
		if err != nil {
			return nil, err
		}
		m.TotalBytes += size
		for _, r := range requests {
			if condition := str(r, "ifNoneExist"); condition != "" {
				key := str(r, "type") + "?" + condition
				if once[key] {
					continue
				}
				once[key] = true
			}
			m.Resources[str(r, "type")]++
		}
	}
	all := newTally()
	type size struct {
		id string
		n  int
	}
	var sizes []size
	err := each(patients, count, func(b *bundle, bytes int64, t *tally) {
		all.add(t)
		n := 0
		for resource, items := range b.byType {
			m.Resources[resource] += len(items)
			n += len(items)
		}
		// Only a patient with some of everything makes a useful include or $everything.
		if len(b.byType["MedicationRequest"]) > 0 && len(b.byType["Condition"]) > 0 {
			sizes = append(sizes, size{b.id, n})
		}
		m.TotalBytes += bytes
		m.LargestBytes = max(m.LargestBytes, bytes)
	})
	if err != nil {
		return nil, err
	}
	if len(sizes) == 0 {
		return nil, fmt.Errorf("no patient has both a MedicationRequest and a Condition")
	}
	// From small records to large, leaving out the last twentieth: one huge record would otherwise
	// be a fifth of every patient workload.
	slices.SortFunc(sizes, func(a, b size) int { return cmp.Or(cmp.Compare(a.n, b.n), strings.Compare(a.id, b.id)) })
	sizes = sizes[:max(1, len(sizes)*19/20)]
	var ids []string
	for i := range min(perKind, len(sizes)) {
		ids = append(ids, sizes[i*(len(sizes)-1)/max(1, min(perKind, len(sizes))-1)].id)
	}

	cases := choose(all, ids)
	// visit runs on many patients at once and merge writes the cases, so visit reads only these.
	matchers := make([]func(*bundle) int, len(cases))
	for i, c := range cases {
		matchers[i] = c.matches
	}
	err = each(patients, func(b *bundle) []int {
		out := make([]int, len(matchers))
		for i, match := range matchers {
			out[i] = match(b)
		}
		return out
	}, func(b *bundle, _ int64, got []int) {
		for i := range cases {
			cases[i].Expect += got[i]
			if cases[i].Check == "everything" && b.id == cases[i].Patient {
				cases[i].Counts = map[string]int{}
				for _, resource := range everythingTypes {
					cases[i].Counts[resource] = len(b.byType[resource])
				}
			}
		}
	})
	if err != nil {
		return nil, err
	}
	for _, c := range cases {
		m.Cases = append(m.Cases, c.Case)
	}
	for _, n := range m.Resources {
		m.TotalResources += n
	}
	return m, nil
}
