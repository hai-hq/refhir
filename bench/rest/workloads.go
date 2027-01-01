package main

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math"
	"net/http"
	"strings"
	"sync/atomic"
	"time"

	"github.com/hai-hq/refhir/bench/internal/dataset"
	"github.com/hai-hq/refhir/bench/internal/fhir"
	"github.com/hai-hq/refhir/bench/internal/load"
	"github.com/hai-hq/refhir/bench/internal/run"
	"github.com/hai-hq/refhir/bench/internal/target"
)

// answer turns a response into a result: the status has to be `want`, and check (which may be nil)
// has to accept the body.
func answer(op, class string, resp *fhir.Response, err error, want int, check func([]byte) error) load.Result {
	res := load.Result{Op: op, Class: class}
	if err != nil {
		res.Err = err.Error()
		return res
	}
	res.Status, res.Bytes = resp.Status, int64(len(resp.Body))
	if resp.Status != want {
		res.Err = fmt.Sprintf("HTTP %d, want %d: %s", resp.Status, want, load.Snippet([]byte(fhir.Diagnostics(resp.Body))))
		return res
	}
	if check != nil {
		if err := check(resp.Body); err != nil {
			res.Err, res.Wrong = err.Error(), true
		}
	}
	return res
}

// is checks that a body is one resource, and that it holds every text of `holds`.
func is(resource, id, version string, holds ...string) func([]byte) error {
	return func(body []byte) error {
		var got fhir.Resource
		if err := json.Unmarshal(body, &got); err != nil {
			return err
		}
		if got.Type != resource || (id != "" && got.ID != id) || (version != "" && got.Meta.VersionID != version) || got.ID == "" {
			return fmt.Errorf("the answer is %s, want %s/%s@%s", got.Token(), resource, id, version)
		}
		for _, text := range holds {
			if !bytes.Contains(body, []byte(`"`+text+`"`)) {
				return fmt.Errorf("%s does not hold %q", got.Token(), text)
			}
		}
		return nil
	}
}

var crudOps = []string{"create", "read", "vread", "update", "patch", "delete"}

// crud sends the six operations on the nine types in turn, so each pair gets the same rate.
func (b *bench) crud(ctx context.Context) error {
	rate := b.rateOf("crud")
	pairs := int64(len(crudOps) * len(crudTypes))
	// A delete needs a resource nobody else uses, and making it must not be part of the load.
	deletes := int(math.Ceil(rate*(b.Warmup+b.Window).Seconds()/float64(pairs))) + 1
	doomed := map[string][]item{}
	for _, resource := range crudTypes {
		made, err := b.stock.create(ctx, b.c, resource, deletes)
		if err != nil {
			return err
		}
		doomed[resource] = made
	}
	_, err := b.cell(ctx, "crud", "crud", rate, nil, func(ctx context.Context, n int64) load.Result {
		round, pair := n/pairs, n%pairs
		op, resource := crudOps[pair%int64(len(crudOps))], crudTypes[pair/int64(len(crudOps))]
		name := op + " " + resource
		// Updates have half of the resources to themselves, and patches the other half. Two writers of
		// one resource would measure conflicts, which are not what this workload is about.
		half := int64(poolSize / 2)
		it := b.stock.pool[resource][round%poolSize]
		switch op {
		case "update":
			it = b.stock.pool[resource][round%half]
		case "patch":
			it = b.stock.pool[resource][half+round%half]
		}
		path := "/" + resource + "/" + it.id
		mark := b.stock.mark()
		switch op {
		case "create":
			resp, err := b.c.Write(ctx, http.MethodPost, "/"+resource, encode(build(resource, b.stock.patient(n), mark)), nil)
			return answer(name, op, resp, err, http.StatusCreated, is(resource, "", "", mark))
		case "read":
			resp, err := b.c.Read(ctx, path)
			return answer(name, op, resp, err, http.StatusOK, is(resource, it.id, ""))
		case "vread":
			resp, err := b.c.Read(ctx, path+"/_history/"+it.first)
			return answer(name, op, resp, err, http.StatusOK, is(resource, it.id, it.first))
		case "update":
			body := build(resource, b.stock.patient(n), mark)
			body["id"] = it.id
			resp, err := b.c.Write(ctx, http.MethodPut, path, encode(body), nil)
			return answer(name, op, resp, err, http.StatusOK, is(resource, it.id, "", mark))
		case "patch":
			patch, _ := json.Marshal([]any{object{"op": "replace", "path": "/identifier/0/value", "value": mark}})
			resp, err := b.c.Write(ctx, http.MethodPatch, path, patch, map[string]string{"Content-Type": "application/json-patch+json"})
			return answer(name, op, resp, err, http.StatusOK, is(resource, it.id, "", mark))
		default:
			resp, err := b.c.Write(ctx, http.MethodDelete, "/"+resource+"/"+doomed[resource][round].id, nil, nil)
			return answer(name, op, resp, err, http.StatusNoContent, nil)
		}
	})
	return err
}

