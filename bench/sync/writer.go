package main

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"strconv"
	"strings"
	"sync"
	"time"

	"golang.org/x/sync/errgroup"

	"github.com/hai-hq/refhir/bench/internal/fhir"
)

// Writer makes every write of a scenario and keeps the log of them.
type Writer struct {
	c     *fhir.Client
	gps   []string // ids of the Practitioners, by number
	mu    sync.Mutex
	ids   map[int]string
	lanes map[int]chan struct{} // for each resource, closed when its last planned write is answered
	log   []Commit
	fatal error
	// failed are the writes the server refused. They changed nothing. abandoned were never sent: the
	// server was so far behind that waiting for them would only make the cell longer.
	failed, abandoned int
	// shed are the answers that said the server had too many requests in flight. Each was sent
	// again after the time the server asked for, so it is not a refused write.
	shed int
	gate chan struct{} // limits the writes that are open at once
	// from and to are the measured part of the last play, in nanoseconds since 1970.
	from, to int64
	// serial makes each version differ from the one before, so that every update is a new version.
	serial int
}

const (
	maxOpenWrites = 256
	giveUpAfter   = 15 * time.Second
	// maxShedRetries bounds how often one write is sent again after a 503.
	maxShedRetries = 20
)

// retryAfter is how long a 503 asks the client to wait, or one second when it does not say.
func retryAfter(h http.Header) time.Duration {
	if s, err := strconv.Atoi(h.Get("Retry-After")); err == nil && s >= 0 {
		return time.Duration(s) * time.Second
	}
	return time.Second
}

func newWriter(c *fhir.Client) *Writer {
	return &Writer{c: c, ids: map[int]string{}, lanes: map[int]chan struct{}{}, gate: make(chan struct{}, maxOpenWrites)}
}

type object = map[string]any

func (w *Writer) resource(item Item, serial int) (kind string, body object, seen Resource) {
	f := item.Set
	if item.Chart {
		subject := w.id(f.Subject)
		return "Observation", object{
			"resourceType": "Observation", "status": "final", "code": object{"text": fmt.Sprintf("bench %d", serial)},
			"subject": object{"reference": "Patient/" + subject}, "effectiveDateTime": f.Sort,
		}, Resource{Type: "Observation", For: subject, Sort: f.Sort}
	}
	refs, ids := make([]any, len(f.GP)), make([]string, len(f.GP))
	for i, gp := range f.GP {
		ids[i] = w.gps[gp]
		refs[i] = object{"reference": "Practitioner/" + ids[i]}
	}
	return "Patient", object{
		"resourceType": "Patient", "active": f.Active, "generalPractitioner": refs,
		"name": []any{object{"family": f.Sort, "given": []any{fmt.Sprintf("v%d", serial)}}},
	}, Resource{Type: "Patient", Active: f.Active, GP: ids, Sort: f.Sort}
}

func (w *Writer) id(r int) string {
	w.mu.Lock()
	defer w.mu.Unlock()
	return w.ids[r]
}

// send sends one write. A 503 says the server had too many requests in flight and changed
// nothing, so the write is sent again after the time the server asks for. sent and acked are the
// times of the last attempt.
func (w *Writer) send(ctx context.Context, method, path string, payload []byte) (resp *fhir.Response, sent, acked int64, err error) {
	for attempt := 0; ; attempt++ {
		sent = time.Now().UnixNano()
		resp, err = w.c.Write(ctx, method, path, payload, nil)
		acked = time.Now().UnixNano()
		if err != nil || resp.Status != http.StatusServiceUnavailable || attempt == maxShedRetries {
			return resp, sent, acked, err
		}
		w.mu.Lock()
		w.shed++
		w.mu.Unlock()
		select {
		case <-time.After(retryAfter(resp.Header)):
		case <-ctx.Done():
			return nil, sent, acked, ctx.Err()
		}
	}
}

