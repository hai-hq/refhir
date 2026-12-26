package dataset

import (
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"slices"
	"strings"
	"testing"
)

// writeD is a data set of one shard with the resources the Suite D cases count.
func writeD(t *testing.T) string {
	t.Helper()
	dir := t.TempDir()
	fhirDir := filepath.Join(dir, "shard-0000", "fhir")
	if err := os.MkdirAll(fhirDir, 0o755); err != nil {
		t.Fatal(err)
	}
	entries := []string{entry(fmt.Sprintf(`{"resourceType": "Patient", "identifier": [{"system": %q, "value": "p1"}], "name": [{"family": "Hernandez"}]}`, SyntheaID), "")}
	weight := func(value float64, unit, system string) string {
		return entry(fmt.Sprintf(`{"resourceType": "Observation", "status": "final", "effectiveDateTime": "2020-01-01T10:00:00Z",
			"category": [{"coding": [{"system": "http://terminology.hl7.org/CodeSystem/observation-category", "code": "vital-signs"}]}],
			"code": {"coding": [{"system": "http://loinc.org", "code": "29463-7"}], "text": "Body weight"},
			"valueQuantity": {"value": %g, "unit": %q, "system": %q, "code": %q}}`, value, unit, system, unit), "")
	}
	for _, v := range []float64{70, 72, 79.9, 80, 85, 88, 88.5, 95} {
		entries = append(entries, weight(v, "kg", "http://unitsofmeasure.org"))
	}
	entries = append(entries, weight(90, "lb", "http://example.org/units"))
	entries = append(entries, weight(85000, "g", "http://unitsofmeasure.org"))
	entries = append(entries, entry(`{"resourceType": "CarePlan", "text": {"div": "<div>Care plan for dialysis.</div>"}}`, ""))
	body := `{"resourceType": "Bundle", "entry": [` + strings.Join(entries, ",") + `]}`
	if err := os.WriteFile(filepath.Join(fhirDir, "patient.json"), []byte(body), 0o644); err != nil {
		t.Fatal(err)
	}
	return dir
}

func TestDescribeDCountsQuantities(t *testing.T) {
	m, err := DescribeD(writeD(t), nil)
	if err != nil {
		t.Fatal(err)
	}
	got := map[string]Case{}
	for _, c := range m.Cases {
		got[c.Name] = c
	}
	// gt80 does not match 80: the server compares the stored number. ap80 is 72 to 88. A UCUM search
	// in kg finds 85000 g, and a composite does not.
	for name, want := range map[string]int{"weight-gt": 6, "weight-gt-ucum": 5, "weight-ap": 6, "weight-composite": 4} {
		if c, ok := got[name]; !ok || c.Expect != want {
			t.Errorf("%s expects %d, want %d", name, c.Expect, want)
		}
	}
	paging, ok := got[PagingKind]
	if !ok || !strings.Contains(paging.Path, "_count=1000") || paging.Expect != 10 {
		t.Errorf("paging: %+v", paging)
	}
	if c, ok := got["sort-date"]; ok && c.Check != "sorted-desc:effectiveDateTime" {
		t.Errorf("sort-date checks %q", c.Check)
	}
}

func TestTenantsSplitTheShards(t *testing.T) {
	dir := writeD(t)
	if tenants, err := ReadTenants(dir); err != nil || tenants != nil {
		t.Fatalf("no tenants.json gives no tenants: %v %v", tenants, err)
	}
	file := filepath.Join(dir, "tenants.json")
	for text, ok := range map[string]bool{
		`{"tenants":[{"name":"t1","shards":["shard-0000"]},{"name":"s1","shards":["shard-0001"]}]}`: true,
		`{"tenants":[{"name":"t1","shards":["shard-0000"]},{"name":"t1","shards":["shard-0001"]}]}`: false,
		`{"tenants":[{"name":"t1","shards":["shard-0000"]},{"name":"s1","shards":["shard-0000"]}]}`: false,
	} {
		if err := os.WriteFile(file, []byte(text), 0o644); err != nil {
			t.Fatal(err)
		}
		if tenants, err := ReadTenants(dir); (err == nil) != ok || ok && len(tenants) != 2 {
			t.Errorf("%s: %v, %v", text, tenants, err)
		}
	}
	_, patients, err := FilesOf(dir, Tenant{Name: "t1", Shards: []string{"shard-0000"}})
	if err != nil || len(patients) != 1 {
		t.Fatalf("t1 has %d patient files: %v", len(patients), err)
	}
	if _, _, err := FilesOf(dir, Tenant{Name: "t2", Shards: []string{"shard-0009"}}); err == nil {
		t.Fatal("a tenant with no shard on disk must be an error")
	}
}

