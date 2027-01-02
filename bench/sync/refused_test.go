package main

import (
	"context"
	"errors"
	"net/http"
	"net/http/httptest"
	"sync/atomic"
	"testing"
	"time"
)

// refusingServer refuses the first requests with the given statuses, and then answers with an empty
// result.
func refusingServer(t *testing.T, refusals ...int) (*httptest.Server, *atomic.Int32) {
	var calls atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if n := int(calls.Add(1)); n <= len(refusals) {
			w.Header().Set("Retry-After", "0")
			w.WriteHeader(refusals[n-1])
			return
		}
		w.Write([]byte(`{"resourceType":"Bundle","type":"searchset","entry":[]}`))
	}))
	t.Cleanup(server.Close)
	return server, &calls
}

func pollFleet(base string, patient bool) *Fleet {
	return &Fleet{arm: "poll-30s", primary: base, reads: []string{base}, traffic: &Traffic{}, views: newViewCache(), patient: patient}
}

func TestStartRetriesARefusedSearch(t *testing.T) {
	server, calls := refusingServer(t, http.StatusServiceUnavailable, http.StatusTooManyRequests, http.StatusServiceUnavailable)
	f := pollFleet(server.URL, true)
	if err := f.start(context.Background(), []Query{newQuery("worklist:1")}); err != nil {
		t.Fatal(err)
	}
	f.close(context.Background())
	if f.retries.Load() != 3 || calls.Load() != 4 {
		t.Fatalf("%d retries, %d calls", f.retries.Load(), calls.Load())
	}
}

func TestARefusalIsAResultWhenTheFleetIsNotPatient(t *testing.T) {
	server, _ := refusingServer(t, http.StatusServiceUnavailable)
	f := pollFleet(server.URL, false)
	err := f.start(context.Background(), []Query{newQuery("worklist:1")})
	f.close(context.Background())
	if _, refused := refusal(err); !refused || f.retries.Load() != 0 {
		t.Fatalf("%d retries: %v", f.retries.Load(), err)
	}
}

func TestRetriesStopAtTheBound(t *testing.T) {
	defer func(was time.Duration) { patienceFor = was }(patienceFor)
	patienceFor = 500 * time.Millisecond
	var retries atomic.Int64
	began := time.Now()
	err := patiently(context.Background(), &retries, func() error {
		return &refusedError{status: http.StatusServiceUnavailable, msg: "HTTP 503"}
	})
	if _, refused := refusal(err); !refused || retries.Load() == 0 || time.Since(began) > patienceFor {
		t.Fatalf("%d retries in %s: %v", retries.Load(), time.Since(began), err)
	}
}

func TestOtherErrorsAreNotSentAgain(t *testing.T) {
	var retries atomic.Int64
	calls := 0
	want := errors.New("HTTP 400")
	err := patiently(context.Background(), &retries, func() error { calls++; return want })
	if err != want || calls != 1 || retries.Load() != 0 {
		t.Fatalf("%d calls, %d retries: %v", calls, retries.Load(), err)
	}
}

func TestAskedWait(t *testing.T) {
	for value, want := range map[string]time.Duration{"": 0, "0": 0, "3": 3 * time.Second, "soon": 0} {
		if got := askedWait(http.Header{"Retry-After": {value}}); got != want {
			t.Errorf("Retry-After %q: %s, want %s", value, got, want)
		}
	}
	later := time.Now().Add(10 * time.Second).UTC().Format(http.TimeFormat)
	if got := askedWait(http.Header{"Retry-After": {later}}); got < 8*time.Second || got > 10*time.Second {
		t.Errorf("Retry-After %q: %s", later, got)
	}
}
