package main

import (
	"testing"
	"time"
)

const ms = int64(time.Millisecond)

func patient(id string, v uint64, active bool) Resource {
	return Resource{Type: "Patient", ID: id, V: v, Active: active, GP: []string{"g"}, Sort: id}
}

// trial has three commits on one worklist: b joins (at 100 ms), b leaves (at 200), c joins (300).
// Each is acknowledged 10 ms after it is sent. States 0 and 2 are the same result: a alone.
func trial(t *testing.T) *Oracle {
	t.Helper()
	o := newOracle([]Query{newQuery("worklist:g")})
	o.Begin([]Resource{patient("a", 1, true)}, 0)
	commits := []Commit{
		{N: 3, TS: 4, Sent: 300 * ms, Acked: 310 * ms, Measured: true, Changes: []Resource{patient("c", 4, true)}},
		{N: 1, TS: 2, Sent: 100 * ms, Acked: 110 * ms, Measured: true, Changes: []Resource{patient("b", 2, true)}},
		{N: 2, TS: 3, Sent: 200 * ms, Acked: 210 * ms, Measured: true, Changes: []Resource{patient("b", 3, false)}},
	}
	if err := o.Replay(commits); err != nil {
		t.Fatal(err)
	}
	o.Finish()
	return o
}

func shown(at int64, add, rm []string, tokens ...string) Shown {
	v := newView(tokens, nil, 0)
	return Shown{Query: "worklist:g", At: at * ms, Kind: "view", Order: v.Order, Fingerprint: v.Fingerprint, Entries: len(tokens), Added: add, Removed: rm}
}

func judge(t *testing.T, lines ...Shown) *Verdict {
	t.Helper()
	v := newVerdict()
	if err := trial(t).Judge(v, lines, 0, 1000*ms, 1000*ms); err != nil {
		t.Fatal(err)
	}
	return v
}

func near(t *testing.T, what string, got time.Duration, want int64) {
	t.Helper()
	if d := got - time.Duration(want*ms); d < -time.Millisecond || d > time.Millisecond {
		t.Errorf("%s is %s, want %d ms", what, got, want)
	}
}

func TestAClientThatSeesEveryState(t *testing.T) {
	v := judge(t,
		shown(0, []string{"a"}, nil, "Patient/a@1"),
		shown(105, []string{"b"}, nil, "Patient/a@1", "Patient/b@2"), // before the acknowledgment
		shown(230, nil, []string{"b"}, "Patient/a@1"),
		shown(350, []string{"c"}, nil, "Patient/a@1", "Patient/c@4"))
	if v.Changes != 3 || v.Unseen != 0 || v.Wrong != 0 || v.Missed != 0 || v.Removals != 1 {
		t.Errorf("%+v", v)
	}
	// 0 ms for the first change, 20 ms for the second, 40 ms for the third.
	near(t, "time stale", v.Stale, 60)
	near(t, "the slowest view", time.Duration(v.FromAck.Millis(100)*float64(time.Millisecond)), 40)
	near(t, "the slowest view from the send", time.Duration(v.FromSend.Millis(100)*float64(time.Millisecond)), 50)
	near(t, "the removal", time.Duration(v.RemovalLatency.Millis(50)*float64(time.Millisecond)), 20)
}

// A poll that missed b coming and going shows the true result again as soon as b has left.
func TestAResultThatComesBack(t *testing.T) {
	v := judge(t,
		shown(0, []string{"a"}, nil, "Patient/a@1"),
		shown(500, []string{"c"}, nil, "Patient/a@1", "Patient/c@4"))
	near(t, "time stale", v.Stale, (200-110)+(500-310))
	if v.Changes != 3 || v.Unseen != 0 || v.Wrong != 0 || v.Removals != 0 {
		t.Errorf("%+v", v)
	}
}

// A client with no news of the removal keeps b, and every view with b in it is wrong.
func TestMissedRemoval(t *testing.T) {
	v := judge(t,
		shown(0, []string{"a"}, nil, "Patient/a@1"),
		shown(120, []string{"b"}, nil, "Patient/a@1", "Patient/b@2"),
		shown(320, []string{"c"}, nil, "Patient/a@1", "Patient/b@2", "Patient/c@4"))
	if v.Wrong != 1 || v.Missed != 1 || v.Unseen != 2 {
		t.Errorf("wrong %d missed %d unseen %d", v.Wrong, v.Missed, v.Unseen)
	}
	near(t, "time stale", v.Stale, 10+(1000-210))
}

func TestWrongOrder(t *testing.T) {
	v := judge(t, shown(0, []string{"a"}, nil, "Patient/a@1"), shown(120, []string{"b"}, nil, "Patient/b@2", "Patient/a@1"))
	if v.Wrong != 1 || v.WrongOrder != 1 {
		t.Errorf("wrong %d, in order only %d", v.Wrong, v.WrongOrder)
	}
}

func TestRecovery(t *testing.T) {
	v := judge(t,
		shown(0, []string{"a"}, nil, "Patient/a@1"),
		Shown{Query: "worklist:g", Kind: "drop", At: 290 * ms},
		Shown{Query: "worklist:g", Kind: "up", At: 400 * ms},
		shown(400, []string{"c"}, nil, "Patient/a@1", "Patient/c@4"))
	if v.Recovery.Count() != 1 || v.Unrecovered != 0 {
		t.Fatalf("%d recoveries, %d without", v.Recovery.Count(), v.Unrecovered)
	}
	near(t, "the recovery", time.Duration(v.Recovery.Millis(50)*float64(time.Millisecond)), 110)
}
