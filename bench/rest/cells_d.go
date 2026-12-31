package main

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"regexp"
	"slices"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/hai-hq/refhir/bench/internal/dataset"
	"github.com/hai-hq/refhir/bench/internal/fhir"
	"github.com/hai-hq/refhir/bench/internal/load"
	"github.com/hai-hq/refhir/bench/internal/run"
	"github.com/hai-hq/refhir/bench/internal/target"
)

// searchD sends the Suite D searches, each kind at the same rate.
func (b *bench) searchD(ctx context.Context) error {
	kinds, missing := b.dKinds()
	if len(kinds) == 0 {
		return fmt.Errorf("manifest-d.json has no search case")
	}
	c, err := b.cell(ctx, "search-d", "search-d", b.rateOf("search-d"), nil, func(ctx context.Context, n int64) load.Result {
		return b.search(ctx, "search-d", kinds, n)
	})
	if err != nil {
		return err
	}
	c.Metrics["wrong_cases"] = float64(len(b.dWrong))
	c.Notes = append(c.Notes, b.dWrong...)
	if len(missing) > 0 {
		c.Notes = append(c.Notes, "the data set has no case of "+strings.Join(missing, ", "))
	}
	return nil
}

// searchKnee raises the rate of the Suite D searches until p99 passes 500 ms. The highest rate
// held is the arm's search knee.
func (b *bench) searchKnee(ctx context.Context) error {
	kinds, _ := b.dKinds()
	if len(kinds) == 0 {
		return fmt.Errorf("manifest-d.json has no search case")
	}
	limit := b.p99Limit
	b.p99Limit = 500 * time.Millisecond
	defer func() { b.p99Limit = limit }()
	_, err := b.knee(ctx, "search-knee", "search-knee", nil, func(ctx context.Context, n int64) load.Result {
		return b.search(ctx, "search-knee", kinds, n)
	})
	return err
}

// parityLimit is the most matches a case may have for parity to read all of them.
const parityLimit = dataset.LargeTotal

// Parity is one line of parity.json: the matches of a case, as a count and a hash of the sorted
// ids. Two arms that start from one prepared database give the same ids.
type Parity struct {
	Count  int    `json:"count"`
	SHA256 string `json:"sha256"`
}

// parity reads every match of each case and writes parity.json, which the report compares
// across arms.
func (b *bench) parity(ctx context.Context) error {
	if b.repeat > 1 {
		return nil
	}
	out := map[string]Parity{}
	wrong := 0
	for _, c := range b.dcases {
		if c.Expect > parityLimit {
			continue
		}
		ids, err := b.allIDs(ctx, withCount(c.Path, 1000), nil)
		if err != nil {
			return fmt.Errorf("%s: %w", c.Path, err)
		}
		slices.Sort(ids)
		sum := sha256.Sum256([]byte(strings.Join(ids, "\n")))
		out[c.Path] = Parity{Count: len(ids), SHA256: hex.EncodeToString(sum[:])}
		if len(ids) != c.Expect {
			wrong++
		}
	}
	data, _ := json.MarshalIndent(out, "", " ")
	if err := os.WriteFile(filepath.Join(b.dir, "parity.json"), data, 0o644); err != nil {
		return err
	}
	c := &run.Cell{Name: "parity", Workload: "parity", Repeat: b.repeat, Files: []string{"parity.json"},
		Metrics: map[string]float64{"cases": float64(len(out)), "wrong_counts": float64(wrong)}}
	if err := b.add(ctx, c); err != nil {
		return err
	}
	fmt.Printf("%-22s #%d  %d cases, %d with the wrong number of matches\n", "parity", b.repeat, len(out), wrong)
	return nil
}

var countParam = regexp.MustCompile(`([?&])_count=\d+`)

// withCount sets _count in a search path.
func withCount(path string, n int) string {
	if countParam.MatchString(path) {
		return countParam.ReplaceAllString(path, fmt.Sprintf("${1}_count=%d", n))
	}
	sep := "?"
	if strings.Contains(path, "?") {
		sep = "&"
	}
	return fmt.Sprintf("%s%s_count=%d", path, sep, n)
}

