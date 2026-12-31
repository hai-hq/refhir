package dataset

import (
	"cmp"
	"encoding/json"
	"fmt"
	"maps"
	"net/url"
	"os"
	"path/filepath"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"time"
	"unicode"
)

// ManifestDVersion is the version of manifest-d.json. Raise it as ManifestVersion.
const ManifestDVersion = 2

// ManifestD holds the search cases of Suite D with the answer each must give. It is a file of its
// own, so that manifest.json and the prepared databases made from it stay the same.
type ManifestD struct {
	Version int    `json:"version"`
	Cases   []Case `json:"cases"`
}

// The kinds of search of Suite D-1, by the names in manifest-d.json.
var (
	// DKinds run in the search workloads of Suite D.
	DKinds = []string{"broad", "text", "content", "contains", "sort-date", "total-large",
		"weight-gt", "weight-gt-ucum", "weight-ap", "weight-composite", "bp-composite",
		"subject", "subject-include", "subject-revinclude"}
	// PagingKind is the search the paging cell pages through.
	PagingKind = "paging"
)

// LargeTotal is the number of matches above which a search counts as large.
const LargeTotal = 10000

const (
	weightCode = "http://loinc.org|29463-7"
	ucum       = "http://unitsofmeasure.org"
	vitals     = "http://terminology.hl7.org/CodeSystem/observation-category|vital-signs"
	laboratory = "http://terminology.hl7.org/CodeSystem/observation-category|laboratory"
)

// dTally is what the first pass counts, to choose the values of the Suite D cases from.
type dTally struct {
	days     map[string]int            // days of final vital signs
	codes    map[string]int            // Observation codes
	words    map[string]map[string]int // resource type → word of code.text → resources
	narrated map[string]int            // words of the CarePlan narrative → resources
	grams    map[string]int            // four letters of a patient name → patients
}

func newDTally() *dTally {
	return &dTally{map[string]int{}, map[string]int{}, map[string]map[string]int{}, map[string]int{}, map[string]int{}}
}

func (t *dTally) add(o *dTally) {
	for _, pair := range [][2]map[string]int{{t.days, o.days}, {t.codes, o.codes}, {t.narrated, o.narrated}, {t.grams, o.grams}} {
		for key, n := range pair[1] {
			pair[0][key] += n
		}
	}
	for resource, words := range o.words {
		if t.words[resource] == nil {
			t.words[resource] = map[string]int{}
		}
		for w, n := range words {
			t.words[resource][w] += n
		}
	}
}

var tag = regexp.MustCompile(`<[^>]*>`)

// narrative is the text of a resource's narrative, without its markup.
func narrative(r object) string {
	return tag.ReplaceAllString(str(child(r, "text"), "div"), " ")
}

// words splits text into runs of letters and digits, folded.
func words(text string) []string {
	return strings.FieldsFunc(fold(text), func(r rune) bool { return !unicode.IsLetter(r) && !unicode.IsDigit(r) })
}

// candidate is a word that can be a search value: letters only, long enough to be selective.
func candidate(w string, least int) bool {
	if len(w) < least {
		return false
	}
	for _, r := range w {
		if r < 'a' || r > 'z' {
			return false
		}
	}
	return true
}

func distinct(items []string) []string {
	slices.Sort(items)
	return slices.Compact(items)
}

func countD(b *bundle) *dTally {
	t := newDTally()
	for _, o := range b.byType["Observation"] {
		for _, code := range codings(o, "code") {
			t.codes[code]++
		}
		if at, ok := effective(o); ok && str(o, "status") == "final" && slices.Contains(categories(o), vitals) {
			t.days[at.UTC().Format(time.DateOnly)]++
		}
	}
	for _, resource := range []string{"Condition", "Observation"} {
		for _, r := range b.byType[resource] {
			for _, w := range distinct(words(str(child(r, "code"), "text"))) {
				if candidate(w, 5) {
					if t.words[resource] == nil {
						t.words[resource] = map[string]int{}
					}
					t.words[resource][w]++
				}
			}
		}
	}
	for _, r := range b.byType["CarePlan"] {
		for _, w := range distinct(words(narrative(r))) {
			if candidate(w, 5) {
				t.narrated[w]++
			}
		}
	}
	var grams []string
	for _, name := range list(b.byType["Patient"][0], "name") {
		family := fold(str(name, "family"))
		for i := 0; i+4 <= len(family); i++ {
			if g := family[i : i+4]; candidate(g, 4) {
				grams = append(grams, g)
			}
		}
	}
	for _, g := range distinct(grams) {
		t.grams[g]++
	}
	return t
}

