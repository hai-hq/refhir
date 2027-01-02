// sync is Suite B: how fresh and how correct a client's view is with live queries, with R4
// Subscriptions and with polling, and what each one costs.
//
//	go run ./sync --local --scenarios 1
//	go run ./sync --targets targets.json --scenarios 2,3 --arms live,sub-ws
//	go run ./sync --targets targets.json --scenarios 12 --tier medium
//
// One process makes every write and holds every client, so they share one clock. After each cell the
// oracle works out the true result of every query from the writer's log, and judges each client's
// log by it. bench/README.md says what each field means.
package main

import (
	"context"
	"flag"
	"fmt"
	"net"
	"os"
	"os/signal"
	"path/filepath"
	"strconv"
	"strings"
	"syscall"

	suiteArms "github.com/hai-hq/refhir/bench/internal/arms"
	"github.com/hai-hq/refhir/bench/internal/run"
	"github.com/hai-hq/refhir/bench/internal/target"
)

type options struct {
	*target.Options
	grid                grid
	scenarios           []string
	hookListen, hookURL string
	satMax              float64
	tier                string
	setup               string
	serverArm           string
}

func main() {
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	o := &options{Options: target.Flags(flag.CommandLine)}
	scenarios := flag.String("scenarios", "1,2,3,4,5,6,7,9,10,11", "scenarios to run; 8.2, 8.3 and 8.4 are 2, 3 and 4 with the clients on the replicas; 12 runs in every tenant at once")
	armList := flag.String("arms", strings.Join(arms, ","), "arms to run")
	clients := flag.String("clients", "", "client counts in place of the scenario's own (2, 3, 11)")
	queries := flag.String("queries", "", "numbers of queries in place of the scenario's own (4)")
	sizes := flag.String("sizes", "", "result sizes in place of the scenario's own (5)")
	rates := flag.String("rates", "", "commits/s in place of the scenario's own (2, 3, 4, 10)")
	touched := flag.String("touched", "", "shares of the queries that writes touch in place of the scenario's own (4)")
	churns := flag.String("churn-rates", "", "live queries added per second in place of the scenario's own (9)")
	flag.Float64Var(&o.grid.streamRate, "stream-rate", 20, "scenario 1: writes/s of the random stream")
	flag.Float64Var(&o.satMax, "max-rate", 10000, "scenario 11: the last rate to try")
	flag.StringVar(&o.hookListen, "hook-listen", "", "address the rest-hook receiver listens on; default: this machine's address on the route to the server")
	flag.StringVar(&o.hookURL, "hook-url", "", "host:port at which the server reaches the receiver, when it is not the one it listens on")
	flag.StringVar(&o.tier, "tier", "", "Suite D: small or medium, for the record")
	flag.StringVar(&o.setup, "setup", "", "Suite D: the machines, when the targets file does not name them")
	flag.StringVar(&o.serverArm, "server-arm", "database", "Suite D: the server configuration, such as commit-stream (bench/SUITE-D.md)")
	from := flag.String("local-addrs", "", "addresses of this machine to connect from, for more than about 30,000 clients")
	flag.Parse()
	for _, addr := range split(*from) {
		localAddrs = append(localAddrs, net.ParseIP(addr))
	}
	o.scenarios, o.grid.arms = split(*scenarios), split(*armList)
	err := errorsOf(
		numbers(*clients, &o.grid.clients), numbers(*queries, &o.grid.queries), numbers(*sizes, &o.grid.sizes),
		numbers(*rates, &o.grid.rates), numbers(*touched, &o.grid.touched), numbers(*churns, &o.grid.churns))
	if err == nil {
		err = o.run(ctx)
	}
	if err != nil {
		fmt.Fprintln(os.Stderr, "sync:", err)
		os.Exit(1)
	}
}

func split(s string) []string {
	return strings.FieldsFunc(s, func(r rune) bool { return r == ',' || r == ' ' })
}

func errorsOf(errs ...error) error {
	for _, err := range errs {
		if err != nil {
			return err
		}
	}
	return nil
}

