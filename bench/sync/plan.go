package main

import (
	"fmt"
	"math/rand/v2"
	"slices"
	"time"
)

// Fields are what a write makes a resource into. Resources are named by number: the server gives
// the ids, and the writer keeps them.
type Fields struct {
	Active  bool   `json:"active,omitempty"`
	GP      []int  `json:"gp,omitempty"`      // numbers of Practitioners
	Subject int    `json:"subject,omitempty"` // number of a Patient, for an Observation
	Sort    string `json:"sort,omitempty"`
}

// Item is one resource of a write. Set is what it becomes, and nil deletes it.
type Item struct {
	R     int     `json:"r"`
	Chart bool    `json:"chart,omitempty"` // an Observation, and not a Patient
	Set   *Fields `json:"set,omitempty"`
}

// Step is one line of a scenario file: a write with its planned time. Several items are one
// transaction. A checkpoint is a step of its own: the writer stops, waits for every answer, and
// the oracle's results are compared with the server's.
type Step struct {
	N          int           `json:"n"`
	At         time.Duration `json:"at_ns"`
	Op         string        `json:"op"`
	Items      []Item        `json:"items,omitempty"`
	Checkpoint bool          `json:"checkpoint,omitempty"`
}

// Plan is a scenario file: what is stored first, then the writes.
type Plan struct {
	Practitioners int
	// Setup holds the first version of each resource, by number.
	Setup []Item
	Steps []Step
	// Watched are the queries the clients watch: practitioner or patient numbers.
	Worklists, Charts []int
}

// builder makes plans. The same seed gives the same plan.
type builder struct {
	plan  Plan
	rng   *rand.Rand
	state map[int]*Fields // what each resource is now; nil when it is deleted
	chart map[int]bool
	next  int
	lists map[int][]int // practitioner → members
	sorts map[string]bool
}

func newBuilder(seed uint64) *builder {
	return &builder{rng: rand.New(rand.NewPCG(seed, 135)), state: map[int]*Fields{}, chart: map[int]bool{}, lists: map[int][]int{}, sorts: map[string]bool{}}
}

// family is a new family name. Names come in random order, so that a new member lands anywhere in
// its list, and no two are the same.
func (b *builder) family() string {
	for {
		s := fmt.Sprintf("Bench%010d", b.rng.Int64N(1e10))
		if !b.sorts[s] {
			b.sorts[s] = true
			return s
		}
	}
}

func (b *builder) date() string {
	start := time.Date(2020, 1, 1, 0, 0, 0, 0, time.UTC)
	for {
		s := start.Add(time.Duration(b.rng.Int64N(365*86400)) * time.Second).Format(time.RFC3339)
		if !b.sorts[s] {
			b.sorts[s] = true
			return s
		}
	}
}

func (b *builder) set(r int, f *Fields) Item {
	if before := b.state[r]; before != nil && before.Active {
		for _, gp := range before.GP {
			b.lists[gp] = slices.DeleteFunc(b.lists[gp], func(m int) bool { return m == r })
		}
	}
	if f != nil && f.Active {
		for _, gp := range f.GP {
			b.lists[gp] = append(b.lists[gp], r)
		}
	}
	b.state[r] = f
	return Item{R: r, Chart: b.chart[r], Set: f}
}

func (b *builder) patient(gp ...int) Item {
	r := b.next
	b.next++
	return b.set(r, &Fields{Active: true, GP: gp, Sort: b.family()})
}

func (b *builder) observation(patient int) Item {
	r := b.next
	b.next++
	b.chart[r] = true
	return b.set(r, &Fields{Subject: patient, Sort: b.date()})
}

// with changes a copy of what r is now.
func (b *builder) with(r int, change func(*Fields)) Item {
	f := *b.state[r]
	change(&f)
	return b.set(r, &f)
}

func (b *builder) step(at time.Duration, op string, items ...Item) {
	b.plan.Steps = append(b.plan.Steps, Step{N: len(b.plan.Steps), At: at, Op: op, Items: items})
}

func (b *builder) checkpoint(at time.Duration) {
	b.plan.Steps = append(b.plan.Steps, Step{N: len(b.plan.Steps), At: at, Op: "checkpoint", Checkpoint: true})
}

// worklists sets up n worklists of `size` patients each.
func (b *builder) worklists(n, size int) {
	b.plan.Practitioners = max(b.plan.Practitioners, n)
	for gp := range n {
		b.plan.Worklists = append(b.plan.Worklists, gp)
		for range size {
			b.plan.Setup = append(b.plan.Setup, b.patient(gp))
		}
	}
}

// churn plans the random stream at a rate: patients come, change, move and go, on worklists that
// stay about `size` long. `lists` says which worklists it writes to.
func (b *builder) churn(from, length time.Duration, rate float64, size int, lists []int) {
	total := int(rate * length.Seconds())
	inactive := map[int][]int{}
	for i := range total {
		at := from + time.Duration(float64(i)/rate*float64(time.Second))
		gp := lists[b.rng.IntN(len(lists))]
		members := b.lists[gp]
		pick := func() int { return members[b.rng.IntN(len(members))] }
		// A list that is too long loses members, and one that is too short gains them.
		dice := b.rng.IntN(100)
		grow, shrink := 25, 25
		if len(members) > size+size/5+2 {
			grow, shrink = 5, 45
		} else if len(members) < size-size/5 || len(members) < 2 {
			grow, shrink = 60, 0
		}
		switch {
		case dice < grow && len(inactive[gp]) > 0 && dice%2 == 0:
			r := inactive[gp][0]
			inactive[gp] = inactive[gp][1:]
			b.step(at, "reactivate", b.with(r, func(f *Fields) { f.Active = true }))
		case dice < grow || len(members) == 0:
			b.step(at, "create", b.patient(gp))
		case dice < grow+shrink && dice%5 == 0:
			b.step(at, "delete", b.set(pick(), nil))
		case dice < grow+shrink:
			r := pick()
			b.step(at, "deactivate", b.with(r, func(f *Fields) { f.Active = false }))
			inactive[gp] = append(inactive[gp], r)
		case dice < grow+shrink+10 && len(lists) > 1:
			to := lists[b.rng.IntN(len(lists))]
			b.step(at, "move", b.with(pick(), func(f *Fields) { f.GP = []int{to} }))
		case dice < grow+shrink+20 && len(members) > 1:
			// One leaves and one joins, in one commit. A view with only half of it is wrong.
			out := pick()
			leave := b.with(out, func(f *Fields) { f.Active = false })
			inactive[gp] = append(inactive[gp], out)
			b.step(at, "transaction", leave, b.patient(gp))
		case dice < grow+shrink+30:
			b.step(at, "rename", b.with(pick(), func(f *Fields) { f.Sort = b.family() }))
		default:
			b.step(at, "edit", b.with(pick(), func(*Fields) {}))
		}
	}
}
