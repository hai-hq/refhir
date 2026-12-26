package main

import (
	"fmt"
	"slices"
	"time"
)

// spec is one cell: a scenario at one setting, for one arm.
type spec struct {
	scenario string
	name     string
	arm      string
	params   map[string]any
	clients  int
	perConn  int
	replicas bool
	// plan makes the scenario file. The same seed gives the same one, so every arm and every repeat
	// sees the same data, the same queries and the same writes.
	plan func(warmup, window time.Duration) *Plan
	// dropEvery cuts every client's connection at this interval.
	dropEvery time.Duration
	// noWarmup measures from the first write.
	noWarmup bool
	// adds is the rate of new live queries, for the churn scenario, which has no writer.
	adds float64
	// tenants runs one copy of the cell in each tenant of the server at once.
	tenants bool
}

type grid struct {
	arms                   []string
	clients, queries       []int
	sizes                  []int
	rates, touched, churns []float64
	streamRate             float64
}

const seed = 135

func pick[T any](given, otherwise []T) []T {
	if len(given) > 0 {
		return given
	}
	return otherwise
}

func (g grid) specs(scenario string) ([]spec, error) {
	var out []spec
	each := func(only []string, make func(arm string) spec) {
		for _, arm := range g.arms {
			if only != nil && !slices.Contains(only, arm) {
				continue
			}
			s := make(arm)
			s.scenario, s.arm = scenario, arm
			s.name = "s" + scenario + "-" + arm
			for _, key := range []string{"clients", "queries", "entries", "commits_per_s", "touched", "adds_per_s"} {
				if value, ok := s.params[key]; ok {
					s.name += fmt.Sprintf("-%s%v", map[string]string{"clients": "c", "queries": "q", "entries": "n", "commits_per_s": "r", "touched": "t", "adds_per_s": "a"}[key], value)
				}
			}
			s.params["arm"], s.params["scenario"] = arm, scenario
			out = append(out, s)
		}
	}
	base, replicas := scenario, false
	switch scenario {
	case "8.2", "8.3", "8.4":
		base, replicas = scenario[2:], true
	}
	switch base {
	case "1":
		each(nil, func(string) spec {
			return spec{clients: 6, noWarmup: true, params: map[string]any{"commits_per_s": g.streamRate}, plan: g.correctness}
		})
	case "2":
		for _, clients := range pick(g.clients, []int{10, 100, 1000}) {
			for _, rate := range pick(g.rates, []float64{1, 10, 100, 1000}) {
				each(nil, func(string) spec {
					return spec{clients: clients, params: map[string]any{"clients": clients, "commits_per_s": rate}, plan: stream(min(clients, 100), 10, rate)}
				})
			}
		}
	case "3":
		for _, clients := range pick(g.clients, []int{1, 100, 1000, 10000, 50000}) {
			for _, rate := range pick(g.rates, []float64{1, 10, 100}) {
				each(nil, func(string) spec {
					return spec{clients: clients, params: map[string]any{"clients": clients, "commits_per_s": rate}, plan: stream(1, 10, rate)}
				})
			}
		}
	case "4":
		for _, queries := range pick(g.queries, []int{1000, 10000, 100000}) {
			for _, share := range pick(g.touched, []float64{0, 0.01, 0.1, 1}) {
				for _, rate := range pick(g.rates, []float64{10, 100}) {
					each(nil, func(string) spec {
						return spec{clients: queries, perConn: 100, params: map[string]any{"queries": queries, "touched": share, "commits_per_s": rate}, plan: charts(queries, share, rate)}
					})
				}
			}
		}
	case "5":
		for _, size := range pick(g.sizes, []int{10, 100, 900}) {
			each(nil, func(string) spec {
				return spec{clients: 10, params: map[string]any{"entries": size, "commits_per_s": 10}, plan: stream(1, size, 10)}
			})
		}
	case "6":
		each(nil, func(string) spec {
			return spec{clients: 10, noWarmup: true, params: map[string]any{"clients": 10}, plan: bursts}
		})
	case "7":
		each([]string{"sub-ws", "sub-naive", "live"}, func(string) spec {
			return spec{clients: 10, dropEvery: 5 * time.Second, params: map[string]any{"clients": 10, "commits_per_s": 20}, plan: stream(2, 10, 20)}
		})
	case "9":
		for _, rate := range pick(g.churns, []float64{10, 100, 1000}) {
			each([]string{"sub-ws", "live"}, func(string) spec {
				return spec{clients: 100, adds: rate, params: map[string]any{"adds_per_s": rate}, plan: func(_, _ time.Duration) *Plan {
					b := newBuilder(seed)
					b.worklists(100, 10)
					return &b.plan
				}}
			})
		}
	case "10":
		for _, rate := range pick(g.rates, []float64{1, 10, 100}) {
			each(nil, func(string) spec {
				return spec{clients: 100, params: map[string]any{"clients": 100, "commits_per_s": rate}, plan: hot(100, rate)}
			})
		}
	case "12":
		for _, clients := range pick(g.clients, []int{50}) {
			for _, rate := range pick(g.rates, []float64{10}) {
				each(nil, func(string) spec {
					return spec{clients: clients, tenants: true, params: map[string]any{"clients": clients, "commits_per_s": rate}, plan: stream(min(clients, 100), 10, rate)}
				})
			}
		}
	default:
		return nil, fmt.Errorf("no scenario %q", scenario)
	}
	for i := range out {
		out[i].replicas = replicas
		if out[i].perConn == 0 {
			out[i].perConn = 1
		}
	}
	return out, nil
}

