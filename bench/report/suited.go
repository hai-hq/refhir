package main

import (
	"encoding/json"
	"fmt"
	"math"
	"os"
	"path/filepath"
	"slices"
	"sort"
	"strings"

	"github.com/hai-hq/refhir/bench/internal/run"
)

// The expected peak of each tier, in requests/s (bench/SUITE-D.md).
var tierPeak = map[string]float64{"small": 50, "medium": 500}

// runDirs maps a run's id to its folder, for the files a run keeps beside run.json.
var runDirs = map[string]string{}

func isSuiteD(r *run.Run) bool { return r.Arm != nil || r.Suite == "feed" }

func armOf(r *run.Run) string {
	if r.Arm == nil {
		return "database"
	}
	return r.Arm.Name
}

// baselineArm is the arm that a sub-suite compares the others with.
func baselineArm(r *run.Run) string {
	switch {
	case r.Suite == "feed":
		return "none"
	case slices.Contains([]string{"s3", "garage"}, armOf(r)):
		return "local"
	}
	return "database"
}

// tenantOf is the tenant a run sent its requests to, or "".
func tenantOf(r *run.Run) string {
	s, _ := r.Settings["tenant"].(string)
	return s
}

// sameBench reports whether two runs measured the same thing on the same machines.
func sameBench(a, b *run.Run) bool {
	return a.Suite == b.Suite && a.Tier == b.Tier && a.Setup == b.Setup && a.Server.Backend == b.Server.Backend && tenantOf(a) == tenantOf(b)
}

// baseline is the run of the baseline arm for r, or nil.
func baseline(runs []*run.Run, r *run.Run) *run.Run {
	want := baselineArm(r)
	if armOf(r) == want {
		return nil
	}
	for _, each := range runs {
		if armOf(each) == want && sameBench(each, r) {
			return each
		}
	}
	if want == "local" {
		for _, each := range runs {
			if armOf(each) == "database" && sameBench(each, r) {
				return each
			}
		}
	}
	return nil
}

func cellsOf(r *run.Run, name string) []*run.Cell {
	var out []*run.Cell
	for _, c := range r.Cells {
		if c.Name == name {
			out = append(out, c)
		}
	}
	return out
}

// metricOf is the median over the repeats of a cell's metric.
func metricOf(r *run.Run, cell, metric string) float64 {
	var v values
	for _, c := range cellsOf(r, cell) {
		if x, ok := c.Metrics[metric]; ok {
			v = append(v, x)
		}
	}
	return v.median()
}

// maxMetric is the largest value of a metric in any cell of the run.
func maxMetric(r *run.Run, metric string) float64 {
	out := math.NaN()
	for _, c := range r.Cells {
		if x, ok := c.Metrics[metric]; ok && (math.IsNaN(out) || x > out) {
			out = x
		}
	}
	return out
}

// opP99 is the median over the repeats of the p99 of one kind of request in a cell.
func opP99(r *run.Run, cell, op string) float64 {
	var v values
	for _, c := range cellsOf(r, cell) {
		if o := c.Ops[op]; o != nil && o.Latency != nil && o.Latency.Count() > 0 {
			v = append(v, o.Latency.Millis(99))
		}
	}
	return v.median()
}

func machineOf(r *run.Run, role string) *run.Machine {
	for i := range r.Machines {
		if r.Machines[i].Role == role {
			return &r.Machines[i]
		}
	}
	return nil
}

// hourly is the price of the machines under test, without the load generator.
func hourly(r *run.Run) float64 {
	total := 0.0
	for _, m := range r.Machines {
		if m.Role != "load" {
			total += m.PricePerHour
		}
	}
	return total
}

func ratio(a, b float64) float64 {
	if b == 0 || math.IsNaN(a) || math.IsNaN(b) {
		return math.NaN()
	}
	return a / b
}

// larger is the larger of two numbers, where NaN is no number.
func larger(a, b float64) float64 {
	if math.IsNaN(a) || b > a {
		return b
	}
	return a
}

func num(v float64, digits int) string {
	if math.IsNaN(v) {
		return "–"
	}
	return fmt.Sprintf("%.*f", digits, v)
}

func percent(v float64) string {
	if math.IsNaN(v) {
		return "–"
	}
	return fmt.Sprintf("%+.1f%%", 100*(v-1))
}

