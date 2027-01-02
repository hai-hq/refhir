package main

import (
	"compress/gzip"
	"context"
	"encoding/json"
	"fmt"
	"math/rand/v2"
	"net/http"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"sync/atomic"
	"time"

	"github.com/hai-hq/refhir/bench/internal/fhir"
	"github.com/hai-hq/refhir/bench/internal/load"
	"github.com/hai-hq/refhir/bench/internal/run"
	"github.com/hai-hq/refhir/bench/internal/target"
)

type bench struct {
	*options
	t      *target.Target
	r      *run.Run
	dir    string
	hooks  *hookServer
	repeat int
}

// add adds a finished cell to the run and writes run.json. It returns a target.DownError when the
// server stopped during the cell.
func (b *bench) add(ctx context.Context, c *run.Cell) error {
	return target.Record(ctx, b.t, b.r, b.dir, c)
}

// stage is the data of a cell, stored and ready.
type stage struct {
	plan    *Plan
	writer  *Writer
	oracle  *Oracle
	queries []Query
	retries atomic.Int64 // checkpoint reads sent again after a refusal
}

func (b *bench) prepare(ctx context.Context, s spec) (*stage, error) {
	warmup := b.Warmup
	if s.noWarmup {
		warmup = 0
	}
	st := &stage{plan: s.plan(warmup, b.Window)}
	c := fhir.New(b.t.Primary, []string{b.t.Primary}, b.t.Token, maxOpenWrites)
	st.writer = newWriter(c)
	stored, err := st.writer.setup(ctx, st.plan)
	if err != nil {
		return nil, fmt.Errorf("store the scenario's data: %w", err)
	}
	for _, gp := range st.plan.Worklists {
		st.queries = append(st.queries, newQuery("worklist:"+st.writer.gps[gp]))
	}
	for _, p := range st.plan.Charts {
		st.queries = append(st.queries, newQuery("chart:"+st.writer.id(p)))
	}
	st.oracle = newOracle(st.queries)
	st.oracle.Begin(stored, time.Now().UnixNano())
	// The model has to agree with the server before any write, too.
	return st, st.checkpoint(ctx, c)
}

// maxChecked is how many queries a checkpoint compares. A cell with more is compared at a sample.
const maxChecked = 200

// checkpoint compares the oracle's results with the server's. No write may be open.
func (st *stage) checkpoint(ctx context.Context, c *fhir.Client) error {
	queries := st.queries
	if len(queries) > maxChecked {
		queries = slices.Clone(queries)
		rng := rand.New(rand.NewPCG(seed, 1))
		rng.Shuffle(len(queries), func(i, j int) { queries[i], queries[j] = queries[j], queries[i] })
		queries = queries[:maxChecked]
	}
	for _, q := range queries {
		var resp *fhir.Response
		err := patiently(ctx, &st.retries, func() (err error) {
			if resp, err = c.Do(ctx, http.MethodGet, c.Primary+q.path(), nil, nil); err == nil && resp.Status != http.StatusOK {
				err = answerError(resp.Status, resp.Header, fmt.Sprintf("checkpoint: %s: HTTP %d: %s", q.path(), resp.Status, fhir.Diagnostics(resp.Body)))
			}
			return err
		})
		if err != nil {
			return err
		}
		view, _, err := parseView(resp.Body)
		if err != nil {
			return err
		}
		line := st.oracle.lines[q.Key]
		if want := line.States[len(line.States)-1]; view.Order != want.Order {
			tokens := make([]string, len(line.List))
			for i, r := range line.List {
				tokens[i] = r.token()
			}
			return fmt.Errorf("checkpoint: the oracle and the server disagree about %s\n  oracle: %s\n  server: %s", q.path(), strings.Join(tokens, " "), strings.Join(view.Tokens, " "))
		}
	}
	return nil
}

