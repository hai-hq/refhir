package main

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"sync"
	"sync/atomic"
	"time"

	"golang.org/x/sync/errgroup"

	"github.com/hai-hq/refhir/bench/internal/dataset"
	"github.com/hai-hq/refhir/bench/internal/fhir"
)

// What the suite writes must never be an answer to a search of the data set, whose number of
// matches is known. So its resources have a code system, a family name and patients of their own,
// no gender, and dates that no Synthea record reaches.
const (
	benchSystem = "http://bench.refhir.invalid/codes"
	benchFamily = "Refhirbench"
	benchDate   = "1950-01-01T00:00:00Z"
)

// crudTypes are the types of the CRUD workload.
var crudTypes = []string{"Patient", "Encounter", "Observation", "Condition", "MedicationRequest", "Procedure", "Immunization", "AllergyIntolerance", "DiagnosticReport"}

type object = map[string]any

func concept(code string) object {
	return object{"coding": []any{object{"system": benchSystem, "code": code}}}
}

// build is a valid resource of a type, about a patient. mark is a value to find again in what the
// server returns.
func build(resource, patient, mark string) object {
	subject := object{"reference": "Patient/" + patient}
	r := object{"resourceType": resource, "identifier": []any{object{"system": benchSystem, "value": mark}}}
	switch resource {
	case "Patient":
		r["name"] = []any{object{"family": benchFamily, "given": []any{mark}}}
		r["active"] = true
	case "Encounter":
		r["status"], r["class"] = "finished", object{"system": benchSystem, "code": "AMB"}
		r["subject"], r["period"] = subject, object{"start": benchDate, "end": benchDate}
	case "Observation":
		r["status"], r["code"], r["subject"], r["effectiveDateTime"] = "final", concept("obs"), subject, benchDate
		r["valueQuantity"] = object{"value": 42, "unit": "bench", "system": benchSystem, "code": "bench"}
	case "Condition":
		r["subject"], r["code"], r["onsetDateTime"] = subject, concept("cond"), benchDate
		r["clinicalStatus"] = object{"coding": []any{object{"system": "http://terminology.hl7.org/CodeSystem/condition-clinical", "code": "active"}}}
	case "MedicationRequest":
		r["status"], r["intent"], r["subject"], r["authoredOn"] = "active", "order", subject, benchDate
		r["medicationCodeableConcept"] = concept("med")
	case "Procedure":
		r["status"], r["subject"], r["code"], r["performedDateTime"] = "completed", subject, concept("proc"), benchDate
	case "Immunization":
		r["status"], r["vaccineCode"], r["patient"], r["occurrenceDateTime"] = "completed", concept("vacc"), subject, benchDate
	case "AllergyIntolerance":
		r["patient"], r["code"] = subject, concept("allergy")
		r["clinicalStatus"] = object{"coding": []any{object{"system": "http://terminology.hl7.org/CodeSystem/allergyintolerance-clinical", "code": "active"}}}
	case "DiagnosticReport":
		r["status"], r["code"], r["subject"], r["effectiveDateTime"] = "final", concept("report"), subject, benchDate
	}
	return r
}

func encode(r object) []byte {
	data, _ := json.Marshal(r)
	return data
}

// item is a stored resource that the workloads read and change.
type item struct {
	id string
	// first is the version it was created at.
	first string
}

// poolSize is how many resources of each type are read, updated and patched in turn. It is larger
// than the number of writes in flight on one type, so that writes do not wait for each other.
const poolSize = 200

// stock is what the suite made for its own use.
type stock struct {
	patients []item
	pool     map[string][]item
	serial   atomic.Int64
	started  int64
	// The searches of the mixed workload, found once.
	once     sync.Once
	searches [][]dataset.Case
}

func newStock(ctx context.Context, b *bench) (*stock, error) {
	s := &stock{pool: map[string][]item{}, started: time.Now().UnixNano()}
	var err error
	if s.patients, err = s.create(ctx, b.c, "Patient", poolSize); err != nil {
		return nil, err
	}
	for _, resource := range crudTypes {
		if s.pool[resource], err = s.create(ctx, b.c, resource, poolSize); err != nil {
			return nil, err
		}
	}
	return s, nil
}

func (s *stock) mark() string { return fmt.Sprintf("bench-%x-%d", s.started, s.serial.Add(1)) }

func (s *stock) patient(n int64) string {
	if len(s.patients) == 0 {
		return ""
	}
	return s.patients[int(n)%len(s.patients)].id
}

// create stores n resources outside any measurement.
func (s *stock) create(ctx context.Context, c *fhir.Client, resource string, n int) ([]item, error) {
	out := make([]item, n)
	group, ctx := errgroup.WithContext(ctx)
	group.SetLimit(8)
	for i := range n {
		group.Go(func() error {
			resp, err := c.Write(ctx, http.MethodPost, "/"+resource, encode(build(resource, s.patient(int64(i)), s.mark())), nil)
			if err != nil {
				return err
			}
			var got fhir.Resource
			if resp.Status != http.StatusCreated {
				return fmt.Errorf("create %s: HTTP %d: %s", resource, resp.Status, fhir.Diagnostics(resp.Body))
			}
			if err := json.Unmarshal(resp.Body, &got); err != nil {
				return err
			}
			out[i] = item{got.ID, got.Meta.VersionID}
			return nil
		})
	}
	return out, group.Wait()
}
