package main

import (
	"fmt"
	"math"
	"slices"
	"strings"

	"github.com/hai-hq/refhir/bench/internal/chart"
	"github.com/hai-hq/refhir/bench/internal/run"
)

// armOrder gives every arm its place in the tables and its color in the charts.
var armOrder = []string{"live", "sub-ws", "sub-hook", "sub-naive", "poll-1s", "poll-5s", "poll-30s"}

func param(g group, name string) string {
	s, _ := g.cells[0].Params[name].(string)
	return s
}

func opAt(name string, p float64) func(*run.Cell) float64 {
	return func(c *run.Cell) float64 {
		if o := c.Ops[name]; o != nil && o.Latency.Count() > 0 {
			return o.Latency.Millis(p)
		}
		return math.NaN()
	}
}

func times(v values, by float64) values {
	for i := range v {
		v[i] *= by
	}
	return v
}

func (r *report) sync(runs []*run.Run) {
	r.line("## Suite B: how fresh and how correct a client's view is\n")
	var cells []group
	for _, g := range groups(runs, "sync") {
		if !strings.HasSuffix(g.name, "-step") {
			cells = append(cells, g)
		}
	}
	slices.SortStableFunc(cells, func(a, b group) int {
		return slices.Index(armOrder, param(a, "arm")) - slices.Index(armOrder, param(b, "arm"))
	})
	in := func(scenario string) (out []group) {
		for _, g := range cells {
			if param(g, "scenario") == scenario {
				out = append(out, g)
			}
		}
		return out
	}
	r.line("A commit happens between the moment the write is sent and the moment its answer comes. So the time from the *answer* to the correct view is a lower bound of the true latency, and the time from the *send* is an upper bound. *Stale* is the share of the time in which a view was not the true result. A *wrong* view is one that was the result of no commit at all. A *missed removal* is a record that had left the result and was still shown when the run ended.\n")

	if g := in("1"); len(g) > 0 {
		r.line("### Worklist correctness\n")
		r.line("| Server | Client | Views | Wrong views | Missed removals | Stale %% | p50 ms | p95 ms | p99 ms | p95 from the send, ms | Pushes per change |\n| --- | --- | --: | --: | --: | --: | --: | --: | --: | --: | --: |")
		for _, g := range g {
			r.line("| %s | %s | %s | %s | %s | %s | %s | %s | %s | %s | %s |", config(g.run), param(g, "arm"), g.metric("views").text(0), g.metric("wrong_views").text(0), g.metric("missed_removals").text(0), times(g.metric("stale_share"), 100).text(1),
				g.of(opAt("view_from_ack", 50)).text(1), g.of(opAt("view_from_ack", 95)).text(1), g.of(opAt("view_from_ack", 99)).text(1), g.of(opAt("view_from_send", 95)).text(1), g.metric("pushes_per_change").text(2))
		}
		r.line("")
	}

	sustained := in("11")
	for _, grid := range []struct{ scenario, title, size, extra string }{
		{"2", "Freshness under load", "clients", ""}, {"3", "Fan-out: every client watches one query", "clients", ""}, {"4", "Many different queries", "queries", "touched"},
		{"8.2", "Freshness under load, on replicas", "clients", ""}, {"8.3", "Fan-out, on replicas", "clients", ""}, {"8.4", "Many different queries, on replicas", "queries", "touched"},
	} {
		if g := in(grid.scenario); len(g) > 0 {
			r.syncGrid(grid.scenario, grid.title, grid.size, grid.extra, g, sustained)
		}
	}
	if g := in("5"); len(g) > 0 {
		r.line("### Result size\n\n| Server | Client | Entries | p50 ms | p95 ms | p99 ms | Bytes to a client each hour |\n| --- | --- | --: | --: | --: | --: | --: |")
		for _, g := range g {
			r.line("| %s | %s | %v | %s | %s | %s | %s |", config(g.run), param(g, "arm"), g.cells[0].Params["entries"], g.of(opAt("view_from_ack", 50)).text(1), g.of(opAt("view_from_ack", 95)).text(1), g.of(opAt("view_from_ack", 99)).text(1), g.metric("bytes_in_per_client_hour").text(0))
		}
		r.line("")
	}
	if g := in("6"); len(g) > 0 {
		r.line("### A burst of 100 commits in 100 ms\n\n| Server | Client | Pushes per burst | p50 ms | p99 ms | The last view is the true result |\n| --- | --- | --: | --: | --: | --- |")
		for _, g := range g {
			r.line("| %s | %s | %s | %s | %s | %s |", config(g.run), param(g, "arm"), g.metric("pushes_per_burst").text(1), g.of(opAt("view_from_ack", 50)).text(1), g.of(opAt("view_from_ack", 99)).text(1), always(g, "converged"))
		}
		r.line("")
	}
	if g := in("7"); len(g) > 0 {
		r.line("### Reconnect while writes go on\n\nFrom the moment the connection is cut to the first correct view after it is back.\n\n| Server | Client | Cuts | p50 ms | p95 ms | Largest ms | Never correct again |\n| --- | --- | --: | --: | --: | --: | --: |")
		for _, g := range g {
			var cuts, never int64
			for _, c := range g.cells {
				if o := c.Ops["recovery"]; o != nil {
					cuts, never = cuts+o.Count+o.Unfinished, never+o.Unfinished
				}
			}
			r.line("| %s | %s | %d | %s | %s | %s | %d |", config(g.run), param(g, "arm"), cuts, g.of(opAt("recovery", 50)).text(1), g.of(opAt("recovery", 95)).text(1), g.of(opAt("recovery", 100)).text(1), never)
		}
		r.line("")
	}
	if g := in("9"); len(g) > 0 {
		r.line("### Connection churn\n\nEach client connects, waits for its first result, and leaves.\n\n| Server | Client | Asked/s | Done/s | p50 ms | p99 ms | Errors %% |\n| --- | --- | --: | --: | --: | --: | --: |")
		for _, g := range g {
			r.line("| %s | %s | %v | %s | %s | %s | %s |", config(g.run), param(g, "arm"), g.cells[0].Params["adds_per_s"], g.metric("throughput_per_s").text(1), g.of(opAt("add-remove", 50)).text(1), g.of(opAt("add-remove", 99)).text(1), times(g.metric("error_share"), 100).text(2))
		}
		r.line("")
	}
	if g := in("10"); len(g) > 0 {
		r.line("### One resource that every query reads\n\n| Server | Client | Commits/s | Commits/s done | p50 ms | p95 ms | Stale %% |\n| --- | --- | --: | --: | --: | --: | --: |")
		for _, g := range g {
			r.line("| %s | %s | %v | %s | %s | %s | %s |", config(g.run), param(g, "arm"), g.cells[0].Params["commits_per_s"], g.metric("commits_per_s").text(1), g.of(opAt("view_from_ack", 50)).text(1), g.of(opAt("view_from_ack", 95)).text(1), times(g.metric("stale_share"), 100).text(1))
		}
		r.line("")
	}
	if len(sustained) > 0 {
		r.line("### Highest sustained write rate\n\nThe rate rises until the views no longer keep up: they get later through the window, or their p95 is over %.0f ms (and the interval of a poll).\n", number(sustained[0].run.Settings["sustained_p95_ms"]))
		r.line("| Server | Client | Clients | Commits/s |\n| --- | --- | --: | --: |")
		for _, g := range sustained {
			r.line("| %s | %s | %v | %s |", config(g.run), param(g, "arm"), g.cells[0].Params["clients"], g.metric("sustained_commits_per_s").text(0))
		}
		r.line("")
	}
	r.line("### What a client costs\n")
	r.line("For one client in one hour, except the memory. The memory is the growth of the server when the clients connect, before any write.\n")
	r.line("| Server | Cell | Server CPU s | HTTP requests | Pushes | Bytes to the client | Bytes from it | Server memory for one client, KB | Live queries lost |\n| --- | --- | --: | --: | --: | --: | --: | --: | --: |")
	for _, g := range cells {
		if len(g.metric("cpu_s_per_client_hour").clean()) == 0 {
			continue
		}
		r.line("| %s | %s | %s | %s | %s | %s | %s | %s | %s |", config(g.run), g.name, g.metric("cpu_s_per_client_hour").text(2), g.metric("http_requests_per_client_hour").text(0), g.metric("pushes_per_client_hour").text(0),
			g.metric("bytes_in_per_client_hour").text(0), g.metric("bytes_out_per_client_hour").text(0), times(g.metric("rss_per_client_bytes"), 1.0/1024).text(1), g.metric("lost_live_queries").text(0))
	}
	r.line("")
}

