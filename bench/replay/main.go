// replay plays the transcripts of Suite C again, for many agents at once and with no model, so that
// the server is what limits them.
//
//	go run ./replay --local --traces results/<run>/transcripts --agents 10,100,1000
//
// Each agent holds the live queries of its transcript, waits as long as the model did, and makes the
// same calls. bench/README.md says what each number means.
package main

import (
	"context"
	"crypto/rand"
	"encoding/json"
	"flag"
	"fmt"
	mrand "math/rand/v2"
	"net/http"
	"os"
	"os/signal"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"time"

	"github.com/hai-hq/refhir/bench/internal/fhir"
	"github.com/hai-hq/refhir/bench/internal/load"
	"github.com/hai-hq/refhir/bench/internal/run"
	"github.com/hai-hq/refhir/bench/internal/target"
)

type options struct {
	*target.Options
	traces, tasks, agents string
	share                 int
	speed                 float64
}

func main() {
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	o := &options{Options: target.Flags(flag.CommandLine)}
	flag.StringVar(&o.traces, "traces", "", "transcripts to play: files, patterns or folders, with commas between them")
	flag.StringVar(&o.tasks, "tasks", "agents/tasks", "folder of the tasks that the transcripts name")
	flag.StringVar(&o.agents, "agents", "10,100,1000", "how many agents run at once, one cell for each number")
	flag.IntVar(&o.share, "share", 1, "how many agents work on the same records")
	flag.Float64Var(&o.speed, "speed", 1, "play the pauses of the model this much faster")
	flag.Parse()
	if err := o.run(ctx); err != nil {
		fmt.Fprintln(os.Stderr, "replay:", err)
		os.Exit(1)
	}
}

func split(s string) []string {
	return strings.FieldsFunc(s, func(r rune) bool { return r == ',' || r == ' ' })
}

func (o *options) run(ctx context.Context) error {
	traces, err := readTraces(split(o.traces), o.tasks)
	if err != nil {
		return err
	}
	var sizes []int
	for _, text := range split(o.agents) {
		n, err := strconv.Atoi(text)
		if err != nil || n < 1 {
			return fmt.Errorf("--agents: %q is not a number of agents", text)
		}
		sizes = append(sizes, n)
	}
	if o.share < 1 || o.speed <= 0 {
		return fmt.Errorf("--share and --speed must be above 0")
	}
	var limit syscall.Rlimit
	if syscall.Getrlimit(syscall.RLIMIT_NOFILE, &limit) == nil {
		limit.Cur = limit.Max
		_ = syscall.Setrlimit(syscall.RLIMIT_NOFILE, &limit)
	}
	t, err := target.Open(ctx, o.Options, target.Variant{Empty: true})
	if err != nil {
		return err
	}
	defer t.Close()
	r, dir, err := run.New(o.Results, "replay", o.Tag(t, ""))
	if err != nil {
		return err
	}
	if err := t.Describe(ctx, r); err != nil {
		return err
	}
	var models []string
	for _, trace := range traces {
		if !slices.Contains(models, trace.Model) {
			models = append(models, trace.Model)
		}
	}
	r.Settings = map[string]any{"traces": len(traces), "models": models, "share": o.share, "speed": o.speed, "ramp_s": o.Warmup.Seconds(), "max_attempts": maxAttempts}
	for repeat := 1; repeat <= o.Repeats; repeat++ {
		for _, agents := range sizes {
			c, err := o.cell(ctx, t, traces, agents, repeat)
			if err == nil {
				err = target.Record(ctx, t, r, dir, c)
			}
			if err != nil {
				return target.Stopped(r, dir, fmt.Errorf("%d agents: %w", agents, err))
			}
		}
	}
	if err := t.Finish(ctx, r); err != nil {
		return target.Stopped(r, dir, err)
	}
	if err := r.Save(dir); err != nil {
		return err
	}
	fmt.Println("wrote", filepath.Join(dir, "run.json"))
	return nil
}

func uuid() string {
	var b [16]byte
	_, _ = rand.Read(b[:])
	b[6], b[8] = b[6]&0x0f|0x40, b[8]&0x3f|0x80
	return fmt.Sprintf("%x-%x-%x-%x-%x", b[:4], b[4:6], b[6:8], b[8:10], b[10:])
}

// each runs do for 0 to n-1, at most `at` of them at once, and returns the first error.
func each(ctx context.Context, n, at int, do func(ctx context.Context, i int) error) error {
	ctx, cancel := context.WithCancelCause(ctx)
	defer cancel(nil)
	slots := make(chan struct{}, at)
	var wg sync.WaitGroup
	for i := range n {
		slots <- struct{}{}
		if ctx.Err() != nil {
			break
		}
		wg.Add(1)
		go func() {
			defer wg.Done()
			defer func() { <-slots }()
			if err := do(ctx, i); err != nil {
				cancel(err)
			}
		}()
	}
	wg.Wait()
	return context.Cause(ctx)
}