func TestSubjectCasesSearchBySubject(t *testing.T) {
	resolved := []Case{
		{Name: "reference", Type: "Observation", Path: "/Observation?subject=Patient/p1&_count=20", Patient: "s1", Expect: 7},
		{Name: "include", Type: "MedicationRequest", Path: "/MedicationRequest?patient=Patient/p1&_include=MedicationRequest:encounter&_count=20", Patient: "s1", Expect: 3, Check: "includes:encounter"},
		{Name: "revinclude", Type: "Encounter", Path: "/Encounter?patient=Patient/p1&_revinclude=Condition:encounter&_count=20", Patient: "s1", Expect: 5, Check: "revincludes:encounter"},
		{Name: "include-iterate", Type: "MedicationRequest", Path: "/MedicationRequest?patient=Patient/p1&_include=MedicationRequest:encounter&_count=20", Patient: "s1", Expect: 3},
		{Name: "include", Type: "MedicationRequest", Path: "/MedicationRequest?patient=Patient/{patient}&_count=20", Patient: "s2", Expect: 1},
		{Name: "token", Type: "Observation", Path: "/Observation?code=x&_count=20", Expect: 9},
	}
	got := SubjectCases(resolved)
	want := []Case{
		{Name: "subject", Type: "Observation", Path: "/Observation?subject=Patient/p1&_count=20", Patient: "s1", Expect: 7},
		{Name: "subject-include", Type: "MedicationRequest", Path: "/MedicationRequest?subject=Patient/p1&_include=MedicationRequest:encounter&_count=20", Patient: "s1", Expect: 3, Check: "includes:encounter"},
		{Name: "subject-revinclude", Type: "Encounter", Path: "/Encounter?subject=Patient/p1&_revinclude=Condition:encounter&_count=20", Patient: "s1", Expect: 5, Check: "revincludes:encounter"},
	}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("SubjectCases:\n got %+v\nwant %+v", got, want)
	}
	for _, kind := range []string{"subject", "subject-include", "subject-revinclude"} {
		if !slices.Contains(DKinds, kind) {
			t.Errorf("DKinds has no %s", kind)
		}
	}
}

func TestContainsSkipsLettersAcrossAnAccent(t *testing.T) {
	dir := t.TempDir()
	fhirDir := filepath.Join(dir, "shard-0000", "fhir")
	if err := os.MkdirAll(fhirDir, 0o755); err != nil {
		t.Fatal(err)
	}
	patient := entry(fmt.Sprintf(`{"resourceType": "Patient", "identifier": [{"system": %q, "value": "p1"}], "name": [{"family": "Calderón"}]}`, SyntheaID), "")
	body := `{"resourceType": "Bundle", "entry": [` + patient + `]}`
	if err := os.WriteFile(filepath.Join(fhirDir, "patient.json"), []byte(body), 0o644); err != nil {
		t.Fatal(err)
	}
	m, err := DescribeD(dir, nil)
	if err != nil {
		t.Fatal(err)
	}
	kept := 0
	for _, c := range m.Cases {
		if c.Name != "contains" {
			continue
		}
		kept++
		if strings.Contains(c.Path, "dero") || strings.Contains(c.Path, "eron") {
			t.Errorf("%s: text rows off and on give different counts", c.Path)
		}
	}
	if kept == 0 {
		t.Error("no contains case from the letters before the accent")
	}
}