// store sends items as one commit and returns what changed. It is a plain request for one item and
// a transaction for several.
func (w *Writer) store(ctx context.Context, items []Item, serial int) (changes []Resource, ts uint64, sent, acked int64, refused string, err error) {
	entries := make([]any, len(items))
	changes = make([]Resource, len(items))
	var method, path string
	var single object
	for i, item := range items {
		id := w.id(item.R)
		kind := "Patient"
		if item.Chart {
			kind = "Observation"
		}
		var body object
		switch {
		case item.Set == nil && id == "":
			return nil, 0, time.Now().UnixNano(), time.Now().UnixNano(), "the resource to delete was never stored", nil
		case item.Set == nil:
			method, path, single = http.MethodDelete, kind+"/"+id, nil
			changes[i] = Resource{Type: kind, ID: id, Gone: true}
		case id == "":
			_, body, changes[i] = w.resource(item, serial)
			method, path, single = http.MethodPost, kind, body
		default:
			_, body, changes[i] = w.resource(item, serial)
			body["id"] = id
			changes[i].ID = id
			method, path, single = http.MethodPut, kind+"/"+id, body
		}
		entry := object{"request": object{"method": method, "url": path}}
		if body != nil {
			entry["resource"] = body
		}
		entries[i] = entry
	}
	var payload []byte
	if len(items) > 1 {
		method, path = http.MethodPost, ""
		single = object{"resourceType": "Bundle", "type": "transaction", "entry": entries}
	}
	if single != nil {
		payload, _ = json.Marshal(single)
	}
	resp, sent, acked, err := w.send(ctx, method, "/"+path, payload)
	if err != nil {
		return nil, 0, sent, acked, "", err
	}
	if resp.Status/100 != 2 {
		return nil, 0, sent, acked, fmt.Sprintf("HTTP %d: %s", resp.Status, fhir.Diagnostics(resp.Body)), nil
	}
	ts, err = strconv.ParseUint(resp.Header.Get("X-Refhir-Commit-Ts"), 10, 64)
	if err != nil {
		return nil, 0, sent, acked, "", fmt.Errorf("a write has no commit timestamp: %w", err)
	}
	if len(items) == 1 {
		if items[0].Set != nil {
			var got fhir.Resource
			if err := json.Unmarshal(resp.Body, &got); err != nil {
				return nil, 0, sent, acked, "", err
			}
			changes[0].ID = got.ID
		}
	} else {
		b, err := fhir.ParseBundle(resp.Body)
		if err != nil || len(b.Entry) != len(items) {
			return nil, 0, sent, acked, "", fmt.Errorf("the answer to a transaction of %d has %d entries (%v)", len(items), len(b.Entry), err)
		}
		for i, e := range b.Entry {
			// Type/id/_history/version
			parts := strings.Split(e.Response.Location, "/")
			if changes[i].ID == "" {
				for j, part := range parts {
					if part == "_history" && j > 0 {
						changes[i].ID = parts[j-1]
					}
				}
			}
			if changes[i].ID == "" {
				return nil, 0, sent, acked, "", fmt.Errorf("a transaction did not say which id it gave: %q", e.Response.Location)
			}
		}
	}
	w.mu.Lock()
	for i := range changes {
		changes[i].V = ts
		w.ids[items[i].R] = changes[i].ID
	}
	w.mu.Unlock()
	return changes, ts, sent, acked, "", nil
}