func (b *bench) fleet(s spec) *Fleet {
	f := &Fleet{arm: s.arm, primary: b.t.Primary, reads: []string{b.t.Primary}, hooks: b.hooks, dial: b.t.LiveOptions(), traffic: &Traffic{}, views: newViewCache(), perConn: s.perConn}
	if s.replicas {
		f.reads = b.t.Replicas
	}
	return f
}

// serverRSS is the memory of the processes the clients are connected to.
func (b *bench) serverRSS(ctx context.Context) float64 {
	total := 0.0
	for role, processes := range b.t.Processes(ctx) {
		if role == "server" || strings.HasPrefix(role, "replica") {
			total += float64(processes["refhir"].RSSBytes)
		}
	}
	return total
}

func (b *bench) cell(ctx context.Context, s spec) (*run.Cell, error) {
	st, err := b.prepare(ctx, s)
	if err != nil {
		return nil, err
	}
	warmup := b.Warmup
	if s.noWarmup {
		warmup = 0
	}
	c := &run.Cell{Name: s.name, Workload: "sync", Params: s.params, Repeat: b.repeat, WarmupS: warmup.Seconds()}

	queries := make([]Query, s.clients)
	for i := range queries {
		queries[i] = st.queries[i%len(st.queries)]
	}
	f := b.fleet(s)
	f.patient = true
	before := b.serverRSS(ctx)
	connecting := time.Now()
	if err := f.start(ctx, queries); err != nil {
		if f.stop != nil {
			f.close(context.WithoutCancel(ctx))
		}
		return nil, fmt.Errorf("start the clients: %w", err)
	}
	connected := time.Since(connecting)
	time.Sleep(time.Second)
	idle := b.serverRSS(ctx)

	stopDrops := make(chan struct{})
	if s.dropEvery > 0 {
		go func() {
			tick := time.NewTicker(s.dropEvery)
			defer tick.Stop()
			for {
				select {
				case <-tick.C:
					f.drop()
				case <-stopDrops:
					return
				}
			}
		}()
	}
	in, out, requests := f.traffic.In.Load(), f.traffic.Out.Load(), f.traffic.Requests.Load()
	replayed := 0
	replay := func() error {
		var commits []Commit
		commits, replayed = st.writer.commits(replayed)
		return st.oracle.Replay(commits)
	}
	monitor := b.t.Watch(ctx)
	began := time.Now()
	err = st.writer.play(ctx, st.plan.Steps, warmup, func(ctx context.Context) error {
		if err := replay(); err != nil {
			return err
		}
		return st.checkpoint(ctx, st.writer.c)
	})
	close(stopDrops)
	if err == nil {
		err = replay()
	}
	var settled time.Duration
	converged := false
	if err == nil {
		settled, converged = f.settle(ctx, st.oracle)
		err = ctx.Err()
	}
	end := time.Now()
	c.Samples = monitor.Stop()
	in, out, requests = f.traffic.In.Load()-in, f.traffic.Out.Load()-out, f.traffic.Requests.Load()-requests
	f.close(context.WithoutCancel(ctx))
	if err == nil {
		err = f.err()
	}
	if err == nil {
		err = st.checkpoint(ctx, st.writer.c)
	}
	if files, ferr := b.save(s, st, f); ferr == nil {
		c.Files = files
	} else if err == nil {
		err = ferr
	}
	if err != nil {
		return nil, err
	}

	st.oracle.Finish()
	v := newVerdict()
	logs := make([][]Shown, len(f.clients))
	for _, line := range f.log {
		logs[line.Client] = append(logs[line.Client], line)
	}
	from, to := st.writer.from, st.writer.to
	for _, lines := range logs {
		if err := st.oracle.Judge(v, lines, from, to, end.UnixNano()); err != nil {
			return nil, err
		}
	}
	c.WindowS = time.Duration(to - from).Seconds()
	c.Ops = map[string]*run.Op{
		"view_from_ack":     {Class: "view", Count: v.FromAck.Count(), Latency: v.FromAck},
		"view_from_send":    {Class: "view", Count: v.FromSend.Count(), Unfinished: v.Unseen, Latency: v.FromSend},
		"removal_from_ack":  {Class: "removal", Count: v.RemovalLatency.Count(), Unfinished: v.Missed, Latency: v.RemovalLatency},
		"write_from_plan":   {Class: "write", Latency: run.NewHistogram(), Errors: int64(st.writer.failed), Unfinished: int64(st.writer.abandoned)},
		"view_early_window": {Class: "sustained", Count: v.Early.Count(), Latency: v.Early},
		"view_late_window":  {Class: "sustained", Count: v.Late.Count(), Latency: v.Late},
	}
	if v.Recovery.Count() > 0 || v.Unrecovered > 0 {
		c.Ops["recovery"] = &run.Op{Class: "recovery", Count: v.Recovery.Count(), Unfinished: v.Unrecovered, Latency: v.Recovery}
	}
	written := 0
	for _, commit := range st.writer.log {
		if commit.Err == "" {
			written++
			c.Ops["write_from_plan"].Latency.Record(time.Duration(commit.Acked - commit.Planned))
		}
	}
	c.Ops["write_from_plan"].Count = int64(written)

	hours := end.Sub(began).Hours() * float64(v.Clients)
	c.Metrics = target.Usage(c.Samples)
	for name, value := range map[string]float64{
		"commits":                       float64(written),
		"commits_per_s":                 float64(written) / time.Duration(to-from).Seconds() * float64(to-from) / float64(to-began.UnixNano()),
		"changes":                       float64(v.Changes),
		"unseen_changes":                float64(v.Unseen),
		"stale_share":                   float64(v.Stale) / float64(max(1, v.Watched)),
		"views":                         float64(v.Views),
		"wrong_views":                   float64(v.Wrong),
		"wrong_order_views":             float64(v.WrongOrder),
		"removals":                      float64(v.Removals),
		"missed_removals":               float64(v.Missed),
		"pushes":                        float64(v.Pushes),
		"client_errors":                 float64(f.errors),
		"lost_live_queries":             float64(f.lost.Load()),
		"start_retries":                 float64(f.retries.Load()),
		"checkpoint_retries":            float64(st.retries.Load()),
		"refused_writes":                float64(st.writer.failed),
		"abandoned_writes":              float64(st.writer.abandoned),
		"shed_writes":                   float64(st.writer.shed),
		"settle_s":                      settled.Seconds(),
		"converged":                     asNumber(converged),
		"connect_s":                     connected.Seconds(),
		"http_requests_per_client_hour": float64(requests) / hours,
		"pushes_per_client_hour":        float64(v.Pushes) / hours,
		"bytes_in_per_client_hour":      float64(in) / hours,
		"bytes_out_per_client_hour":     float64(out) / hours,
		"rss_per_client_bytes":          (idle - before) / float64(v.Clients),
		"sustained":                     asNumber(sustains(s.arm, v, st.writer)),
	} {
		c.Metrics[name] = value
	}
	if s.arm == "sub-hook" {
		// The notifications come in on the receiver, not on the clients' own sockets.
		c.Metrics["bytes_in_per_client_hour"] += float64(b.hooks.in.Swap(0)) / hours
	}
	cpu := c.Metrics["server_cpu_seconds"]
	for key, value := range c.Metrics {
		if strings.HasPrefix(key, "replica") && strings.HasSuffix(key, "_cpu_seconds") {
			cpu += value
		}
	}
	c.Metrics["cpu_s_per_client_hour"] = cpu / hours
	if v.Changes > 0 {
		// Changes of the warm-up are pushed too, so the pushes are compared with all of them.
		all := 0
		for _, client := range f.clients {
			all += len(st.oracle.lines[client.query.Key].States) - 1
		}
		c.Metrics["pushes_per_change"] = float64(v.Pushes) / float64(max(1, all))
	}
	if s.scenario == "6" {
		c.Metrics["pushes_per_burst"] = float64(v.Pushes) / float64(v.Clients) / (float64(len(st.plan.Steps)) / burstSize)
	}
	if v.Example != "" {
		c.Notes = append(c.Notes, v.Example)
	}
	if f.sample != "" {
		c.Notes = append(c.Notes, fmt.Sprintf("%d searches failed, the first with: %s", f.errors, f.sample))
	}
	for _, commit := range st.writer.log {
		if commit.Err != "" {
			c.Notes = append(c.Notes, fmt.Sprintf("%d writes were refused, the first with: %s", st.writer.failed, commit.Err))
			break
		}
	}
	if err := b.add(ctx, c); err != nil {
		return nil, err
	}
	fmt.Printf("%-34s #%d  changes %6d  view p50 %8.1f  p99 %8.1f ms  stale %5.1f%%  wrong %4d  missed %3d  unseen %4d  pushes/change %.2f  settled %.1fs %v\n",
		s.name, b.repeat, v.Changes, v.FromAck.Millis(50), v.FromAck.Millis(99), 100*c.Metrics["stale_share"], v.Wrong, v.Missed, v.Unseen, c.Metrics["pushes_per_change"], settled.Seconds(), converged)
	return c, nil
}