// correctness is scenario 1: the tutorial's four changes one second apart, then a random stream of
// the same kinds of change, with a checkpoint every ten seconds.
func (g grid) correctness(_, window time.Duration) *Plan {
	b := newBuilder(seed)
	b.worklists(3, 10)
	b.step(1*time.Second, "create", b.patient(0))
	second := b.patient(0)
	b.step(2*time.Second, "create", second)
	b.step(3*time.Second, "deactivate", b.with(second.R, func(f *Fields) { f.Active = false }))
	leaving := b.lists[0][0]
	b.step(4*time.Second, "transaction", b.with(leaving, func(f *Fields) { f.Active = false }), b.patient(0))
	b.checkpoint(5 * time.Second)
	for from := 5 * time.Second; from < 5*time.Second+window; from += 10 * time.Second {
		length := min(10*time.Second, 5*time.Second+window-from)
		b.churn(from, length, g.streamRate, 10, []int{0, 1, 2})
		b.checkpoint(from + length)
	}
	return &b.plan
}

// stream is a random stream of writes on worklists that clients watch.
func stream(lists, size int, rate float64) func(warmup, window time.Duration) *Plan {
	return func(warmup, window time.Duration) *Plan {
		b := newBuilder(seed)
		b.worklists(lists, size)
		b.churn(0, warmup+window, rate, size, b.plan.Worklists)
		return &b.plan
	}
}

// renames is the stream of scenario 11: every write renames a patient on a worklist. Each one
// changes a watched result, and every arm can see it, so the rate that an arm sustains is not
// lowered by removals that it misses. Scenarios 1 and 6 measure those.
func renames(lists, size int, rate float64) func(warmup, window time.Duration) *Plan {
	return func(warmup, window time.Duration) *Plan {
		b := newBuilder(seed)
		b.worklists(lists, size)
		for i := range int(rate * (warmup + window).Seconds()) {
			members := b.lists[b.plan.Worklists[b.rng.IntN(len(b.plan.Worklists))]]
			r := members[b.rng.IntN(len(members))]
			b.step(time.Duration(float64(i)/rate*float64(time.Second)), "rename", b.with(r, func(f *Fields) { f.Sort = b.family() }))
		}
		return &b.plan
	}
}

// charts is scenario 4: each query is about its own patient, and the writes go to a share of them.
// With a share of 0 they go to patients that nobody watches.
func charts(queries int, share, rate float64) func(warmup, window time.Duration) *Plan {
	return func(warmup, window time.Duration) *Plan {
		b := newBuilder(seed)
		b.plan.Practitioners = 1
		const unwatched = 100
		patients := make([]int, queries+unwatched)
		seen := map[int][]int{}
		for i := range patients {
			item := b.patient(0)
			patients[i] = item.R
			b.plan.Setup = append(b.plan.Setup, item)
		}
		for _, p := range patients {
			for range 3 {
				item := b.observation(p)
				b.plan.Setup = append(b.plan.Setup, item)
				seen[p] = append(seen[p], item.R)
			}
		}
		b.plan.Charts = patients[:queries]
		touched := patients[:int(float64(queries)*share)]
		if share == 0 {
			touched = patients[queries:]
		}
		for i := range int(rate * (warmup + window).Seconds()) {
			at := time.Duration(float64(i) / rate * float64(time.Second))
			p := touched[b.rng.IntN(len(touched))]
			switch have := seen[p]; {
			case len(have) < 3 || (len(have) < 5 && b.rng.IntN(2) == 0):
				item := b.observation(p)
				seen[p] = append(have, item.R)
				b.step(at, "create", item)
			case b.rng.IntN(2) == 0:
				n := b.rng.IntN(len(have))
				b.step(at, "delete", b.set(have[n], nil))
				seen[p] = slices.Delete(have, n, n+1)
			default:
				b.step(at, "edit", b.with(have[b.rng.IntN(len(have))], func(*Fields) {}))
			}
		}
		return &b.plan
	}
}

const burstSize = 100

// bursts is scenario 6: every five seconds, 100 commits within 100 ms on one worklist. The bursts
// take turns: 100 patients join, and the next burst makes the same 100 leave. So the list stays far
// below one page however long the window is.
func bursts(_, window time.Duration) *Plan {
	b := newBuilder(seed)
	b.worklists(1, 10)
	var joined []int
	for from := time.Second; from < max(window, 2*time.Second); from += 5 * time.Second {
		leaving := joined
		joined = nil
		for i := range burstSize {
			at := from + time.Duration(i)*time.Millisecond
			if leaving != nil {
				b.step(at, "deactivate", b.with(leaving[i], func(f *Fields) { f.Active = false }))
				continue
			}
			p := b.patient(0)
			joined = append(joined, p.R)
			b.step(at, "create", p)
		}
	}
	return &b.plan
}

// hot is scenario 10: one patient is on every worklist, and every write changes that patient.
func hot(lists int, rate float64) func(warmup, window time.Duration) *Plan {
	return func(warmup, window time.Duration) *Plan {
		b := newBuilder(seed)
		b.worklists(lists, 5)
		star := b.patient(b.plan.Worklists...)
		b.plan.Setup = append(b.plan.Setup, star)
		for i := range int(rate * (warmup + window).Seconds()) {
			b.step(time.Duration(float64(i)/rate*float64(time.Second)), "rename", b.with(star.R, func(f *Fields) { f.Sort = b.family() }))
		}
		return &b.plan
	}
}
