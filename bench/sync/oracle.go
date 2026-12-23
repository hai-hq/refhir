package main

import (
	"fmt"
	"slices"
	"sort"
	"strings"
	"time"

	"github.com/hai-hq/refhir/bench/internal/run"
)

// Commit is one line of the writer's log: a write that the server stored, and when.
type Commit struct {
	N  int    `json:"n"`
	Op string `json:"op"`
	// The planned time, the time it was sent and the time of the answer, in nanoseconds since 1970.
	// The commit itself is somewhere between the last two.
	Planned int64      `json:"planned"`
	Sent    int64      `json:"sent"`
	Acked   int64      `json:"acked"`
	TS      uint64     `json:"ts"`
	Changes []Resource `json:"changes"`
	// Measured is false for the setup and the warm-up.
	Measured bool   `json:"measured"`
	Err      string `json:"err,omitempty"`
}

// State is the true result of a query from one commit to the next one that changes it.
type State struct {
	TS          uint64
	Planned     int64
	Sent, Acked int64
	Measured    bool
	Order       string
	Fingerprint string
	Left        []string // ids that this commit took out of the result
}

// Timeline is every true result of a query, in commit order. State 0 is the result of the setup.
type Timeline struct {
	States []State
	// List is the result now.
	List []Resource
	// latest is the newest state among the acknowledged ones, over time: from acks[i].at on, the
	// true result is state acks[i].state or a later one.
	acks []ack
	// at finds the states with a given order hash. There can be several: adding a resource and
	// removing it again gives the same result as before.
	at map[string][]int
}

type ack struct {
	at    int64
	state int
}

// Oracle replays the writer's log and works out the true results.
type Oracle struct {
	lines map[string]*Timeline
	now   map[string]Resource // the current version of each resource, by Type/id
	last  uint64
}

func newOracle(queries []Query) *Oracle {
	o := &Oracle{lines: map[string]*Timeline{}, now: map[string]Resource{}}
	for _, q := range queries {
		o.lines[q.Key] = &Timeline{at: map[string][]int{}}
	}
	return o
}

func compare(a, b Resource) int {
	if c := strings.Compare(a.Sort, b.Sort); c != 0 {
		return c
	}
	return strings.Compare(a.ID, b.ID)
}

// Begin makes state 0 of every query from the resources the setup stored.
func (o *Oracle) Begin(resources []Resource, at int64) {
	for _, r := range resources {
		o.now[r.Type+"/"+r.ID] = r
		o.last = max(o.last, r.V)
		for _, key := range r.queries() {
			if line := o.lines[key]; line != nil {
				line.List = append(line.List, r)
			}
		}
	}
	for _, line := range o.lines {
		slices.SortFunc(line.List, compare)
		line.push(State{TS: o.last, Sent: at, Acked: at})
	}
}

func (t *Timeline) push(s State) {
	tokens := make([]string, len(t.List))
	for i, r := range t.List {
		tokens[i] = r.token()
	}
	s.Order, s.Fingerprint = orderHash(tokens), fingerprint(tokens)
	t.at[s.Order] = append(t.at[s.Order], len(t.States))
	t.States = append(t.States, s)
}

// Replay applies commits in the order of their timestamps, whatever order they were answered in.
func (o *Oracle) Replay(commits []Commit) error {
	commits = slices.Clone(commits)
	slices.SortFunc(commits, func(a, b Commit) int {
		if a.TS < b.TS {
			return -1
		}
		return 1
	})
	for _, c := range commits {
		if c.TS <= o.last {
			return fmt.Errorf("write %d has the commit timestamp %d, which is not after %d", c.N, c.TS, o.last)
		}
		o.last = c.TS
		left := map[string][]string{}
		for _, r := range c.Changes {
			key := r.Type + "/" + r.ID
			before, existed := o.now[key]
			if existed {
				for _, q := range before.queries() {
					line := o.lines[q]
					if line == nil {
						continue
					}
					i, found := slices.BinarySearchFunc(line.List, before, compare)
					if !found {
						return fmt.Errorf("the model lost %s of %s", before.token(), q)
					}
					line.List = slices.Delete(line.List, i, i+1)
					if left[q] == nil {
						left[q] = []string{}
					}
					if !slices.Contains(r.queries(), q) {
						left[q] = append(left[q], r.ID)
					}
				}
			}
			for _, q := range r.queries() {
				line := o.lines[q]
				if line == nil {
					continue
				}
				i, _ := slices.BinarySearchFunc(line.List, r, compare)
				line.List = slices.Insert(line.List, i, r)
				if left[q] == nil {
					left[q] = []string{}
				}
			}
			o.now[key] = r
		}
		for q, ids := range left {
			o.lines[q].push(State{TS: c.TS, Planned: c.Planned, Sent: c.Sent, Acked: c.Acked, Measured: c.Measured, Left: ids})
		}
	}
	return nil
}

