package main

import (
	"context"
	"errors"
	"fmt"
	"math/rand/v2"
	"net/http"
	"strconv"
	"strings"
	"sync/atomic"
	"time"

	refhir "github.com/hai-hq/refhir/clients/go"
)

// A 503 or a 429 says that the server did not act on the request. Before a cell measures, the
// harness sends such a request again: a refusal while clients connect or a checkpoint reads is
// not a result, and it must not stop the run.

// patienceFor bounds how long one request is sent again while the server refuses it.
var patienceFor = 2 * time.Minute

const (
	firstBackoff = 100 * time.Millisecond
	maxBackoff   = 5 * time.Second
)

// refusedError is an answer that the server refused without acting on the request.
type refusedError struct {
	status int
	asked  time.Duration // what Retry-After asked for, or zero
	msg    string
}

func (e *refusedError) Error() string { return e.msg }

func refusedStatus(status int) bool {
	return status == http.StatusServiceUnavailable || status == http.StatusTooManyRequests
}

// answerError is the error of an answer with an unexpected status.
func answerError(status int, h http.Header, msg string) error {
	if refusedStatus(status) {
		return &refusedError{status: status, asked: askedWait(h), msg: msg}
	}
	return errors.New(msg)
}

// askedWait reads Retry-After: a number of seconds, or an HTTP date. It is zero when the header is
// missing.
func askedWait(h http.Header) time.Duration {
	value := strings.TrimSpace(h.Get("Retry-After"))
	if seconds, err := strconv.Atoi(value); err == nil && seconds > 0 {
		return time.Duration(seconds) * time.Second
	}
	if when, err := http.ParseTime(value); err == nil {
		return max(0, time.Until(when))
	}
	return 0
}

// refusal reports whether err is a refusal, and the wait it asked for.
func refusal(err error) (time.Duration, bool) {
	var refused *refusedError
	if errors.As(err, &refused) {
		return refused.asked, true
	}
	var upgrade *refhir.UpgradeError
	if errors.As(err, &upgrade) && refusedStatus(upgrade.Status) {
		return upgrade.RetryAfter, true
	}
	return 0, false
}

// patiently runs do until the server does not refuse it. A nil retries sends nothing again. The
// waits grow, are at least what Retry-After asks for, and end at patienceFor.
func patiently(ctx context.Context, retries *atomic.Int64, do func() error) error {
	if retries == nil {
		return do()
	}
	deadline := time.Now().Add(patienceFor)
	backoff := firstBackoff
	for {
		err := do()
		asked, refused := refusal(err)
		if !refused {
			return err
		}
		wait := max(backoff, asked)
		// Clients refused at one moment do not all come back at the next.
		wait += rand.N(wait/2 + 1)
		if time.Now().Add(wait).After(deadline) {
			return fmt.Errorf("refused for %s: %w", patienceFor, err)
		}
		retries.Add(1)
		select {
		case <-time.After(wait):
		case <-ctx.Done():
			return ctx.Err()
		}
		backoff = min(2*backoff, maxBackoff)
	}
}