func (o *options) cell(ctx context.Context, t *target.Target, traces []*Trace, size, repeat int) (*run.Cell, error) {
	client := &http.Client{Transport: &http.Transport{MaxIdleConns: 0, MaxIdleConnsPerHost: size + 16, IdleConnTimeout: 5 * time.Minute, DisableCompression: true}}
	defer client.CloseIdleConnections()
	rest := fhir.New(t.Primary, []string{t.Primary}, t.Token, 64)
	rec, n := load.NewRecorder(), &counts{}

	// The agents that share records play the same trace.
	worlds := make([]*world, (size+o.share-1)/o.share)
	if err := each(ctx, len(worlds), 8, func(ctx context.Context, i int) (err error) {
		worlds[i], err = traces[i%len(traces)].task.seed(ctx, rest, uuid)
		return err
	}); err != nil {
		return nil, err
	}
	all, cancel := context.WithCancel(ctx)
	defer cancel()
	before := t.Processes(ctx)
	agents := make([]*agent, size)
	defer func() {
		for _, a := range agents {
			if a != nil {
				a.close()
			}
		}
	}()
	if err := each(ctx, size, 32, func(_ context.Context, i int) error {
		g := i / o.share
		agents[i] = &agent{trace: traces[g%len(traces)], world: worlds[g], base: t.Primary, dial: t.LiveOptions(), http: client, rest: rest, rec: rec, n: n}
		return agents[i].open(all)
	}); err != nil {
		return nil, fmt.Errorf("connect the agents: %w", err)
	}
	held := n.held.Load()
	connected := t.Processes(ctx)

	name := fmt.Sprintf("replay-a%d", size)
	if o.share > 1 {
		name += fmt.Sprintf("-share%d", o.share)
	}
	c := &run.Cell{Name: name, Workload: "replay", Repeat: repeat, Params: map[string]any{"agents": size, "share": o.share, "speed": o.speed}}
	monitor := t.Watch(ctx)
	began := time.Now()
	rng := mrand.New(mrand.NewPCG(135, uint64(size)))
	starts := make([]time.Time, size)
	for i := range starts {
		starts[i] = began.Add(time.Duration(rng.Float64() * float64(o.Warmup)))
	}
	var failed string
	var mu sync.Mutex
	err := each(ctx, size, size, func(ctx context.Context, i int) error {
		err := agents[i].play(ctx, starts[i], o.speed)
		if err != nil && ctx.Err() == nil {
			mu.Lock()
			failed = err.Error()
			mu.Unlock()
			return nil // one agent that fails is a result, and the others go on
		}
		return err
	})
	took := time.Since(began)
	c.Samples = monitor.Stop()
	if err != nil {
		return nil, err
	}
	c.WindowS = took.Seconds()
	c.Ops = rec.Ops()
	c.Metrics = target.Usage(c.Samples)
	conflicts := counter(c.Samples, "occ_conflicts")
	for name, value := range map[string]float64{
		"agents": float64(size), "agents_finished": float64(n.finished.Load()),
		"live_queries_held": float64(held), "live_queries_held_at_end": float64(n.held.Load()), "lost_live_queries": float64(n.lost.Load()), "pushes": float64(n.pushes.Load()),
		"writes": float64(n.writes.Load()), "refused_as_recorded": float64(n.refusedAgain.Load()), "refused_new": float64(n.refusedNew.Load()), "not_refused_again": float64(n.notRefused.Load()),
		"agent_retries": float64(n.retries.Load()), "gave_up": float64(n.gaveUp.Load()), "conflict_409": float64(n.exhausted.Load()), "server_commit_conflicts": conflicts,
		"other_errors": float64(n.otherErrors.Load()), "failed_calls": float64(n.runtime.Load()),
		"server_rss_per_agent_bytes": (rss(connected) - rss(before)) / float64(size),
	} {
		c.Metrics[name] = value
	}
	if failed != "" {
		c.Notes = append(c.Notes, "an agent failed: "+failed)
	}
	fmt.Printf("%-18s #%d  %d of %d agents finished in %.1f s  %d live queries  %d writes  refused %d as recorded, %d new  retries %d  409s %d  commit conflicts %.0f  errors %d\n",
		name, repeat, n.finished.Load(), size, took.Seconds(), held, n.writes.Load(), n.refusedAgain.Load(), n.refusedNew.Load(), n.retries.Load(), n.exhausted.Load(), conflicts, n.otherErrors.Load()+n.runtime.Load())
	return c, nil
}

// counter is how much a counter of /healthz grew while the cell ran.
func counter(samples []run.Sample, name string) float64 {
	read := func(s run.Sample) float64 {
		var health map[string]any
		_ = json.Unmarshal(s.Health["server"], &health)
		value, _ := health[name].(float64)
		return value
	}
	if len(samples) < 2 {
		return 0
	}
	return read(samples[len(samples)-1]) - read(samples[0])
}

func rss(roles map[string]map[string]run.Process) (total float64) {
	for role, processes := range roles {
		if role != "database" {
			for _, p := range processes {
				total += float64(p.RSSBytes)
			}
		}
	}
	return total
}
