// feed is Suite D-4: consumers of the change feed (GET /$changes) and of rest-hook Subscriptions,
// checked against every write the server confirmed.
//
//	go run ./feed --local --backend postgres --server-arm feed
//	go run ./feed --targets targets.json --restart ./restart.sh --tier medium --server-arm feed
//
// bench/SUITE-D.md says what each cell measures.
package main

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/url"
	"os"
	"os/signal"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"time"

	"github.com/hai-hq/refhir/bench/internal/arms"
	"github.com/hai-hq/refhir/bench/internal/fhir"
	"github.com/hai-hq/refhir/bench/internal/load"
	"github.com/hai-hq/refhir/bench/internal/run"
	"github.com/hai-hq/refhir/bench/internal/target"
)

const (
	benchSystem = "http://bench.refhir.invalid/codes"
	// drainLimit is how long the consumers may take to catch up after the writes stop.
	drainLimit = 60 * time.Second
)

type options struct {
	*target.Options
	arm        arms.Arm
	rates      []float64
	sizes      []int
	consumers  []int
	failure    bool
	tier       string
	setup      string
	hookListen string
	hookURL    string
}

func main() {
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	if err := start(ctx); err != nil {
		fmt.Fprintln(os.Stderr, "feed:", err)
		os.Exit(1)
	}
}

func start(ctx context.Context) error {
	o := &options{Options: target.Flags(flag.CommandLine)}
	armName := flag.String("server-arm", "feed", "none (writes only), feed, or sub-hook")
	rates := flag.String("rates", "100,300,1000", "resources/s the writer makes")
	sizes := flag.String("sizes", "1,10,100", "resources in each transaction")
	consumers := flag.String("consumers", "1,4", "consumers that each read every change")
	flag.BoolVar(&o.failure, "failure", true, "also run a cell that kills the server with SIGKILL while it writes")
	flag.StringVar(&o.tier, "tier", "", "small or medium, for the record")
	flag.StringVar(&o.setup, "setup", "", "the machines, when the targets file does not name them")
	flag.StringVar(&o.hookListen, "hook-listen", "127.0.0.1:0", "sub-hook: the address the receiver listens on")
	flag.StringVar(&o.hookURL, "hook-url", "", "sub-hook: host:port at which the server reaches the receiver")
	flag.Parse()
	switch *armName {
	case "none":
		o.arm = arms.Arm{Name: "none"}
	case "feed", "sub-hook":
		o.arm, _ = arms.Find(*armName)
	default:
		return fmt.Errorf("--server-arm %s: use none, feed or sub-hook", *armName)
	}
	for _, part := range split(*rates) {
		v, err := strconv.ParseFloat(part, 64)
		if err != nil || v <= 0 {
			return fmt.Errorf("--rates: %q is not a rate", part)
		}
		o.rates = append(o.rates, v)
	}
	for _, list := range []struct {
		text string
		into *[]int
	}{{*sizes, &o.sizes}, {*consumers, &o.consumers}} {
		for _, part := range split(list.text) {
			v, err := strconv.Atoi(part)
			if err != nil || v < 1 {
				return fmt.Errorf("%q is not a count", part)
			}
			*list.into = append(*list.into, v)
		}
	}
	return o.run(ctx)
}

func split(s string) []string {
	return strings.FieldsFunc(s, func(r rune) bool { return r == ',' || r == ' ' })
}

type bench struct {
	*options
	t      *target.Target
	c      *fhir.Client
	r      *run.Run
	dir    string
	hooks  *hooks
	repeat int
	serial int64
	mu     sync.Mutex
}

