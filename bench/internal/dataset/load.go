package dataset

import (
	"context"
	"errors"
	"fmt"
	"net"
	"net/http"
	"os"
	"path/filepath"
	"regexp"
	"slices"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/hai-hq/refhir/bench/internal/fhir"
)

// Refusal is a reason the server refused Bundles, with how many it refused for it.
type Refusal struct {
	Reason  string `json:"reason"`
	Bundles int    `json:"bundles"`
	Example string `json:"example"`
}

// Loaded is what loading a data set did.
type Loaded struct {
	// Method is "api" for POST / on Threads connections, or "import" for `refhir import`.
	Method    string    `json:"method"`
	Threads   int       `json:"threads"`
	Bundles   int       `json:"bundles"`
	Resources int64     `json:"resources"`
	Bytes     int64     `json:"bytes"`
	Seconds   float64   `json:"seconds"`
	Refusals  []Refusal `json:"refusals"`
	// Timeouts are Bundles that got no answer before the client's timeout.
	Timeouts int `json:"timeouts,omitempty"`
}

// Load posts every Bundle: first the shared ones, one at a time, then the patients on `threads`
// connections. A refused Bundle is recorded, and the rest go on. With each, a Bundle that times out
// is also recorded, and each gets its error. Without each, a timeout stops the load.
//
// This is a closed loop on purpose. It measures how fast a set amount of data goes in, where the
// next Bundle waits for the last one, as it does in a real import.
func Load(ctx context.Context, c *fhir.Client, dir string, threads int, each func(time.Duration, error)) (*Loaded, error) {
	shared, patients, err := Files(dir)
	if err != nil {
		return nil, err
	}
	return LoadFiles(ctx, c, shared, patients, threads, each)
}

// LoadFiles is Load for a list of Bundles, such as the shards of one tenant.
func LoadFiles(ctx context.Context, c *fhir.Client, shared, patients []string, threads int, each func(time.Duration, error)) (*Loaded, error) {
	out := &Loaded{Method: "api", Threads: threads, Bundles: len(shared) + len(patients), Refusals: []Refusal{}}
	var resources, bytes atomic.Int64
	var mu sync.Mutex
	post := func(path string) error {
		body, err := os.ReadFile(path)
		if err != nil {
			return err
		}
		start := time.Now()
		resp, err := c.Write(ctx, http.MethodPost, "/", body, nil)
		took := time.Since(start)
		if err != nil {
			if each == nil || !timedOut(ctx, err) {
				return err
			}
			mu.Lock()
			out.Timeouts++
			mu.Unlock()
			each(took, err)
			return nil
		}
		reason := ""
		if resp.Status != http.StatusOK {
			reason = fmt.Sprintf("HTTP %d: %s", resp.Status, fhir.Diagnostics(resp.Body))
		} else {
			b, err := fhir.ParseBundle(resp.Body)
			if err != nil {
				return err
			}
			for _, e := range b.Entry {
				if e.Response.Status == "" || e.Response.Status[0] != '2' {
					reason = "an entry was refused: " + e.Response.Status
					continue
				}
				resources.Add(1)
			}
			bytes.Add(int64(len(body)))
		}
		var refused error
		if reason != "" {
			refused = fmt.Errorf("%s", reason)
			mu.Lock()
			out.refuse(reason, filepath.Base(path))
			mu.Unlock()
		}
		if each != nil {
			each(took, refused)
		}
		return nil
	}
	start := time.Now()
	for _, path := range shared {
		if err := post(path); err != nil {
			return nil, err
		}
	}
	ctx, cancel := context.WithCancelCause(ctx)
	defer cancel(nil)
	work := make(chan string)
	var wg sync.WaitGroup
	for range threads {
		wg.Go(func() {
			for path := range work {
				if ctx.Err() != nil {
					continue
				}
				if err := post(path); err != nil {
					cancel(err)
				}
			}
		})
	}
	for _, path := range patients {
		work <- path
	}
	close(work)
	wg.Wait()
	if ctx.Err() != nil {
		return nil, context.Cause(ctx)
	}
	out.Seconds = time.Since(start).Seconds()
	out.Resources, out.Bytes = resources.Load(), bytes.Load()
	slices.SortFunc(out.Refusals, func(a, b Refusal) int { return b.Bundles - a.Bundles })
	return out, nil
}

// timedOut reports whether err is the client's timeout, and not the end of ctx.
func timedOut(ctx context.Context, err error) bool {
	var netErr net.Error
	return ctx.Err() == nil && errors.As(err, &netErr) && netErr.Timeout()
}

// What makes two refusals for one cause read differently: the entry, the ids and the values.
var varying = regexp.MustCompile(`entry \d+|\[\d+\]|[0-9a-f]{8}-[0-9a-f-]{27}|\d{4,}`)

func (l *Loaded) refuse(reason, file string) {
	general := varying.ReplaceAllStringFunc(reason, func(s string) string {
		switch {
		case strings.HasPrefix(s, "entry"):
			return "entry N"
		case strings.HasPrefix(s, "["):
			return "[N]"
		}
		return "…"
	})
	for i := range l.Refusals {
		if l.Refusals[i].Reason == general {
			l.Refusals[i].Bundles++
			return
		}
	}
	l.Refusals = append(l.Refusals, Refusal{Reason: general, Bundles: 1, Example: file + ": " + reason})
}
