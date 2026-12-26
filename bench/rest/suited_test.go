package main

import (
	"bytes"
	"os"
	"path/filepath"
	"testing"
)

func TestCheckPaging(t *testing.T) {
	before := []string{"a", "b", "c", "d"}
	got := checkPaging(before, []string{"a", "b", "b", "x", "d", "y"})
	if got.Duplicates != 1 || got.Skipped != 1 || got.New != 2 {
		t.Fatalf("got %+v", got)
	}
	if got := checkPaging(before, []string{"d", "c", "b", "a"}); got != (PagingResult{}) {
		t.Fatalf("every match once, in any order, is right: %+v", got)
	}
}

func TestWithCount(t *testing.T) {
	for in, want := range map[string]string{
		"/Observation?code=x&_count=20": "/Observation?code=x&_count=1000",
		"/Observation?_count=20&code=x": "/Observation?_count=1000&code=x",
		"/Observation?code=x":           "/Observation?code=x&_count=1000",
		"/Patient":                      "/Patient?_count=1000",
		"/Observation?x_count=5&code=y": "/Observation?x_count=5&code=y&_count=1000",
	} {
		if got := withCount(in, 1000); got != want {
			t.Errorf("%s: got %s, want %s", in, got, want)
		}
	}
}

func TestSearchParam(t *testing.T) {
	path := "/Observation?code=http%3A%2F%2Floinc.org%7C72514-3&_count=1000"
	if got := searchParam(path, "code"); got != "http://loinc.org|72514-3" {
		t.Fatalf("got %q", got)
	}
}

func TestFallbackShare(t *testing.T) {
	f := func(v float64) *float64 { return &v }
	before := &searchState{IndexSearches: f(100), Fallbacks: f(1)}
	after := &searchState{IndexSearches: f(1090), Fallbacks: f(11)}
	if got, ok := fallbackShare(before, after); !ok || got != 0.01 {
		t.Fatalf("got %v %v", got, ok)
	}
	if _, ok := fallbackShare(before, &searchState{}); ok {
		t.Fatal("a server that does not count has no share")
	}
	if s := searchStateOf([]byte(`{"status":"ok","search":{"backend":"tantivy","ready":true,"lag_ms":12}}`)); s == nil || !*s.Ready || *s.LagMS != 12 {
		t.Fatalf("got %+v", s)
	}
	if s := searchStateOf([]byte(`{"status":"ok"}`)); s != nil {
		t.Fatalf("no search part: %+v", s)
	}
}

func TestPayloadAndLocation(t *testing.T) {
	a, b := payload(1000, 1), payload(1000, 1)
	if !bytes.Equal(a, b) || bytes.Equal(a, payload(1000, 2)) || len(payload(13, 1)) != 13 {
		t.Fatal("a payload is the same for one seed and size")
	}
	if got := locationID("http://h/Binary/abc/_history/1"); got != "abc" {
		t.Fatalf("got %q", got)
	}
}

func TestReadEnv(t *testing.T) {
	path := filepath.Join(t.TempDir(), "garage.env")
	text := "# made by garage.sh\nBENCH_OBJECTS_ENDPOINT=http://10.0.0.5:3900\nexport REFHIR_S3_ACCESS_KEY_ID='GK1'\n"
	if err := os.WriteFile(path, []byte(text), 0o600); err != nil {
		t.Fatal(err)
	}
	env, err := readEnv(path)
	if err != nil || env["BENCH_OBJECTS_ENDPOINT"] != "http://10.0.0.5:3900" || env["REFHIR_S3_ACCESS_KEY_ID"] != "GK1" || len(env) != 2 {
		t.Fatalf("got %v %v", env, err)
	}
}