func label(r *run.Run) string {
	parts := []string{dash(r.Tier), dash(r.Setup), config(r)}
	if t := tenantOf(r); t != "" {
		parts = append(parts, "tenant "+t)
	}
	return strings.Join(parts, ", ")
}

func (r *report) suiteD(runs []*run.Run) {
	r.line("## Suite D: what each deployment size needs\n")
	var ran []*run.Run
	var skipped []*run.Run
	for _, each := range runs {
		if each.NotRun() {
			skipped = append(skipped, each)
		} else {
			ran = append(ran, each)
		}
	}
	if len(skipped) > 0 {
		r.line("### Arms that did not run\n")
		r.line("| Suite | Tier, setup, server | Arm | Reason |")
		r.line("| --- | --- | --- | --- |")
		for _, each := range skipped {
			r.line("| %s | %s | %s | %s |", each.Suite, label(each), armOf(each), each.Arm.Reason)
		}
		r.line("")
	}
	r.headroom(ran)
	r.compare(ran)
	r.parity(ran)
	r.rules(ran)
}

func (r *report) headroom(runs []*run.Run) {
	var rows []string
	for _, each := range runs {
		knee := metricOf(each, "saturation", "knee_per_s")
		peak, ok := tierPeak[each.Tier]
		if math.IsNaN(knee) || !ok {
			continue
		}
		rows = append(rows, fmt.Sprintf("| %s | %s | %s | %s | %s |", label(each), armOf(each), num(knee, 0), num(peak, 0), num(knee/peak, 2)))
	}
	if len(rows) == 0 {
		return
	}
	r.line("### Headroom of each tier\n")
	r.line("Headroom is the knee of `saturation` divided by the expected peak of the tier.\n")
	r.line("| Tier, setup, server | Arm | Knee/s | Expected peak/s | Headroom |")
	r.line("| --- | --- | --: | --: | --: |")
	for _, row := range rows {
		r.line("%s", row)
	}
	r.line("")
}

// keyRate is the number a cell is about: a knee, or a rate of correct answers.
func keyRate(c *run.Cell) (string, float64) {
	for _, name := range []string{"knee_per_s", "throughput_per_s", "commits_per_s", "resources_per_s"} {
		if v, ok := c.Metrics[name]; ok {
			return name, v
		}
	}
	return "", math.NaN()
}

func (r *report) compare(runs []*run.Run) {
	var rows []string
	for _, each := range runs {
		base := baseline(runs, each)
		if base == nil {
			continue
		}
		seen := map[string]bool{}
		for _, c := range each.Cells {
			if seen[c.Name] || len(cellsOf(base, c.Name)) == 0 {
				continue
			}
			seen[c.Name] = true
			p99 := groupOf(each, c.Name).of(percentile(99)).median()
			baseP99 := groupOf(base, c.Name).of(percentile(99)).median()
			metric, _ := keyRate(c)
			rate, baseRate := math.NaN(), math.NaN()
			if metric != "" {
				rate, baseRate = metricOf(each, c.Name, metric), metricOf(base, c.Name, metric)
			}
			rows = append(rows, fmt.Sprintf("| %s | %s | %s | %s | %s | %s | %s | %s | %s | %s |", label(each), armOf(each), armOf(base), c.Name,
				num(p99, 2), num(baseP99, 2), percent(ratio(p99, baseP99)), dash(strings.TrimSuffix(metric, "_per_s")), num(rate, 1), num(baseRate, 1)))
		}
	}
	if len(rows) == 0 {
		return
	}
	r.line("### Each option against plain ReFHIR\n")
	r.line("| Tier, setup, server | Arm | Against | Cell | p99 ms | Against p99 ms | p99 change | Rate | Rate/s | Against rate/s |")
	r.line("| --- | --- | --- | --- | --: | --: | --: | --- | --: | --: |")
	for _, row := range rows {
		r.line("%s", row)
	}
	r.line("")
}

func groupOf(r *run.Run, name string) group {
	return group{run: r, name: name, cells: cellsOf(r, name)}
}

// Parity is one line of the parity.json that rest writes.
type Parity struct {
	Count  int    `json:"count"`
	SHA256 string `json:"sha256"`
}

func readParity(r *run.Run) map[string]Parity {
	dir, ok := runDirs[r.ID]
	if !ok {
		return nil
	}
	data, err := os.ReadFile(filepath.Join(dir, "parity.json"))
	if err != nil {
		return nil
	}
	var out map[string]Parity
	if json.Unmarshal(data, &out) != nil {
		return nil
	}
	return out
}

