package main

import (
	"context"
	"net/http"
	"net/http/httptest"
	"sync/atomic"
	"testing"

	"github.com/hai-hq/refhir/bench/internal/fhir"
)

func TestSendRetriesAWriteThatWasShed(t *testing.T) {
	var calls atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if calls.Add(1) <= 2 {
			w.Header().Set("Retry-After", "0")
			w.WriteHeader(http.StatusServiceUnavailable)
			return
		}
		w.WriteHeader(http.StatusCreated)
	}))
	defer server.Close()
	w := newWriter(fhir.New(server.URL, []string{server.URL}, nil, 1))
	resp, _, _, err := w.send(context.Background(), http.MethodPost, "/Patient", []byte(`{}`))
	if err != nil {
		t.Fatal(err)
	}
	if resp.Status != http.StatusCreated || calls.Load() != 3 || w.shed != 2 {
		t.Fatalf("status %d after %d calls, %d shed", resp.Status, calls.Load(), w.shed)
	}
}

func TestSendGivesUpOnAServerThatKeepsShedding(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Retry-After", "0")
		w.WriteHeader(http.StatusServiceUnavailable)
	}))
	defer server.Close()
	w := newWriter(fhir.New(server.URL, []string{server.URL}, nil, 1))
	resp, _, _, err := w.send(context.Background(), http.MethodPost, "/Patient", []byte(`{}`))
	if err != nil {
		t.Fatal(err)
	}
	if resp.Status != http.StatusServiceUnavailable || w.shed != maxShedRetries {
		t.Fatalf("status %d, %d shed", resp.Status, w.shed)
	}
}