func (o *options) run(ctx context.Context) error {
	variant := o.arm.Variant(arms.Objects{})
	variant.Empty = true
	t, err := target.Open(ctx, o.Options, variant)
	if refused, ok := target.IsRefused(err); ok {
		return o.notRun(ctx, nil, "the server did not start with the arm's config: "+refused.Log)
	}
	if err != nil {
		return err
	}
	defer t.Close()
	if why := o.arm.Missing(t.IgnoredSections, func(path string) int { return t.Status(ctx, path) }); why != "" {
		return o.notRun(ctx, t, why)
	}
	r, dir, err := run.New(o.Results, "feed", o.Tag(t, o.setup))
	if err != nil {
		return err
	}
	if err := t.Describe(ctx, r); err != nil {
		return err
	}
	r.Tier, r.Setup = o.tier, o.setupOf(t)
	r.Arm = o.arm.Describe(r.Server.Version, "")
	r.Settings = map[string]any{"rates": o.rates, "sizes": o.sizes, "consumers": o.consumers, "failure": o.failure,
		"warmup_s": o.Warmup.Seconds(), "window_s": o.Window.Seconds(), "drain_limit_s": drainLimit.Seconds()}
	b := &bench{options: o, t: t, r: r, dir: dir, c: fhir.New(t.Primary, []string{t.Primary}, t.Token, 256)}
	if o.arm.Name == "sub-hook" {
		if b.hooks, err = newHooks(o.hookListen, o.hookURL); err != nil {
			return err
		}
		defer b.hooks.server.Close()
	}
	if err := b.cells(ctx); err != nil {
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

// add adds a finished cell to the run and writes run.json. It returns a target.DownError when the
// server stopped during the cell.
func (b *bench) add(ctx context.Context, c *run.Cell) error {
	return target.Record(ctx, b.t, b.r, b.dir, c)
}

// cells runs every cell of the run, once for each repeat.
func (b *bench) cells(ctx context.Context) error {
	o := b.options
	consumers := o.consumers
	if o.arm.Name == "none" {
		consumers = []int{0}
	}
	for b.repeat = 1; b.repeat <= o.Repeats; b.repeat++ {
		for _, rate := range o.rates {
			for _, size := range o.sizes {
				if float64(size) > rate*b.Window.Seconds() {
					continue
				}
				for _, k := range consumers {
					if err := b.cell(ctx, rate, size, k, false); err != nil {
						return err
					}
				}
			}
		}
		if o.failure && o.arm.Name != "none" {
			if err := b.cell(ctx, o.rates[0], o.sizes[0], o.consumers[0], true); err != nil {
				return err
			}
		}
	}
	return nil
}

func (o *options) setupOf(t *target.Target) string {
	if o.setup != "" || t == nil {
		return o.setup
	}
	return t.Setup
}

func (o *options) notRun(ctx context.Context, t *target.Target, reason string) error {
	r, dir, err := run.New(o.Results, "feed", o.Tag(t, o.setup))
	if err != nil {
		return err
	}
	r.Local = o.Local
	if t != nil {
		if err := t.Describe(ctx, r); err != nil {
			return err
		}
	}
	r.Tier, r.Setup = o.tier, o.setupOf(t)
	r.Arm = o.arm.Describe(r.Server.Version, "")
	r.Arm.Status, r.Arm.Reason = run.ArmNotRun, reason
	if err := r.Save(dir); err != nil {
		return err
	}
	fmt.Printf("arm %s: not run: %s\nwrote %s\n", o.arm.Name, reason, filepath.Join(dir, "run.json"))
	return nil
}

// transaction is a Bundle of size creates.
func (b *bench) transaction(size int) []byte {
	b.mu.Lock()
	b.serial++
	mark := fmt.Sprintf("feed-%d-%d", time.Now().UnixNano(), b.serial)
	b.mu.Unlock()
	entries := make([]any, size)
	for i := range entries {
		entries[i] = map[string]any{"request": map[string]any{"method": "POST", "url": "Observation"}, "resource": map[string]any{
			"resourceType": "Observation", "status": "final",
			"identifier": []any{map[string]any{"system": benchSystem, "value": fmt.Sprintf("%s-%d", mark, i)}},
			"code":       map[string]any{"coding": []any{map[string]any{"system": benchSystem, "code": "feed"}}},
		}}
	}
	data, _ := json.Marshal(map[string]any{"resourceType": "Bundle", "type": "transaction", "entry": entries})
	return data
}

// locationKey turns .../Observation/<id>/_history/<version> into Observation/<id>/<version>.
func locationKey(location string) string {
	location, _, _ = strings.Cut(location, "?")
	parts := strings.Split(location, "/")
	n := len(parts)
	if n < 4 || parts[n-2] != "_history" {
		return ""
	}
	return parts[n-4] + "/" + parts[n-3] + "/" + parts[n-1]
}

// ledger holds the confirmed writes of a cell, by key.
type ledger struct {
	mu    sync.Mutex
	acked map[string]time.Time
}

func (l *ledger) add(keys []string, at time.Time) {
	l.mu.Lock()
	for _, key := range keys {
		l.acked[key] = at
	}
	l.mu.Unlock()
}

func (l *ledger) snapshot() map[string]time.Time {
	l.mu.Lock()
	defer l.mu.Unlock()
	out := make(map[string]time.Time, len(l.acked))
	for k, v := range l.acked {
		out[k] = v
	}
	return out
}

// consumer reads every change from its start, and keeps what it read.
type consumer struct {
	mu    sync.Mutex
	seen  []Seen
	bytes int64
	errs  int
}

func (c *consumer) add(keys []string, at time.Time, n int) {
	c.mu.Lock()
	for _, key := range keys {
		c.seen = append(c.seen, Seen{key, at})
	}
	c.bytes += int64(n)
	c.mu.Unlock()
}

func (c *consumer) has(acked map[string]time.Time) bool {
	c.mu.Lock()
	defer c.mu.Unlock()
	got := make(map[string]bool, len(c.seen))
	for _, s := range c.seen {
		got[s.Key] = true
	}
	for key := range acked {
		if !got[key] {
			return false
		}
	}
	return true
}

func (b *bench) cell(ctx context.Context, rate float64, size, consumers int, failure bool) error {
	name := fmt.Sprintf("%s-r%g-n%d-c%d", b.arm.Name, rate, size, consumers)
	if failure {
		name = fmt.Sprintf("%s-failure-r%g-n%d-c%d", b.arm.Name, rate, size, consumers)
	}
	c := &run.Cell{Name: name, Workload: "feed", Repeat: b.repeat, WarmupS: b.Warmup.Seconds(), WindowS: b.Window.Seconds(),
		Params: map[string]any{"resources_per_s": rate, "entries": size, "consumers": consumers, "failure": failure, "arm": b.arm.Name}}
	from, err := b.position(ctx)
	if err != nil {
		return err
	}
	l := &ledger{acked: map[string]time.Time{}}
	readers := make([]*consumer, consumers)
	cctx, stopReaders := context.WithCancel(ctx)
	var group sync.WaitGroup
	for i := range readers {
		readers[i] = &consumer{}
		group.Add(1)
		go func() {
			defer group.Done()
			b.consume(cctx, readers[i], from)
		}()
	}
	var failedAt time.Time
	var restartErr error
	restarted := make(chan struct{})
	if failure {
		go func() {
			defer close(restarted)
			select {
			case <-ctx.Done():
				return
			case <-time.After(b.Warmup + b.Window/2):
			}
			failedAt = time.Now()
			restartErr = b.t.Restart(ctx, true)
		}()
	} else {
		close(restarted)
	}
	var monitor *target.Monitor
	plan := load.Plan{Rate: rate / float64(size), Warmup: b.Warmup, Window: b.Window, MaxInFlight: 1024, Do: func(ctx context.Context, _ int64) load.Result {
		resp, err := b.c.Write(ctx, http.MethodPost, "/", b.transaction(size), nil)
		res := load.Result{Op: "commit", Class: "feed"}
		if err != nil {
			res.Err = err.Error()
			return res
		}
		res.Status, res.Bytes = resp.Status, int64(len(resp.Body))
		if resp.Status != http.StatusOK {
			res.Err = fmt.Sprintf("HTTP %d: %s", resp.Status, load.Snippet([]byte(fhir.Diagnostics(resp.Body))))
			return res
		}
		got, err := fhir.ParseBundle(resp.Body)
		if err != nil {
			res.Err, res.Wrong = err.Error(), true
			return res
		}
		keys := make([]string, 0, len(got.Entry))
		for _, e := range got.Entry {
			if key := locationKey(e.Response.Location); key != "" {
				keys = append(keys, key)
			}
		}
		if len(keys) != size {
			res.Err, res.Wrong = fmt.Sprintf("%d entries have a location, want %d", len(keys), size), true
		}
		l.add(keys, time.Now())
		return res
	}}
	begun := time.Now()
	rec, err := load.Run(ctx, plan, func(open bool) {
		if open {
			monitor = b.t.Watch(ctx)
		} else {
			c.Samples = monitor.Stop()
		}
	})
	<-restarted
	if err != nil {
		stopReaders()
		group.Wait()
		return err
	}
	acked := l.snapshot()
	for deadline := time.Now().Add(drainLimit); consumers > 0 && time.Now().Before(deadline); time.Sleep(200 * time.Millisecond) {
		all := true
		for _, r := range readers {
			all = all && r.has(acked)
		}
		if all {
			break
		}
	}
	stopReaders()
	group.Wait()

	c.Ops = rec.Ops()
	planned, errors, inWindow, all := load.Totals(c.Ops)
	c.Metrics = target.Usage(c.Samples)
	c.Metrics["commits_per_s"] = float64(inWindow) / b.Window.Seconds()
	c.Metrics["resources_per_s_done"] = c.Metrics["commits_per_s"] * float64(size)
	c.Metrics["error_share"] = float64(errors) / float64(max(1, planned))
	c.Metrics["commit_p50_ms"], c.Metrics["commit_p99_ms"] = all.Millis(50), all.Millis(99)
	c.Metrics["confirmed"] = float64(len(acked))
	if failure {
		if restartErr != nil {
			c.Notes = append(c.Notes, "the restart failed: "+restartErr.Error())
		}
		c.Metrics["failure_at_s"] = failedAt.Sub(begun).Seconds()
	}
	lag := run.NewHistogram()
	var lost, dups, early, unconfirmed, errs int
	var bytesRead int64
	for _, r := range readers {
		got := Check(acked, r.seen, failedAt)
		lag.Merge(got.Lag)
		lost, dups, early, unconfirmed = max(lost, got.Lost), dups+got.Duplicates, early+got.EarlyDuplicates, max(unconfirmed, got.Unconfirmed)
		bytesRead += r.bytes
		errs += r.errs
	}
	if consumers > 0 {
		c.Metrics["lost"], c.Metrics["duplicates"], c.Metrics["early_duplicates"] = float64(lost), float64(dups), float64(early)
		c.Metrics["unconfirmed_seen"], c.Metrics["consumer_errors"] = float64(unconfirmed), float64(errs)
		c.Metrics["lag_p50_ms"], c.Metrics["lag_p99_ms"] = lag.Millis(50), lag.Millis(99)
		c.Metrics["consumer_bytes"] = float64(bytesRead)
		if lost > 0 {
			c.Notes = append(c.Notes, fmt.Sprintf("a consumer never read %d confirmed writes", lost))
		}
		if early > 0 {
			c.Notes = append(c.Notes, fmt.Sprintf("consumers read %d changes twice with no failure before", early))
		}
	}
	if err := b.add(ctx, c); err != nil {
		return err
	}
	fmt.Printf("%-34s #%d  %6.0f commits/s  commit p99 %7.2f ms  lag p99 %8.2f ms  lost %d  duplicates %d (%d early)\n",
		name, b.repeat, c.Metrics["commits_per_s"], c.Metrics["commit_p99_ms"], lag.Millis(99), lost, dups, early)
	return nil
}

// position is where the feed ends now, so that a cell reads only its own changes.
func (b *bench) position(ctx context.Context) (string, error) {
	if b.arm.Name != "feed" {
		return time.Now().UTC().Format(time.RFC3339Nano), nil
	}
	since := "0"
	for {
		body, next, err := b.changes(ctx, since, 0)
		if err != nil {
			return "", err
		}
		if next == "" || next == since || len(bytes.TrimSpace(body)) == 0 {
			return since, nil
		}
		since = next
	}
}

// changes reads one page of the feed after since. It returns the page and the checkpoint after it.
func (b *bench) changes(ctx context.Context, since string, wait time.Duration) ([]byte, string, error) {
	path := "/$changes?since=" + url.QueryEscape(since) + "&_count=1000"
	if wait > 0 {
		path += fmt.Sprintf("&_wait=%d", int(wait.Seconds()))
	}
	resp, err := b.c.Do(ctx, http.MethodGet, b.t.Primary+path, nil, map[string]string{"Accept": "application/x-ndjson"})
	if err != nil {
		return nil, "", err
	}
	if resp.Status != http.StatusOK {
		return nil, "", fmt.Errorf("$changes: HTTP %d: %s", resp.Status, load.Snippet(resp.Body))
	}
	next := resp.Header.Get("X-Refhir-Checkpoint")
	if next == "" {
		next = since
	}
	return resp.Body, next, nil
}

// parseChanges reads the keys of an NDJSON page of the feed.
func parseChanges(body []byte) ([]string, error) {
	var keys []string
	lines := bufio.NewScanner(bytes.NewReader(body))
	lines.Buffer(make([]byte, 1<<20), 64<<20)
	for lines.Scan() {
		line := bytes.TrimSpace(lines.Bytes())
		if len(line) == 0 {
			continue
		}
		var change struct {
			Type    string          `json:"resourceType"`
			ID      string          `json:"id"`
			Version json.RawMessage `json:"version"`
		}
		if err := json.Unmarshal(line, &change); err != nil {
			return nil, err
		}
		keys = append(keys, change.Type+"/"+change.ID+"/"+strings.Trim(string(change.Version), `"`))
	}
	return keys, lines.Err()
}

func (b *bench) consume(ctx context.Context, c *consumer, from string) {
	if b.arm.Name == "sub-hook" {
		b.consumeHooks(ctx, c, from)
		return
	}
	since := from
	for ctx.Err() == nil {
		body, next, err := b.changes(ctx, since, 2*time.Second)
		if err != nil {
			if ctx.Err() == nil {
				c.mu.Lock()
				c.errs++
				c.mu.Unlock()
				time.Sleep(200 * time.Millisecond)
			}
			continue
		}
		keys, err := parseChanges(body)
		if err != nil {
			c.mu.Lock()
			c.errs++
			c.mu.Unlock()
			continue
		}
		c.add(keys, time.Now(), len(body))
		since = next
	}
}

// consumeHooks waits for a notification, or for five seconds, then reads the history of
// Observation since the last change it read.
func (b *bench) consumeHooks(ctx context.Context, c *consumer, from string) {
	wake := make(chan struct{}, 1)
	path := b.hooks.add(wake)
	defer b.hooks.remove(path)
	sub := map[string]any{"resourceType": "Subscription", "status": "requested", "reason": "bench feed", "criteria": "Observation?identifier=" + benchSystem + "|",
		"channel": map[string]any{"type": "rest-hook", "endpoint": b.hooks.base + path, "payload": "application/fhir+json"}}
	body, _ := json.Marshal(sub)
	if resp, err := b.c.Write(ctx, http.MethodPost, "/Subscription", body, nil); err != nil || resp.Status != http.StatusCreated {
		c.mu.Lock()
		c.errs++
		c.mu.Unlock()
	}
	since := from
	for ctx.Err() == nil {
		select {
		case <-ctx.Done():
			return
		case <-wake:
		case <-time.After(5 * time.Second):
		}
		next := b.c.Primary + "/Observation/_history?_count=1000&_since=" + url.QueryEscape(since)
		for next != "" && ctx.Err() == nil {
			resp, err := b.c.Do(ctx, http.MethodGet, next, nil, nil)
			if err != nil || resp.Status != http.StatusOK {
				c.mu.Lock()
				c.errs++
				c.mu.Unlock()
				break
			}
			page, err := fhir.ParseBundle(resp.Body)
			if err != nil {
				break
			}
			var keys []string
			for _, e := range page.Entry {
				var r fhir.Resource
				if json.Unmarshal(e.Resource, &r) == nil && r.ID != "" {
					keys = append(keys, r.Type+"/"+r.ID+"/"+r.Meta.VersionID)
					since = max(since, r.Meta.LastUpdated)
				}
			}
			c.add(keys, time.Now(), len(resp.Body))
			next = page.NextFrom(b.c.Primary)
		}
	}
}

// hooks receives rest-hook notifications and wakes the consumer each one is for.
type hooks struct {
	base   string
	server *http.Server
	mu     sync.Mutex
	to     map[string]chan struct{}
	next   int
}

func newHooks(listen, advertise string) (*hooks, error) {
	listener, err := net.Listen("tcp", listen)
	if err != nil {
		return nil, err
	}
	if advertise == "" {
		advertise = listener.Addr().String()
	}
	h := &hooks{base: "http://" + advertise, to: map[string]chan struct{}{}}
	h.server = &http.Server{Handler: http.HandlerFunc(func(w http.ResponseWriter, req *http.Request) {
		_, _ = io.Copy(io.Discard, req.Body)
		w.WriteHeader(http.StatusOK)
		h.mu.Lock()
		wake := h.to[req.URL.Path]
		h.mu.Unlock()
		if wake != nil {
			select {
			case wake <- struct{}{}:
			default:
			}
		}
	})}
	go func() { _ = h.server.Serve(listener) }()
	return h, nil
}

func (h *hooks) add(wake chan struct{}) string {
	h.mu.Lock()
	defer h.mu.Unlock()
	h.next++
	path := fmt.Sprintf("/hook/%d", h.next)
	h.to[path] = wake
	return path
}

func (h *hooks) remove(path string) {
	h.mu.Lock()
	delete(h.to, path)
	h.mu.Unlock()
}
