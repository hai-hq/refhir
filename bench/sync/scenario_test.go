package main

import (
	"context"
	"flag"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"testing"
	"time"

	"github.com/hai-hq/refhir/bench/internal/run"
	"github.com/hai-hq/refhir/bench/internal/target"
)

// Scenario 1 on a real server. A live query must never show a result that was not true at some
// commit, and must never keep a record that left. A client that trusts Subscriptions alone must
// keep some: if it does not, the harness has stopped seeing what it is there to see.
//
// Set REFHIR_BIN to the server's binary. Without it the test is skipped.
func TestScenario1(t *testing.T) {
	bin := os.Getenv("REFHIR_BIN")
	if bin == "" {
		t.Skip("set REFHIR_BIN to run this test")
	}
	bin, err := filepath.Abs(bin)
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 4*time.Minute)
	t.Cleanup(cancel)
	flags := flag.NewFlagSet("sync", flag.ContinueOnError)
	o := &options{Options: target.Flags(flags)}
	if err := flags.Parse([]string{"--local", "--refhir-bin", bin, "--window", "8s", "--repeats", "1"}); err != nil {
		t.Fatal(err)
	}
	o.grid = grid{arms: []string{"live", "sub-ws", "sub-naive", "poll-1s"}, streamRate: 10}
	server, err := target.Open(ctx, o.Options, target.Variant{Empty: true})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(server.Close)
	hooks, err := newHookServer(server, "", "")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { hooks.server.Close() })
	specs, err := o.grid.specs("1")
	if err != nil {
		t.Fatal(err)
	}
	for _, s := range specs {
		t.Run(s.arm, func(t *testing.T) {
			// Each arm has its own resources, so they can share the server.
			t.Parallel()
			b := &bench{options: o, t: server, r: &run.Run{}, dir: t.TempDir(), hooks: hooks, repeat: 1}
			// A checkpoint at which the oracle and the server disagree is an error here.
			c, err := b.cell(ctx, s)
			if err != nil {
				t.Fatal(err)
			}
			m := c.Metrics
			if m["changes"] == 0 || m["refused_writes"] != 0 || m["abandoned_writes"] != 0 {
				t.Fatalf("%v changes, %v refused writes, %v abandoned: %v", m["changes"], m["refused_writes"], m["abandoned_writes"], c.Notes)
			}
			if m["shed_writes"] > 0 {
				t.Logf("%v writes were sent again after a 503", m["shed_writes"])
			}
			if s.arm == "sub-naive" {
				if m["missed_removals"] == 0 || m["converged"] != 0 {
					t.Error("a client that applies notifications to a copy missed no removal")
				}
				return
			}
			if m["wrong_views"] != 0 {
				t.Errorf("%v wrong views: %v", m["wrong_views"], c.Notes)
			}
			if s.arm == "sub-ws" {
				return // no notification says that a record left, so it may still show the last one
			}
			if m["missed_removals"] != 0 || m["converged"] != 1 || m["unseen_changes"] != 0 {
				t.Errorf("%v missed removals and %v unseen changes: %v", m["missed_removals"], m["unseen_changes"], c.Notes)
			}
		})
	}
}

// Every result has to fit on one page, or a client and a checkpoint see only a part of it.
func TestBurstsStayOnOnePage(t *testing.T) {
	plan := bursts(0, 10*time.Minute)
	limit, _ := strconv.Atoi(pageSize)
	active := map[int]bool{}
	for _, it := range plan.Setup {
		active[it.R] = it.Set != nil && it.Set.Active
	}
	most := 0
	for _, step := range plan.Steps {
		for _, it := range step.Items {
			active[it.R] = it.Set != nil && it.Set.Active
		}
		n := 0
		for _, on := range active {
			if on {
				n++
			}
		}
		most = max(most, n)
	}
	if most > limit {
		t.Fatalf("the worklist reaches %d patients, more than one page of %d", most, limit)
	}
	if most < burstSize {
		t.Fatalf("the worklist never holds a whole burst: at most %d patients", most)
	}
}

// Scenario 11 measures speed, so each write must change a watched result in a way that every arm
// can see: no patient joins or leaves a worklist.
func TestRenamesKeepEveryList(t *testing.T) {
	plan := renames(20, 10, 50)(10*time.Second, time.Minute)
	gp := map[int][]int{}
	for _, it := range plan.Setup {
		if it.Set != nil {
			gp[it.R] = it.Set.GP
		}
	}
	if len(plan.Steps) != 50*70 {
		t.Fatalf("%d writes, want %d", len(plan.Steps), 50*70)
	}
	for _, step := range plan.Steps {
		if step.Op != "rename" || len(step.Items) != 1 {
			t.Fatalf("step %d is %s with %d items", step.N, step.Op, len(step.Items))
		}
		it := step.Items[0]
		was, ok := gp[it.R]
		if !ok || it.Set == nil || !it.Set.Active || !slices.Equal(it.Set.GP, was) {
			t.Fatalf("step %d moves patient %d on or off a worklist", step.N, it.R)
		}
	}
}

func TestManyTenantsScenario(t *testing.T) {
	specs, err := grid{arms: []string{"live", "sub-ws"}}.specs("12")
	if err != nil {
		t.Fatal(err)
	}
	if len(specs) != 2 {
		t.Fatalf("one cell for each arm, got %d", len(specs))
	}
	for _, s := range specs {
		if !s.tenants || s.clients != 50 || s.params["commits_per_s"] != 10.0 || s.name != "s12-"+s.arm+"-c50-r10" {
			t.Fatalf("got %+v", s)
		}
	}
}