// allIDs follows the next links of a search to its end. each, when set, sees each page's time.
func (b *bench) allIDs(ctx context.Context, path string, each func(time.Duration)) ([]string, error) {
	var ids []string
	address := b.c.ReadBase() + path
	for address != "" {
		start := time.Now()
		resp, err := b.c.Do(ctx, http.MethodGet, address, nil, nil)
		if err != nil {
			return nil, err
		}
		if each != nil {
			each(time.Since(start))
		}
		if resp.Status != http.StatusOK {
			return nil, fmt.Errorf("HTTP %d: %s", resp.Status, fhir.Diagnostics(resp.Body))
		}
		page, err := fhir.ParseBundle(resp.Body)
		if err != nil {
			return nil, err
		}
		ids = append(ids, matchIDs(page)...)
		address = page.NextFrom(b.c.ReadBase())
	}
	return ids, nil
}

func matchIDs(page *fhir.Bundle) []string {
	var ids []string
	for _, e := range page.Entry {
		if e.Search.Mode == "include" {
			continue
		}
		var r fhir.Resource
		if json.Unmarshal(e.Resource, &r) == nil {
			ids = append(ids, r.ID)
		}
	}
	return ids
}

// searchWrites sends the Suite D searches while writes go on, and measures how long a write takes
// to show in a search.
func (b *bench) searchWrites(ctx context.Context) error {
	kinds, _ := b.dKinds()
	if len(kinds) == 0 {
		return fmt.Errorf("manifest-d.json has no search case")
	}
	searches, writes := b.rateOf("search-writes"), b.d.writeRate
	total := searches + writes
	before := searchStateOf(b.t.Health(ctx))
	lag := run.NewHistogram()
	var misses atomic.Int64
	probe, stop := context.WithCancel(ctx)
	done := make(chan struct{})
	go func() {
		defer close(done)
		b.probeLag(probe, lag, &misses)
	}()
	c, err := b.cell(ctx, "search-writes", "search-writes", total, map[string]any{"search_rate": searches, "write_rate": writes}, func(ctx context.Context, n int64) load.Result {
		// 617 has no factor in common with 1000, so the writes are spread over each thousand.
		if float64(n*617%1000) < 1000*writes/total {
			mark := b.stock.mark()
			resp, err := b.c.Write(ctx, http.MethodPost, "/Observation", encode(build("Observation", b.stock.patient(n), mark)), nil)
			return answer("write", "search-writes", resp, err, http.StatusCreated, is("Observation", "", "", mark))
		}
		return b.search(ctx, "search-writes", kinds, n)
	})
	stop()
	<-done
	if err != nil {
		return err
	}
	c.Metrics["index_lag_p50_ms"], c.Metrics["index_lag_p99_ms"] = lag.Millis(50), lag.Millis(99)
	c.Metrics["index_lag_probes"], c.Metrics["index_lag_timeouts"] = float64(lag.Count()), float64(misses.Load())
	after := searchStateOf(b.t.Health(ctx))
	if share, ok := fallbackShare(before, after); ok {
		c.Metrics["fallback_share"] = share
	}
	if before != nil && after != nil && before.CheckFailures != nil && after.CheckFailures != nil {
		c.Metrics["check_failures"] = *after.CheckFailures - *before.CheckFailures
	}
	return nil
}

// fallbackShare is the share of searches that went to the database path between two states.
func fallbackShare(before, after *searchState) (float64, bool) {
	if before == nil || after == nil || before.Fallbacks == nil || after.Fallbacks == nil || before.IndexSearches == nil || after.IndexSearches == nil {
		return 0, false
	}
	fell := *after.Fallbacks - *before.Fallbacks
	served := *after.IndexSearches - *before.IndexSearches
	if fell+served <= 0 {
		return 0, false
	}
	return fell / (fell + served), true
}