// parityFailures counts the cases whose matches differ from the baseline's. It is NaN when either
// run has no parity.json.
func parityFailures(r, base *run.Run) float64 {
	mine, theirs := readParity(r), readParity(base)
	if mine == nil || theirs == nil {
		return math.NaN()
	}
	failures := 0
	for path, want := range theirs {
		if got, ok := mine[path]; !ok || got != want {
			failures++
		}
	}
	return float64(failures)
}

func (r *report) parity(runs []*run.Run) {
	var rows []string
	for _, each := range runs {
		base := baseline(runs, each)
		if base == nil || readParity(each) == nil {
			continue
		}
		rows = append(rows, fmt.Sprintf("| %s | %s | %d | %s |", label(each), armOf(each), len(readParity(each)), num(parityFailures(each, base), 0)))
	}
	if len(rows) == 0 {
		return
	}
	r.line("### Parity\n")
	r.line("A parity failure is a search whose matches differ from those of the database path. Both arms start from one prepared database.\n")
	r.line("| Tier, setup, server | Arm | Cases | Failures |")
	r.line("| --- | --- | --: | --: |")
	for _, row := range rows {
		r.line("%s", row)
	}
	r.line("")
}

// Rule is one decision rule of bench/SUITE-D.md and its result.
type Rule struct {
	SubSuite, Rule, Where, Measured, Target, Result string
}

const (
	pass   = "pass"
	fail   = "fail"
	noData = "no data"
)

func verdict(ok bool, values ...float64) string {
	for _, v := range values {
		if math.IsNaN(v) {
			return noData
		}
	}
	if ok {
		return pass
	}
	return fail
}

// all is the result of rules that must all pass.
func all(results ...string) string {
	out := pass
	for _, r := range results {
		switch r {
		case fail:
			return fail
		case noData:
			out = noData
		}
	}
	return out
}

func (r *report) rules(runs []*run.Run) {
	rules := Rules(runs)
	if len(rules) == 0 {
		return
	}
	r.line("### Decision rules\n")
	r.line("| Sub-suite | Rule | Where | Measured | Target | Result |")
	r.line("| --- | --- | --- | --- | --- | --- |")
	for _, rule := range rules {
		r.line("| %s | %s | %s | %s | %s | **%s** |", rule.SubSuite, rule.Rule, rule.Where, rule.Measured, rule.Target, rule.Result)
	}
	r.line("")
}

// Rules evaluates every decision rule that the runs have data for.
func Rules(runs []*run.Run) []Rule {
	var out []Rule
	out = append(out, d0(runs)...)
	out = append(out, d1(runs)...)
	out = append(out, d2(runs)...)
	out = append(out, d4(runs)...)
	out = append(out, d5(runs)...)
	return out
}

// atPeak is the mixed cell of a run at the tier's expected peak, or "".
func atPeak(r *run.Run) string {
	peak := tierPeak[r.Tier]
	for _, c := range r.Cells {
		if c.Workload == "mixed" && fmt.Sprint(c.Params["rate"]) == fmt.Sprint(peak) {
			return c.Name
		}
	}
	return ""
}

func cpuShare(r *run.Run, cell, role string) float64 {
	m := machineOf(r, role)
	if m == nil || m.Cores == 0 {
		return math.NaN()
	}
	return metricOf(r, cell, role+"_cpu_cores") / float64(m.Cores)
}