func numbers[T int | float64](s string, into *[]T) error {
	for _, part := range split(s) {
		v, err := strconv.ParseFloat(part, 64)
		if err != nil {
			return fmt.Errorf("%q is not a number", part)
		}
		*into = append(*into, T(v))
	}
	return nil
}

func (o *options) run(ctx context.Context) error {
	for _, arm := range o.grid.arms {
		if !contains(arms, arm) {
			return fmt.Errorf("no arm %q: use %s", arm, strings.Join(arms, ", "))
		}
	}
	var specs []spec
	sustained := false
	for _, name := range o.scenarios {
		if name == "11" {
			sustained = true
			continue
		}
		more, err := o.grid.specs(name)
		if err != nil {
			return err
		}
		specs = append(specs, more...)
	}
	raiseFileLimit()
	server, err := suiteArms.Find(o.serverArm)
	if err != nil {
		return err
	}
	variant := server.Variant(suiteArms.Objects{})
	variant.Empty = true
	t, err := target.Open(ctx, o.Options, variant)
	if refused, ok := target.IsRefused(err); ok {
		return o.notRun(ctx, nil, server, "the server did not start with the arm's config: "+refused.Log)
	}
	if err != nil {
		return err
	}
	defer t.Close()
	if why := server.Missing(t.IgnoredSections, func(path string) int { return t.Status(ctx, path) }); why != "" {
		return o.notRun(ctx, t, server, why)
	}
	for _, s := range specs {
		if s.replicas && len(t.Replicas) == 0 {
			return fmt.Errorf("scenario %s needs replicas: use the postgres-replicas backend", s.scenario)
		}
	}
	r, dir, err := run.New(o.Results, "sync", o.Tag(t, o.setup))
	if err != nil {
		return err
	}
	if err := t.Describe(ctx, r); err != nil {
		return err
	}
	r.Tier, r.Setup = o.tier, o.setupOf(t)
	if o.serverArm != "database" || o.tier != "" {
		r.Arm = server.Describe(r.Server.Version, "")
	}
	if strings.Contains(r.Server.Config, "[rate_limit]") {
		return fmt.Errorf("the server's config has a [rate_limit]: Suite B runs without one")
	}
	r.Settings = map[string]any{
		"rate_limit": "off", "seed": seed, "warmup_s": o.Warmup.Seconds(), "window_s": o.Window.Seconds(),
		"max_open_writes": maxOpenWrites, "sustained_p95_ms": sustainedP95.Milliseconds(), "settle_max_s": settleMax.Seconds(), "give_up_after_s": giveUpAfter.Seconds(), "poll_phase": "random", "refused_retry_max_s": patienceFor.Seconds(),
	}
	hooks, err := newHookServer(t, o.hookListen, o.hookURL)
	if err != nil {
		return err
	}
	defer hooks.server.Close()
	b := &bench{options: o, t: t, r: r, dir: dir, hooks: hooks}
	if err := b.cells(ctx, specs, sustained); err != nil {
		return target.Stopped(r, dir, err)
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

// cells runs every cell of the run, once for each repeat.
func (b *bench) cells(ctx context.Context, specs []spec, sustained bool) error {
	for b.repeat = 1; b.repeat <= b.Repeats; b.repeat++ {
		for _, s := range specs {
			var err error
			switch {
			case s.tenants:
				err = b.manyTenants(ctx, s)
			case s.adds > 0:
				err = b.churn(ctx, s)
			default:
				_, err = b.cell(ctx, s)
			}
			if err != nil {
				return fmt.Errorf("%s: %w", s.name, err)
			}
		}
		if sustained {
			if err := b.sustained(ctx); err != nil {
				return fmt.Errorf("scenario 11: %w", err)
			}
		}
	}
	return nil
}

func contains(list []string, s string) bool {
	for _, each := range list {
		if each == s {
			return true
		}
	}
	return false
}

// raiseFileLimit lets this process open as many sockets as the system allows.
func raiseFileLimit() {
	var limit syscall.Rlimit
	if syscall.Getrlimit(syscall.RLIMIT_NOFILE, &limit) == nil {
		limit.Cur = limit.Max
		_ = syscall.Setrlimit(syscall.RLIMIT_NOFILE, &limit)
	}
}