// always says whether a yes-or-no metric was yes in every repeat.
func always(g group, metric string) string {
	yes := 0
	for _, c := range g.cells {
		if c.Metrics[metric] == 1 {
			yes++
		}
	}
	switch yes {
	case len(g.cells):
		return "yes"
	case 0:
		return "no"
	}
	return fmt.Sprintf("in %d of %d repeats", yes, len(g.cells))
}

// syncGrid is the table of clients × commits/s with the p95 latency in each cell, and a chart for
// each server.
func (r *report) syncGrid(scenario, title, size, extra string, gs, sustained []group) {
	var rates []float64
	for _, g := range gs {
		if rate := number(g.cells[0].Params["commits_per_s"]); !slices.Contains(rates, rate) {
			rates = append(rates, rate)
		}
	}
	slices.Sort(rates)
	r.line("### %s\n\nThe p95 from the write's answer to the correct view, in ms, by commits/s. A star marks a rate the clients did not keep up with.\n", title)
	head, rule := "| Server | Client | "+strings.ToUpper(size[:1])+size[1:]+" |", "| --- | --- | --: |"
	if extra != "" {
		head, rule = head+" Queries that writes touch |", rule+" --: |"
	}
	for _, rate := range rates {
		head, rule = head+fmt.Sprintf(" %v/s |", rate), rule+" --: |"
	}
	r.line("%s Highest sustained rate |\n%s --: |", head, rule)
	type key struct {
		server, arm string
		size, share float64
	}
	var keys []key
	at := map[key]map[float64]group{}
	for _, g := range gs {
		p := g.cells[0].Params
		k := key{config(g.run), param(g, "arm"), number(p[size]), 0}
		if extra != "" {
			k.share = number(p[extra])
		}
		if at[k] == nil {
			at[k] = map[float64]group{}
			keys = append(keys, k)
		}
		at[k][number(p["commits_per_s"])] = g
	}
	for _, k := range keys {
		row := fmt.Sprintf("| %s | %s | %.0f |", k.server, k.arm, k.size)
		if extra != "" {
			row += fmt.Sprintf(" %v %% |", 100*k.share)
		}
		best := "none of these"
		for _, rate := range rates {
			g, ok := at[k][rate]
			if !ok {
				row += " |"
				continue
			}
			star := " *"
			if always(g, "sustained") == "yes" {
				star, best = "", fmt.Sprintf("at least %v", rate)
			}
			row += " " + g.of(opAt("view_from_ack", 95)).text(1) + star + " |"
		}
		if scenario == "2" {
			for _, g := range sustained {
				if config(g.run) == k.server && param(g, "arm") == k.arm && number(g.cells[0].Params["clients"]) == k.size {
					best = g.metric("sustained_commits_per_s").text(0)
				}
			}
		}
		r.line("%s %s |", row, best)
	}
	r.line("")

	// The chart holds one server and one share, with the arms as lines: over the rates for one
	// number of clients, or over the number of clients for one rate.
	first := keys[0]
	largest := 0.0
	for _, k := range keys {
		if k.server == first.server {
			largest, first.share = max(largest, k.size), max(first.share, k.share)
		}
	}
	overClients := size == "clients" && strings.HasSuffix(scenario, "3")
	var series []chart.Series
	for slot, arm := range armOrder {
		line := chart.Series{Name: arm, Slot: slot}
		for _, k := range keys {
			if k.server != first.server || k.arm != arm || k.share != first.share || (!overClients && k.size != largest) {
				continue
			}
			for _, rate := range rates {
				if g, ok := at[k][rate]; ok && (!overClients || rate == rates[0]) {
					x := rate
					if overClients {
						x = k.size
					}
					line.Points = append(line.Points, g.of(opAt("view_from_ack", 95)).point(x))
				}
			}
		}
		for i := range line.Points {
			// The axis is logarithmic, and a view can be there before the writer has its answer.
			p := &line.Points[i]
			p.Y, p.Low, p.High = max(p.Y, 0.1), max(p.Low, 0.1), max(p.High, 0.1)
		}
		slices.SortFunc(line.Points, func(a, b chart.Point) int {
			if a.X < b.X {
				return -1
			}
			return 1
		})
		line.Points = slices.DeleteFunc(line.Points, func(p chart.Point) bool { return math.IsNaN(p.Y) })
		if len(line.Points) > 0 {
			series = append(series, line)
		}
	}
	if len(series) == 0 {
		return
	}
	label, name := "commits/s", fmt.Sprintf("%s: %.0f %s, %s", title, largest, size, first.server)
	if overClients {
		label, name = "clients", fmt.Sprintf("%s: %v commits/s, %s", title, rates[0], first.server)
	}
	r.chart("sync-"+strings.ReplaceAll(scenario, ".", "-"), "p95 time to the correct view for each kind of client", chart.Line{
		Title: name, XLabel: label, YLabel: "p95 to the correct view, ms", Log: true, Series: series,
	}.SVG())
}