// strings of a resource: every string value, or only those of display, text and div.
func allStrings(v any, textOnly bool, key string, out *[]string) {
	switch x := v.(type) {
	case string:
		if !textOnly || key == "display" || key == "text" || key == "div" {
			*out = append(*out, x)
		}
	case map[string]any:
		for k, item := range x {
			if k == "text" && textOnly {
				if m, ok := item.(map[string]any); ok { // a narrative: its div
					allStrings(m["div"], true, "div", out)
					continue
				}
			}
			allStrings(item, textOnly, k, out)
		}
	case []any:
		for _, item := range x {
			allStrings(item, textOnly, key, out)
		}
	}
}

// startsWord reports whether a word of text starts with w. This is how _text and _content match
// with text rows on.
func startsWord(text, w string) bool {
	for _, each := range words(text) {
		if strings.HasPrefix(each, w) {
			return true
		}
	}
	return false
}

// holds reports whether the folded text holds w.
func holds(text, w string) bool { return strings.Contains(fold(text), w) }

// lowered reports whether the lowercase text holds w, with its accents. This is how _text,
// _content and :contains match with text rows off.
func lowered(text, w string) bool { return strings.Contains(strings.ToLower(text), w) }

// agreeing counts the resources that match w in each of several ways. A case is kept only when
// every way gives one count, so that every arm and every reading of the parameter agrees on it.
type agreeing struct {
	Case
	match func(*bundle) []int
}

func anyOf(texts []string, w string, match func(string, string) bool) bool {
	return slices.ContainsFunc(texts, func(text string) bool { return match(text, w) })
}

// quantityOf is the value of a valueQuantity, its unit code, and whether its system is UCUM.
func quantityOf(q object) (float64, string, bool, bool) {
	v, ok := q["value"].(float64)
	return v, str(q, "code"), str(q, "system") == ucum, ok
}

