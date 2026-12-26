package main

import (
	"fmt"
	"math"
	"slices"
	"strings"

	"github.com/hai-hq/refhir/bench/internal/chart"
	"github.com/hai-hq/refhir/bench/internal/load"
	"github.com/hai-hq/refhir/bench/internal/run"
)

// percentile is a latency percentile over every kind of request in a cell.
func percentile(p float64) func(*run.Cell) float64 {
	return func(c *run.Cell) float64 {
		_, _, _, all := load.Totals(c.Ops)
		if all.Count() == 0 {
			return math.NaN()
		}
		return all.Millis(p)
	}
}

// perMillion is what a million correct requests cost on the run's server and database machines.
func perMillion(g group) values {
	hour := 0.0
	for _, m := range g.run.Machines {
		if m.Role != "load" {
			hour += m.PricePerHour
		}
	}
	return g.of(func(c *run.Cell) float64 {
		rate := c.Metrics["throughput_per_s"]
		if hour == 0 || rate == 0 {
			return math.NaN()
		}
		return hour / (rate * 3600) * 1e6
	})
}

func (r *report) rest(runs []*run.Run) {
	r.line("## Suite A: a standard FHIR workload\n")
	loaded := groups(runs, "search", "complex", "everything", "crud", "transactions", "mixed", "features")
	if len(loaded) > 0 {
		r.line("Latency runs from the planned send time. *Asked* is the arrival rate, and *right* is how many correct answers came back inside the window. A cost needs the price of the machines.\n")
		r.line("| Server | Cell | Asked/s | Right/s | p50 ms | p95 ms | p99 ms | p99.9 ms | Errors %% | Server cores | Database cores | Server memory MB | $ per million |")
		r.line("| --- | --- | --: | --: | --: | --: | --: | --: | --: | --: | --: | --: | --: |")
		scale := func(v values, by float64) values {
			for i := range v {
				v[i] *= by
			}
			return v
		}
		for _, g := range loaded {
			r.line("| %s | %s | %v | %s | %s | %s | %s | %s | %s | %s | %s | %s | %s |", config(g.run), g.name, g.cells[0].Params["rate"],
				g.metric("throughput_per_s").text(1), g.of(percentile(50)).text(2), g.of(percentile(95)).text(2), g.of(percentile(99)).text(2), g.of(percentile(99.9)).text(2),
				scale(g.metric("error_share"), 100).text(2), g.metric("server_cpu_cores").text(2), g.metric("database_cpu_cores").text(2), scale(g.metric("server_rss_max_bytes"), 1e-6).text(0), perMillion(g).text(2))
		}
		r.line("\nThe cost uses the on-demand Linux price of these machines:\n")
		for _, each := range runs {
			for _, m := range each.Machines {
				if m.Role != "load" {
					r.line("- `%s`, %s, %s in %s: %s", each.ID, m.Role, dash(m.Type), dash(m.Region), priceNote(m))
				}
			}
		}
		r.line("")
		r.cellChart(loaded)
		r.line("### Each kind of request\n")
		r.line("| Server | Cell | Request | Answers in each repeat | p50 ms | p95 ms | p99 ms | p99.9 ms | Errors | Shed (503) | Wrong content |")
		r.line("| --- | --- | --- | --: | --: | --: | --: | --: | --: | --: | --: |")
		for _, g := range loaded {
			var ops []string
			for _, c := range g.cells {
				for name := range c.Ops {
					if !slices.Contains(ops, name) {
						ops = append(ops, name)
					}
				}
			}
			slices.Sort(ops)
			for _, name := range ops {
				at := func(p float64) string {
					return g.of(func(c *run.Cell) float64 {
						if o := c.Ops[name]; o != nil && o.Latency.Count() > 0 {
							return o.Latency.Millis(p)
						}
						return math.NaN()
					}).text(2)
				}
				sum := func(get func(*run.Op) int64) (n int64) {
					for _, c := range g.cells {
						if o := c.Ops[name]; o != nil {
							n += get(o)
						}
					}
					return n
				}
				r.line("| %s | %s | %s | %d | %s | %s | %s | %s | %d | %d | %d |", config(g.run), g.name, name, sum(func(o *run.Op) int64 { return o.Count })/int64(len(g.cells)),
					at(50), at(95), at(99), at(99.9), sum(func(o *run.Op) int64 { return o.Errors }), sum(func(o *run.Op) int64 { return o.Shed }), sum(func(o *run.Op) int64 { return o.Wrong }))
			}
		}
		r.line("")
	}
	r.saturation(runs)
	if g := groups(runs, "ingest"); len(g) > 0 {
		r.line("### Ingest\n\nSynthea transaction Bundles, each connection sending the next one when the last is stored.\n")
		r.line("| Server | Connections | Resources/s | Total s | Database after MB | Refused Bundles |")
		r.line("| --- | --: | --: | --: | --: | --: |")
		for _, each := range g {
			size := each.metric("database_bytes_after")
			for i := range size {
				size[i] /= 1e6
			}
			refused := int64(0)
			for _, c := range each.cells {
				refused += c.Ops["bundle"].Errors
			}
			r.line("| %s | %v | %s | %s | %s | %d |", config(each.run), each.cells[0].Params["threads"], each.metric("resources_per_s").text(0), each.metric("total_s").text(1), size.text(0), refused)
		}
		r.line("")
		r.chart("ingest", "Resources stored each second by the number of connections", chart.Line{
			Title: "Ingest: resources/s by connections", XLabel: "connections", YLabel: "resources/s",
			Series: r.lines(g, "threads", func(g group) values { return g.metric("resources_per_s") }),
		}.SVG())
	}
	if g := groups(runs, "export"); len(g) > 0 {
		r.line("### Bulk export\n")
		r.line("| Server | Resources | MB | Total s | Resources/s | MB/s |\n| --- | --: | --: | --: | --: | --: |")
		for _, each := range g {
			r.line("| %s | %s | %s | %s | %s | %s |", config(each.run), each.metric("resources").text(0), each.metric("megabytes").text(1), each.metric("total_s").text(2), each.metric("resources_per_s").text(0), each.metric("megabytes_per_s").text(1))
		}
		r.line("")
	}
	if g := groups(runs, "coldstart"); len(g) > 0 {
		what := map[string]string{"start-empty": "Empty database", "start-prepared": "Prepared database", "start-image": "Docker image, empty database"}
		r.line("### Start to `/readyz`\n")
		r.line("| Server | Start | FHIR packages | Seconds |\n| --- | --- | --- | --: |")
		for _, each := range g {
			r.line("| %s | %s | %v | %s |", config(each.run), what[each.name], each.cells[0].Params["packages"], each.metric("ready_s").text(2))
		}
		r.line("")
	}
}