// Finish sorts what Judge reads. Call it when every commit is in.
func (o *Oracle) Finish() {
	for _, t := range o.lines {
		t.acks = t.acks[:0]
		for i, s := range t.States {
			t.acks = append(t.acks, ack{s.Acked, i})
		}
		sort.Slice(t.acks, func(i, j int) bool { return t.acks[i].at < t.acks[j].at })
		newest := 0
		for i := range t.acks {
			newest = max(newest, t.acks[i].state)
			t.acks[i].state = newest
		}
	}
}

// Shown is one line of a client's log.
type Shown struct {
	Client int    `json:"c"`
	Query  string `json:"q"`
	At     int64  `json:"t"`
	// Kind is view (the view changed), drop (the harness cut the connection), up (the first full
	// result after that) or end (the view when the run ended).
	Kind        string   `json:"k"`
	Fingerprint string   `json:"fp,omitempty"`
	Order       string   `json:"o,omitempty"`
	Entries     int      `json:"n"`
	Bytes       int      `json:"b,omitempty"`
	Added       []string `json:"add,omitempty"`
	Removed     []string `json:"rm,omitempty"`
	// Pushes is on the end line: results or notifications the client got from the server.
	Pushes int64 `json:"pushes,omitempty"`
}

// Verdict is what the oracle says about one client, or about many added together.
type Verdict struct {
	Clients int
	// Changes counts the measured commits that changed the client's query.
	Changes int64
	// FromAck runs from the writer's acknowledgment to the first correct view, and FromSend from
	// the moment the write was sent. The commit is between the two, so the true latency is between
	// them too.
	FromAck, FromSend *run.Histogram
	// Unseen is the changes that the client never caught up with.
	Unseen int64
	// Stale and Watched are the time the view was not the true result, and all of the time.
	Stale, Watched time.Duration
	Views          int64
	// Wrong views are the result of no commit. WrongOrder is the part of them that has the right
	// resources in the wrong order.
	Wrong, WrongOrder int64
	// Removals are records that left the result while the client showed them. Missed ones were
	// still shown at the end.
	Removals, Missed int64
	RemovalLatency   *run.Histogram
	Pushes           int64
	Recovery         *run.Histogram
	Unrecovered      int64
	Example          string
	// Early and Late hold the latency from the planned time of the writes in the first half and in
	// the last quarter of the window. When Late is much larger, the server does not keep up.
	Early, Late *run.Histogram
}

func newVerdict() *Verdict {
	return &Verdict{FromAck: run.NewHistogram(), FromSend: run.NewHistogram(), RemovalLatency: run.NewHistogram(), Recovery: run.NewHistogram(), Early: run.NewHistogram(), Late: run.NewHistogram()}
}

// stand is a view with the time it was on the screen.
type stand struct {
	from, to int64
	states   []int
}