func d0(runs []*run.Run) []Rule {
	var out []Rule
	type held struct {
		run *run.Run
		ok  bool
	}
	byTier := map[string][]held{}
	for _, each := range runs {
		if each.Suite != "rest" || armOf(each) != "database" || each.Tier == "" {
			continue
		}
		if cell := atPeak(each); cell != "" {
			read, search := opP99(each, cell, "read"), opP99(each, cell, "search")
			write := larger(opP99(each, cell, "create"), opP99(each, cell, "update"))
			errors := metricOf(each, cell, "error_share")
			server, database := cpuShare(each, cell, "server"), cpuShare(each, cell, "database")
			if math.IsNaN(database) {
				database = 0
			}
			result := verdict(read <= 50 && search <= 500 && write <= 200 && errors <= 0.01 && server < 0.7 && database < 0.7, read, search, write, server)
			out = append(out, Rule{"D-0", "Holds every target at the expected peak", label(each),
				fmt.Sprintf("read p99 %s ms, search p99 %s ms, write p99 %s ms, server CPU %s%%, database CPU %s%%", num(read, 1), num(search, 1), num(write, 1), num(100*server, 0), num(100*database, 0)),
				"read ≤ 50 ms, search ≤ 500 ms, write ≤ 200 ms, each process < 70% CPU", result})
			byTier[each.Tier] = append(byTier[each.Tier], held{each, result == pass})
			if server >= 0.7 {
				out = append(out, Rule{"D-0", "Add a replica", label(each), fmt.Sprintf("server CPU %s%% at the peak", num(100*server, 0)), "one process ≥ 70% CPU", "recommend a replica"})
			}
		}
		if one, three := metricOf(each, "tenants-1", "knee_per_s"), metricOf(each, "tenants-3", "knee_per_s"); !math.IsNaN(one) || !math.IsNaN(three) {
			out = append(out, Rule{"D-0", "Recommend tenants for write capacity", label(each),
				fmt.Sprintf("write knee %s/s with one tenant, %s/s with three (%s×)", num(one, 0), num(three, 0), num(ratio(three, one), 2)), "three tenants ≥ 2× one", verdict(three >= 2*one, one, three)})
		}
	}
	tiers := make([]string, 0, len(byTier))
	for tier := range byTier {
		tiers = append(tiers, tier)
	}
	sort.Strings(tiers)
	for _, tier := range tiers {
		list := byTier[tier]
		slices.SortFunc(list, func(a, b held) int { return int(math.Copysign(1, hourly(a.run)-hourly(b.run))) })
		i := slices.IndexFunc(list, func(h held) bool { return h.ok })
		if i >= 0 {
			out = append(out, Rule{"D-0", "Recommended setup", tier, fmt.Sprintf("%s at $%.2f each hour", label(list[i].run), hourly(list[i].run)), "the cheapest setup that holds every target", pass})
			continue
		}
		need := math.NaN()
		for _, h := range list {
			if m := machineOf(h.run, "server"); m != nil {
				knee := metricOf(h.run, "saturation", "knee_per_s")
				need = larger(need, float64(m.Cores)*tierPeak[tier]/knee/0.7)
			}
		}
		out = append(out, Rule{"D-0", "Recommended setup", tier, fmt.Sprintf("no setup holds every target; the tier needs about %s vCPU, from the knee", num(need, 0)), "the cheapest setup that holds every target", fail})
	}
	return out
}

// diskOf is the largest size of a folder that the monitor saw, by its name.
func diskOf(r *run.Run, name string) float64 {
	out := math.NaN()
	for _, role := range []string{"server", "database"} {
		out = larger(out, maxMetric(r, role+"_disk_"+name+"_max_bytes"))
	}
	return out
}

func databaseBytes(r *run.Run) float64 {
	if v := diskOf(r, "database"); !math.IsNaN(v) {
		return v
	}
	if v := diskOf(r, "postgres"); !math.IsNaN(v) {
		return v
	}
	return diskOf(r, "run")
}