// slots gives each server its color, by the order the servers first appear in the report.
func (r *report) slots(gs []group) []string {
	var names []string
	for _, g := range gs {
		if name := config(g.run); !slices.Contains(names, name) {
			names = append(names, name)
		}
	}
	return names
}

func (r *report) lines(gs []group, param string, get func(group) values) []chart.Series {
	names := r.slots(gs)
	out := make([]chart.Series, len(names))
	for i, name := range names {
		out[i] = chart.Series{Name: name, Slot: i}
		for _, g := range gs {
			if config(g.run) == name {
				out[i].Points = append(out[i].Points, get(g).point(number(g.cells[0].Params[param])))
			}
		}
	}
	return out
}

func number(v any) float64 {
	switch n := v.(type) {
	case float64:
		return n
	case int:
		return float64(n)
	}
	return math.NaN()
}

func (r *report) cellChart(gs []group) {
	names := r.slots(gs)
	if len(names) > 8 {
		return // more servers than colors: the table has them
	}
	var labels []string
	for _, g := range gs {
		if !slices.Contains(labels, g.name) {
			labels = append(labels, g.name)
		}
	}
	series := make([]chart.Series, len(names))
	for i, name := range names {
		series[i] = chart.Series{Name: name, Slot: i}
		for _, label := range labels {
			point := chart.Point{Y: math.NaN()}
			for _, g := range gs {
				if g.name == label && config(g.run) == name {
					point = g.of(percentile(99)).point(0)
				}
			}
			series[i].Points = append(series[i].Points, point)
		}
	}
	r.chart("rest-p99", "p99 latency of each cell", chart.Bars{Title: "p99 latency by workload", XLabel: "p99 latency, ms (the line shows the range of the repeats)", Labels: labels, Series: series}.SVG())
}

func (r *report) saturation(runs []*run.Run) {
	var knees, steps []group
	for _, g := range groups(runs, "saturation") {
		if g.name == "saturation" {
			knees = append(knees, g)
			continue
		}
		// The steps of every repeat, gathered by rate.
		at := map[float64]int{}
		for _, c := range g.cells {
			rate := number(c.Params["rate"])
			i, ok := at[rate]
			if !ok {
				i = len(steps)
				at[rate] = i
				steps = append(steps, group{run: g.run, name: g.name})
			}
			steps[i].cells = append(steps[i].cells, c)
		}
	}
	if len(knees) == 0 {
		return
	}
	limit := number(knees[0].run.Settings["p99_limit_ms"])
	r.line("### Saturation\n\nThe mixed workload at a rising rate. The knee is the highest rate with a p99 of at most %.0f ms and at most %.1f%% errors.\n", limit, 100*number(knees[0].run.Settings["error_limit"]))
	r.line("| Server | Knee, requests/s | Notes |\n| --- | --: | --- |")
	for _, g := range knees {
		var notes []string
		for _, c := range g.cells {
			for _, note := range c.Notes {
				if !slices.Contains(notes, note) {
					notes = append(notes, note)
				}
			}
		}
		r.line("| %s | %s | %s |", config(g.run), g.metric("knee_per_s").text(0), strings.Join(notes, "; "))
	}
	r.line("")
	r.chart("saturation", "p99 latency as the arrival rate rises", chart.Line{
		Title: "Saturation: p99 latency by arrival rate", XLabel: "requests/s asked", YLabel: "p99 latency, ms", Log: true,
		Limit:  &chart.Limit{Name: fmt.Sprintf("limit, %.0f ms", limit), Y: limit},
		Series: r.lines(steps, "rate", func(g group) values { return g.of(percentile(99)) }),
	}.SVG())
}
