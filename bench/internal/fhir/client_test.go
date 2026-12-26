package fhir

import (
	"strconv"
	"testing"
)

func TestNextFromReadsARelativeLinkAgainstTheBase(t *testing.T) {
	page := func(next string) *Bundle {
		b, err := ParseBundle([]byte(`{"resourceType": "Bundle", "link": [{"relation": "next", "url": ` + strconv.Quote(next) + `}]}`))
		if err != nil {
			t.Fatal(err)
		}
		return b
	}
	for next, want := range map[string]string{
		"Observation?category=http://x.org|vs&_cursor=a": "http://h/fhir/Observation?category=http://x.org|vs&_cursor=a",
		"/Observation?_cursor=a":                         "http://h/fhir/Observation?_cursor=a",
		"https://other/fhir/Observation?_cursor=a":       "https://other/fhir/Observation?_cursor=a",
		"": "",
	} {
		if got := page(next).NextFrom("http://h/fhir/"); got != want {
			t.Errorf("%q: got %q, want %q", next, got, want)
		}
	}
}