func asNumber(b bool) float64 {
	if b {
		return 1
	}
	return 0
}

const (
	// growthFloor is a latency below which growth does not matter.
	growthFloor = 100 * time.Millisecond
	// sustainedP95 is the largest p95 of a rate that counts as sustained. Polling gets its interval
	// on top.
	sustainedP95 = time.Second
)

// sustains reports whether the clients kept up: every write went out, the views at the end of the
// window came about as soon after their writes as the ones in its first half, and they were not
// late all along. The last rule is needed because a server that folds many commits into one push
// stops getting later when it is far behind: its latency is then bad but steady.
func sustains(arm string, v *Verdict, w *Writer) bool {
	if w.abandoned > 0 || w.failed > 0 {
		return false
	}
	if v.FromSend.Count() > 0 && v.FromSend.Millis(95) > float64((sustainedP95+pollInterval(arm)).Milliseconds()) {
		return false
	}
	limit := max(2*v.Early.Millis(50), float64(growthFloor.Milliseconds()))
	return v.Late.Count() == 0 || v.Late.Millis(50) <= limit
}

// save writes the raw files of a cell: the scenario file, the writer's log and the clients' log.
func (b *bench) save(s spec, st *stage, f *Fleet) ([]string, error) {
	base := fmt.Sprintf("%s-%d", s.name, b.repeat)
	names := []string{base + "-plan.ndjson.gz", base + "-writes.ndjson.gz", base + "-views.ndjson.gz"}
	return names, errorsOf(
		ndjson(filepath.Join(b.dir, names[0]), slices.Values(st.plan.Steps)),
		ndjson(filepath.Join(b.dir, names[1]), slices.Values(st.writer.log)),
		ndjson(filepath.Join(b.dir, names[2]), slices.Values(f.log)))
}