// lagLimit is how long a write may take to show in a search before it counts as a timeout.
const lagLimit = 30 * time.Second

// probeLag writes one resource every half second and times how long it takes to be found.
func (b *bench) probeLag(ctx context.Context, lag *run.Histogram, misses *atomic.Int64) {
	for ctx.Err() == nil {
		mark := b.stock.mark()
		resp, err := b.c.Write(ctx, http.MethodPost, "/Observation", encode(build("Observation", b.stock.patient(0), mark)), nil)
		if err == nil && resp.Status == http.StatusCreated {
			path := "/Observation?identifier=" + url.QueryEscape(benchSystem+"|"+mark) + "&_summary=count"
			start := time.Now()
			for ctx.Err() == nil {
				if n, err := dataset.Total(ctx, b.c, path); err == nil && n == 1 {
					lag.Record(time.Since(start))
					break
				}
				if time.Since(start) > lagLimit {
					misses.Add(1)
					break
				}
				time.Sleep(10 * time.Millisecond)
			}
		}
		select {
		case <-ctx.Done():
		case <-time.After(500 * time.Millisecond):
		}
	}
}

// PagingResult is what one pass through a large search found.
type PagingResult struct {
	Duplicates, Skipped, New int
}

// checkPaging compares the ids a pass saw with the matches before it began. A match that was
// there before must show once. A match made during the pass may show once or not at all.
func checkPaging(before []string, seen []string) PagingResult {
	count := map[string]int{}
	for _, id := range seen {
		count[id]++
	}
	var out PagingResult
	was := map[string]bool{}
	for _, id := range before {
		was[id] = true
		if count[id] == 0 {
			out.Skipped++
		}
	}
	for id, n := range count {
		if n > 1 {
			out.Duplicates += n - 1
		}
		if !was[id] {
			out.New++
		}
	}
	return out
}

// searchParam is the value of one parameter of a search path.
func searchParam(path, name string) string {
	_, query, _ := strings.Cut(path, "?")
	values, _ := url.ParseQuery(query)
	return values.Get(name)
}