// describeD makes the cases of Suite D.
func describeD(patients []string) ([]Case, error) {
	all := newDTally()
	if err := each(patients, countD, func(_ *bundle, _ int64, t *dTally) { all.add(t) }); err != nil {
		return nil, err
	}
	q := url.QueryEscape
	var cases []agreeing
	add := func(name, resource, path, check string, match func(*bundle) []int) {
		cases = append(cases, agreeing{Case{Name: name, Type: resource, Path: path, Check: check}, match})
	}
	one := func(n int) []int { return []int{n} }

	// Three broad clauses: a category, a status and a date, at a quarter, a half and three quarters
	// of the days.
	for _, p := range []float64{0.25, 0.5, 0.75} {
		days := slices.Sorted(maps.Keys(all.days))
		if len(days) == 0 {
			break
		}
		start, _ := time.Parse(time.DateOnly, quantileDay(days, all.days, p))
		path := "/Observation?category=" + q(vitals) + "&status=final&date=ge" + start.Format(time.RFC3339) + "&_count=20"
		add("broad", "Observation", path, "", func(b *bundle) []int {
			return one(where(b.byType["Observation"], func(o object) bool {
				at, ok := effective(o)
				return ok && !at.Before(start) && str(o, "status") == "final" && slices.Contains(categories(o), vitals)
			}))
		})
	}
	// _text on the narrative of CarePlan, the type that Synthea writes a narrative for.
	for _, w := range spread(all.narrated, 3*perKind) {
		add("text", "CarePlan", "/CarePlan?_text="+q(w)+"&_count=20", "", func(b *bundle) []int {
			var prefix, inside, lower int
			for _, r := range b.byType["CarePlan"] {
				text := narrative(r)
				prefix += btoi(startsWord(text, w))
				inside += btoi(holds(text, w))
				lower += btoi(lowered(text, w))
			}
			return []int{prefix, inside, lower}
		})
	}
	// _content on Condition and Observation, with words of their codes' text.
	for _, resource := range []string{"Condition", "Observation"} {
		for _, w := range spread(all.words[resource], 2*perKind) {
			add("content", resource, "/"+resource+"?_content="+q(w)+"&_count=20", "", func(b *bundle) []int {
				out := make([]int, 6)
				for _, both := range b.stringsOf(resource) {
					every, texts := both[0], both[1]
					out[0] += btoi(anyOf(every, w, startsWord))
					out[1] += btoi(anyOf(every, w, holds))
					out[2] += btoi(anyOf(texts, w, startsWord))
					out[3] += btoi(anyOf(texts, w, holds))
					out[4] += btoi(anyOf(every, w, lowered))
					out[5] += btoi(anyOf(texts, w, lowered))
				}
				return out
			})
		}
	}
	// :contains on Patient.name, with four letters of family names.
	for _, g := range spread(all.grams, 3*perKind) {
		add("contains", "Patient", "/Patient?name:contains="+q(g)+"&_count=20", "", func(b *bundle) []int {
			var narrow, wide []string
			for _, name := range list(b.byType["Patient"][0], "name") {
				narrow = append(narrow, str(name, "family"))
				for _, key := range []string{"given", "prefix", "suffix"} {
					items, _ := name[key].([]any)
					for _, item := range items {
						if s, ok := item.(string); ok {
							narrow = append(narrow, s)
						}
					}
				}
				wide = append(wide, str(name, "text"))
			}
			all := append(narrow, wide...)
			return []int{btoi(anyOf(narrow, g, holds)), btoi(anyOf(all, g, holds)), btoi(anyOf(narrow, g, lowered)), btoi(anyOf(all, g, lowered))}
		})
	}
	// _sort=-date on broad searches.
	for _, category := range []string{vitals, laboratory} {
		add("sort-date", "Observation", "/Observation?category="+q(category)+"&_sort=-date&_count=20", "sorted-desc:effectiveDateTime", func(b *bundle) []int {
			return one(where(b.byType["Observation"], func(o object) bool { return slices.Contains(categories(o), category) }))
		})
	}
	// _total=accurate and paging on codes with more than LargeTotal matches.
	codes := slices.SortedFunc(maps.Keys(all.codes), func(a, b string) int { return cmp.Or(cmp.Compare(all.codes[b], all.codes[a]), strings.Compare(a, b)) })
	for _, code := range codes[:min(perKind, len(codes))] {
		if all.codes[code] <= LargeTotal {
			break
		}
		add("total-large", "Observation", "/Observation?code="+q(code)+"&_total=accurate&_count=20", "", func(b *bundle) []int {
			return one(where(b.byType["Observation"], coded(code)))
		})
	}
	if len(codes) > 0 {
		code := codes[0]
		add(PagingKind, "Observation", "/Observation?code="+q(code)+"&_count=1000", "", func(b *bundle) []int {
			return one(where(b.byType["Observation"], coded(code)))
		})
	}
	// Quantities on body weight. The server compares a stored value as an exact number, so gt80
	// finds the values above 80. ap80 takes the values within 10%, from 72 to 88. A search in a UCUM
	// unit also finds the values of the same dimension in other units.
	weights := func(keep func(v float64, unit string, isUCUM bool) bool) func(*bundle) []int {
		return func(b *bundle) []int {
			return one(where(b.byType["Observation"], func(o object) bool {
				v, unit, isUCUM, ok := quantityOf(child(o, "valueQuantity"))
				return ok && coded(weightCode)(o) && keep(v, unit, isUCUM)
			}))
		}
	}
	gtKg := func(v float64, unit string, isUCUM bool) bool {
		value, bound, same := ucumCompare(v, unit, 80, "kg")
		return isUCUM && same && value > bound
	}
	apKg := func(v float64, unit string, isUCUM bool) bool {
		low, lowBound, same := ucumCompare(v, unit, 72, "kg")
		_, highBound, _ := ucumCompare(v, unit, 88, "kg")
		return isUCUM && same && low >= lowBound && low <= highBound
	}
	kg := "|" + ucum + "|kg"
	add("weight-gt", "Observation", "/Observation?code="+q(weightCode)+"&value-quantity=gt80&_count=20", "", weights(func(v float64, _ string, _ bool) bool { return v > 80 }))
	add("weight-gt-ucum", "Observation", "/Observation?code="+q(weightCode)+"&value-quantity="+q("gt80"+kg)+"&_count=20", "", weights(gtKg))
	add("weight-ap", "Observation", "/Observation?code="+q(weightCode)+"&value-quantity="+q("ap80"+kg)+"&_count=20", "", weights(apKg))
	// A composite compares in the unit of the search only.
	add("weight-composite", "Observation", "/Observation?code-value-quantity="+q(weightCode+"$gt80"+kg)+"&_count=20", "", weights(func(v float64, unit string, isUCUM bool) bool { return isUCUM && unit == "kg" && v > 80 }))
	// Blood pressure: only a composite can say that one component has both the code and the value.
	for _, bp := range []struct {
		code  string
		limit float64
	}{{"http://loinc.org|8480-6", 140}, {"http://loinc.org|8462-4", 90}} {
		value := "gt" + strconv.FormatFloat(bp.limit, 'f', -1, 64) + "|" + ucum + "|mm[Hg]"
		add("bp-composite", "Observation", "/Observation?component-code-value-quantity="+q(bp.code+"$"+value)+"&_count=20", "", func(b *bundle) []int {
			return one(where(b.byType["Observation"], func(o object) bool {
				for _, c := range list(o, "component") {
					v, unit, isUCUM, ok := quantityOf(child(c, "valueQuantity"))
					if ok && isUCUM && unit == "mm[Hg]" && v > bp.limit && slices.Contains(codings(c, "code"), bp.code) {
						return true
					}
				}
				return false
			}))
		})
	}

	matchers := make([]func(*bundle) []int, len(cases))
	for i, c := range cases {
		matchers[i] = c.match
	}
	counts := make([][]int, len(cases))
	err := each(patients, func(b *bundle) [][]int {
		out := make([][]int, len(matchers))
		for i, match := range matchers {
			out[i] = match(b)
		}
		return out
	}, func(_ *bundle, _ int64, got [][]int) {
		for i := range got {
			if counts[i] == nil {
				counts[i] = make([]int, len(got[i]))
			}
			for j, n := range got[i] {
				counts[i][j] += n
			}
		}
	})
	if err != nil {
		return nil, err
	}
	kept := map[string]int{}
	var out []Case
	for i, c := range cases {
		if len(counts[i]) == 0 || slices.Min(counts[i]) != slices.Max(counts[i]) {
			continue // the ways of matching disagree on this value
		}
		c.Expect = counts[i][0]
		if limit := map[string]int{"text": perKind, "content": perKind, "contains": perKind}[c.Name]; limit > 0 {
			if c.Expect == 0 || kept[c.Name+c.Type] >= limit {
				continue
			}
		}
		kept[c.Name+c.Type]++
		out = append(out, c.Case)
	}
	return out, nil
}

