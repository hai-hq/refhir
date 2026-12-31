package main

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"time"

	"github.com/hai-hq/refhir/bench/internal/arms"
	"github.com/hai-hq/refhir/bench/internal/dataset"
	"github.com/hai-hq/refhir/bench/internal/run"
	"github.com/hai-hq/refhir/bench/internal/target"
)

// The workloads of Suite D (bench/SUITE-D.md). A run that names one runs every workload it names
// once for each arm, so Suite A workloads such as saturation give each arm its knee.
var suiteD = []string{"search-d", "search-knee", "parity", "search-writes", "paging", "restart", "tenants", "binary", "objects-compat", "export-group"}

// The expected peak of each tier, in requests/s. Headroom is the knee divided by it.
var tierPeak = map[string]float64{"small": 50, "medium": 500}

type dOptions struct {
	arms         []string
	tier         string
	setup        string
	tenant       string
	writeRate    float64
	pagingHold   time.Duration
	pagingWrites float64
	pagingCount  int
	binarySizes  []int
	binaryRates  []float64
	s3           arms.Objects
	garageEnv    string
}

func (d *dOptions) flags(fs *flag.FlagSet) {
	d.arms = []string{"database"}
	d.binarySizes = []int{1, 5, 20}
	d.binaryRates = []float64{1, 10}
	fs.Func("arms", "Suite D: the arms to run, one server each, such as database,text-rows (default database)", func(s string) error {
		d.arms = list(s)
		for _, name := range d.arms {
			if _, err := arms.Find(name); err != nil {
				return err
			}
		}
		return nil
	})
	fs.StringVar(&d.tier, "tier", "", "Suite D: small or medium")
	fs.StringVar(&d.setup, "setup", "", "Suite D: the machines, when the targets file does not name them (bench/infra/aws.sh)")
	fs.StringVar(&d.tenant, "tenant", "", "Suite D: send every request to this tenant, and read its manifests from <dataset>/tenants/<name>")
	fs.Float64Var(&d.writeRate, "write-rate", 300, "Suite D: writes/s of search-writes")
	fs.DurationVar(&d.pagingHold, "paging-hold", 10*time.Minute, "Suite D: time paging keeps a next link before it follows it")
	fs.Float64Var(&d.pagingWrites, "paging-writes", 50, "Suite D: writes/s while paging runs")
	fs.IntVar(&d.pagingCount, "paging-count", 1000, "Suite D: matches on each page of the paging cell")
	fs.Func("binary-sizes", "Suite D: MiB of each Binary cell (default 1,5,20)", func(s string) error {
		d.binarySizes = nil
		for _, each := range list(s) {
			var n int
			if _, err := fmt.Sscan(each, &n); err != nil || n < 1 {
				return fmt.Errorf("want whole MiB")
			}
			d.binarySizes = append(d.binarySizes, n)
		}
		return nil
	})
	fs.Func("binary-rates", "Suite D: requests/s of each Binary cell (default 1,10)", func(s string) error {
		d.binaryRates = nil
		for _, each := range list(s) {
			var n float64
			if _, err := fmt.Sscan(each, &n); err != nil || n <= 0 {
				return fmt.Errorf("want requests/s")
			}
			d.binaryRates = append(d.binaryRates, n)
		}
		return nil
	})
	fs.StringVar(&d.s3.Endpoint, "objects-endpoint", "", "Suite D, arm s3: the S3 endpoint; empty for AWS")
	fs.StringVar(&d.s3.Region, "objects-region", "eu-north-1", "Suite D, arm s3: the bucket's region")
	fs.StringVar(&d.s3.Bucket, "objects-bucket", "", "Suite D, arm s3: the bucket")
	fs.StringVar(&d.s3.Prefix, "objects-prefix", "bench/", "Suite D: the key prefix of every object")
	fs.StringVar(&d.garageEnv, "garage-env", "garage.env", "Suite D, arm garage: the file bench/infra/garage.sh up writes")
}

func (o *options) isSuiteD() bool {
	return o.d.tier != "" || o.namesD()
}

func (o *options) namesD() bool {
	return slices.ContainsFunc(o.workloads, func(name string) bool { return slices.Contains(suiteD, name) })
}

// manifestDir is the folder of the manifests the run checks the server against. A data set with no
// tenant split stands for each tenant whole.
func (o *options) manifestDir() string {
	if o.d.tenant != "" {
		dir := dataset.TenantDir(o.dataset, o.d.tenant)
		if _, err := os.Stat(filepath.Join(dir, "manifest.json")); err == nil {
			return dir
		}
	}
	return o.dataset
}

