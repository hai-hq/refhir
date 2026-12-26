package dataset

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/url"
	"slices"
	"strings"

	"github.com/hai-hq/refhir/bench/internal/fhir"
)

// Verify checks that the server holds the data set: the number of resources of each type, and the
// answer of every search case.
func Verify(ctx context.Context, c *fhir.Client, m *Manifest) error {
	var wrong []string
	for resource, want := range m.Resources {
		got, err := Total(ctx, c, "/"+resource+"?_summary=count")
		if err != nil {
			return err
		}
		if got != want {
			wrong = append(wrong, fmt.Sprintf("%d %s, and the manifest has %d", got, resource, want))
		}
	}
	cases, err := Resolve(ctx, c, m)
	if err != nil {
		return err
	}
	for _, each := range cases {
		if err := each.Run(ctx, c); err != nil {
			wrong = append(wrong, fmt.Sprintf("%s: %v", each.Name, err))
		}
	}
	if len(wrong) > 0 {
		slices.Sort(wrong)
		return fmt.Errorf("the server does not hold the data set:\n  %s", strings.Join(wrong, "\n  "))
	}
	return nil
}

// Total is the total of a search.
func Total(ctx context.Context, c *fhir.Client, path string) (int, error) {
	resp, err := c.Read(ctx, path)
	if err != nil {
		return 0, err
	}
	if resp.Status != http.StatusOK {
		return 0, fmt.Errorf("%s: HTTP %d: %s", path, resp.Status, fhir.Diagnostics(resp.Body))
	}
	b, err := fhir.ParseBundle(resp.Body)
	if err != nil {
		return 0, err
	}
	if b.Total == nil {
		return 0, fmt.Errorf("%s: the Bundle has no total", path)
	}
	return *b.Total, nil
}

// Resolve puts the server's ids in the paths of the cases.
func Resolve(ctx context.Context, c *fhir.Client, m *Manifest) ([]Case, error) {
	ids := map[string]string{}
	out := slices.Clone(m.Cases)
	for i := range out {
		patient := out[i].Patient
		if patient == "" {
			continue
		}
		if ids[patient] == "" {
			resp, err := c.Read(ctx, "/Patient?identifier="+url.QueryEscape(SyntheaID+"|"+patient))
			if err != nil {
				return nil, err
			}
			b, err := fhir.ParseBundle(resp.Body)
			if err != nil || len(b.Entry) != 1 {
				return nil, fmt.Errorf("the server does not hold one patient %s of the data set: HTTP %d", patient, resp.Status)
			}
			var r fhir.Resource
			if err := json.Unmarshal(b.Entry[0].Resource, &r); err != nil {
				return nil, err
			}
			ids[patient] = r.ID
		}
		out[i].Path = strings.ReplaceAll(out[i].Path, "{patient}", ids[patient])
	}
	return out, nil
}

// WrongError is a response that says it succeeded and has the wrong content.
type WrongError struct{ What string }

func (e *WrongError) Error() string { return e.What }

func wrong(format string, args ...any) error { return &WrongError{fmt.Sprintf(format, args...)} }

// StatusError is a response that says it failed.
type StatusError struct {
	Status int
	What   string
}

func (e *StatusError) Error() string { return fmt.Sprintf("HTTP %d: %s", e.Status, e.What) }

// Run sends the case's request and checks the answer. The request is one page, except for
// $everything, which is read to its last page.
func (e Case) Run(ctx context.Context, c *fhir.Client) error {
	if e.Check == "everything" {
		return e.everything(ctx, c)
	}
	b, err := page(ctx, c, c.ReadBase()+e.Path)
	if err != nil {
		return err
	}
	if b.Total == nil || *b.Total != e.Expect {
		got := "none"
		if b.Total != nil {
			got = fmt.Sprint(*b.Total)
		}
		return wrong("total %s, want %d: %s", got, e.Expect, e.Path)
	}
	var matches, included []json.RawMessage
	for _, entry := range b.Entry {
		if entry.Search.Mode == "include" {
			included = append(included, entry.Resource)
		} else {
			matches = append(matches, entry.Resource)
		}
	}
	if want := min(e.Expect, 20); len(matches) != want {
		return wrong("%d matches on the page, want %d: %s", len(matches), want, e.Path)
	}
	for _, m := range matches {
		var r fhir.Resource
		if err := json.Unmarshal(m, &r); err != nil || r.Type != e.Type || r.ID == "" {
			return wrong("a match is not a %s with an id: %s", e.Type, e.Path)
		}
	}
	kind, arg, _ := strings.Cut(e.Check, ":")
	switch kind {
	case "sorted":
		return sorted(matches, arg, e.Path, false)
	case "sorted-desc":
		return sorted(matches, arg, e.Path, true)
	case "includes":
		return includes(matches, included, strings.Split(arg, ","), e.Path)
	case "revincludes":
		return revincludes(matches, included, arg, e.Path)
	}
	return nil
}

