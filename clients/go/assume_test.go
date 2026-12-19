package refhir

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"strings"
	"testing"
	"time"
)

func TestFingerprintIsTheServersOfTheResourcesAndTheirVersions(t *testing.T) {
	bundle := json.RawMessage(`{"resourceType": "Bundle", "entry": [
		{"resource": {"resourceType": "Patient", "id": "p", "meta": {"versionId": "1"}}, "search": {"mode": "include"}},
		{"resource": {"resourceType": "AllergyIntolerance", "id": "a", "meta": {"versionId": "3"}}},
		{"resource": {"resourceType": "OperationOutcome"}, "search": {"mode": "outcome"}}
	]}`)
	got, err := Fingerprint(bundle)
	if err != nil {
		t.Fatal(err)
	}
	// The same lines the server's own test spells out (crates/fhir/src/assume.rs).
	sum := sha256.Sum256([]byte("AllergyIntolerance/a@3\nPatient/p@1"))
	if want := hex.EncodeToString(sum[:]); got != want {
		t.Fatalf("fingerprint %s, want %s", got, want)
	}
	nothing, _ := Fingerprint(nil)
	empty, _ := Fingerprint(json.RawMessage(`{"resourceType": "Bundle", "total": 0}`))
	if nothing != empty || nothing != "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855" {
		t.Fatalf("no result %s and an empty one %s should be the SHA-256 of nothing", nothing, empty)
	}
	one, _ := Fingerprint(json.RawMessage(`{"resourceType": "Patient", "id": "p", "meta": {"versionId": "7"}}`))
	sum = sha256.Sum256([]byte("Patient/p@7"))
	if one != hex.EncodeToString(sum[:]) {
		t.Fatalf("a read's fingerprint is of the one resource: %s", one)
	}
}

func observationJSON(id, subject string) json.RawMessage {
	return json.RawMessage(`{"resourceType": "Observation", "id": "` + id + `", "status": "final",
		"subject": {"reference": "Patient/` + subject + `"},
		"code": {"coding": [{"system": "http://loinc.org", "code": "8480-6"}]}}`)
}

func TestAWriteThatAssumesALiveQueryIsRefusedWhenItsResultChanged(t *testing.T) {
	base := startServer(t, "--update-as-create")
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	agent, err := Dial(ctx, base)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { agent.Close() })
	nurse, err := Dial(ctx, base)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { nurse.Close() })
	if _, err := agent.Update(ctx, "Patient", "p1", patientJSON("p1", "Ann"), ""); err != nil {
		t.Fatal(err)
	}

	readings, err := agent.Search(ctx, "Observation", map[string]string{"subject": "Patient/p1"})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { readings.Close() })
	// The agent decides on what the live query holds now.
	basis, err := readings.Assumption()
	if err != nil {
		t.Fatal(err)
	}

	// Unchanged, the write commits.
	if _, err := agent.Update(ctx, "Patient", "p1", patientJSON("p1", "Ann"), "", Assume(basis)); err != nil {
		t.Fatalf("an unchanged result: %v", err)
	}

	// A reading joins the result while the agent reasons. The push reaches the agent's watch, but
	// the agent decided on the result before it.
	if _, err := nurse.Update(ctx, "Observation", "o1", observationJSON("o1", "p1"), ""); err != nil {
		t.Fatal(err)
	}
	if _, err := readings.Next(ctx); err != nil {
		t.Fatal(err)
	}
	_, err = agent.Update(ctx, "Patient", "p1", patientJSON("p1", "Bee"), "", Assume(basis))
	var refused *OutcomeError
	if !errors.As(err, &refused) {
		t.Fatalf("the write was not refused: %v", err)
	}
	if !strings.Contains(string(refused.Outcome), "Observation?subject=Patient/p1") ||
		!strings.Contains(string(refused.Outcome), `"conflict"`) {
		t.Fatalf("the refusal should name the query: %s", refused.Outcome)
	}

	// Taken again from the newer result, it commits.
	again, err := readings.Assumption()
	if err != nil {
		t.Fatal(err)
	}
	if _, err := agent.Update(ctx, "Patient", "p1", patientJSON("p1", "Bee"), "", Assume(again)); err != nil {
		t.Fatalf("the current result: %v", err)
	}
}
