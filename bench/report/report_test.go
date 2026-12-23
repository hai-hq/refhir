package main

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/hai-hq/refhir/bench/internal/run"
)

func sound() *run.Run {
	zero := 0.0
	r := &run.Run{
		SchemaVersion: run.SchemaVersion, ID: "r", Suite: "rest",
		Harness: run.Harness{Commit: "abc"}, Server: run.Server{Commit: "def", Backend: "sqlite"},
		Database: run.Database{Kind: "sqlite", JournalMode: "wal", Synchronous: "FULL"}, Settings: map[string]any{},
	}
	for _, role := range []string{"server", "load"} {
		r.Machines = append(r.Machines, run.Machine{Role: role, Hostname: role, Type: "x", PricePerHour: 1, ClockStart: &zero, ClockEnd: &zero})
	}
	for i := range run.MinRepeats {
		h := run.NewHistogram()
		h.Record(time.Duration(i+1) * time.Millisecond)
		r.Cells = append(r.Cells, &run.Cell{Name: "mixed", Workload: "mixed", Repeat: i + 1, Params: map[string]any{"rate": 10}, Metrics: map[string]float64{"throughput_per_s": 10}, Ops: map[string]*run.Op{"read": {Count: 1, Latency: h}}})
	}
	return r
}

func save(t *testing.T, r *run.Run) string {
	t.Helper()
	dir := t.TempDir()
	data, err := json.Marshal(r)
	if err == nil {
		err = os.WriteFile(filepath.Join(dir, "run.json"), data, 0o644)
	}
	if err != nil {
		t.Fatal(err)
	}
	return dir
}

func TestReport(t *testing.T) {
	out := t.TempDir()
	if err := write(out, false, []string{save(t, sound())}); err != nil {
		t.Fatal(err)
	}
	page, _ := os.ReadFile(filepath.Join(out, "report.md"))
	for _, want := range []string{"3.00 [1.00–5.00]", "27.78", "rest-p99.svg"} { // the median of 1 to 5 ms; $1 for 36,000 requests
		if !strings.Contains(string(page), want) {
			t.Errorf("the page does not hold %q:\n%s", want, page)
		}
	}
	if strings.Contains(string(page), "Draft") {
		t.Error("a sound run is marked as a draft")
	}
}

// The file's own list of problems does not decide: the rules are checked from the data.
func TestReportRefusesRunsThatBreakARule(t *testing.T) {
	for name, spoil := range map[string]func(*run.Run){
		"local":          func(r *run.Run) { r.Local = true },
		"too few":        func(r *run.Run) { r.Cells = r.Cells[1:] },
		"not durable":    func(r *run.Run) { r.Database.Synchronous = "OFF" },
		"shared machine": func(r *run.Run) { r.Machines[1].Hostname = "server" },
		"no clock":       func(r *run.Run) { r.Machines[0].ClockEnd = nil },
		"dirty":          func(r *run.Run) { r.Harness.Dirty = true },
	} {
		r := sound()
		spoil(r)
		r.Problems = nil
		dir, out := save(t, r), t.TempDir()
		if err := write(out, false, []string{dir}); err == nil {
			t.Errorf("%s: the run was accepted", name)
		}
		if err := write(out, true, []string{dir}); err != nil {
			t.Errorf("%s: a draft was refused: %v", name, err)
		}
		page, _ := os.ReadFile(filepath.Join(out, "report.md"))
		if !strings.Contains(string(page), "Do not publish") {
			t.Errorf("%s: the draft is not marked", name)
		}
	}
}
