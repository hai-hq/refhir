package main

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/hai-hq/refhir/bench/internal/run"
)

func op(ms float64) *run.Op {
	h := run.NewHistogram()
	h.Record(time.Duration(ms * float64(time.Millisecond)))
	return &run.Op{Count: 1, Latency: h}
}

// armRun is a Suite D rest run of one arm, with the cells the D-1 rules read.
func armRun(t *testing.T, arm string, knee, searchMS, writeMS, lagMS, fallback float64) *run.Run {
	r := &run.Run{ID: arm, Suite: "rest", Tier: "medium", Setup: "medium-one", Server: run.Server{Backend: "postgres"},
		Arm: &run.Arm{Name: arm, Status: run.ArmRan}, Settings: map[string]any{}}
	r.Machines = []run.Machine{{Role: "server", Cores: 8, MemoryBytes: 32 << 30}}
	r.Cells = []*run.Cell{
		{Name: "search-d", Workload: "search-d", Ops: map[string]*run.Op{"broad": op(searchMS), "text": op(searchMS)}, Metrics: map[string]float64{"wrong_cases": 0, "server_disk_search_max_bytes": 1e9, "server_disk_database_max_bytes": 1e10, "server_rss_max_bytes": 8 << 30}},
		{Name: "search-knee", Workload: "search-knee", Metrics: map[string]float64{"knee_per_s": knee}},
		{Name: "search-writes", Workload: "search-writes", Ops: map[string]*run.Op{"write": op(writeMS)}, Metrics: map[string]float64{"index_lag_p99_ms": lagMS, "fallback_share": fallback, "check_failures": 0}},
	}
	dir := t.TempDir()
	runDirs[r.ID] = dir
	if err := os.WriteFile(filepath.Join(dir, "parity.json"), []byte(`{"/Observation?x":{"count":3,"sha256":"aa"}}`), 0o644); err != nil {
		t.Fatal(err)
	}
	return r
}

func find(rules []Rule, name string) *Rule {
	for i := range rules {
		if rules[i].Rule == name {
			return &rules[i]
		}
	}
	return nil
}

func TestTantivyRule(t *testing.T) {
	base := armRun(t, "database", 400, 100, 20, 0, 0)
	good := armRun(t, "tantivy", 600, 80, 20.5, 900, 0.001)
	rules := Rules([]*run.Run{base, good})
	if got := find(rules, "Tantivy as the default search path"); got == nil || got.Result != pass {
		t.Fatalf("got %+v", rules)
	}
	slow := armRun(t, "tantivy", 600, 80, 20.5, 3000, 0.001)
	if got := find(Rules([]*run.Run{base, slow}), "Tantivy: index lag and fallbacks"); got == nil || got.Result != fail {
		t.Fatalf("a lag p99 of 3 s fails: %+v", got)
	}
	if got := find(Rules([]*run.Run{base, slow}), "Tantivy as the default search path"); got.Result != fail {
		t.Fatalf("one failed part fails the rule: %+v", got)
	}
	unknown := armRun(t, "tantivy", 600, 80, 20.5, 900, 0.001)
	delete(runDirs, unknown.ID)
	if got := find(Rules([]*run.Run{base, unknown}), "Tantivy: parity"); got.Result != noData {
		t.Fatalf("no parity.json is no data: %+v", got)
	}
}

func TestFeedRule(t *testing.T) {
	cell := func(arm string, failure bool, commit, lag, lost, early float64) *run.Cell {
		return &run.Cell{Name: arm, Workload: "feed", Params: map[string]any{"resources_per_s": 1000.0, "entries": 10.0, "failure": failure},
			Metrics: map[string]float64{"commit_p99_ms": commit, "lag_p99_ms": lag, "lost": lost, "early_duplicates": early}}
	}
	none := &run.Run{ID: "none", Suite: "feed", Arm: &run.Arm{Name: "none", Status: run.ArmRan}, Cells: []*run.Cell{cell("none", false, 10, 0, 0, 0)}}
	feed := &run.Run{ID: "feed", Suite: "feed", Arm: &run.Arm{Name: "feed", Status: run.ArmRan}, Cells: []*run.Cell{cell("feed", false, 10.3, 400, 0, 0), cell("feed-failure", true, 50, 2000, 0, 0)}}
	if got := find(Rules([]*run.Run{none, feed}), "Turn on feed"); got == nil || got.Result != pass {
		t.Fatalf("got %+v", Rules([]*run.Run{none, feed}))
	}
	feed.Cells[1].Metrics["lost"] = 2
	if got := find(Rules([]*run.Run{none, feed}), "No change lost after the restart"); got.Result != fail {
		t.Fatalf("got %+v", got)
	}
}

func TestNotRunArmsAreListed(t *testing.T) {
	skipped := &run.Run{ID: "skipped", Suite: "rest", Tier: "small", Server: run.Server{Backend: "sqlite"},
		Arm: &run.Arm{Name: "feed", Status: run.ArmNotRun, Reason: "the server answers 404 at /$changes"}, Settings: map[string]any{}}
	if problems := skipped.Check(); len(problems) != 0 {
		t.Fatalf("a run that did not run breaks no rule: %v", problems)
	}
	page := build([]*run.Run{skipped}, nil).String()
	if !strings.Contains(page, "Arms that did not run") || !strings.Contains(page, "404 at /$changes") || strings.Contains(page, "Suite A") {
		t.Fatalf("got:\n%s", page)
	}
}