// stringsOf gives, for each resource of the type, its strings: every one, and those of display, text
// and div. A bundle is read by one goroutine, so it keeps them for the next case.
func (b *bundle) stringsOf(resource string) [][2][]string {
	if got, ok := b.texts[resource]; ok {
		return got
	}
	out := make([][2][]string, 0, len(b.byType[resource]))
	for _, r := range b.byType[resource] {
		var every, texts []string
		allStrings(map[string]any(r), false, "", &every)
		allStrings(map[string]any(r), true, "", &texts)
		out = append(out, [2][]string{every, texts})
	}
	if b.texts == nil {
		b.texts = map[string][][2][]string{}
	}
	b.texts[resource] = out
	return out
}

// categories are the system|code pairs of every category of a resource: a list of CodeableConcepts.
func categories(o object) []string {
	var out []string
	for _, c := range list(o, "category") {
		for _, coding := range list(c, "coding") {
			out = append(out, str(coding, "system")+"|"+str(coding, "code"))
		}
	}
	return out
}

func btoi(b bool) int {
	if b {
		return 1
	}
	return 0
}

// quantileDay is the day that a share p of the counted resources is on or before.
func quantileDay(days []string, counts map[string]int, p float64) string {
	total := 0
	for _, d := range days {
		total += counts[d]
	}
	left := int(p * float64(total))
	for _, d := range days {
		if left -= counts[d]; left < 0 {
			return d
		}
	}
	return days[len(days)-1]
}

// subjectKinds maps a Suite A case of one patient to the Suite D kind that searches by subject.
var subjectKinds = map[string]string{"reference": "subject", "include": "subject-include", "revinclude": "subject-revinclude"}

// SubjectCases makes Suite D cases from Suite A cases of one patient whose paths already hold the
// server's id. Each searches by subject, not patient: patient reads the resource it names, so a
// search index cannot answer it. In Synthea data both name the same patient, so Expect stays.
func SubjectCases(resolved []Case) []Case {
	var out []Case
	for _, c := range resolved {
		kind, ok := subjectKinds[c.Name]
		if !ok || strings.Contains(c.Path, "{patient}") {
			continue
		}
		c.Name = kind
		c.Path = strings.Replace(c.Path, "?patient=Patient/", "?subject=Patient/", 1)
		out = append(out, c)
	}
	return out
}

// DescribeD makes manifest-d.json for the Bundles of a data set, or of one tenant.
func DescribeD(dir string, tenant *Tenant) (*ManifestD, error) {
	var patients []string
	var err error
	if tenant != nil {
		_, patients, err = FilesOf(dir, *tenant)
	} else {
		_, patients, err = Files(dir)
	}
	if err != nil {
		return nil, err
	}
	cases, err := describeD(patients)
	if err != nil {
		return nil, err
	}
	return &ManifestD{Version: ManifestDVersion, Cases: cases}, nil
}

// ReadD loads dir/manifest-d.json.
func ReadD(dir string) (*ManifestD, error) {
	path := filepath.Join(dir, "manifest-d.json")
	data, err := os.ReadFile(path)
	if err != nil {
		return nil, fmt.Errorf("%w: run `go run ./data manifest-d --dir %s`", err, dir)
	}
	var m ManifestD
	if err := json.Unmarshal(data, &m); err != nil {
		return nil, fmt.Errorf("%s: %w", path, err)
	}
	if m.Version != ManifestDVersion {
		return nil, fmt.Errorf("%s: version %d, and this harness reads version %d: run `go run ./data manifest-d --dir %s`", path, m.Version, ManifestDVersion, dir)
	}
	return &m, nil
}