// The kinds of search each cell sends, by the names in the manifest.
var searchKinds = map[string][]string{
	"search":     {"token", "string", "date", "reference", "quantity", "composite"},
	"complex":    {"chain", "has", "include", "revinclude", "include-iterate", "sort", "total-accurate", "compartment"},
	"everything": {"everything"},
}

// kinds groups the cases by name, so that each kind of search gets the same rate, however many
// values it has.
func (b *bench) kinds(names []string) ([][]dataset.Case, error) {
	var out [][]dataset.Case
	for _, name := range names {
		var of []dataset.Case
		for _, c := range b.cases {
			if c.Name == name {
				of = append(of, c)
			}
		}
		if len(of) == 0 {
			return nil, fmt.Errorf("the manifest has no %s search", name)
		}
		out = append(out, of)
	}
	return out, nil
}

func (b *bench) searches(ctx context.Context, workload string) error {
	kinds, err := b.kinds(searchKinds[workload])
	if err != nil {
		return err
	}
	_, err = b.cell(ctx, workload, workload, b.rateOf(workload), nil, func(ctx context.Context, n int64) load.Result {
		return b.search(ctx, workload, kinds, n)
	})
	return err
}

func (b *bench) search(ctx context.Context, class string, kinds [][]dataset.Case, n int64) load.Result {
	of := kinds[n%int64(len(kinds))]
	c := of[(n/int64(len(kinds)))%int64(len(of))]
	res := load.Result{Op: c.Name, Class: class, Status: http.StatusOK}
	if err := c.Run(ctx, b.c); err != nil {
		res.Err = err.Error()
		var status *dataset.StatusError
		var wrong *dataset.WrongError
		switch {
		case errors.As(err, &status):
			res.Status = status.Status
		case errors.As(err, &wrong):
			res.Wrong = true
		default:
			res.Status = 0
		}
	}
	return res
}

// bundle is a transaction of n creates: a patient, and observations that refer to it by fullUrl.
func (b *bench) bundle(n int) []byte {
	const url = "urn:uuid:3f1c5e0a-7a63-4f0e-9d3b-0d6c7f1c2a10"
	entries := []any{object{"fullUrl": url, "request": object{"method": "POST", "url": "Patient"}, "resource": build("Patient", "", b.stock.mark())}}
	for len(entries) < n {
		r := build("Observation", "", b.stock.mark())
		r["subject"] = object{"reference": url}
		entries = append(entries, object{"request": object{"method": "POST", "url": "Observation"}, "resource": r})
	}
	return encode(object{"resourceType": "Bundle", "type": "transaction", "entry": entries})
}

// transactions sends Bundles of three sizes, each in a cell of its own: a large one among small
// ones would decide their tail.
func (b *bench) transactions(ctx context.Context) error {
	for _, size := range []int{1, 10, 100} {
		name := fmt.Sprintf("transaction-%d", size)
		c, err := b.cell(ctx, name, "transactions", b.rateOf(name), map[string]any{"entries": size}, func(ctx context.Context, _ int64) load.Result {
			resp, err := b.c.Write(ctx, http.MethodPost, "/", b.bundle(size), nil)
			return answer(name, "transaction", resp, err, http.StatusOK, func(body []byte) error {
				got, err := fhir.ParseBundle(body)
				if err != nil {
					return err
				}
				created := 0
				for _, e := range got.Entry {
					if strings.HasPrefix(e.Response.Status, "201") {
						created++
					}
				}
				if created != size {
					return fmt.Errorf("%d entries were created, want %d", created, size)
				}
				return nil
			})
		})
		if err != nil {
			return err
		}
		c.Metrics["resources_per_s"] = c.Metrics["throughput_per_s"] * float64(size)
	}
	return nil
}

