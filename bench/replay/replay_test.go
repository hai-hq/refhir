package main

import (
	"context"
	"os"
	"testing"
	"time"

	"github.com/hai-hq/refhir/bench/internal/target"
)

func TestLearnMatchesKnownIDsFirst(t *testing.T) {
	n := names{"t1": "A", "t2": "B"}
	n.learn([]string{"Task/t1@3", "Task/t2@4", "Appointment/x@9"}, []string{"Appointment/N@70", "Task/B@61", "Task/A@60"})
	for old, want := range map[string]string{"Task/t1@3": "Task/A@60", "Task/t2@4": "Task/B@61", "Appointment/x@9": "Appointment/N@70", "x": "N"} {
		if n[old] != want {
			t.Errorf("%s is %s, want %s", old, n[old], want)
		}
	}
	got, err := n.translate(map[string]any{"resource": map[string]any{"resourceType": "Task", "id": "t1", "meta": map[string]any{"versionId": "3"}}, "basis": []any{"Task/t1@3"}})
	if err != nil {
		t.Fatal(err)
	}
	resource := got["resource"].(map[string]any)
	if resource["id"] != "A" || resource["meta"].(map[string]any)["versionId"] != "60" || got["basis"].([]any)[0] != "Task/A@60" {
		t.Errorf("translated to %v", got)
	}
}

// The recordings are of the rule agent: a booking and a task whose first write is refused because
// the other actor came first, and an order that nothing disturbs.
func recordings(t *testing.T) []*Trace {
	traces, err := readTraces([]string{"testdata"}, "../agents/tasks")
	if err != nil {
		t.Fatal(err)
	}
	if len(traces) != 3 {
		t.Fatalf("%d recordings, want 3", len(traces))
	}
	return traces
}

func TestTraceKeepsTheOrderOfEvents(t *testing.T) {
	for _, trace := range recordings(t) {
		change, refused := -1, -1
		for i, e := range trace.Events {
			if e.other {
				change = i
			}
			if e.refused {
				refused = i
			}
			if e.after < 0 || e.after > time.Minute {
				t.Errorf("%s: event %d waits %s", trace.Name, i, e.after)
			}
		}
		if refused >= 0 && change != refused-1 {
			t.Errorf("%s: the refused write is event %d and the change is event %d", trace.Name, refused, change)
		}
	}
}

// TestReplay needs a ReFHIR program in REFHIR_BIN.
func TestReplay(t *testing.T) {
	bin := os.Getenv("REFHIR_BIN")
	if bin == "" {
		t.Skip("set REFHIR_BIN to run this test")
	}
	traces := recordings(t)
	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Minute)
	defer cancel()
	o := &options{Options: &target.Options{Local: true, Bin: bin, Backend: target.SQLite, Warmup: time.Second}, speed: 1, share: 1}
	server, err := target.Open(ctx, o.Options, target.Variant{Empty: true})
	if err != nil {
		t.Fatal(err)
	}
	defer server.Close()

	// With records of its own, each agent sees what the recording saw.
	c, err := o.cell(ctx, server, traces, 12, 1)
	if err != nil {
		t.Fatal(err)
	}
	for name, want := range map[string]float64{"agents_finished": 12, "live_queries_held": 24, "live_queries_held_at_end": 24, "refused_as_recorded": 8, "refused_new": 0, "not_refused_again": 0, "gave_up": 0, "other_errors": 0, "failed_calls": 0} {
		if c.Metrics[name] != want {
			t.Errorf("%s is %v, want %v (%v)", name, c.Metrics[name], want, c.Notes)
		}
	}
	// Agents that share records refuse one another's writes, and read again.
	o.share = 4
	if c, err = o.cell(ctx, server, traces, 12, 1); err != nil {
		t.Fatal(err)
	}
	if c.Metrics["agents_finished"] != 12 || c.Metrics["agent_retries"]+c.Metrics["refused_as_recorded"] == 0 || c.Metrics["failed_calls"] != 0 {
		t.Errorf("shared records: %v %v", c.Metrics, c.Notes)
	}
}