// paging pages through a search of more than LargeTotal matches while writes add and change
// matches, and keeps a next link for --paging-hold before it follows it.
func (b *bench) paging(ctx context.Context) error {
	i := slices.IndexFunc(b.dcases, func(c dataset.Case) bool { return c.Name == dataset.PagingKind })
	if i < 0 {
		return fmt.Errorf("manifest-d.json has no paging case")
	}
	pc := b.dcases[i]
	system, code, _ := strings.Cut(searchParam(pc.Path, "code"), "|")
	path := withCount(pc.Path, b.d.pagingCount)
	before, err := b.allIDs(ctx, path, nil)
	if err != nil {
		return err
	}
	c := &run.Cell{Name: "paging", Workload: "paging", Repeat: b.repeat, Params: map[string]any{"writes_per_s": b.d.pagingWrites, "hold_s": b.d.pagingHold.Seconds(), "path": path}}
	if len(before) != pc.Expect {
		c.Notes = append(c.Notes, fmt.Sprintf("the search has %d matches before the pass, and the manifest has %d", len(before), pc.Expect))
	}
	if pc.Expect <= dataset.LargeTotal {
		c.Notes = append(c.Notes, fmt.Sprintf("the search has %d matches, not more than %d: use the M1 data set", pc.Expect, dataset.LargeTotal))
	}

	writes, stop := context.WithCancel(ctx)
	var made []string
	var mu sync.Mutex
	var wrote, failed atomic.Int64
	done := make(chan struct{})
	go func() {
		defer close(done)
		changed := before[:min(len(before), 200)]
		tick := time.NewTicker(time.Duration(float64(time.Second) / max(b.d.pagingWrites, 0.1)))
		defer tick.Stop()
		for n := 0; ; n++ {
			select {
			case <-writes.Done():
				return
			case <-tick.C:
			}
			id, err := b.pagingWrite(writes, n, system, code, changed)
			if writes.Err() != nil {
				return
			}
			if err != nil {
				failed.Add(1)
				continue
			}
			wrote.Add(1)
			if id != "" {
				mu.Lock()
				made = append(made, id)
				mu.Unlock()
			}
		}
	}()

	monitor := b.t.Watch(ctx)
	pages := run.NewHistogram()
	var seen []string
	held, afterHold := false, 0
	start := time.Now()
	address := b.c.ReadBase() + path
	half := max(1, (pc.Expect/b.d.pagingCount+1)/2)
	for page := 1; address != ""; page++ {
		t0 := time.Now()
		resp, err := b.c.Do(ctx, http.MethodGet, address, nil, nil)
		if err != nil {
			stop()
			<-done
			return err
		}
		pages.Record(time.Since(t0))
		if held && afterHold == 0 {
			afterHold = resp.Status
		}
		if resp.Status != http.StatusOK {
			c.Notes = append(c.Notes, fmt.Sprintf("page %d: HTTP %d: %s", page, resp.Status, fhir.Diagnostics(resp.Body)))
			break
		}
		bundle, err := fhir.ParseBundle(resp.Body)
		if err != nil {
			c.Notes = append(c.Notes, fmt.Sprintf("page %d: %v", page, err))
			break
		}
		seen = append(seen, matchIDs(bundle)...)
		address = bundle.NextFrom(b.c.ReadBase())
		if page == half && address != "" && !held {
			held = true
			select {
			case <-ctx.Done():
			case <-time.After(b.d.pagingHold):
			}
		}
	}
	took := time.Since(start)
	stop()
	<-done
	c.Samples = monitor.Stop()
	got := checkPaging(before, seen)
	c.WindowS = took.Seconds()
	c.Metrics = target.Usage(c.Samples)
	c.Metrics["matches_before"], c.Metrics["seen"] = float64(len(before)), float64(len(seen))
	c.Metrics["duplicates"], c.Metrics["skipped"], c.Metrics["new_seen"] = float64(got.Duplicates), float64(got.Skipped), float64(got.New)
	c.Metrics["writes"], c.Metrics["write_errors"] = float64(wrote.Load()), float64(failed.Load())
	c.Metrics["pages"], c.Metrics["page_p50_ms"], c.Metrics["page_p99_ms"] = float64(pages.Count()), pages.Millis(50), pages.Millis(99)
	if held {
		c.Metrics["next_after_hold_status"] = float64(afterHold)
		c.Metrics["next_after_hold_ok"] = float64(btoi(afterHold == http.StatusOK))
	} else {
		c.Notes = append(c.Notes, "the search has one page, so no next link was kept")
	}
	if got.Duplicates > 0 || got.Skipped > 0 {
		c.Notes = append(c.Notes, fmt.Sprintf("the pages repeat %d matches and skip %d", got.Duplicates, got.Skipped))
	}
	if err := b.add(ctx, c); err != nil {
		return err
	}
	fmt.Printf("%-22s #%d  %d matches, %d pages, %d duplicates, %d skipped, next link after hold: HTTP %d\n", "paging", b.repeat, len(before), pages.Count(), got.Duplicates, got.Skipped, afterHold)
	// The resources it made would change the matches of the cells after it.
	for _, id := range made {
		_, _ = b.c.Write(ctx, http.MethodDelete, "/Observation/"+id, nil, nil)
	}
	return nil
}

func btoi(ok bool) int {
	if ok {
		return 1
	}
	return 0
}