// mixText is the mix of the mixed workload, which is the one of clients/go/cmd/loadgen.
const mixText = "read=60,search=25,write=15"

// mixed sends 60 reads, 25 searches and 15 writes of every 100, spread evenly.
func (b *bench) mixed(ctx context.Context, n int64) load.Result {
	// 61 has no factor in common with 100, so this visits every slot of a hundred once.
	slot := n * 61 % 100
	resource := crudTypes[n/100%int64(len(crudTypes))]
	it := b.stock.pool[resource][n*7919%poolSize]
	switch {
	case slot < 60:
		resp, err := b.c.Read(ctx, "/"+resource+"/"+it.id)
		return answer("read", "mixed", resp, err, http.StatusOK, is(resource, it.id, ""))
	case slot < 85:
		res := b.search(ctx, "mixed", b.mixedSearches(), n)
		res.Op = "search"
		return res
	case slot < 93:
		mark := b.stock.mark()
		resp, err := b.c.Write(ctx, http.MethodPost, "/"+resource, encode(build(resource, b.stock.patient(n), mark)), nil)
		return answer("create", "mixed", resp, err, http.StatusCreated, is(resource, "", "", mark))
	default:
		mark := b.stock.mark()
		body := build(resource, b.stock.patient(n), mark)
		body["id"] = it.id
		resp, err := b.c.Write(ctx, http.MethodPut, "/"+resource+"/"+it.id, encode(body), nil)
		return answer("update", "mixed", resp, err, http.StatusOK, is(resource, it.id, "", mark))
	}
}

func (b *bench) mixedSearches() [][]dataset.Case {
	b.stock.once.Do(func() { b.stock.searches, _ = b.kinds(searchKinds["search"]) })
	return b.stock.searches
}

// saturation raises the rate of the mixed workload until the server passes a limit, then looks
// between the last rate it held and the first it did not. The knee is the highest rate it held.
func (b *bench) saturation(ctx context.Context) error {
	_, err := b.knee(ctx, "saturation", "saturation", nil, b.mixed)
	return err
}

// knee raises the rate of a workload until the server passes a limit, looks between the last rate
// it held and the first it did not, and adds a cell named name with the highest rate it held.
func (b *bench) knee(ctx context.Context, name, workload string, params map[string]any, do func(context.Context, int64) load.Result) (*run.Cell, error) {
	held, failed := 0.0, 0.0
	step := func(rate float64) (bool, error) {
		rate = math.Round(rate)
		// The rate is part of what the cell is, and which rates run depends on the server, so each
		// step is a note of the search for the knee and not a cell to compare.
		c, err := b.cell(ctx, name+"-step", workload, rate, params, do)
		if err != nil {
			return false, err
		}
		_, _, _, all := load.Totals(c.Ops)
		ok := c.Metrics["error_share"] <= b.errorLimit && all.Millis(99) <= float64(b.p99Limit.Milliseconds())
		c.Params["held"] = ok
		if ok {
			held = rate
		} else {
			failed = rate
		}
		return ok, nil
	}
	for rate := b.satStart; rate <= b.satMax; rate *= 2 {
		ok, err := step(rate)
		if err != nil {
			return nil, err
		}
		if !ok {
			break
		}
	}
	for range 3 {
		if held == 0 || failed == 0 {
			break
		}
		if _, err := step((held + failed) / 2); err != nil {
			return nil, err
		}
	}
	c := &run.Cell{Name: name, Workload: workload, Params: params, Repeat: b.repeat, WarmupS: b.Warmup.Seconds(), WindowS: b.Window.Seconds(), Metrics: map[string]float64{"knee_per_s": held}}
	if held == 0 {
		c.Notes = append(c.Notes, fmt.Sprintf("the server did not hold the first rate, %.0f/s: start lower", b.satStart))
	}
	if failed == 0 {
		c.Notes = append(c.Notes, fmt.Sprintf("the server held every rate up to %.0f/s, so the knee is higher", held))
	}
	if err := b.add(ctx, c); err != nil {
		return nil, err
	}
	fmt.Printf("%-22s #%d  knee %.0f/s\n", name, b.repeat, held)
	return c, nil
}

