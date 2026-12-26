package main

import (
	"time"

	"github.com/hai-hq/refhir/bench/internal/run"
)

// Seen is one change a consumer read: Type/id/version, and when it read it.
type Seen struct {
	Key string    `json:"key"`
	At  time.Time `json:"at"`
}

// Result is how one consumer's changes compare with the writes the server confirmed.
type Result struct {
	// Lost are confirmed writes the consumer never read.
	Lost int
	// Duplicates are changes read more than once. Only the ones read again after the failure are
	// allowed: a consumer that resumes from its last checkpoint may read a few twice.
	Duplicates, EarlyDuplicates int
	// Unconfirmed are changes read that no confirmed write made, such as a write in flight when
	// the server was killed.
	Unconfirmed int
	// Lag is the time from the write's confirmation to the read.
	Lag *run.Histogram
}

// Check compares what a consumer read with the confirmed writes. failure is when the server was
// stopped, or the zero time when it was not.
func Check(acked map[string]time.Time, seen []Seen, failure time.Time) Result {
	out := Result{Lag: run.NewHistogram()}
	first := map[string]bool{}
	for _, s := range seen {
		if first[s.Key] {
			out.Duplicates++
			if failure.IsZero() || s.At.Before(failure) {
				out.EarlyDuplicates++
			}
			continue
		}
		first[s.Key] = true
		at, ok := acked[s.Key]
		if !ok {
			out.Unconfirmed++
			continue
		}
		out.Lag.Record(max(0, s.At.Sub(at)))
	}
	for key := range acked {
		if !first[key] {
			out.Lost++
		}
	}
	return out
}
