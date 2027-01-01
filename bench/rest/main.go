// rest is Suite A: a standard FHIR workload, sent at a fixed arrival rate. With a Suite D workload
// it runs the REST parts of Suite D once for each arm of --arms.
//
//	go run ./rest --local --dataset data/sets/S --backend sqlite
//	go run ./rest --targets targets.json --dataset data/sets/M --workloads crud,search,mixed
//	go run ./rest --targets targets.json --dataset data/sets/M1 --tier medium --arms database,text-rows --workloads search-d,saturation
//
// bench/README.md says how to run it, and what each field of the result means.
package main

import (
	"context"
	"flag"
	"fmt"
	"os"
	"os/signal"
	"path/filepath"
	"slices"
	"strings"
	"syscall"
	"time"

	"github.com/hai-hq/refhir/bench/internal/dataset"
	"github.com/hai-hq/refhir/bench/internal/fhir"
	"github.com/hai-hq/refhir/bench/internal/load"
	"github.com/hai-hq/refhir/bench/internal/run"
	"github.com/hai-hq/refhir/bench/internal/target"
)

// The workloads of the suite, in the order they run. The ones that need a server of their own come
// last: each makes a run.json of its own, since the server is part of what a run records.
var shared = []string{"search", "complex", "everything", "crud", "transactions", "mixed", "saturation", "export"}
var alone = []string{"ingest", "features", "coldstart"}

type options struct {
	*target.Options
	dataset     string
	workloads   []string
	rate        float64
	rates       map[string]float64
	inFlight    int
	p99Limit    time.Duration
	errorLimit  float64
	satStart    float64
	satMax      float64
	threads     []int
	ingestWait  time.Duration
	image       string
	onServer    bool
	backends    []string
	readYourOwn bool
	d           dOptions
}

func main() {
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	if err := start(ctx); err != nil {
		fmt.Fprintln(os.Stderr, "rest:", err)
		os.Exit(1)
	}
}

func start(ctx context.Context) error {
	o := &options{Options: target.Flags(flag.CommandLine)}
	workloads := flag.String("workloads", strings.Join(append(slices.Clone(shared), alone...), ","), "what to run")
	rates := flag.String("rates", "", "requests/s for a workload in place of --rate, such as crud=500,transaction-100=5")
	threads := flag.String("ingest-threads", "1,8,20,64", "connections of each ingest cell")
	flag.DurationVar(&o.ingestWait, "ingest-timeout", 10*time.Minute, "time an ingest Bundle may wait for its answer before it counts as failed")
	backends := flag.String("backends", "", "with --local: several backends, one after the other")
	flag.StringVar(&o.dataset, "dataset", "", "folder of the data set, with its manifest.json")
	flag.Float64Var(&o.rate, "rate", 200, "requests/s")
	flag.IntVar(&o.inFlight, "max-inflight", 1024, "requests that may be open at once; more wait in line with their clock running")
	flag.DurationVar(&o.p99Limit, "p99-limit", 250*time.Millisecond, "saturation: the p99 latency a server may not pass")
	flag.Float64Var(&o.errorLimit, "error-limit", 0.01, "saturation: the share of failed requests a server may not pass")
	flag.Float64Var(&o.satStart, "saturation-start", 100, "saturation: the first rate")
	flag.Float64Var(&o.satMax, "saturation-max", 100000, "saturation: the last rate")
	flag.StringVar(&o.image, "image", "", "coldstart: also time this Docker image, which must be on the machine")
	flag.BoolVar(&o.onServer, "on-server", false, "coldstart: this is the server machine of a published run, so the result is not marked local")
	flag.BoolVar(&o.readYourOwn, "read-your-writes", true, "with replicas: each read waits for the last write this client made")
	o.d.flags(flag.CommandLine)
	flag.Parse()

	o.workloads = list(*workloads)
	every := append(append(slices.Clone(shared), alone...), suiteD...)
	for _, name := range o.workloads {
		if !slices.Contains(every, name) {
			return fmt.Errorf("no workload %q: use %s", name, strings.Join(every, ", "))
		}
	}
	o.rates = map[string]float64{"transaction-1": 20, "transaction-10": 20, "transaction-100": 2, "everything": 5, "restart": 50}
	for _, pair := range list(*rates) {
		name, value, _ := strings.Cut(pair, "=")
		var rate float64
		if _, err := fmt.Sscan(value, &rate); err != nil || rate <= 0 {
			return fmt.Errorf("--rates %s: want workload=requests/s", pair)
		}
		o.rates[name] = rate
	}
	for _, each := range list(*threads) {
		var n int
		if _, err := fmt.Sscan(each, &n); err != nil || n < 1 {
			return fmt.Errorf("--ingest-threads %s: want numbers", *threads)
		}
		o.threads = append(o.threads, n)
	}
	o.backends = []string{o.Backend}
	if *backends != "" {
		if !o.Local {
			return fmt.Errorf("--backends is for --local: a targets file describes one backend")
		}
		o.backends = list(*backends)
	}
	if o.isSuiteD() {
		return o.suiteD(ctx)
	}
	for _, backend := range o.backends {
		each := *o
		opts := *o.Options
		each.Options = &opts
		each.Backend = backend
		if err := each.run(ctx); err != nil {
			if name := each.BackendName(); name != "" {
				return fmt.Errorf("%s: %w", name, err)
			}
			return err
		}
	}
	return nil
}