func page(ctx context.Context, c *fhir.Client, address string) (*fhir.Bundle, error) {
	resp, err := c.Do(ctx, http.MethodGet, address, nil, nil)
	if err != nil {
		return nil, err
	}
	if resp.Status != http.StatusOK {
		return nil, &StatusError{resp.Status, fhir.Diagnostics(resp.Body)}
	}
	b, err := fhir.ParseBundle(resp.Body)
	if err != nil {
		return nil, wrong("%v", err)
	}
	return b, nil
}

func sorted(matches []json.RawMessage, element, path string, descending bool) error {
	last := ""
	for i, m := range matches {
		var r map[string]any
		_ = json.Unmarshal(m, &r)
		value, _ := r[element].(string)
		if i > 0 && (value < last) != descending && value != last {
			return wrong("%s %s comes after %s: %s", element, value, last, path)
		}
		last = value
	}
	return nil
}

func references(resource json.RawMessage, element string) string {
	var r map[string]any
	_ = json.Unmarshal(resource, &r)
	ref, _ := r[element].(map[string]any)
	value, _ := ref["reference"].(string)
	return value
}

func addresses(resources []json.RawMessage) map[string]json.RawMessage {
	out := map[string]json.RawMessage{}
	for _, raw := range resources {
		var r fhir.Resource
		if json.Unmarshal(raw, &r) == nil {
			out[r.Type+"/"+r.ID] = raw
		}
	}
	return out
}

// includes follows the elements one after the other from the matches: each reference has to be
// among the included resources, and nothing else may be.
func includes(matches, included []json.RawMessage, elements []string, path string) error {
	there := addresses(included)
	from := matches
	want := map[string]bool{}
	for _, element := range elements {
		var next []json.RawMessage
		for _, raw := range from {
			ref := references(raw, element)
			if ref == "" || want[ref] {
				continue
			}
			target, ok := there[ref]
			if !ok {
				return wrong("%s is not included: %s", ref, path)
			}
			want[ref] = true
			next = append(next, target)
		}
		from = next
	}
	if len(there) != len(want) || len(there) != len(included) {
		return wrong("%d resources are included, want %d: %s", len(included), len(want), path)
	}
	return nil
}

// revincludes checks that every included resource refers to a match.
func revincludes(matches, included []json.RawMessage, element, path string) error {
	there := addresses(matches)
	for _, raw := range included {
		if _, ok := there[references(raw, element)]; !ok {
			return wrong("an included resource refers to no match: %s", path)
		}
	}
	return nil
}

func (e Case) everything(ctx context.Context, c *fhir.Client) error {
	got := map[string]int{}
	seen := map[string]bool{}
	// Every page comes from one server: the next page of a search belongs to the one that began it.
	base := c.ReadBase()
	for address := base + e.Path; address != ""; {
		b, err := page(ctx, c, address)
		if err != nil {
			return err
		}
		for _, entry := range b.Entry {
			var r fhir.Resource
			if err := json.Unmarshal(entry.Resource, &r); err != nil {
				return wrong("%v", err)
			}
			if key := r.Type + "/" + r.ID; !seen[key] {
				seen[key] = true
				got[r.Type]++
			}
		}
		if address = b.Next(); address != "" && !strings.Contains(address, "://") {
			address = base + "/" + strings.TrimPrefix(address, "/")
		}
	}
	for resource, want := range e.Counts {
		if got[resource] != want {
			return wrong("%d %s, want %d: %s", got[resource], resource, want, e.Path)
		}
	}
	return nil
}