// Judge compares one client's log with the truth and adds the result to v. The client is judged
// from `from` to `to`, and its last view stays on the screen until `end`: after the last write the
// clients get time to catch up.
func (o *Oracle) Judge(v *Verdict, lines []Shown, from, to, end int64) error {
	if len(lines) == 0 {
		return fmt.Errorf("a client has no log")
	}
	t := o.lines[lines[0].Query]
	if t == nil {
		return fmt.Errorf("no query %s", lines[0].Query)
	}
	v.Clients++
	var stands []stand
	var drops, ups []int64
	shown := map[string]int64{} // id → since when
	type removal struct{ since, until int64 }
	gone := map[string][]removal{}
	for _, line := range lines {
		switch line.Kind {
		case "drop":
			drops = append(drops, line.At)
			continue
		case "up":
			ups = append(ups, line.At)
			continue
		case "end":
			v.Pushes += line.Pushes
			continue
		}
		if n := len(stands); n > 0 {
			stands[n-1].to = line.At
		}
		states := t.at[line.Order]
		stands = append(stands, stand{line.At, end, states})
		if line.At >= from {
			v.Views++
			if len(states) == 0 {
				v.Wrong++
				if slices.ContainsFunc(t.States, func(s State) bool { return s.Fingerprint == line.Fingerprint }) {
					v.WrongOrder++
				}
				if v.Example == "" {
					v.Example = fmt.Sprintf("client %d of %s showed %d entries that were never the result", line.Client, line.Query, line.Entries)
				}
			}
		}
		for _, id := range line.Added {
			shown[id] = line.At
		}
		for _, id := range line.Removed {
			gone[id] = append(gone[id], removal{shown[id], line.At})
			delete(shown, id)
		}
	}
	v.Watched += time.Duration(to - from)
	v.Stale += t.stale(stands, from, to)

	// best[k] is the first moment the client showed state k or a later one.
	const never = int64(1) << 62
	best := make([]int64, len(t.States)+1)
	for i := range best {
		best[i] = never
	}
	for _, s := range stands {
		for _, k := range s.states {
			// A view from before the state existed becomes its view when the state comes.
			if at := max(s.from, t.States[k].Sent); at < s.to || at == s.from {
				best[k] = min(best[k], at)
			}
		}
	}
	for k := len(t.States) - 1; k > 0; k-- {
		best[k] = min(best[k], best[k+1])
		s := t.States[k]
		if !s.Measured {
			continue
		}
		v.Changes++
		if best[k] == never {
			v.Unseen++
			continue
		}
		if s.Planned < from+(to-from)/2 {
			v.Early.Record(time.Duration(best[k] - s.Planned))
		} else if s.Planned >= to-(to-from)/4 {
			v.Late.Record(time.Duration(best[k] - s.Planned))
		}
		v.FromSend.Record(time.Duration(best[k] - s.Sent))
		v.FromAck.Record(time.Duration(max(0, best[k]-s.Acked)))
	}

	final := map[string]bool{}
	for _, r := range t.List {
		final[r.ID] = true
	}
	last := map[string]int{} // id → the last state that took it out
	for k, s := range t.States {
		for _, id := range s.Left {
			last[id] = k
			if !s.Measured {
				continue
			}
			for _, g := range gone[id] {
				if g.since < s.Acked && g.until >= s.Sent {
					v.Removals++
					v.RemovalLatency.Record(time.Duration(max(0, g.until-s.Acked)))
					break
				}
			}
		}
	}
	for id := range shown {
		if k, left := last[id]; left && !final[id] && t.States[k].Measured {
			v.Removals++
			v.Missed++
			if v.Example == "" {
				v.Example = fmt.Sprintf("client %d of %s still showed %s at the end", lines[0].Client, lines[0].Query, id)
			}
		}
	}

	for i, drop := range drops {
		// The view is correct again at the first moment after the reconnect when it is not stale.
		recovered := never
		if i < len(ups) {
			for _, s := range stands {
				if at := max(s.from, ups[i]); at < s.to && t.stale([]stand{s}, at, at+1) == 0 {
					recovered = at
					break
				}
			}
		}
		if recovered == never {
			v.Unrecovered++
			continue
		}
		v.Recovery.Record(time.Duration(recovered - drop))
	}
	return nil
}

// newestAt is the newest state that was acknowledged by a moment.
func (t *Timeline) newestAt(at int64) (state, next int) {
	next = sort.Search(len(t.acks), func(i int) bool { return t.acks[i].at > at })
	if next == 0 {
		return 0, 0
	}
	return t.acks[next-1].state, next
}

// stale is how long, between from and to, the view on the screen was not the true result. A view is
// the true result if it is the newest acknowledged state, or a later state whose write was already
// sent: that one may have been committed before its acknowledgment came.
func (t *Timeline) stale(stands []stand, from, to int64) time.Duration {
	var total int64
	for _, s := range stands {
		a, end := max(s.from, from), min(s.to, to)
		if a >= end {
			continue
		}
		newest, next := t.newestAt(a)
		for a < end {
			b := end
			if next < len(t.acks) {
				b = min(b, t.acks[next].at)
			}
			// The view is right from the first moment that one of its states is new enough and sent.
			right := b
			for _, k := range s.states {
				if k >= newest {
					right = min(right, max(a, t.States[k].Sent))
				}
			}
			total += max(0, right-a)
			a = b
			if next < len(t.acks) {
				newest = t.acks[next].state
				next++
			} else {
				break
			}
		}
	}
	return time.Duration(total)
}
