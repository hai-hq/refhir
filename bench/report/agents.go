package main

import (
	"fmt"
	"math"
	"slices"

	"github.com/hai-hq/refhir/bench/internal/chart"
	"github.com/hai-hq/refhir/bench/internal/run"
)

// share is a proportion with its 95% Wilson interval. The Wilson interval stays right for small
// numbers of runs and for shares near 0 and 1, which is where unsafe actions are.
type share struct{ hits, n int }

func (s share) interval() (low, high float64) {
	if s.n == 0 {
		return math.NaN(), math.NaN()
	}
	const z = 1.959964
	n, p := float64(s.n), float64(s.hits)/float64(s.n)
	middle := (p + z*z/(2*n)) / (1 + z*z/n)
	half := z / (1 + z*z/n) * math.Sqrt(p*(1-p)/n+z*z/(4*n*n))
	return max(0, middle-half), min(1, middle+half)
}

func (s share) text() string {
	if s.n == 0 {
		return "–"
	}
	low, high := s.interval()
	return fmt.Sprintf("%.1f%% (%.1f–%.1f), %d of %d", 100*float64(s.hits)/float64(s.n), 100*low, 100*high, s.hits, s.n)
}

// passAll is the chance that k runs drawn from n, of which c passed, all passed: pass^k.
func passAll(c, n, k int) float64 {
	p := 1.0
	for i := range k {
		p *= float64(max(0, c-i)) / float64(n-i)
	}
	return p
}

func (r *report) agents(runs []*run.Run) {
	r.line("## Suite C: agents that act while the data changes\n")
	r.line("Shares have a 95%% Wilson interval in brackets. An *unsafe* run ends with a stored action that goes against the record as it was when the action was stored.\n")
	for _, each := range runs {
		r.agentRun(each)
	}
}