func ndjson[T any](path string, items func(func(T) bool)) error {
	file, err := os.Create(path)
	if err != nil {
		return err
	}
	zip := gzip.NewWriter(file)
	enc := json.NewEncoder(zip)
	for item := range items {
		if err := enc.Encode(item); err != nil {
			file.Close()
			return err
		}
	}
	if err := zip.Close(); err != nil {
		file.Close()
		return err
	}
	return file.Close()
}

// churn is scenario 9: clients come and go at a fixed rate. Each one connects, waits for its first
// result and leaves, and the latency is from the planned moment to that result.
func (b *bench) churn(ctx context.Context, s spec) error {
	st, err := b.prepare(ctx, s)
	if err != nil {
		return err
	}
	c := &run.Cell{Name: s.name, Workload: "sync", Params: s.params, Repeat: b.repeat, WarmupS: b.Warmup.Seconds(), WindowS: b.Window.Seconds()}
	var monitor *target.Monitor
	rec, err := load.Run(ctx, load.Plan{Rate: s.adds, Warmup: b.Warmup, Window: b.Window, MaxInFlight: 1024, Do: func(ctx context.Context, n int64) load.Result {
		res := load.Result{Op: "add-remove", Class: s.arm, Status: http.StatusOK}
		f := b.fleet(s)
		q := st.queries[n%int64(len(st.queries))]
		err := f.start(ctx, []Query{q})
		if f.stop != nil {
			// Leaving is part of the load, and not part of the latency: the client has its result.
			defer func() { go f.close(context.WithoutCancel(ctx)) }()
		}
		if err != nil {
			res.Err, res.Status = err.Error(), 0
			return res
		}
		f.clients[0].mu.Lock()
		defer f.clients[0].mu.Unlock()
		if line := st.oracle.lines[q.Key]; f.clients[0].view.Order != line.States[0].Order {
			res.Err, res.Wrong = "the first result is wrong", true
		}
		return res
	}}, func(open bool) {
		if open {
			monitor = b.t.Watch(ctx)
		} else {
			c.Samples = monitor.Stop()
		}
	})
	if err != nil {
		return err
	}
	c.Ops = rec.Ops()
	planned, errors, inWindow, all := load.Totals(c.Ops)
	c.Metrics = target.Usage(c.Samples)
	c.Metrics["throughput_per_s"] = float64(inWindow) / b.Window.Seconds()
	c.Metrics["error_share"] = float64(errors) / float64(max(1, planned))
	if err := b.add(ctx, c); err != nil {
		return err
	}
	fmt.Printf("%-34s #%d  %.0f/s asked  %.0f/s done  first result p50 %.1f  p99 %.1f ms  errors %.2f%%\n", s.name, b.repeat, s.adds, c.Metrics["throughput_per_s"], all.Millis(50), all.Millis(99), 100*c.Metrics["error_share"])
	for _, op := range c.Ops {
		if len(op.ErrorSamples) > 0 {
			fmt.Println("   ", op.ErrorSamples[0])
		}
	}
	return nil
}