func list(s string) []string {
	return strings.FieldsFunc(s, func(r rune) bool { return r == ',' || r == ' ' })
}

func (o *options) rateOf(workload string) float64 {
	if rate, ok := o.rates[workload]; ok {
		return rate
	}
	return o.rate
}

func (o *options) wants(name string) bool { return slices.Contains(o.workloads, name) }

func (o *options) run(ctx context.Context) error {
	if o.Local && o.Prepared == "" && o.dataset != "" {
		file := "refhir.dump"
		if o.Backend == target.SQLite {
			file = "refhir.sqlite"
		}
		if _, err := os.Stat(filepath.Join(o.dataset, file)); err == nil {
			o.Prepared = filepath.Join(o.dataset, file)
		}
	}
	var together []string
	for _, name := range shared {
		if o.wants(name) {
			together = append(together, name)
		}
	}
	if len(together) > 0 {
		if err := o.session(ctx, target.Default, together); err != nil {
			return err
		}
	}
	if o.wants("features") {
		for _, variant := range target.FeatureVariants {
			if err := o.session(ctx, variant, []string{"features"}); err != nil {
				return fmt.Errorf("features, %s: %w", variantName(variant), err)
			}
		}
	}
	if o.wants("ingest") {
		if err := o.ingest(ctx); err != nil {
			return fmt.Errorf("ingest: %w", err)
		}
	}
	if o.wants("coldstart") {
		if err := o.coldStart(ctx); err != nil {
			return fmt.Errorf("coldstart: %w", err)
		}
	}
	return nil
}

func variantName(v target.Variant) string {
	if v.Name == "" {
		return "default"
	}
	return v.Name
}

// bench is one server under test, with everything a workload needs.
type bench struct {
	*options
	t        *target.Target
	c        *fhir.Client
	r        *run.Run
	dir      string
	manifest *dataset.Manifest
	cases    []dataset.Case
	stock    *stock
	repeat   int
	dRun
}

func (o *options) open(ctx context.Context, variant target.Variant) (*bench, error) {
	if o.dataset == "" {
		return nil, fmt.Errorf("give --dataset")
	}
	t, err := target.Open(ctx, o.Options, variant)
	if err != nil {
		return nil, err
	}
	return o.with(ctx, t)
}

// with is a bench on a server that is running. It closes t when it fails.
func (o *options) with(ctx context.Context, t *target.Target) (*bench, error) {
	manifest, err := dataset.Read(o.manifestDir())
	if err != nil {
		t.Close()
		return nil, err
	}
	b := &bench{options: o, t: t, manifest: manifest}
	fail := func(err error) (*bench, error) { t.Close(); return nil, err }
	b.c = fhir.New(t.Primary, t.Reads(), t.Token, o.inFlight)
	b.c.ReadYourWrites = o.readYourOwn && len(t.Replicas) > 0
	b.r, b.dir, err = run.New(o.Results, "rest", o.Tag(t, o.d.setup))
	if err != nil {
		return fail(err)
	}
	sum, err := run.FileSHA256(filepath.Join(o.manifestDir(), "manifest.json"))
	if err != nil {
		return fail(err)
	}
	b.r.Dataset = &run.Dataset{
		Scale: manifest.Settings.Scale, Synthea: manifest.Settings.Synthea, Seed: manifest.Settings.Seed,
		ManifestSHA256: sum, Resources: manifest.Resources, TotalBytes: manifest.TotalBytes,
	}
	b.r.Settings = map[string]any{
		"rate": o.rate, "rates": o.rates, "max_inflight": o.inFlight, "warmup_s": o.Warmup.Seconds(), "window_s": o.Window.Seconds(),
		"p99_limit_ms": o.p99Limit.Seconds() * 1000, "error_limit": o.errorLimit, "read_your_writes": b.c.ReadYourWrites, "mix": mixText,
	}
	if err := t.Describe(ctx, b.r); err != nil {
		return fail(err)
	}
	return b, nil
}

// add adds a finished cell to the run and writes run.json. It returns a target.DownError when the
// server stopped during the cell.
func (b *bench) add(ctx context.Context, c *run.Cell) error {
	return target.Record(ctx, b.t, b.r, b.dir, c)
}

// stopped writes run.json as a run that err stopped, and returns err.
func (b *bench) stopped(err error) error {
	if err == nil {
		return nil
	}
	return target.Stopped(b.r, b.dir, err)
}

func (b *bench) finish(ctx context.Context) error {
	if err := b.t.Finish(ctx, b.r); err != nil {
		return err
	}
	if err := b.r.Save(b.dir); err != nil {
		return err
	}
	fmt.Println("wrote", filepath.Join(b.dir, "run.json"))
	return nil
}