func d1(runs []*run.Run) []Rule {
	var out []Rule
	for _, each := range runs {
		base := baseline(runs, each)
		if each.Suite != "rest" || base == nil {
			continue
		}
		writeRise := ratio(opP99(each, "search-writes", "write"), opP99(base, "search-writes", "write"))
		switch armOf(each) {
		case "text-rows":
			if each.Tier != "medium" {
				continue
			}
			var kinds []string
			worst, missing := math.NaN(), false
			for _, kind := range []string{"text", "content", "contains"} {
				p := opP99(each, "search-d", kind)
				kinds = append(kinds, fmt.Sprintf("%s %s ms", kind, num(p, 1)))
				worst, missing = larger(worst, p), missing || math.IsNaN(p)
			}
			if missing {
				worst = math.NaN()
			}
			growth := ratio(databaseBytes(each), databaseBytes(base))
			results := []string{verdict(worst <= 500, worst), noData, verdict(growth <= 1.3, growth), verdict(writeRise <= 1.1, writeRise)}
			out = append(out,
				Rule{"D-1", "Text rows: text searches meet their target", label(each), strings.Join(kinds, ", "), "p99 ≤ 500 ms", results[0]},
				Rule{"D-1", "Text rows: live queries on text pass", label(each), "the harness has no live query on _text or :contains yet", "sustained, no wrong views", results[1]},
				Rule{"D-1", "Text rows: index growth", label(each), "database size " + percent(growth), "≤ +30%", results[2]},
				Rule{"D-1", "Text rows: write p99", label(each), percent(writeRise), "≤ +10%", results[3]},
				Rule{"D-1", "Text rows on by default", label(each), "all of the above", "all pass at the medium tier", all(results...)})
		case "tantivy":
			parity := parityFailures(each, base)
			wrong := maxMetric(each, "wrong_cases")
			if dropped := maxMetric(each, "check_failures"); !math.IsNaN(dropped) {
				wrong += dropped
			}
			knee := ratio(metricOf(each, "search-knee", "knee_per_s"), metricOf(base, "search-knee", "knee_per_s"))
			worstKind, worstName := math.NaN(), ""
			if cells := cellsOf(each, "search-d"); len(cells) > 0 {
				for op := range cells[0].Ops {
					if v := ratio(opP99(each, "search-d", op), opP99(base, "search-d", op)); v > worstKind || math.IsNaN(worstKind) && !math.IsNaN(v) {
						worstKind, worstName = v, op
					}
				}
			}
			lag, fallback := metricOf(each, "search-writes", "index_lag_p99_ms"), metricOf(each, "search-writes", "fallback_share")
			index, database := diskOf(each, "search"), databaseBytes(each)
			free := math.NaN()
			if m := machineOf(each, "server"); m != nil && m.MemoryBytes > 0 {
				free = 1 - maxMetric(each, "server_rss_max_bytes")/float64(m.MemoryBytes)
			}
			results := []string{
				verdict(parity == 0 && wrong == 0, parity, wrong),
				verdict(knee >= 1.25 && worstKind <= 1.1, knee, worstKind),
				verdict(lag <= 2000 && fallback < 0.01, lag, fallback),
				verdict(writeRise <= 1.05, writeRise),
				verdict(index <= database/2 && free >= 0.25, index, database, free),
			}
			out = append(out,
				Rule{"D-1", "Tantivy: parity", label(each), fmt.Sprintf("%s parity failures, %s dropped or wrong", num(parity, 0), num(wrong, 0)), "0 and 0", results[0]},
				Rule{"D-1", "Tantivy: search knee", label(each), fmt.Sprintf("knee %s× the database path; worst kind %s %s", num(knee, 2), dash(worstName), percent(worstKind)), "≥ 1.25×, no kind > +10%", results[1]},
				Rule{"D-1", "Tantivy: index lag and fallbacks", label(each), fmt.Sprintf("lag p99 %s ms, fallbacks %s%%", num(lag, 0), num(100*fallback, 2)), "≤ 2,000 ms, < 1%", results[2]},
				Rule{"D-1", "Tantivy: write p99", label(each), percent(writeRise), "≤ +5%", results[3]},
				Rule{"D-1", "Tantivy: index size and memory", label(each), fmt.Sprintf("index %s MB, database %s MB, memory free %s%%", num(index/1e6, 0), num(database/1e6, 0), num(100*free, 0)), "index ≤ half the database, ≥ 25% memory free", results[4]},
				Rule{"D-1", "Tantivy as the default search path", label(each), "all of the above", "all pass at both tiers", all(results...)})
		}
	}
	return out
}

func freshnessP95(r *run.Run) float64 {
	var v values
	for _, c := range r.Cells {
		if o := c.Ops["view_from_ack"]; o != nil && o.Latency != nil && o.Latency.Count() > 0 {
			v = append(v, o.Latency.Millis(95))
		}
	}
	return v.median()
}

func d2(runs []*run.Run) []Rule {
	var out []Rule
	for _, each := range runs {
		base := baseline(runs, each)
		if each.Suite != "sync" || armOf(each) != "commit-stream" || base == nil {
			continue
		}
		wrong := 0.0
		for _, c := range each.Cells {
			wrong += c.Metrics["wrong_views"] + c.Metrics["missed_removals"]
		}
		fresh := ratio(freshnessP95(each), freshnessP95(base))
		results := []string{verdict(wrong == 0), verdict(fresh <= 0.5, fresh), noData}
		out = append(out,
			Rule{"D-2", "Commit stream: correct views", label(each), fmt.Sprintf("%s wrong views and missed removals", num(wrong, 0)), "0", results[0]},
			Rule{"D-2", "Commit stream: freshness p95", label(each), fmt.Sprintf("%s ms against %s ms", num(freshnessP95(each), 1), num(freshnessP95(base), 1)), "at most half", results[1]},
			Rule{"D-2", "Commit stream: CPU of the stream", label(each), "the harness does not split the primary's CPU by task", "< 5% of the primary", results[2]},
			Rule{"D-2", "Commit stream on by default", label(each), "all of the above", "all pass", all(results...)})
	}
	return out
}

