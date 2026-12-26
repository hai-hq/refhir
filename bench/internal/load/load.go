// Package load sends requests at a fixed arrival rate (an open loop) and records what came back.
//
// Each request has a planned send time. Its latency runs from that time, not from when it was
// really sent, so a server that falls behind cannot hide it: the requests that waited their turn
// count the wait. The number of requests in flight has a limit, and one past the limit waits in
// line with its clock running.
package load

import (
	"context"
	"fmt"
	"math"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/hai-hq/refhir/bench/internal/run"
)

// Result is how one request ended.
type Result struct {
	// Op and Class name the request in the report.
	Op, Class string
	// Status is the HTTP status, or 0 if there was no response.
	Status int
	Bytes  int64
	// Err is why the request failed. Empty for a correct answer.
	Err string
	// Wrong is true when the server said the request succeeded and the content was wrong.
	Wrong bool
}

// Plan is one open-loop measurement.
type Plan struct {
	Rate   float64 // requests planned for each second
	Warmup time.Duration
	Window time.Duration
	// MaxInFlight is how many requests may be open at once. Default 4096.
	MaxInFlight int
	// Drain is how long to wait for the last requests after the window. Default 30 s.
	Drain time.Duration
	// Do sends request n and checks the response. It is called from many goroutines.
	Do func(ctx context.Context, n int64) Result
}

// Recorder adds up results. It is safe for use from many goroutines.
type Recorder struct {
	mu     sync.Mutex
	ops    map[string]*run.Op
	closes time.Time // when the window closes; zero when there is none
}

// NewRecorder is an empty recorder.
func NewRecorder() *Recorder { return &Recorder{ops: map[string]*run.Op{}} }

const maxErrorSamples = 5

// Add records one finished request with its latency. Only a correct answer has a latency: a fast
// refusal must not make the server look quick.
func (r *Recorder) Add(res Result, latency time.Duration) {
	r.mu.Lock()
	op := r.op(res)
	op.Planned++
	op.Count++
	op.BytesIn += res.Bytes
	status := fmt.Sprint(res.Status)
	if res.Status == 0 {
		status = "none"
	}
	op.Status[status]++
	if res.Err != "" {
		op.Errors++
		if res.Wrong {
			op.Wrong++
		}
		if res.Status == 503 {
			op.Shed++
		}
		if len(op.ErrorSamples) < maxErrorSamples {
			op.ErrorSamples = append(op.ErrorSamples, res.Err)
		}
	}
	if res.Err == "" && (r.closes.IsZero() || time.Now().Before(r.closes)) {
		op.InWindow++
	}
	hist := op.Latency
	r.mu.Unlock()
	if res.Err == "" {
		hist.Record(latency)
	}
}

func (r *Recorder) op(res Result) *run.Op {
	op := r.ops[res.Op]
	if op == nil {
		op = &run.Op{Class: res.Class, Status: map[string]int64{}, Latency: run.NewHistogram()}
		r.ops[res.Op] = op
	}
	return op
}

// unfinished records requests that were due in the window and had no answer when the wait ended.
func (r *Recorder) unfinished(n int64) {
	if n <= 0 {
		return
	}
	r.mu.Lock()
	defer r.mu.Unlock()
	op := r.op(Result{Op: "unfinished", Class: "unfinished"})
	op.Planned += n
	op.Unfinished += n
	op.Errors += n
}

// Ops is what was recorded.
func (r *Recorder) Ops() map[string]*run.Op {
	r.mu.Lock()
	defer r.mu.Unlock()
	return r.ops
}

// Run carries out the plan. onWindow, if not nil, is called when the measured window opens and
// again when it closes.
func Run(ctx context.Context, p Plan, onWindow func(open bool)) (*Recorder, error) {
	if p.Rate <= 0 || p.Window <= 0 {
		return nil, fmt.Errorf("an open-loop plan needs a rate and a window")
	}
	if p.MaxInFlight <= 0 {
		p.MaxInFlight = 4096
	}
	if p.Drain <= 0 {
		p.Drain = 30 * time.Second
	}
	rec := NewRecorder()
	total := int64(math.Ceil(p.Rate * (p.Warmup + p.Window).Seconds()))
	first := int64(math.Ceil(p.Rate * p.Warmup.Seconds())) // the first request that is measured
	if total <= first {
		return nil, fmt.Errorf("at %g requests/s a window of %s holds no request", p.Rate, p.Window)
	}
	interval := float64(time.Second) / p.Rate

	reqCtx, cancel := context.WithCancel(ctx)
	defer cancel()
	// The line that planned requests wait in. It holds all of them, so the clock that plans them is
	// never held up by the server.
	due := make(chan int64, total)
	var finished atomic.Int64
	var closed atomic.Bool
	var wg sync.WaitGroup
	start := time.Now()
	rec.closes = start.Add(p.Warmup + p.Window)
	planned := func(n int64) time.Time { return start.Add(time.Duration(float64(n) * interval)) }

	worker := func() {
		defer wg.Done()
		for n := range due {
			if reqCtx.Err() != nil {
				return
			}
			res := p.Do(reqCtx, n)
			latency := time.Since(planned(n))
			if n >= first && !closed.Load() && reqCtx.Err() == nil {
				rec.Add(res, latency)
				finished.Add(1)
			}
		}
	}
	// Workers start as they are needed, so a small rate does not open thousands of goroutines.
	workers := 0
	opened := false
	for n := int64(0); n < total; n++ {
		if wait := time.Until(planned(n)); wait > 0 {
			select {
			case <-time.After(wait):
			case <-ctx.Done():
				close(due)
				return rec, ctx.Err()
			}
		}
		if n == first && onWindow != nil {
			opened = true
			onWindow(true)
		}
		due <- n
		if workers < p.MaxInFlight && len(due) > 0 {
			workers++
			wg.Add(1)
			go worker()
		}
	}
	close(due)
	if wait := time.Until(start.Add(p.Warmup + p.Window)); wait > 0 {
		time.Sleep(wait)
	}
	if opened {
		onWindow(false)
	}
	done := make(chan struct{})
	go func() { wg.Wait(); close(done) }()
	select {
	case <-done:
	case <-time.After(p.Drain):
	case <-ctx.Done():
	}
	closed.Store(true)
	cancel()
	<-done // every Do honors its context, so this is short
	rec.unfinished(total - first - finished.Load())
	return rec, ctx.Err()
}

// Totals adds up every op.
func Totals(ops map[string]*run.Op) (planned, errors, inWindow int64, all *run.Histogram) {
	all = run.NewHistogram()
	for _, op := range ops {
		inWindow += op.InWindow
		planned += op.Planned
		errors += op.Errors
		all.Merge(op.Latency)
	}
	return planned, errors, inWindow, all
}

// Snippet is a response body as one short line, for an error sample.
func Snippet(body []byte) string {
	s := strings.Join(strings.Fields(string(body)), " ")
	if len(s) > 240 {
		s = s[:240] + "..."
	}
	return s
}
