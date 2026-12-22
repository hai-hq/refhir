package refhir

import (
	"context"
	"net"
	"net/http"
	"sync/atomic"
	"testing"
	"time"
)

// The caller's HTTP client carries the first /sync dial, each redial, and Do, and Updates counts
// the results that Next folds together.
func TestHTTPClientAndUpdates(t *testing.T) {
	base := startServer(t)
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()

	var dials atomic.Int64
	transport := &http.Transport{DialContext: func(ctx context.Context, network, addr string) (net.Conn, error) {
		dials.Add(1)
		return (&net.Dialer{}).DialContext(ctx, network, addr)
	}}
	defer transport.CloseIdleConnections()
	client, err := Dial(ctx, base, WithHTTPClient(&http.Client{Transport: transport}))
	if err != nil {
		t.Fatal(err)
	}
	defer client.Close()
	if dials.Load() != 1 {
		t.Fatalf("dials after Dial: %d, want 1", dials.Load())
	}
	if _, err := client.Metadata(ctx); err != nil {
		t.Fatal(err)
	}
	if dials.Load() != 2 {
		t.Fatalf("dials after Metadata: %d, want 2", dials.Load())
	}

	watch, err := client.Search(ctx, "Patient", map[string]string{"active": "true"})
	if err != nil {
		t.Fatal(err)
	}
	if watch.Updates() != 1 {
		t.Fatalf("updates after the first result: %d, want 1", watch.Updates())
	}
	const writes = 3
	for range writes {
		if _, err := client.Create(ctx, "Patient", patientJSON("", "Ann")); err != nil {
			t.Fatal(err)
		}
		before := watch.Updates()
		for watch.Updates() == before && ctx.Err() == nil {
			time.Sleep(time.Millisecond)
		}
	}
	// One call to Next, which returns the latest of them.
	if _, err := watch.Next(ctx); err != nil {
		t.Fatal(err)
	}
	if watch.Updates() < writes {
		t.Fatalf("updates: %d, want at least %d", watch.Updates(), writes)
	}

	before := dials.Load()
	client.sever()
	for dials.Load() == before && ctx.Err() == nil {
		time.Sleep(time.Millisecond)
	}
	if dials.Load() == before {
		t.Fatal("the redial did not use the caller's client")
	}
}