// dRun is what a Suite D session keeps.
type dRun struct {
	arm       arms.Arm
	root      *target.Target
	dcases    []dataset.Case
	dWrong    []string
	group     string
	groupSize int
	indexed   bool
}

func (o *options) suiteD(ctx context.Context) error {
	if _, ok := tierPeak[o.d.tier]; !ok {
		return fmt.Errorf("give --tier small or --tier medium")
	}
	if o.dataset == "" {
		return fmt.Errorf("give --dataset")
	}
	for _, name := range o.workloads {
		if slices.Contains(alone, name) {
			return fmt.Errorf("%s needs a server of its own: run it without --tier and without Suite D workloads", name)
		}
	}
	if o.Local && o.Prepared == "" {
		file := "refhir.dump"
		if o.Backend == target.SQLite {
			file = "refhir.sqlite"
		}
		if _, err := os.Stat(filepath.Join(o.dataset, file)); err == nil {
			o.Prepared = filepath.Join(o.dataset, file)
		}
	}
	// A server that stopped ends its arm's run. The next arm starts a server of its own.
	var down []error
	for _, name := range o.d.arms {
		arm, _ := arms.Find(name)
		err := o.armSession(ctx, arm)
		if target.IsDown(err) && ctx.Err() == nil {
			fmt.Fprintf(os.Stderr, "arm %s: %v\n", name, err)
			down = append(down, fmt.Errorf("arm %s: %w", name, err))
			continue
		}
		if err != nil {
			return errors.Join(append(down, fmt.Errorf("arm %s: %w", name, err))...)
		}
	}
	return errors.Join(down...)
}

// objectsFor is the store of an objects arm and its version.
func (o *options) objectsFor(arm arms.Arm) (arms.Objects, string, error) {
	switch arm.Store {
	case "aws":
		if o.d.s3.Bucket == "" {
			return arms.Objects{}, "", fmt.Errorf("give --objects-bucket")
		}
		return o.d.s3, "aws-s3", nil
	case "garage":
		env, err := readEnv(o.d.garageEnv)
		if err != nil {
			return arms.Objects{}, "", fmt.Errorf("%w: run bench/infra/garage.sh up on the load machine", err)
		}
		out := arms.Objects{Endpoint: env["BENCH_OBJECTS_ENDPOINT"], Region: env["BENCH_OBJECTS_REGION"], Bucket: env["BENCH_OBJECTS_BUCKET"], Prefix: o.d.s3.Prefix, Env: map[string]string{}}
		for key, value := range env {
			if strings.HasPrefix(key, "REFHIR_S3_") {
				out.Env[key] = value
			}
		}
		return out, "garage " + env["BENCH_OBJECTS_VERSION"], nil
	}
	return arms.Objects{}, "", nil
}

// readEnv reads NAME=value lines.
func readEnv(path string) (map[string]string, error) {
	f, err := os.Open(path)
	if err != nil {
		return nil, err
	}
	defer f.Close()
	out := map[string]string{}
	lines := bufio.NewScanner(f)
	for lines.Scan() {
		line := strings.TrimSpace(lines.Text())
		if name, value, ok := strings.Cut(line, "="); ok && !strings.HasPrefix(line, "#") {
			out[strings.TrimPrefix(name, "export ")] = strings.Trim(value, `"'`)
		}
	}
	return out, lines.Err()
}

func (o *options) setupOf(t *target.Target) string {
	if o.d.setup != "" || t == nil {
		return o.d.setup
	}
	return t.Setup
}

