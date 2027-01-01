package dataset

import (
	"context"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/hai-hq/refhir/bench/internal/fhir"
)

// A server whose writes queue behind each other answers some Bundles after the client's timeout.
// Those count as failed, and the load goes on, so that the cell is still reported.
func TestLoadCountsATimeoutAsAFailedBundle(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, _ := io.ReadAll(r.Body)
		if strings.Contains(string(body), "slow") {
			select {
			case <-r.Context().Done():
			case <-time.After(5 * time.Second):
			}
			return
		}
		_, _ = w.Write([]byte(`{"resourceType":"Bundle","type":"transaction-response","entry":[{"response":{"status":"201 Created"}}]}`))
	}))
	defer server.Close()
	dir := t.TempDir()
	var patients []string
	for i, content := range []string{`{"a":1}`, `{"slow":1}`, `{"b":1}`} {
		path := filepath.Join(dir, string(rune('a'+i))+".json")
		if err := os.WriteFile(path, []byte(content), 0o600); err != nil {
			t.Fatal(err)
		}
		patients = append(patients, path)
	}
	c := fhir.New(server.URL, []string{server.URL}, nil, 2)
	c.HTTP.Timeout = 100 * time.Millisecond

	var failed atomic.Int64
	loaded, err := LoadFiles(context.Background(), c, nil, patients, 2, func(_ time.Duration, refused error) {
		if refused != nil {
			failed.Add(1)
		}
	})
	if err != nil {
		t.Fatal(err)
	}
	if loaded.Timeouts != 1 || failed.Load() != 1 || loaded.Resources != 2 {
		t.Errorf("%d timeouts, %d failed, %d resources", loaded.Timeouts, failed.Load(), loaded.Resources)
	}

	if _, err := LoadFiles(context.Background(), c, nil, patients, 2, nil); err == nil {
		t.Error("without each, a timeout did not stop the load")
	}
}
