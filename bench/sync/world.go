package main

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"slices"
	"strings"
)

// The suite's data is small and its own, so that the harness can work out every result exactly.
// There are two kinds of query:
//
//	a worklist:  Patient?active=true&general-practitioner=Practitioner/p&_sort=family
//	a chart:     Observation?subject=Patient/p&date=ge2020-01-01&date=lt2021-01-01&_sort=date
//
// Families and dates are unique, so the order has no ties.

// Resource is one version of a Patient or an Observation, as far as the queries can see it.
type Resource struct {
	Type string `json:"type"`
	ID   string `json:"id"`
	V    uint64 `json:"v"`
	// Gone is true for a deleted resource. The rest is then empty.
	Gone   bool     `json:"gone,omitempty"`
	Active bool     `json:"active,omitempty"`
	GP     []string `json:"gp,omitempty"`      // ids of Practitioners
	For    string   `json:"subject,omitempty"` // id of a Patient
	Sort   string   `json:"sort,omitempty"`    // the family or the date
}

func (r Resource) token() string { return fmt.Sprintf("%s/%s@%d", r.Type, r.ID, r.V) }

// queries are the keys of the queries that r is a result of.
func (r Resource) queries() []string {
	switch {
	case r.Gone:
		return nil
	case r.Type == "Observation":
		return []string{"chart:" + r.For}
	case r.Active:
		out := make([]string, len(r.GP))
		for i, gp := range r.GP {
			out[i] = "worklist:" + gp
		}
		return out
	}
	return nil
}

const (
	yearStart = "2020-01-01"
	yearEnd   = "2021-01-01"
	pageSize  = "1000" // the largest page, so that every result is one page
)

// Query is one search that clients watch.
type Query struct {
	Key  string // worklist:<practitioner> or chart:<patient>
	Type string
}

func newQuery(key string) Query {
	if strings.HasPrefix(key, "chart:") {
		return Query{key, "Observation"}
	}
	return Query{key, "Patient"}
}

func (q Query) id() string { _, id, _ := strings.Cut(q.Key, ":"); return id }

// criteria is the search without its order and page, as a Subscription holds it.
func (q Query) criteria() string {
	if q.Type == "Observation" {
		return "Observation?subject=Patient/" + q.id() + "&date=ge" + yearStart + "&date=lt" + yearEnd
	}
	return "Patient?active=true&general-practitioner=Practitioner/" + q.id()
}

func (q Query) path() string {
	if q.Type == "Observation" {
		return "/" + q.criteria() + "&_sort=date&_count=" + pageSize
	}
	return "/" + q.criteria() + "&_sort=family&_count=" + pageSize
}

// args is the same search for /sync.
func (q Query) args() map[string]any {
	if q.Type == "Observation" {
		return map[string]any{"subject": "Patient/" + q.id(), "date": []any{"ge" + yearStart, "lt" + yearEnd}, "_sort": "date", "_count": pageSize}
	}
	return map[string]any{"active": "true", "general-practitioner": "Practitioner/" + q.id(), "_sort": "family", "_count": pageSize}
}

// View is what a client shows: the resources of a result, in order.
type View struct {
	Tokens []string // Type/id@version
	IDs    []string
	// Order is a hash of the tokens in order. Fingerprint is the one of the assumptions protocol,
	// which sorts them first, so it does not see a wrong order.
	Order, Fingerprint string
	Bytes              int
}

func newView(tokens, ids []string, bytes int) *View {
	return &View{Tokens: tokens, IDs: ids, Bytes: bytes, Order: orderHash(tokens), Fingerprint: fingerprint(tokens)}
}

func orderHash(tokens []string) string {
	sum := sha256.Sum256([]byte(strings.Join(tokens, "\n")))
	return hex.EncodeToString(sum[:12])
}

func fingerprint(tokens []string) string {
	sorted := slices.Clone(tokens)
	slices.Sort(sorted)
	sum := sha256.Sum256([]byte(strings.Join(sorted, "\n")))
	return hex.EncodeToString(sum[:])
}

type wireResource struct {
	Type string `json:"resourceType"`
	ID   string `json:"id"`
	Meta struct {
		VersionID string `json:"versionId"`
	} `json:"meta"`
	Name []struct {
		Family string `json:"family"`
	} `json:"name"`
	Date string `json:"effectiveDateTime"`
}

func (r wireResource) token() string { return r.Type + "/" + r.ID + "@" + r.Meta.VersionID }

func (r wireResource) sortKey() string {
	if len(r.Name) > 0 {
		return r.Name[0].Family
	}
	return r.Date
}

// parseView reads a searchset Bundle.
func parseView(body []byte) (*View, []wireResource, error) {
	var b struct {
		Type  string `json:"resourceType"`
		Entry []struct {
			Resource wireResource `json:"resource"`
		} `json:"entry"`
	}
	if err := json.Unmarshal(body, &b); err != nil {
		return nil, nil, err
	}
	if b.Type != "Bundle" {
		return nil, nil, fmt.Errorf("the result is a %s, not a Bundle", b.Type)
	}
	tokens, ids := make([]string, len(b.Entry)), make([]string, len(b.Entry))
	resources := make([]wireResource, len(b.Entry))
	for i, e := range b.Entry {
		tokens[i], ids[i], resources[i] = e.Resource.token(), e.Resource.ID, e.Resource
	}
	return newView(tokens, ids, len(body)), resources, nil
}