// armSession runs the workloads on a server with the arm's configuration. A server that lacks an
// option of the arm gives a run.json that says why the arm did not run.
func (o *options) armSession(ctx context.Context, arm arms.Arm) error {
	objects, store, err := o.objectsFor(arm)
	if err != nil {
		return o.notRun(ctx, nil, arm, err.Error())
	}
	root, err := target.Open(ctx, o.Options, arm.Variant(objects))
	if refused, ok := target.IsRefused(err); ok {
		return o.notRun(ctx, nil, arm, fmt.Sprintf("the server did not start with the arm's config: %s", refused.Log))
	}
	if err != nil {
		return err
	}
	t := root.ForTenant(o.d.tenant)
	if why := arm.Missing(root.IgnoredSections, func(path string) int { return t.Status(ctx, path) }); why != "" {
		defer root.Close()
		return o.notRun(ctx, root, arm, why)
	}
	b, err := o.with(ctx, t)
	if err != nil {
		return err
	}
	defer root.Close()
	b.arm, b.root = arm, root
	b.r.Tier, b.r.Setup = o.d.tier, o.setupOf(root)
	b.r.Arm = arm.Describe(b.r.Server.Version, store)
	b.r.Settings["tier_peak_per_s"] = tierPeak[o.d.tier]
	b.r.Settings["workloads"] = o.workloads
	b.r.Settings["tenant"] = o.d.tenant
	b.r.Settings["write_rate"], b.r.Settings["paging_hold_s"] = o.d.writeRate, o.d.pagingHold.Seconds()
	return b.stopped(b.sessionD(ctx))
}

func (o *options) notRun(ctx context.Context, t *target.Target, arm arms.Arm, reason string) error {
	r, dir, err := run.New(o.Results, "rest", o.Tag(t, o.d.setup))
	if err != nil {
		return err
	}
	r.Local = o.Local
	if t != nil {
		if err := t.Describe(ctx, r); err != nil {
			return err
		}
	}
	r.Tier, r.Setup = o.d.tier, o.setupOf(t)
	r.Arm = arm.Describe(r.Server.Version, "")
	r.Arm.Status, r.Arm.Reason = run.ArmNotRun, reason
	r.Settings["workloads"] = o.workloads
	if err := r.Save(dir); err != nil {
		return err
	}
	fmt.Printf("arm %s: not run: %s\nwrote %s\n", arm.Name, reason, filepath.Join(dir, "run.json"))
	return nil
}

// sessionD runs the named workloads on one arm's server, which holds the data set.
func (b *bench) sessionD(ctx context.Context) error {
	n, err := dataset.Total(ctx, b.c, "/Patient?_summary=count")
	if err != nil {
		return err
	}
	if n == 0 {
		if err := b.loadD(ctx); err != nil {
			return err
		}
	}
	md, err := dataset.ReadD(b.manifestDir())
	switch {
	case err == nil:
		b.dcases = md.Cases
	case b.namesD():
		return err
	}
	if b.cases, err = dataset.Resolve(ctx, b.c, b.manifest); err != nil {
		return err
	}
	b.dcases = append(b.dcases, dataset.SubjectCases(b.cases)...)
	if slices.Contains(b.arm.Options, "tantivy") {
		if err := b.indexBuild(ctx); err != nil {
			return err
		}
	}
	b.dWrong = b.verifyD(ctx)
	for _, w := range b.dWrong {
		fmt.Println("  wrong:", w)
	}
	if b.stock, err = newStock(ctx, b); err != nil {
		return fmt.Errorf("make the resources the writes work on: %w", err)
	}
	for b.repeat = 1; b.repeat <= b.Repeats; b.repeat++ {
		for _, name := range b.workloads {
			if err := b.workloadD(ctx, name); err != nil {
				return fmt.Errorf("%s: %w", name, err)
			}
		}
	}
	return b.finish(ctx)
}

// loadD loads the data set, or the tenant's part of it, into an empty local server.
func (b *bench) loadD(ctx context.Context) error {
	if !b.Local {
		return fmt.Errorf("the server is empty: restore the prepared database of the data set first (give --reset)")
	}
	fmt.Println("the server is empty, so the data set is loaded first")
	shared, patients, err := dataset.Files(b.dataset)
	tenants, terr := dataset.ReadTenants(b.dataset)
	if terr != nil {
		return terr
	}
	if b.d.tenant != "" && tenants != nil {
		i := slices.IndexFunc(tenants, func(t dataset.Tenant) bool { return t.Name == b.d.tenant })
		if i < 0 {
			return fmt.Errorf("the data set has no tenant %s", b.d.tenant)
		}
		shared, patients, err = dataset.FilesOf(b.dataset, tenants[i])
	}
	if err != nil {
		return err
	}
	loaded, err := dataset.LoadFiles(ctx, b.c, shared, patients, 4, nil)
	if err != nil {
		return err
	}
	if len(loaded.Refusals) > 0 {
		return fmt.Errorf("the server refused part of the data set: %s", loaded.Refusals[0].Reason)
	}
	return nil
}