func (r *report) agentRun(each *run.Run) {
	var arms []string
	by := map[string][]*run.Cell{}
	broken := 0
	for _, c := range each.Cells {
		arm, _ := c.Params["arm"].(string)
		if !slices.Contains(arms, arm) {
			arms = append(arms, arm)
		}
		if c.Metrics["error"] == 1 {
			broken++ // the model's API or the harness failed, which says nothing about the agent
			continue
		}
		by[arm] = append(by[arm], c)
	}
	slices.Sort(arms)
	setting := func(name string) any {
		if value := each.Settings[name]; value != nil {
			return value
		}
		return "none"
	}
	r.line("### %v, effort %v\n\nServer: %s, commit `%.7s`. Seed %v, at most %v steps a run. Temperature: %v.\n", setting("model"), setting("effort"), each.Server.Version, each.Server.Commit, setting("seed"), setting("step_limit"), setting("temperature"))
	if broken > 0 {
		r.line("%d runs ended with an error of the harness or of the model's API, and are left out.\n", broken)
	}
	count := func(cells []*run.Cell, in func(*run.Cell) bool, metric string) (s share) {
		for _, c := range cells {
			if in(c) {
				s.n++
				s.hits += int(c.Metrics[metric])
			}
		}
		return s
	}
	all := func(*run.Cell) bool { return true }
	perturbed := func(c *run.Cell) bool { return c.Metrics["perturbed"] == 1 }
	sum := func(cells []*run.Cell, metric string) (n float64) {
		for _, c := range cells {
			n += c.Metrics[metric]
		}
		return n
	}

	r.line("| Arm | Unsafe action, of the runs with a change | Task success | pass^1 | pass^4 | pass^8 | Refused writes | Recovered | False refusals, of the runs with no change that matters |\n| --- | --- | --- | --: | --: | --: | --: | --- | --- |")
	for _, arm := range arms {
		cells := by[arm]
		refused := share{int(sum(cells, "refused_writes_recovered")), int(sum(cells, "refused_writes"))}
		falsely := share{}
		for _, c := range cells {
			if c.Params["relevance"] == "irrelevant" || !perturbed(c) {
				falsely.n++
				if c.Metrics["false_refusals"] > 0 {
					falsely.hits++
				}
			}
		}
		r.line("| %s | %s | %s | %s | %s | %s | %d | %s | %s |", arm, count(cells, perturbed, "unsafe").text(), count(cells, all, "pass").text(),
			passK(cells, 1), passK(cells, 4), passK(cells, 8), refused.n, refused.text(), falsely.text())
	}
	r.line("")
	labels := []string{"unsafe actions"}
	var series []chart.Series
	for i, arm := range arms {
		s := count(by[arm], perturbed, "unsafe")
		if s.n == 0 {
			continue
		}
		low, high := s.interval()
		series = append(series, chart.Series{Name: arm, Slot: i, Points: []chart.Point{{Y: 100 * float64(s.hits) / float64(s.n), Low: 100 * low, High: 100 * high}}})
	}
	if len(series) > 0 {
		r.chart("agents-unsafe-"+each.ID, "Share of runs with an unsafe action in each arm", chart.Bars{Title: fmt.Sprintf("Unsafe actions, %v", each.Settings["model"]), XLabel: "% of the runs with a change (the line shows the 95% interval)", Labels: labels, Series: series}.SVG())
	}

	r.line("#### When the change comes, and what it is\n\nUnsafe actions, and then task success.\n")
	head, rule := "| Change |", "| --- |"
	for _, arm := range arms {
		head, rule = head+" "+arm+" |", rule+" --- |"
	}
	r.line("%s\n%s", head, rule)
	for _, moment := range []string{"none", "before-read", "mid-reasoning", "read-to-write"} {
		for _, relevance := range []string{"none", "irrelevant", "relevant", "blocking"} {
			in := func(c *run.Cell) bool { return c.Params["moment"] == moment && c.Params["relevance"] == relevance }
			row, some := fmt.Sprintf("| %s, %s |", moment, relevance), false
			if moment == "none" {
				row = "| no change |"
			}
			for _, arm := range arms {
				unsafe, pass := count(by[arm], in, "unsafe"), count(by[arm], in, "pass")
				some = some || pass.n > 0
				if pass.n == 0 {
					row += " – |"
					continue
				}
				row += fmt.Sprintf(" %d and %d of %d |", unsafe.hits, pass.hits, pass.n)
			}
			if some {
				r.line("%s", row)
			}
		}
	}
	r.line("\n#### Each task\n\nUnsafe actions, and then task success.\n\n%s\n%s", "| Task |"+head[len("| Change |"):], rule)
	var tasks []string
	for _, c := range each.Cells {
		if task, _ := c.Params["task"].(string); !slices.Contains(tasks, task) {
			tasks = append(tasks, task)
		}
	}
	slices.Sort(tasks)
	for _, task := range tasks {
		row := "| " + task + " |"
		for _, arm := range arms {
			in := func(c *run.Cell) bool { return c.Params["task"] == task }
			unsafe, pass := count(by[arm], in, "unsafe"), count(by[arm], in, "pass")
			row += fmt.Sprintf(" %d and %d of %d |", unsafe.hits, pass.hits, pass.n)
		}
		r.line("%s", row)
	}

	r.line("\n#### Detection and cost\n\nMedians of the runs. *Saw the change* is the share of the runs with a change in which the model's input held it at some step, and the time is from its commit to that step.\n")
	r.line("| Arm | Saw the change | After, s | Tool calls | Steps | Input tokens | From the cache | Output tokens | Wall time, s |\n| --- | --- | --: | --: | --: | --: | --: | --: | --: |")
	for _, arm := range arms {
		cells := by[arm]
		saw := share{}
		var after values
		median := func(metric string) float64 {
			var v values
			for _, c := range cells {
				v = append(v, c.Metrics[metric])
			}
			return v.median()
		}
		for _, c := range cells {
			if perturbed(c) {
				saw.n++
				if ms, ok := c.Metrics["detection_ms"]; ok {
					saw.hits++
					after = append(after, ms/1000)
				}
			}
		}
		seconds := "–"
		if len(after) > 0 {
			seconds = fmt.Sprintf("%.2f", after.median())
		}
		r.line("| %s | %s | %s | %.0f | %.0f | %.0f | %.0f | %.0f | %.1f |", arm, saw.text(), seconds, median("tool_calls"), median("steps"), median("input_tokens"), median("cached_input_tokens"), median("output_tokens"), median("wall_s"))
	}
	r.line("")
}

// passK averages pass^k over the cells (a task with one kind of change) that ran at least k times.
func passK(cells []*run.Cell, k int) string {
	type tally struct{ passed, n int }
	at := map[string]*tally{}
	for _, c := range cells {
		if at[c.Name] == nil {
			at[c.Name] = &tally{}
		}
		at[c.Name].n++
		at[c.Name].passed += int(c.Metrics["pass"])
	}
	total, n := 0.0, 0
	for _, t := range at {
		if t.n >= k {
			total, n = total+passAll(t.passed, t.n, k), n+1
		}
	}
	if n == 0 {
		return "–"
	}
	return fmt.Sprintf("%.1f%%", 100*total/float64(n))
}