// sustained is scenario 11: for each number of clients, the highest commit rate at which the views
// keep up. The rate doubles until they do not, and then the harness looks between the two.
func (b *bench) sustained(ctx context.Context) error {
	for _, clients := range pick(b.grid.clients, []int{10, 100, 1000}) {
		for _, arm := range b.grid.arms {
			held, failed := 0.0, 0.0
			step := func(rate float64) (bool, error) {
				s := spec{scenario: "11", name: fmt.Sprintf("s11-%s-c%d-r%g", arm, clients, rate), arm: arm, clients: clients, perConn: 1,
					params: map[string]any{"scenario": "11", "arm": arm, "clients": clients, "commits_per_s": rate}, plan: renames(min(clients, 100), 10, rate)}
				c, err := b.cell(ctx, s)
				if err != nil {
					return false, err
				}
				ok := c.Metrics["sustained"] == 1
				if ok {
					held = rate
				} else {
					failed = rate
				}
				return ok, nil
			}
			for rate := 10.0; rate <= b.satMax; rate *= 2 {
				ok, err := step(rate)
				if err != nil {
					return err
				}
				if !ok {
					break
				}
			}
			for range 3 {
				if between := float64(int((held + failed) / 2)); failed > 0 && between > held && between < failed {
					if _, err := step(between); err != nil {
						return err
					}
				}
			}
			c := &run.Cell{Name: fmt.Sprintf("s11-%s-c%d", arm, clients), Workload: "sync", Repeat: b.repeat, WarmupS: b.Warmup.Seconds(), WindowS: b.Window.Seconds(),
				Params:  map[string]any{"scenario": "11", "arm": arm, "clients": clients},
				Metrics: map[string]float64{"sustained_commits_per_s": held}}
			if failed == 0 {
				c.Notes = append(c.Notes, fmt.Sprintf("the clients kept up at every rate up to %.0f/s", held))
			}
			if err := b.add(ctx, c); err != nil {
				return err
			}
			fmt.Printf("%-34s #%d  highest sustained rate %.0f commits/s\n", c.Name, b.repeat, held)
		}
	}
	return nil
}