// pagingWrite makes a new match of the paging search, or writes a match again unchanged, which
// moves it to the end of an order by last update. It returns the id of a resource it made.
func (b *bench) pagingWrite(ctx context.Context, n int, system, code string, changed []string) (string, error) {
	if n%2 == 1 && len(changed) > 0 {
		id := changed[(n/2)%len(changed)]
		resp, err := b.c.Write(ctx, http.MethodGet, "/Observation/"+id, nil, nil)
		if err != nil || resp.Status != http.StatusOK {
			return "", fmt.Errorf("read %s: %v", id, err)
		}
		resp, err = b.c.Write(ctx, http.MethodPut, "/Observation/"+id, resp.Body, nil)
		if err != nil || resp.Status != http.StatusOK {
			return "", fmt.Errorf("update %s: %v", id, err)
		}
		return "", nil
	}
	r := build("Observation", b.stock.patient(int64(n)), b.stock.mark())
	r["code"] = object{"coding": []any{object{"system": system, "code": code}}}
	resp, err := b.c.Write(ctx, http.MethodPost, "/Observation", encode(r), nil)
	if err != nil || resp.Status != http.StatusCreated {
		return "", fmt.Errorf("create: %v", err)
	}
	var got fhir.Resource
	_ = json.Unmarshal(resp.Body, &got)
	return got.ID, nil
}

// restarts stops the primary while writes go on, once with SIGTERM and once with SIGKILL, and
// checks that every write the server confirmed is still there.
func (b *bench) restarts(ctx context.Context) error {
	for _, hard := range []bool{false, true} {
		if err := b.restartCell(ctx, hard); err != nil {
			return err
		}
	}
	return nil
}

func (b *bench) restartCell(ctx context.Context, hard bool) error {
	name := "restart-soft"
	if hard {
		name = "restart-hard"
	}
	rate := b.rateOf("restart")
	c := &run.Cell{Name: name, Workload: "restart", Repeat: b.repeat, Params: map[string]any{"rate": rate, "hard": hard}, WarmupS: b.Warmup.Seconds()}
	writes, stop := context.WithCancel(ctx)
	type ack struct {
		id string
		at time.Time
	}
	var acked []ack
	var mu sync.Mutex
	var failed atomic.Int64
	var group sync.WaitGroup
	tick := time.NewTicker(time.Duration(float64(time.Second) / max(rate, 0.1)))
	group.Add(1)
	go func() {
		defer group.Done()
		for n := int64(0); ; n++ {
			select {
			case <-writes.Done():
				return
			case <-tick.C:
			}
			group.Add(1)
			go func() {
				defer group.Done()
				mark := b.stock.mark()
				resp, err := b.c.Write(writes, http.MethodPost, "/Observation", encode(build("Observation", b.stock.patient(n), mark)), nil)
				if err != nil || resp.Status != http.StatusCreated {
					if writes.Err() == nil {
						failed.Add(1)
					}
					return
				}
				var got fhir.Resource
				_ = json.Unmarshal(resp.Body, &got)
				mu.Lock()
				acked = append(acked, ack{got.ID, time.Now()})
				mu.Unlock()
			}()
		}
	}()
	monitor := b.t.Watch(ctx)
	time.Sleep(b.Warmup)
	t0 := time.Now()
	err := b.t.Restart(ctx, hard)
	ready := time.Since(t0)
	if err == nil && b.indexed {
		took, _, _, ierr := b.waitIndex(ctx, time.Hour)
		if ierr != nil {
			c.Notes = append(c.Notes, ierr.Error())
		} else {
			c.Metrics = map[string]float64{"index_ready_s": (ready + took).Seconds()}
		}
	}
	time.Sleep(b.Warmup)
	stop()
	tick.Stop()
	group.Wait()
	c.Samples = monitor.Stop()
	if err != nil {
		c.Notes = append(c.Notes, "not run: "+err.Error())
		if err := b.add(ctx, c); err != nil {
			return err
		}
		fmt.Printf("%-22s #%d  not run: %v\n", name, b.repeat, err)
		return nil
	}
	metrics := target.Usage(c.Samples)
	for key, value := range c.Metrics {
		metrics[key] = value
	}
	c.Metrics = metrics
	lost := 0
	for _, a := range acked {
		resp, err := b.c.Do(ctx, http.MethodGet, b.t.Primary+"/Observation/"+a.id, nil, nil)
		if err != nil || resp.Status != http.StatusOK {
			lost++
		}
	}
	slices.SortFunc(acked, func(x, y ack) int { return x.at.Compare(y.at) })
	gap := time.Duration(0)
	for i := 1; i < len(acked); i++ {
		gap = max(gap, acked[i].at.Sub(acked[i-1].at))
	}
	c.Metrics["ready_s"], c.Metrics["write_gap_s"] = ready.Seconds(), gap.Seconds()
	c.Metrics["writes_acked"], c.Metrics["writes_failed"], c.Metrics["lost"] = float64(len(acked)), float64(failed.Load()), float64(lost)
	wrong := b.verifyD(ctx)
	c.Metrics["wrong_cases_after"] = float64(len(wrong))
	c.Notes = append(c.Notes, wrong...)
	if lost > 0 {
		c.Notes = append(c.Notes, fmt.Sprintf("%d writes the server confirmed are gone after the restart", lost))
	}
	if err := b.add(ctx, c); err != nil {
		return err
	}
	fmt.Printf("%-22s #%d  ready after %.1f s, longest gap %.1f s, %d confirmed writes, %d lost\n", name, b.repeat, ready.Seconds(), gap.Seconds(), len(acked), lost)
	return nil
}

