package dataset

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/hai-hq/refhir/bench/internal/fhir"
)

func entry(resource string, condition string) string {
	return fmt.Sprintf(`{"resource": %s, "request": {"ifNoneExist": %q}}`, resource, condition)
}

func writeSet(t *testing.T) string {
	t.Helper()
	dir := t.TempDir()
	for _, shard := range []string{"shard-0000", "shard-0001"} {
		fhir := filepath.Join(dir, shard, "fhir")
		if err := os.MkdirAll(fhir, 0o755); err != nil {
			t.Fatal(err)
		}
		put := func(name string, entries ...string) {
			body := `{"resourceType": "Bundle", "entry": [` + strings.Join(entries, ",") + `]}`
			if err := os.WriteFile(filepath.Join(fhir, name), []byte(body), 0o644); err != nil {
				t.Fatal(err)
			}
		}
		// Both shards bring the same hospital: the server stores it once.
		put("hospitalInformation1.json", entry(`{"resourceType": "Organization"}`, "identifier=x|h1"))
		var entries []string
		entries = append(entries, entry(fmt.Sprintf(`{"resourceType": "Patient", "gender": "female", "birthDate": "1980-01-01",
			"identifier": [{"system": %q, "value": %q}], "name": [{"family": "Muñoz%s"}]}`, SyntheaID, shard, shard[9:]), ""))
		entries = append(entries, entry(`{"resourceType": "Condition", "code": {"coding": [{"system": "s", "code": "c"}]}}`, ""))
		entries = append(entries, entry(`{"resourceType": "MedicationRequest"}`, ""))
		for i := range 30 {
			entries = append(entries, entry(fmt.Sprintf(`{"resourceType": "Observation", "effectiveDateTime": "2020-01-01T23:30:00-01:00",
				"code": {"coding": [{"system": "l", "code": "w"}]},
				"valueQuantity": {"value": %d, "system": "http://unitsofmeasure.org", "code": "kg"}}`, i), ""))
		}
		put("patient.json", entries...)
	}
	return dir
}

func TestDescribe(t *testing.T) {
	m, err := Describe(writeSet(t), Settings{Scale: "test"})
	if err != nil {
		t.Fatal(err)
	}
	want := map[string]int{"Organization": 1, "Patient": 2, "Observation": 60, "Condition": 2, "MedicationRequest": 2}
	for resource, n := range want {
		if m.Resources[resource] != n {
			t.Errorf("%d %s, want %d", m.Resources[resource], resource, n)
		}
	}
	expect := map[string]int{}
	for _, c := range m.Cases {
		expect[c.Name] = c.Expect
		if c.Name == "date" && !strings.Contains(c.Path, "ge2020-01-02T00:00:00Z") {
			t.Errorf("the day of a time with an offset is the day in UTC: %s", c.Path)
		}
		if c.Name == "composite" && c.Expect != 2*14 {
			t.Errorf("%s expects %d", c.Path, c.Expect) // above the median, 15 of 0 to 29
		}
	}
	for name, n := range map[string]int{"token": 60, "string": 1, "date": 60, "has": 2, "reference": 30} {
		if expect[name] != n {
			t.Errorf("%s expects %d matches, want %d", name, expect[name], n)
		}
	}
}

func TestFoldIgnoresCaseAndAccents(t *testing.T) {
	if fold("Muñoz") != fold("MUNOZ") {
		t.Errorf("%q and %q", fold("Muñoz"), fold("MUNOZ"))
	}
}

// A success with the wrong content is an error, whichever part of it is wrong.
func TestRunRejectsWrongContent(t *testing.T) {
	var body string
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) { fmt.Fprint(w, body) }))
	defer server.Close()
	c := fhir.New(server.URL, []string{server.URL}, nil, 1)
	bundle := func(total int, entries ...any) string {
		data, _ := json.Marshal(map[string]any{"resourceType": "Bundle", "total": total, "entry": entries})
		return string(data)
	}
	resource := func(kind, id, mode string, more map[string]any) any {
		r := map[string]any{"resourceType": kind, "id": id}
		for key, value := range more {
			r[key] = value
		}
		return map[string]any{"resource": r, "search": map[string]any{"mode": mode}}
	}
	encounter := map[string]any{"encounter": map[string]any{"reference": "Encounter/e1"}}
	for _, test := range []struct {
		name, body string
		c          Case
		ok         bool
	}{
		{"right", bundle(1, resource("Patient", "a", "match", nil)), Case{Type: "Patient", Expect: 1}, true},
		{"wrong total", bundle(2, resource("Patient", "a", "match", nil)), Case{Type: "Patient", Expect: 1}, false},
		{"missing entry", bundle(1), Case{Type: "Patient", Expect: 1}, false},
		{"wrong type", bundle(1, resource("Group", "a", "match", nil)), Case{Type: "Patient", Expect: 1}, false},
		{"out of order", bundle(2, resource("Patient", "a", "match", map[string]any{"birthDate": "2000"}), resource("Patient", "b", "match", map[string]any{"birthDate": "1990"})), Case{Type: "Patient", Expect: 2, Check: "sorted:birthDate"}, false},
		{"included", bundle(1, resource("Condition", "a", "match", encounter), resource("Encounter", "e1", "include", nil)), Case{Type: "Condition", Expect: 1, Check: "includes:encounter"}, true},
		{"not included", bundle(1, resource("Condition", "a", "match", encounter)), Case{Type: "Condition", Expect: 1, Check: "includes:encounter"}, false},
		{"included too much", bundle(1, resource("Condition", "a", "match", encounter), resource("Encounter", "e1", "include", nil), resource("Encounter", "e2", "include", nil)), Case{Type: "Condition", Expect: 1, Check: "includes:encounter"}, false},
		{"short everything", bundle(1, resource("Patient", "a", "match", nil)), Case{Type: "Patient", Check: "everything", Counts: map[string]int{"Patient": 1, "Condition": 1}}, false},
	} {
		body = test.body
		if err := test.c.Run(context.Background(), c); (err == nil) != test.ok {
			t.Errorf("%s: %v", test.name, err)
		}
	}
}
