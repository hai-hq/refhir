package main

import (
	"testing"
	"time"
)

func TestCheck(t *testing.T) {
	t0 := time.Unix(1000, 0)
	at := func(s int) time.Time { return t0.Add(time.Duration(s) * time.Second) }
	acked := map[string]time.Time{"Observation/a/1": at(0), "Observation/b/1": at(1), "Observation/c/1": at(2)}
	seen := []Seen{
		{"Observation/a/1", at(1)},
		{"Observation/b/1", at(2)},
		{"Observation/a/1", at(3)},
		{"Observation/x/1", at(4)},
		{"Observation/b/1", at(6)},
	}
	got := Check(acked, seen, at(5))
	if got.Lost != 1 || got.Duplicates != 2 || got.EarlyDuplicates != 1 || got.Unconfirmed != 1 {
		t.Fatalf("got %+v", got)
	}
	if got.Lag.Count() != 2 || got.Lag.Millis(99) < 900 {
		t.Fatalf("lag: %d reads, p99 %.0f ms", got.Lag.Count(), got.Lag.Millis(99))
	}
	if none := Check(acked, seen, time.Time{}); none.EarlyDuplicates != 2 {
		t.Fatalf("with no failure every duplicate is early: %+v", none)
	}
}

func TestParseChanges(t *testing.T) {
	body := []byte(`{"key":1,"resourceType":"Observation","id":"a","version":"1","ts":5}
{"key":2,"resourceType":"Observation","id":"b","version":"2","ts":6,"deleted":true}

`)
	got, err := parseChanges(body)
	if err != nil {
		t.Fatal(err)
	}
	if len(got) != 2 || got[0] != "Observation/a/1" || got[1] != "Observation/b/2" {
		t.Fatalf("got %v", got)
	}
	if _, err := parseChanges([]byte("{not json}\n")); err == nil {
		t.Fatal("a broken line must be an error")
	}
}

func TestLocationKey(t *testing.T) {
	for in, want := range map[string]string{
		"Observation/abc/_history/1":                    "Observation/abc/1",
		"http://h/fhir/Observation/abc/_history/2":      "Observation/abc/2",
		"https://h/t/t1/Observation/abc/_history/3?x=1": "Observation/abc/3",
		"Observation/abc":                               "",
	} {
		if got := locationKey(in); got != want {
			t.Errorf("%s: got %q, want %q", in, got, want)
		}
	}
}
