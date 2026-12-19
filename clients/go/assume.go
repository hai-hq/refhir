package refhir

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"sort"
	"strings"
)

// Assumption is a query a write rests on and the fingerprint of the result it relied on. The server
// runs the query again in the write's own transaction and refuses the write (an OutcomeError whose
// issue code is "conflict", HTTP 412 over REST) if the result has changed. Take one from a live
// query with Watch.Assumption, or set the fields for a query read some other way.
type Assumption struct {
	// UdfPath is {resourceType}/search or {resourceType}/read.
	UdfPath string `json:"udfPath"`
	// Args are the query's arguments, as Watch takes them.
	Args map[string]any `json:"args,omitempty"`
	// Fingerprint is Fingerprint of the result relied on.
	Fingerprint string `json:"fingerprint"`
}

// WriteOption configures one write: Create, Update, Delete, Transaction or Mutate.
type WriteOption func(*writeOptions) error

type writeOptions struct {
	assumptions []Assumption
}

// Assume makes a write rest on assumptions: the server refuses the write if the result of any of
// their queries differs from the one each was taken from by the time the write commits. Take each
// with Watch.Assumption when the decision is made, from the result it is made on, not when the
// write is sent: a change that arrives while the decision is being made is the one to be refused.
func Assume(assumptions ...Assumption) WriteOption {
	return func(options *writeOptions) error {
		options.assumptions = append(options.assumptions, assumptions...)
		return nil
	}
}

// Assumption is what the watch holds now (Latest), as an assumption a write can rest on.
func (w *Watch) Assumption() (Assumption, error) {
	w.mu.Lock()
	path, args, latest := w.path, w.args, cloneRaw(w.latest)
	w.mu.Unlock()
	if path == "" {
		return Assumption{}, fmt.Errorf("refhir: this watch was not made by Watch, Search or Read")
	}
	fingerprint, err := Fingerprint(latest)
	if err != nil {
		return Assumption{}, err
	}
	return Assumption{UdfPath: path, Args: args, Fingerprint: fingerprint}, nil
}

// Fingerprint is the fingerprint of a query result, as the server computes it: the SHA-256, in
// lowercase hex, of a line {resourceType}/{id}@{meta.versionId} for each resource in it, sorted and
// joined with "\n". The resources of a Bundle are its entries' (an entry whose search.mode is
// "outcome" is not one); any other result is the one resource it is. A nil result (nothing read
// yet, or a read of a resource that is not there) has none.
func Fingerprint(result json.RawMessage) (string, error) {
	type resource struct {
		ResourceType string `json:"resourceType"`
		ID           string `json:"id"`
		Meta         struct {
			VersionID string `json:"versionId"`
		} `json:"meta"`
	}
	line := func(r resource) string {
		return r.ResourceType + "/" + r.ID + "@" + r.Meta.VersionID
	}
	var lines []string
	if len(result) > 0 && string(result) != "null" {
		var shape struct {
			resource
			Entry []struct {
				Resource *resource `json:"resource"`
				Search   struct {
					Mode string `json:"mode"`
				} `json:"search"`
			} `json:"entry"`
		}
		if err := json.Unmarshal(result, &shape); err != nil {
			return "", fmt.Errorf("refhir: fingerprint: %w", err)
		}
		switch {
		case shape.ResourceType == "Bundle":
			for _, entry := range shape.Entry {
				if entry.Search.Mode == "outcome" || entry.Resource == nil {
					continue
				}
				lines = append(lines, line(*entry.Resource))
			}
		case shape.ResourceType != "":
			lines = append(lines, line(shape.resource))
		}
	}
	sort.Strings(lines)
	sum := sha256.Sum256([]byte(strings.Join(lines, "\n")))
	return hex.EncodeToString(sum[:]), nil
}

func applyWriteOptions(opts []WriteOption) (json.RawMessage, error) {
	var options writeOptions
	for _, opt := range opts {
		if err := opt(&options); err != nil {
			return nil, err
		}
	}
	if options.assumptions == nil {
		return nil, nil
	}
	return json.Marshal(options.assumptions)
}