// tenantCells finds the write knee with one large tenant and with three, and checks that no tenant
// sees what another wrote.
func (b *bench) tenantCells(ctx context.Context) error {
	tenants := b.root.Tenants
	if len(tenants) < 3 {
		b.r.Cells = append(b.r.Cells, &run.Cell{Name: "tenants", Workload: "tenants", Repeat: b.repeat,
			Notes: []string{"not run: the server serves fewer than three tenants (give --tenants t1,t2,t3)"}})
		fmt.Printf("%-22s #%d  not run: fewer than three tenants\n", "tenants", b.repeat)
		return nil
	}
	clients := make([]*fhir.Client, 3)
	patients := make([]string, 3)
	for i, name := range tenants[:3] {
		t := b.root.ForTenant(name)
		clients[i] = fhir.New(t.Primary, t.Reads(), t.Token, b.inFlight)
		made, err := b.stock.create(ctx, clients[i], "Patient", 1)
		if err != nil {
			return fmt.Errorf("tenant %s: %w", name, err)
		}
		patients[i] = made[0].id
	}
	for _, n := range []int{1, 3} {
		do := func(ctx context.Context, i int64) load.Result {
			k := int(i % int64(n))
			mark := b.stock.mark()
			resp, err := clients[k].Write(ctx, http.MethodPost, "/Observation", encode(build("Observation", patients[k], mark)), nil)
			return answer("create", "tenants", resp, err, http.StatusCreated, is("Observation", "", "", mark))
		}
		if _, err := b.knee(ctx, fmt.Sprintf("tenants-%d", n), "tenants", map[string]any{"tenants": n}, do); err != nil {
			return err
		}
	}
	leaks := 0
	for i := range clients {
		mark := b.stock.mark()
		resp, err := clients[i].Write(ctx, http.MethodPost, "/Observation", encode(build("Observation", patients[i], mark)), nil)
		if err != nil || resp.Status != http.StatusCreated {
			return fmt.Errorf("tenant %s: write: %v", tenants[i], err)
		}
		other := clients[(i+1)%len(clients)]
		n, err := dataset.Total(ctx, other, "/Observation?identifier="+url.QueryEscape(benchSystem+"|"+mark)+"&_summary=count")
		if err != nil {
			return err
		}
		leaks += n
	}
	c := &run.Cell{Name: "tenant-isolation", Workload: "tenants", Repeat: b.repeat, Metrics: map[string]float64{"leaks": float64(leaks)}}
	if leaks > 0 {
		c.Notes = append(c.Notes, fmt.Sprintf("%d resources showed in a tenant that did not write them", leaks))
	}
	if err := b.add(ctx, c); err != nil {
		return err
	}
	return nil
}
