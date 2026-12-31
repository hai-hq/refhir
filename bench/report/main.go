// report turns result folders into Markdown tables and SVG charts.
//
//	go run ./report --out report-out results/2027-01-10-rest-abc1234 results/2027-01-10-sync-abc1234
//
// It refuses a run that broke a shared rule: a local run, too few repeats, a database that is not
// durable, a machine without a price. --draft writes such a run anyway, with the reasons at the top
// of the page. --prices infra/prices.tsv fills the prices a run did not record, and the page says so.
package main

import (
	"flag"
	"fmt"
	"math"
	"os"
	"path/filepath"
	"slices"
	"strings"

	"github.com/hai-hq/refhir/bench/internal/chart"
	"github.com/hai-hq/refhir/bench/internal/run"
)

func main() {
	out := flag.String("out", "report-out", "folder for report.md and its charts")
	draft := flag.Bool("draft", false, "also accept runs that must not be published, and mark the page as a draft")
	table := flag.String("prices", "", "price table for the machines a run has no price for, such as infra/prices.tsv")
	flag.Parse()
	if err := write(*out, *draft, *table, flag.Args()); err != nil {
		fmt.Fprintln(os.Stderr, "report:", err)
		os.Exit(1)
	}
}

type report struct {
	strings.Builder
	charts map[string]string
}

func (r *report) line(format string, args ...any) { fmt.Fprintf(r, format+"\n", args...) }

func (r *report) chart(name, alt, svg string) {
	if svg == "" {
		return
	}
	r.charts[name+".svg"] = svg
	r.line("\n![%s](%s.svg)\n", alt, name)
}

func write(out string, draft bool, table string, folders []string) error {
	if len(folders) == 0 {
		return fmt.Errorf("name at least one result folder")
	}
	var added map[[2]string]price
	if table != "" {
		var err error
		if added, err = prices(table); err != nil {
			return err
		}
	}
	var runs []*run.Run
	var reasons []string
	for _, folder := range folders {
		r, err := run.Load(folder)
		if err != nil {
			return err
		}
		addPrices(r, added)
		runDirs[r.ID] = folder
		// The rules are checked again here, from the data: the list in the file is for the reader.
		for _, problem := range r.Check() {
			reasons = append(reasons, r.ID+": "+problem)
		}
		// A cell on a server that stopped is not a result, even in a draft.
		r.Cells = r.Measured()
		runs = append(runs, r)
	}
	if len(reasons) > 0 && !draft {
		return fmt.Errorf("these runs must not be published:\n  %s\n(--draft writes the page anyway, marked as a draft)", strings.Join(reasons, "\n  "))
	}
	page := build(runs, reasons)
	if err := os.MkdirAll(out, 0o755); err != nil {
		return err
	}
	for name, svg := range page.charts {
		if err := os.WriteFile(filepath.Join(out, name), []byte(svg), 0o644); err != nil {
			return err
		}
	}
	path := filepath.Join(out, "report.md")
	if err := os.WriteFile(path, []byte(page.String()), 0o644); err != nil {
		return err
	}
	fmt.Println("wrote", path)
	return nil
}

func build(runs []*run.Run, reasons []string) *report {
	r := &report{charts: map[string]string{}}
	r.line("# ReFHIR benchmark report\n")
	if len(reasons) > 0 {
		r.line("> **Draft. Do not publish these numbers.**\n>")
		for _, reason := range reasons {
			r.line("> - %s", reason)
		}
		r.line("")
	}
	r.line("Each number is the median of the repeats, with the range of the repeats in brackets.\n")
	r.setup(runs)
	by := map[string][]*run.Run{}
	var suiteD []*run.Run
	for _, each := range runs {
		if isSuiteD(each) {
			suiteD = append(suiteD, each)
			continue
		}
		by[each.Suite] = append(by[each.Suite], each)
	}
	if rest := by["rest"]; len(rest) > 0 {
		r.rest(rest)
	}
	if sync := by["sync"]; len(sync) > 0 {
		r.sync(sync)
	}
	if agents := by["agents"]; len(agents) > 0 {
		r.agents(agents)
	}
	if replay := by["replay"]; len(replay) > 0 {
		r.replay(replay)
	}
	if len(suiteD) > 0 {
		r.suiteD(suiteD)
	}
	return r
}

// config names the server a run measured.
func config(r *run.Run) string {
	name := map[string]string{"sqlite": "SQLite", "postgres": "Postgres", "postgres-replicas": "Postgres, 2 replicas"}[r.Server.Backend]
	if name == "" {
		name = r.Server.Backend
	}
	if r.Server.Variant != "" {
		name += ", " + r.Server.Variant
	}
	return name
}

