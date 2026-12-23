package main

import (
	"fmt"
	"slices"

	"github.com/hai-hq/refhir/bench/internal/run"
)

func (r *report) replay(runs []*run.Run) {
	r.line("## Suite C at scale: many agents at once\n")
	r.line("The agents replay recorded transcripts with the pauses of the recording. No model runs. A latency runs from the moment the agent was due to make the call.\n")
	r.line("| Server | Agents | On the same records | Search p50 / p99 ms | Write p50 / p99 ms | Live queries held | Lost | Writes | Refused as recorded | Refused only here | Agent retries | `409` | Commit conflicts in the server | Server CPU, cores | Server memory, MB | Memory for one agent, KB |\n| --- | --: | --: | --: | --: | --: | --: | --: | --: | --: | --: | --: | --: | --: | --: | --: |")
	for _, each := range runs {
		by := map[string][]*run.Cell{}
		var names []string
		for _, c := range each.Cells {
			if by[c.Name] == nil {
				names = append(names, c.Name)
			}
			by[c.Name] = append(by[c.Name], c)
		}
		for _, name := range names {
			cells := by[name]
			metric := func(name string, scale float64, digits int) string {
				var v values
				for _, c := range cells {
					v = append(v, c.Metrics[name]/scale)
				}
				return v.text(digits)
			}
			latency := func(class string) string {
				var p50, p99 values
				for _, c := range cells {
					all := run.NewHistogram()
					var ops []string
					for op := range c.Ops {
						ops = append(ops, op)
					}
					slices.Sort(ops)
					for _, op := range ops {
						if c.Ops[op].Class == class && op != "other actor" {
							all.Merge(c.Ops[op].Latency)
						}
					}
					p50, p99 = append(p50, all.Millis(50)), append(p99, all.Millis(99))
				}
				return fmt.Sprintf("%s / %s", p50.text(1), p99.text(1))
			}
			r.line("| %s | %v | %v | %s | %s | %s | %s | %s | %s | %s | %s | %s | %s | %s | %s | %s |", config(each), cells[0].Params["agents"], cells[0].Params["share"],
				latency("read"), latency("write"), metric("live_queries_held", 1, 0), metric("lost_live_queries", 1, 0), metric("writes", 1, 0), metric("refused_as_recorded", 1, 0), metric("refused_new", 1, 0),
				metric("agent_retries", 1, 0), metric("conflict_409", 1, 0), metric("server_commit_conflicts", 1, 0), metric("server_cpu_cores", 1, 2), metric("server_rss_max_bytes", 1e6, 0), metric("server_rss_per_agent_bytes", 1e3, 0))
		}
	}
	r.line("")
}