// setup stores the Practitioners and the first version of every resource.
func (w *Writer) setup(ctx context.Context, plan *Plan) ([]Resource, error) {
	w.gps = make([]string, plan.Practitioners)
	group, gctx := errgroup.WithContext(ctx)
	group.SetLimit(8)
	for i := range w.gps {
		group.Go(func() error {
			resp, _, _, err := w.send(gctx, http.MethodPost, "/Practitioner", []byte(`{"resourceType":"Practitioner"}`))
			if err != nil {
				return err
			}
			var got fhir.Resource
			if err := json.Unmarshal(resp.Body, &got); err != nil || resp.Status != http.StatusCreated {
				return fmt.Errorf("create a Practitioner: HTTP %d: %s", resp.Status, fhir.Diagnostics(resp.Body))
			}
			w.gps[i] = got.ID
			return nil
		})
	}
	if err := group.Wait(); err != nil {
		return nil, err
	}
	// Patients first: an Observation refers to one.
	var out []Resource
	for _, chart := range []bool{false, true} {
		var items []Item
		for _, item := range plan.Setup {
			if item.Chart == chart {
				items = append(items, item)
			}
		}
		var mu sync.Mutex
		group, gctx := errgroup.WithContext(ctx)
		group.SetLimit(4)
		for start := 0; start < len(items); start += 100 {
			part := items[start:min(start+100, len(items))]
			group.Go(func() error {
				changes, _, _, _, refused, err := w.store(gctx, part, start)
				if err == nil && refused != "" {
					err = fmt.Errorf("the setup was refused: %s", refused)
				}
				if err != nil {
					return err
				}
				mu.Lock()
				out = append(out, changes...)
				mu.Unlock()
				return nil
			})
		}
		if err := group.Wait(); err != nil {
			return nil, err
		}
	}
	return out, nil
}

// play carries out the steps at their planned times, whether or not the server keeps up. Writes to
// one resource go one after the other, since each builds on the one before. check runs at each
// checkpoint, with no write open; the plan's clock stands still while it runs.
func (w *Writer) play(ctx context.Context, steps []Step, measuredFrom time.Duration, check func(context.Context) error) error {
	start := time.Now()
	w.from = 0
	defer func() { w.to = time.Now().UnixNano() }()
	var open sync.WaitGroup
	for i, step := range steps {
		due := start.Add(step.At)
		if wait := time.Until(due); wait > 0 {
			select {
			case <-time.After(wait):
			case <-ctx.Done():
				return ctx.Err()
			}
		}
		if w.from == 0 && step.At >= measuredFrom {
			w.from = due.UnixNano()
		}
		if step.Checkpoint {
			open.Wait()
			if err := w.err(); err != nil {
				return err
			}
			paused := time.Now()
			if err := check(ctx); err != nil {
				return err
			}
			start = start.Add(time.Since(paused))
			continue
		}
		if i%64 == 0 && w.err() != nil {
			break
		}
		w.mu.Lock()
		w.serial++
		serial := w.serial
		done := make(chan struct{})
		var before []chan struct{}
		for _, item := range step.Items {
			if lane := w.lanes[item.R]; lane != nil {
				before = append(before, lane)
			}
			w.lanes[item.R] = done
		}
		w.mu.Unlock()
		open.Add(1)
		go func() {
			defer open.Done()
			defer close(done)
			for _, lane := range before {
				<-lane
			}
			w.gate <- struct{}{}
			defer func() { <-w.gate }()
			if w.err() != nil {
				return
			}
			if time.Since(due) > giveUpAfter {
				w.mu.Lock()
				w.abandoned++
				w.mu.Unlock()
				return
			}
			changes, ts, sent, acked, refused, err := w.store(ctx, step.Items, serial)
			w.mu.Lock()
			defer w.mu.Unlock()
			if err != nil {
				// Whether it was stored is not known, so no result can be judged any more.
				if w.fatal == nil {
					w.fatal = fmt.Errorf("write %d (%s): %w", step.N, step.Op, err)
				}
				return
			}
			if refused != "" {
				w.failed++
			}
			w.log = append(w.log, Commit{N: step.N, Op: step.Op, Planned: due.UnixNano(), Sent: sent, Acked: acked, TS: ts, Changes: changes, Measured: step.At >= measuredFrom, Err: refused})
		}()
	}
	open.Wait()
	return w.err()
}

func (w *Writer) err() error {
	w.mu.Lock()
	defer w.mu.Unlock()
	return w.fatal
}

// commits returns the writes that were stored since the last call, for the oracle.
func (w *Writer) commits(from int) ([]Commit, int) {
	w.mu.Lock()
	defer w.mu.Unlock()
	var out []Commit
	for _, c := range w.log[from:] {
		if c.Err == "" {
			out = append(out, c)
		}
	}
	return out, len(w.log)
}