func (r *report) setup(runs []*run.Run) {
	r.line("## Runs\n")
	r.line("| Run | Server | ReFHIR | Harness | Data set | Database settings |")
	r.line("| --- | --- | --- | --- | --- | --- |")
	short := func(commit string) string { return commit[:min(7, len(commit))] }
	for _, each := range runs {
		data := "–"
		if d := each.Dataset; d != nil {
			total := 0
			for _, n := range d.Resources {
				total += n
			}
			data = fmt.Sprintf("%s: %s resources, Synthea %s, seed %d", d.Scale, thousands(float64(total)), d.Synthea, d.Seed)
		}
		durable := fmt.Sprintf("journal_mode=%s, synchronous=%s", each.Database.JournalMode, each.Database.Synchronous)
		if each.Database.Kind == "postgres" {
			durable = fmt.Sprintf("Postgres %s, fsync=%s, synchronous_commit=%s", each.Database.Version, each.Database.Postgres["fsync"], each.Database.Postgres["synchronous_commit"])
		}
		r.line("| `%s` | %s | %s (`%s`) | `%s` | %s | %s |", each.ID, config(each), each.Server.Version, short(each.Server.Commit), short(each.Harness.Commit), data, durable)
	}
	r.line("\n| Run | Machine | Type | Cores | Memory | Disk | Zone | Clock offset, start and end |")
	r.line("| --- | --- | --- | --: | --: | --- | --- | --- |")
	offset := func(v *float64) string {
		if v == nil {
			return "unknown"
		}
		return fmt.Sprintf("%.3f ms", *v*1000)
	}
	for _, each := range runs {
		for _, m := range each.Machines {
			r.line("| `%s` | %s | %s | %d | %.0f GB | %s | %s | %s, %s |", each.ID, m.Role, dash(m.Type), m.Cores, float64(m.MemoryBytes)/(1<<30), dash(m.Disk), dash(strings.TrimSpace(m.Region+" "+m.Zone)), offset(m.ClockStart), offset(m.ClockEnd))
		}
	}
	r.line("")
}

func dash(s string) string {
	if s == "" {
		return "–"
	}
	return s
}

func thousands(v float64) string {
	s := fmt.Sprintf("%.0f", v)
	for i := len(s) - 3; i > 0; i -= 3 {
		s = s[:i] + "," + s[i:]
	}
	return s
}

// values is one number from each repeat.
type values []float64

func (v values) clean() values {
	return slices.DeleteFunc(slices.Clone(v), math.IsNaN)
}

func (v values) median() float64 {
	s := v.clean()
	if len(s) == 0 {
		return math.NaN()
	}
	slices.Sort(s)
	if n := len(s); n%2 == 0 {
		return (s[n/2-1] + s[n/2]) / 2
	}
	return s[len(s)/2]
}

func (v values) point(x float64) chart.Point {
	s := v.clean()
	if len(s) == 0 {
		return chart.Point{X: x, Y: math.NaN()}
	}
	return chart.Point{X: x, Y: v.median(), Low: slices.Min(s), High: slices.Max(s)}
}

// text is "median [low–high]", or the value alone when there is one repeat.
func (v values) text(digits int) string {
	s := v.clean()
	if len(s) == 0 {
		return "–"
	}
	number := func(x float64) string {
		if digits == 0 {
			return thousands(x)
		}
		return fmt.Sprintf("%.*f", digits, x)
	}
	if len(s) == 1 {
		return number(s[0])
	}
	return fmt.Sprintf("%s [%s–%s]", number(v.median()), number(slices.Min(s)), number(slices.Max(s)))
}

// group is the repeats of one cell of one run.
type group struct {
	run   *run.Run
	name  string
	cells []*run.Cell
}

func groups(runs []*run.Run, workloads ...string) []group {
	var out []group
	for _, each := range runs {
		at := map[string]int{}
		for _, c := range each.Cells {
			if !slices.Contains(workloads, c.Workload) {
				continue
			}
			i, ok := at[c.Name]
			if !ok {
				i = len(out)
				at[c.Name] = i
				out = append(out, group{run: each, name: c.Name})
			}
			out[i].cells = append(out[i].cells, c)
		}
	}
	return out
}

// of is one number from each repeat of the group.
func (g group) of(get func(*run.Cell) float64) values {
	var out values
	for _, c := range g.cells {
		out = append(out, get(c))
	}
	return out
}

func (g group) metric(name string) values {
	return g.of(func(c *run.Cell) float64 {
		if v, ok := c.Metrics[name]; ok {
			return v
		}
		return math.NaN()
	})
}
