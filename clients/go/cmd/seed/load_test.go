package main

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestLoadLibrary(t *testing.T) {
	dir := libraryDir()
	resources, err := loadResources(dir)
	if err != nil {
		t.Fatal(err)
	}
	if len(resources) < 10 {
		t.Fatalf("expected at least 10 resources, got %d", len(resources))
	}
	keys := make(map[string]bool)
	for _, resource := range resources {
		key, err := resourceKey(resource)
		if err != nil {
			t.Fatal(err)
		}
		if keys[key] {
			t.Fatalf("duplicate %s after sort", key)
		}
		keys[key] = true
	}
	if !keys["Organization/demo-org"] || !keys["Patient/demo-patient-3"] {
		t.Fatalf("missing expected demo resources: %v", keys)
	}
}

func TestInvalidJSONIncludesPath(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "bad.json")
	if err := os.WriteFile(path, []byte("{"), 0o644); err != nil {
		t.Fatal(err)
	}
	_, err := loadResources(dir)
	if err == nil || !strings.Contains(err.Error(), "bad.json") {
		t.Fatalf("expected bad.json in error, got %v", err)
	}
}

func TestTheDigitsOfADecimalAreSent(t *testing.T) {
	dir := t.TempDir()
	const quantity = `"valueQuantity":{"value":38.60}`
	const large = `"valueDecimal":3.14159265358979323846`
	data := `{"resourceType":"Observation","id":"o1",` + quantity +
		`,"extension":[{"url":"http://example.org/x",` + large + `}]}`
	if err := os.WriteFile(filepath.Join(dir, "o1.json"), []byte(data), 0o644); err != nil {
		t.Fatal(err)
	}
	resources, err := loadResources(dir)
	if err != nil {
		t.Fatal(err)
	}
	sent, err := json.Marshal(transactionBundle(resources))
	if err != nil {
		t.Fatal(err)
	}
	for _, want := range []string{quantity, large} {
		if !strings.Contains(string(sent), want) {
			t.Fatalf("%s is not in %s", want, sent)
		}
	}
}

func TestMoreAfterTheJSONIsRefused(t *testing.T) {
	if _, err := parseJSONFile([]byte(`{"resourceType":"Patient","id":"p1"} {}`)); err == nil {
		t.Fatal("expected an error")
	}
}

func TestFlattenBundle(t *testing.T) {
	bundle := map[string]any{
		"resourceType": "Bundle",
		"entry": []any{
			map[string]any{
				"resource": map[string]any{
					"resourceType": "Patient",
					"id":           "p1",
				},
			},
		},
	}
	out := flattenBundle(bundle)
	if len(out) != 1 || out[0]["id"] != "p1" {
		t.Fatalf("flatten: %v", out)
	}
}

// libraryDir is relative to this package's folder, which is where go test runs the tests.
// runtime.Caller does not give a real folder when the tests are built with -trimpath.
func libraryDir() string {
	return filepath.Join("..", "..", "..", "..", "fixtures", "mock-fhir", "library")
}