// export runs one system $export and reads the file. It has no arrival rate: it is one long job.
func (b *bench) export(ctx context.Context) error {
	want, err := b.total(ctx)
	if err != nil {
		return err
	}
	_, got, err := b.exportCell(ctx, "export", "/$export")
	if err != nil {
		return err
	}
	if got.lines != want {
		return fmt.Errorf("the export holds %d resources, and the server holds %d", got.lines, want)
	}
	return nil
}

// exported is what an export's file held.
type exported struct {
	lines, patients int
	size            int64
}

// exportCell starts an export at kickoff, waits for it, reads its file, and adds a cell.
func (b *bench) exportCell(ctx context.Context, name, kickoff string) (*run.Cell, exported, error) {
	var got exported
	monitor := b.t.Watch(ctx)
	start := time.Now()
	resp, err := b.c.Write(ctx, http.MethodPost, kickoff, nil, map[string]string{"Prefer": "respond-async"})
	if err != nil {
		monitor.Stop()
		return nil, got, err
	}
	job := resp.Header.Get("Content-Location")
	if resp.Status != http.StatusAccepted || job == "" {
		monitor.Stop()
		return nil, got, fmt.Errorf("%s: HTTP %d: %s", kickoff, resp.Status, fhir.Diagnostics(resp.Body))
	}
	if _, path, ok := strings.Cut(job, "/export/"); ok {
		job = b.t.Primary + "/export/" + path
	}
	for {
		resp, err := b.c.Do(ctx, http.MethodGet, job, nil, nil)
		if err != nil {
			monitor.Stop()
			return nil, got, err
		}
		if resp.Status == http.StatusOK && bytes.Contains(resp.Body, []byte(`"completed"`)) {
			break
		}
		if resp.Status >= 400 || bytes.Contains(resp.Body, []byte(`"failed"`)) {
			monitor.Stop()
			return nil, got, fmt.Errorf("the export failed: HTTP %d: %s", resp.Status, load.Snippet(resp.Body))
		}
		time.Sleep(100 * time.Millisecond)
	}
	built := time.Since(start)
	got, err = b.download(ctx, job+"/file")
	if err != nil {
		monitor.Stop()
		return nil, got, err
	}
	took := time.Since(start)
	c := &run.Cell{Name: name, Workload: name, Repeat: b.repeat, WindowS: took.Seconds(), Samples: monitor.Stop()}
	c.Metrics = target.Usage(c.Samples)
	c.Metrics["total_s"], c.Metrics["build_s"] = took.Seconds(), built.Seconds()
	c.Metrics["resources"], c.Metrics["megabytes"] = float64(got.lines), float64(got.size)/1e6
	c.Metrics["resources_per_s"], c.Metrics["megabytes_per_s"] = float64(got.lines)/took.Seconds(), float64(got.size)/1e6/took.Seconds()
	if err := b.add(ctx, c); err != nil {
		return nil, got, err
	}
	fmt.Printf("%-22s #%d  %d resources, %.0f/s, %.1f MB/s\n", name, b.repeat, got.lines, c.Metrics["resources_per_s"], c.Metrics["megabytes_per_s"])
	return c, got, nil
}

// total is how many resources the server holds, of the types the suite knows it holds.
func (b *bench) total(ctx context.Context) (int, error) {
	all := 0
	for resource := range b.manifest.Resources {
		n, err := dataset.Total(ctx, b.c, "/"+resource+"?_summary=count")
		if err != nil {
			return 0, err
		}
		all += n
	}
	return all, nil
}

