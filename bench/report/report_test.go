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
		r.Machines = append(r.Machines, run.Machine{Role: role, Hostname: role, Type: "x", PricePerHour: 1, PriceSource: "api", PriceDate: "2026-12-25", ClockStart: &zero, ClockEnd: &zero})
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
	if err := write(out, false, "", []string{save(t, sound())}); err != nil {
		t.Fatal(err)
	}
	page, _ := os.ReadFile(filepath.Join(out, "report.md"))
	for _, want := range []string{"3.00 [1.00–5.00]", "27.78", "rest-p99.svg", "$1.0000 an hour (AWS Price List API, 2026-12-25)"} { // the median of 1 to 5 ms; $1 for 36,000 requests
		if !strings.Contains(string(page), want) {
			t.Errorf("the page does not hold %q:\n%s", want, page)
		}
	}
	if strings.Contains(string(page), "Draft") {
		t.Error("a sound run is marked as a draft")
	}
}

// A cell on a server that stopped is listed as a problem, and its numbers are left out of a draft.
func TestDraftLeavesOutCellsWithAProblem(t *testing.T) {
	r := sound()
	h := run.NewHistogram()
	h.Record(time.Second)
	r.Cells = append(r.Cells, &run.Cell{Name: "mixed", Workload: "mixed", Repeat: 6, Params: map[string]any{"rate": 10}, Metrics: map[string]float64{"throughput_per_s": 0},
		Ops: map[string]*run.Op{"read": {Count: 1, Errors: 1, Latency: h}}, Problem: "the server stopped: connection refused"})
	out := t.TempDir()
	if err := write(out, true, "", []string{save(t, r)}); err != nil {
		t.Fatal(err)
	}
	page, _ := os.ReadFile(filepath.Join(out, "report.md"))
	for _, want := range []string{"3.00 [1.00–5.00]", "cell mixed #6 is not a result: the server stopped"} {
		if !strings.Contains(string(page), want) {
			t.Errorf("the page does not hold %q:\n%s", want, page)
		}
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
		"no price":       func(r *run.Run) { r.Machines[0].PricePerHour = 0 },
		"unfinished":     func(r *run.Run) { r.Unfinished = true },
		"server stopped": func(r *run.Run) { r.Cells[0].Problem = "the server stopped" },
	} {
		r := sound()
		spoil(r)
		r.Problems = nil
		dir, out := save(t, r), t.TempDir()
		if err := write(out, false, "", []string{dir}); err == nil {
			t.Errorf("%s: the run was accepted", name)
		}
		if err := write(out, true, "", []string{dir}); err != nil {
			t.Errorf("%s: a draft was refused: %v", name, err)
		}
		page, _ := os.ReadFile(filepath.Join(out, "report.md"))
		if !strings.Contains(string(page), "Do not publish") {
			t.Errorf("%s: the draft is not marked", name)
		}
	}
}

// A price from the table fills a run without one, and the page says it was added.
func TestReportAddsPrices(t *testing.T) {
	r := sound()
	for i := range r.Machines {
		r.Machines[i].Type, r.Machines[i].Region, r.Machines[i].PricePerHour = "m8id.2xlarge", "eu-north-1", 0
	}
	dir := save(t, r)
	before, _ := os.ReadFile(filepath.Join(dir, "run.json"))
	table := filepath.Join(t.TempDir(), "prices.tsv")
	rows := "# type\tregion\tusd\tsource\tchecked\nm8id.2xlarge\teu-north-1\t1\thttps://aws.amazon.com/ec2/pricing/on-demand/\t2026-12-25\n"
	if err := os.WriteFile(table, []byte(rows), 0o644); err != nil {
		t.Fatal(err)
	}
	out := t.TempDir()
	if err := write(out, false, "", []string{dir}); err == nil {
		t.Error("a run without prices was accepted")
	}
	if err := write(out, false, table, []string{dir}); err != nil {
		t.Fatal(err)
	}
	page, _ := os.ReadFile(filepath.Join(out, "report.md"))
	for _, want := range []string{"27.78", "price table checked 2026-12-25, added after the run"} {
		if !strings.Contains(string(page), want) {
			t.Errorf("the page does not hold %q:\n%s", want, page)
		}
	}
	if after, _ := os.ReadFile(filepath.Join(dir, "run.json")); string(after) != string(before) {
		t.Error("the run's file changed")
	}
}

func TestPricesRefusesABadRow(t *testing.T) {
	for name, row := range map[string]string{"columns": "c6i.2xlarge\teu-north-1\t0.364\n", "zero": "c6i.2xlarge\teu-north-1\t0\tx\t2026-12-25\n"} {
		path := filepath.Join(t.TempDir(), "prices.tsv")
		if err := os.WriteFile(path, []byte(row), 0o644); err != nil {
			t.Fatal(err)
		}
		if _, err := prices(path); err == nil {
			t.Errorf("%s: the row was accepted", name)
		}
	}
}

// Every row of the checked-in table reads, and it has each type that aws.sh uses.
func TestCheckedInPrices(t *testing.T) {
	table, err := prices("../infra/prices.tsv")
	if err != nil {
		t.Fatal(err)
	}
	for _, key := range [][2]string{{"m8id.xlarge", "eu-north-1"}, {"m8id.2xlarge", "eu-north-1"}, {"c6i.2xlarge", "eu-north-1"}, {"m6id.2xlarge", "us-east-1"}, {"c6i.4xlarge", "us-east-1"}} {
		if _, ok := table[key]; !ok {
			t.Errorf("no price for %s in %s", key[0], key[1])
		}
	}
}