func (b *bench) workloadD(ctx context.Context, name string) error {
	switch name {
	case "search-d":
		return b.searchD(ctx)
	case "search-knee":
		return b.searchKnee(ctx)
	case "parity":
		return b.parity(ctx)
	case "search-writes":
		return b.searchWrites(ctx)
	case "paging":
		return b.paging(ctx)
	case "restart":
		return b.restarts(ctx)
	case "tenants":
		return b.tenantCells(ctx)
	case "binary":
		return b.binaries(ctx)
	case "objects-compat":
		return b.objectsCompat(ctx)
	case "export-group":
		return b.exportGroup(ctx)
	case "saturation":
		if err := b.saturation(ctx); err != nil {
			return err
		}
		last := b.r.Cells[len(b.r.Cells)-1]
		last.Metrics["headroom"] = last.Metrics["knee_per_s"] / tierPeak[b.d.tier]
		return nil
	}
	return b.workload(ctx, name)
}

// searchState is the "search" part of a verbose /healthz, as the Tantivy index reports it. Each
// field is nil when the server does not report it.
type searchState struct {
	Backend       string   `json:"backend"`
	Ready         *bool    `json:"ready"`
	LagMS         *float64 `json:"lag_ms"`
	IndexSearches *float64 `json:"index_searches"`
	Fallbacks     *float64 `json:"fallbacks"`
	CheckFailures *float64 `json:"check_failures"`
	IndexBytes    *float64 `json:"index_bytes"`
	BuildSeconds  *float64 `json:"build_seconds"`
}

func searchStateOf(health json.RawMessage) *searchState {
	var h struct {
		Search *searchState `json:"search"`
	}
	if json.Unmarshal(health, &h) != nil {
		return nil
	}
	return h.Search
}

// waitIndex waits until the index says it is ready. It returns false when the server does not say.
func (b *bench) waitIndex(ctx context.Context, limit time.Duration) (time.Duration, *searchState, bool, error) {
	start := time.Now()
	for {
		s := searchStateOf(b.t.Health(ctx))
		if s == nil || s.Ready == nil {
			return time.Since(start), s, false, nil
		}
		if *s.Ready {
			return time.Since(start), s, true, nil
		}
		if time.Since(start) > limit {
			return 0, s, true, fmt.Errorf("the search index was not ready after %s", limit)
		}
		select {
		case <-ctx.Done():
			return 0, s, true, ctx.Err()
		case <-time.After(time.Second):
		}
	}
}

// indexBuild records how long the index takes to be ready after the server starts.
func (b *bench) indexBuild(ctx context.Context) error {
	monitor := b.t.Watch(ctx)
	took, s, said, err := b.waitIndex(ctx, 4*time.Hour)
	c := &run.Cell{Name: "index-build", Workload: "index-build", Repeat: 1, Samples: monitor.Stop()}
	c.Metrics = target.Usage(c.Samples)
	if err != nil {
		return err
	}
	b.indexed = said
	if !said {
		c.Notes = append(c.Notes, "the server does not report the state of its search index, so the build time is unknown")
	} else {
		c.Metrics["wait_s"] = took.Seconds()
	}
	if s != nil && s.BuildSeconds != nil {
		c.Metrics["build_s"] = *s.BuildSeconds
	}
	if s != nil && s.IndexBytes != nil {
		c.Metrics["index_bytes"] = *s.IndexBytes
	}
	if err := b.add(ctx, c); err != nil {
		return err
	}
	return nil
}

// verifyD runs every Suite D case once, and lists the ones this server answers wrongly. A wrong
// answer is a result of the arm, so it does not stop the run.
func (b *bench) verifyD(ctx context.Context) []string {
	var out []string
	for _, c := range b.dcases {
		if c.Name == dataset.PagingKind {
			continue
		}
		if err := c.Run(ctx, b.c); err != nil {
			out = append(out, fmt.Sprintf("%s: %v", c.Name, err))
		}
	}
	return out
}

// dKinds groups the Suite D cases by kind, and lists the kinds the data set has no case of.
func (b *bench) dKinds() ([][]dataset.Case, []string) {
	var kinds [][]dataset.Case
	var missing []string
	for _, kind := range dataset.DKinds {
		var of []dataset.Case
		for _, c := range b.dcases {
			if c.Name == kind {
				of = append(of, c)
			}
		}
		if len(of) == 0 {
			missing = append(missing, kind)
		} else {
			kinds = append(kinds, of)
		}
	}
	return kinds, missing
}