// download reads an NDJSON file without keeping it, and counts its lines, its Patients, and its
// bytes.
func (b *bench) download(ctx context.Context, url string) (exported, error) {
	var got exported
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, url, nil)
	if err != nil {
		return got, err
	}
	token, err := b.t.Token(ctx)
	if err != nil {
		return got, err
	}
	if token != "" {
		req.Header.Set("Authorization", "Bearer "+token)
	}
	resp, err := b.c.HTTP.Do(req)
	if err != nil {
		return got, err
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return got, fmt.Errorf("the export's file: HTTP %d", resp.StatusCode)
	}
	reader := bufio.NewReaderSize(resp.Body, 1<<20)
	first := true
	for {
		line, err := reader.ReadSlice('\n')
		got.size += int64(len(line))
		if first && bytes.Contains(line, []byte(`"resourceType":"Patient"`)) {
			got.patients++
		}
		first = len(line) > 0 && line[len(line)-1] == '\n'
		if first {
			got.lines++
		}
		if err == io.EOF {
			return got, nil
		}
		if err != nil && err != bufio.ErrBufferFull {
			return exported{}, err
		}
	}
}

// ingest loads the data set into an empty server at each number of connections.
func (o *options) ingest(ctx context.Context) error {
	b, err := o.open(ctx, target.Variant{Empty: true})
	if err != nil {
		return err
	}
	defer func() { b.t.Close() }()
	return b.stopped(b.ingest(ctx))
}

func (b *bench) ingest(ctx context.Context) error {
	o := b.options
	var err error
	first := true
	for b.repeat = 1; b.repeat <= o.Repeats; b.repeat++ {
		for _, threads := range o.threads {
			if !first {
				b.t.Close()
				if b.t, err = target.Open(ctx, o.Options, target.Variant{Empty: true}); err != nil {
					return err
				}
				b.c = fhir.New(b.t.Primary, b.t.Reads(), b.t.Token, o.inFlight)
			}
			first = false
			n, err := dataset.Total(ctx, b.c, "/Patient?_summary=count")
			if err != nil {
				return err
			}
			if n != 0 {
				return fmt.Errorf("the server already holds %d patients: ingest needs an empty one (give --reset)", n)
			}
			before, err := b.t.DatabaseBytes(ctx)
			if err != nil {
				return err
			}
			var failed atomic.Int64
			hist := run.NewHistogram()
			b.c.HTTP.Timeout = o.ingestWait
			monitor := b.t.Watch(ctx)
			loaded, err := dataset.Load(ctx, b.c, o.dataset, threads, func(took time.Duration, refused error) {
				if refused != nil {
					failed.Add(1)
					return
				}
				hist.Record(took)
			})
			if err != nil {
				return err
			}
			c := &run.Cell{Name: fmt.Sprintf("ingest-%d", threads), Workload: "ingest", Params: map[string]any{"threads": threads}, Repeat: b.repeat, WindowS: loaded.Seconds, Samples: monitor.Stop()}
			after, err := b.t.DatabaseBytes(ctx)
			if err != nil {
				return err
			}
			c.Metrics = target.Usage(c.Samples)
			c.Metrics["resources_per_s"], c.Metrics["total_s"] = float64(loaded.Resources)/loaded.Seconds, loaded.Seconds
			c.Metrics["resources"], c.Metrics["megabytes"] = float64(loaded.Resources), float64(loaded.Bytes)/1e6
			c.Metrics["database_bytes_before"], c.Metrics["database_bytes_after"] = float64(before), float64(after)
			c.Ops = map[string]*run.Op{"bundle": {Class: "ingest", Planned: int64(loaded.Bundles), Count: int64(loaded.Bundles), Errors: failed.Load(), Status: map[string]int64{}, Latency: hist}}
			for _, r := range loaded.Refusals {
				c.Notes = append(c.Notes, fmt.Sprintf("refused %d Bundles: %s", r.Bundles, r.Reason))
			}
			if loaded.Timeouts > 0 {
				c.Ops["bundle"].Status["none"] = int64(loaded.Timeouts)
				c.Notes = append(c.Notes, fmt.Sprintf("%d Bundles got no answer in %s (--ingest-timeout)", loaded.Timeouts, o.ingestWait))
			}
			if err := b.add(ctx, c); err != nil {
				return err
			}
			fmt.Printf("%-22s #%d  %.0f resources/s in %.1f s, database %.0f MB, %d Bundles failed\n", c.Name, b.repeat, c.Metrics["resources_per_s"], loaded.Seconds, float64(after)/1e6, failed.Load())
		}
	}
	return b.finish(ctx)
}