// session runs workloads that share one server, which starts with the data set in it.
func (o *options) session(ctx context.Context, variant target.Variant, workloads []string) error {
	b, err := o.open(ctx, variant)
	if err != nil {
		return err
	}
	defer b.t.Close()
	return b.stopped(b.session(ctx, workloads))
}

func (b *bench) session(ctx context.Context, workloads []string) error {
	o := b.options
	n, err := dataset.Total(ctx, b.c, "/Patient?_summary=count")
	if err != nil {
		return err
	}
	if n == 0 {
		if !o.Local {
			return fmt.Errorf("the server is empty: restore the prepared database of the data set first (give --reset)")
		}
		fmt.Println("the server is empty, so the data set is loaded first")
		loaded, err := dataset.Load(ctx, b.c, o.dataset, 4, nil)
		if err != nil {
			return err
		}
		if len(loaded.Refusals) > 0 {
			return fmt.Errorf("the server refused part of the data set: %s", loaded.Refusals[0].Reason)
		}
	}
	// Every search has to be right before any of them is timed.
	if err := dataset.Verify(ctx, b.c, b.manifest); err != nil {
		return err
	}
	if b.cases, err = dataset.Resolve(ctx, b.c, b.manifest); err != nil {
		return err
	}
	if b.stock, err = newStock(ctx, b); err != nil {
		return fmt.Errorf("make the resources the writes work on: %w", err)
	}
	// Each repeat goes through every cell, so that a database that grows or a disk that slows
	// down is spread over all of them.
	for b.repeat = 1; b.repeat <= o.Repeats; b.repeat++ {
		for _, name := range workloads {
			if err := b.workload(ctx, name); err != nil {
				return fmt.Errorf("%s: %w", name, err)
			}
		}
	}
	return b.finish(ctx)
}

func (b *bench) workload(ctx context.Context, name string) error {
	switch name {
	case "crud":
		return b.crud(ctx)
	case "search", "complex", "everything":
		return b.searches(ctx, name)
	case "transactions":
		return b.transactions(ctx)
	case "mixed", "features":
		_, err := b.cell(ctx, name, name, b.rateOf(name), nil, b.mixed)
		return err
	case "saturation":
		return b.saturation(ctx)
	case "export":
		return b.export(ctx)
	}
	return fmt.Errorf("no workload %q", name)
}

// cell measures one open-loop cell and adds it to the run.
func (b *bench) cell(ctx context.Context, name, workload string, rate float64, params map[string]any, do func(context.Context, int64) load.Result) (*run.Cell, error) {
	c := &run.Cell{Name: name, Workload: workload, Params: map[string]any{"rate": rate}, Repeat: b.repeat, WarmupS: b.Warmup.Seconds(), WindowS: b.Window.Seconds()}
	for key, value := range params {
		c.Params[key] = value
	}
	b.settle(ctx)
	var monitor *target.Monitor
	plan := load.Plan{Rate: rate, Warmup: b.Warmup, Window: b.Window, MaxInFlight: b.inFlight, Do: do}
	rec, err := load.Run(ctx, plan, func(open bool) {
		if open {
			monitor = b.t.Watch(ctx)
		} else {
			// The last requests are still open, so the generator must not wait for this.
			c.Samples = monitor.Stop()
		}
	})
	if err != nil {
		return nil, err
	}
	c.Ops = rec.Ops()
	planned, errors, inWindow, all := load.Totals(c.Ops)
	c.Metrics = target.Usage(c.Samples)
	c.Metrics["throughput_per_s"] = float64(inWindow) / b.Window.Seconds()
	c.Metrics["error_share"] = float64(errors) / float64(max(1, planned))
	if err := b.add(ctx, c); err != nil {
		return nil, err
	}
	fmt.Printf("%-22s #%d  %7.0f/s asked  %7.0f/s right  p50 %7.2f  p99 %8.2f ms  errors %.2f%%\n", name, b.repeat, rate, c.Metrics["throughput_per_s"], all.Millis(50), all.Millis(99), 100*c.Metrics["error_share"])
	for op, o := range c.Ops {
		for i, sample := range o.ErrorSamples {
			if i < 2 {
				fmt.Printf("    %s: %s\n", op, sample)
			}
		}
	}
	return c, nil
}

// settle waits until the server has finished what the cell before left behind, so that a cell that
// overloaded it is not measured twice.
func (b *bench) settle(ctx context.Context) {
	quick := 0
	for deadline := time.Now().Add(time.Minute); quick < 5 && time.Now().Before(deadline) && ctx.Err() == nil; {
		start := time.Now()
		_, err := b.c.Read(ctx, "/Patient/"+b.stock.patient(int64(quick)))
		if err == nil && time.Since(start) < 20*time.Millisecond {
			quick++
		} else {
			quick = 0
		}
		time.Sleep(20 * time.Millisecond)
	}
}
