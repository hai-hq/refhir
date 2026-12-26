package load

import (
	"context"
	"encoding/json"
	"sync/atomic"
	"testing"
	"time"

	"github.com/hai-hq/refhir/bench/internal/run"
)

// A server that stops for a while must show it in every request that was due while it was stopped.
// A closed loop would record one slow request here.
func TestLatencyRunsFromThePlannedTime(t *testing.T) {
	var sent atomic.Int64
	begin := time.Now()
	gate := func(ctx context.Context, n int64) Result {
		sent.Add(1)
		// From 100 ms to 400 ms after the start, nothing is answered.
		if at := time.Since(begin); at > 100*time.Millisecond && at < 400*time.Millisecond {
			time.Sleep(400*time.Millisecond - at)
		}
		return Result{Op: "x", Status: 200}
	}
	rec, err := Run(context.Background(), Plan{Rate: 200, Window: 600 * time.Millisecond, MaxInFlight: 1, Do: gate}, nil)
	if err != nil {
		t.Fatal(err)
	}
	op := rec.Ops()["x"]
	if op.Count != 120 || sent.Load() != 120 {
		t.Fatalf("count %d, sent %d, want 120", op.Count, sent.Load())
	}
	// About 60 of the 120 requests were due in the stop; with one worker each waited its turn.
	if p50 := op.Latency.Millis(60); p50 < 1 {
		t.Errorf("p60 is %.2f ms: the wait was not counted", p50)
	}
	if p90 := op.Latency.Millis(90); p90 < 100 {
		t.Errorf("p90 is %.2f ms, want at least 100", p90)
	}
}

func TestShedIsCountedApart(t *testing.T) {
	rec := NewRecorder()
	rec.Add(Result{Op: "x", Status: 503, Err: "HTTP 503"}, time.Millisecond)
	rec.Add(Result{Op: "x", Status: 409, Err: "HTTP 409"}, time.Millisecond)
	rec.Add(Result{Op: "x", Status: 200}, time.Millisecond)
	op := rec.Ops()["x"]
	if op.Errors != 2 || op.Shed != 1 || op.Wrong != 0 || op.Status["503"] != 1 {
		t.Errorf("errors %d shed %d wrong %d status %v", op.Errors, op.Shed, op.Wrong, op.Status)
	}
}

func TestErrorsWrongAndUnfinished(t *testing.T) {
	do := func(ctx context.Context, n int64) Result {
		switch n % 4 {
		case 0:
			return Result{Op: "x", Status: 200, Err: "total 3, want 4", Wrong: true}
		case 1:
			return Result{Op: "x", Status: 500, Err: "HTTP 500"}
		case 2:
			<-ctx.Done()
			return Result{Op: "x", Err: "gone"}
		}
		return Result{Op: "x", Status: 200}
	}
	rec, err := Run(context.Background(), Plan{Rate: 400, Window: 100 * time.Millisecond, Drain: 50 * time.Millisecond, Do: do}, nil)
	if err != nil {
		t.Fatal(err)
	}
	op, lost := rec.Ops()["x"], rec.Ops()["unfinished"]
	if op.Count != 30 || op.Errors != 20 || op.Wrong != 10 || op.Latency.Count() != 10 {
		t.Errorf("count %d errors %d wrong %d latencies %d", op.Count, op.Errors, op.Wrong, op.Latency.Count())
	}
	if lost == nil || lost.Unfinished != 10 || lost.Errors != 10 {
		t.Errorf("unfinished: %+v", lost)
	}
	planned, errors, _, _ := Totals(rec.Ops())
	if planned != 40 || errors != 30 {
		t.Errorf("planned %d errors %d, want 40 and 30", planned, errors)
	}
}

func TestWarmupIsNotRecorded(t *testing.T) {
	var windows []bool
	rec, err := Run(context.Background(), Plan{Rate: 100, Warmup: 200 * time.Millisecond, Window: 300 * time.Millisecond,
		Do: func(context.Context, int64) Result { return Result{Op: "x", Status: 200} }},
		func(open bool) { windows = append(windows, open) })
	if err != nil {
		t.Fatal(err)
	}
	if n := rec.Ops()["x"].Count; n != 30 {
		t.Errorf("recorded %d, want 30", n)
	}
	if len(windows) != 2 || !windows[0] || windows[1] {
		t.Errorf("window calls: %v", windows)
	}
}

func TestHistogramRoundTrip(t *testing.T) {
	h := run.NewHistogram()
	for i := 1; i <= 1000; i++ {
		h.Record(time.Duration(i) * time.Millisecond)
	}
	data, err := json.Marshal(h)
	if err != nil {
		t.Fatal(err)
	}
	var back run.Histogram
	if err := json.Unmarshal(data, &back); err != nil {
		t.Fatal(err)
	}
	if back.Count() != 1000 || back.Millis(99) != h.Millis(99) {
		t.Errorf("after the round trip: %d values, p99 %v, want %v", back.Count(), back.Millis(99), h.Millis(99))
	}
	back.Record(9 * time.Minute) // the range survives too
	back.Merge(h)
	if back.Count() != 2001 {
		t.Errorf("after the merge: %d", back.Count())
	}
}