// feedCell finds the cell of a feed run at a rate and size.
func feedCell(r *run.Run, rate float64, size int, failure bool) string {
	for _, c := range r.Cells {
		if fmt.Sprint(c.Params["resources_per_s"]) == fmt.Sprint(rate) && fmt.Sprint(c.Params["entries"]) == fmt.Sprint(size) && c.Params["failure"] == failure {
			return c.Name
		}
	}
	return ""
}

func d4(runs []*run.Run) []Rule {
	var out []Rule
	for _, each := range runs {
		base := baseline(runs, each)
		if each.Suite != "feed" || base == nil {
			continue
		}
		rise, lag := math.NaN(), math.NaN()
		for _, size := range []int{1, 10, 100} {
			mine, theirs := feedCell(each, 1000, size, false), feedCell(base, 1000, size, false)
			if mine == "" || theirs == "" {
				continue
			}
			rise = larger(rise, ratio(metricOf(each, mine, "commit_p99_ms"), metricOf(base, theirs, "commit_p99_ms")))
			lag = larger(lag, metricOf(each, mine, "lag_p99_ms"))
		}
		lost, early := math.NaN(), 0.0
		for _, c := range each.Cells {
			early += c.Metrics["early_duplicates"]
			if c.Params["failure"] == true {
				lost = larger(lost, 0) + c.Metrics["lost"]
			}
		}
		results := []string{verdict(rise <= 1.05, rise), verdict(lag <= 1000, lag), verdict(lost == 0, lost), verdict(early == 0)}
		out = append(out,
			Rule{"D-4", "Commit p99 at 1,000 resources/s", label(each) + ", " + armOf(each), percent(rise), "≤ +5%", results[0]},
			Rule{"D-4", "Lag p99 at 1,000 resources/s", label(each) + ", " + armOf(each), num(lag, 0) + " ms", "≤ 1,000 ms", results[1]},
			Rule{"D-4", "No change lost after the restart", label(each) + ", " + armOf(each), num(lost, 0) + " lost", "0", results[2]},
			Rule{"D-4", "Duplicates only after the restart", label(each) + ", " + armOf(each), num(early, 0) + " before any failure", "0", results[3]},
			Rule{"D-4", "Turn on " + armOf(each), label(each), "all of the above", "all pass", all(results...)})
	}
	return out
}

func d5(runs []*run.Run) []Rule {
	var out []Rule
	for _, each := range runs {
		if each.Suite != "rest" {
			continue
		}
		arm := armOf(each)
		if failures := maxMetric(each, "failures"); len(cellsOf(each, "objects-compat")) > 0 {
			out = append(out, Rule{"D-5", "Binary operations keep the bytes", label(each) + ", " + arm, num(failures, 0) + " failed checks", "0", verdict(failures == 0, failures)})
		}
		base := baseline(runs, each)
		if arm != "s3" || base == nil {
			continue
		}
		gate := math.NaN()
		mine, theirs := math.NaN(), math.NaN()
		for _, c := range each.Cells {
			if c.Workload == "binary" && fmt.Sprint(c.Params["mib"]) == "1" && len(cellsOf(base, c.Name)) > 0 {
				mine, theirs = opP99(each, c.Name, "read"), opP99(base, c.Name, "read")
				gate = mine - theirs
				break
			}
		}
		out = append(out, Rule{"D-5", "Binary gate: read p99 of 1 MiB", label(each), fmt.Sprintf("%s ms against %s ms inline", num(mine, 1), num(theirs, 1)), "≤ inline p99 + 20 ms", verdict(gate <= 20, gate)})
		if mb := metricOf(each, "export", "megabytes"); !math.IsNaN(mb) {
			out = append(out, Rule{"D-5", "Turn on object storage for export", label(each), fmt.Sprintf("the export is %s MB", num(mb, 0)), "larger than half the free disk, or several processes serve files", "the operator decides from the free disk"})
		}
	}
	return out
}
