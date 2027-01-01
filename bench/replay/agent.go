package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"slices"
	"strings"
	"sync/atomic"
	"time"

	"github.com/hai-hq/refhir/bench/internal/fhir"
	"github.com/hai-hq/refhir/bench/internal/load"
	"github.com/hai-hq/refhir/clients/go"
)

// maxAttempts is how often an agent tries a write that is refused here and was not in the
// recording. It reads everything again before each new try, as a refusal asks for.
const maxAttempts = 4

// world is one copy of a task's data. Agents that share it write the same records.
type world struct {
	ids     map[string]string // name → id
	changed atomic.Bool
}

func (t *task) seed(ctx context.Context, c *fhir.Client, uuid func() string) (*world, error) {
	pairs := make([]string, 0, 2*len(t.names))
	for _, name := range t.names {
		pairs = append(pairs, `"urn:bench:`+name+`"`, `"urn:uuid:`+uuid()+`"`)
	}
	body := strings.NewReplacer(pairs...).Replace(string(t.world))
	stored, err := transaction(ctx, c, body)
	if err != nil {
		return nil, fmt.Errorf("store the data of a task: %w", err)
	}
	w := &world{ids: map[string]string{}}
	for i, name := range t.names {
		w.ids[name] = stored[i]
	}
	return w, nil
}

// transaction returns the id of each entry.
func transaction(ctx context.Context, c *fhir.Client, body string) ([]string, error) {
	res, err := c.Write(ctx, http.MethodPost, "/", []byte(body), nil)
	if err != nil {
		return nil, err
	}
	if res.Status != http.StatusOK {
		return nil, fmt.Errorf("%d: %.300s", res.Status, res.Body)
	}
	var bundle struct {
		Entry []struct {
			Response struct {
				Location string `json:"location"`
			} `json:"response"`
		} `json:"entry"`
	}
	if err := json.Unmarshal(res.Body, &bundle); err != nil {
		return nil, err
	}
	var ids []string
	for _, e := range bundle.Entry {
		reference, _, _ := strings.Cut(e.Response.Location, "/_history/")
		ids = append(ids, reference[strings.LastIndex(reference, "/")+1:])
	}
	return ids, nil
}

func (w *world) fill(text string) string {
	var pairs []string
	for name, id := range w.ids {
		pairs = append(pairs, "{{"+name+"}}", id)
	}
	return strings.NewReplacer(pairs...).Replace(text)
}

// counts is what the agents of a cell saw.
type counts struct {
	held, pushes, lost                     atomic.Int64
	refusedAgain, refusedNew, notRefused   atomic.Int64
	retries, gaveUp, exhausted             atomic.Int64
	finished, writes, otherErrors, runtime atomic.Int64
}

type agent struct {
	trace *Trace
	world *world
	names names
	base  string
	dial  []refhir.Option
	http  *http.Client
	rest  *fhir.Client
	rec   *load.Recorder
	n     *counts

	session string
	calls   int
	live    *refhir.Client
}

// answer is the result of a tool call.
type answer struct {
	refused bool
	code    string
	text    string
	basis   []string
	bytes   int64
}

func (a *agent) rpc(ctx context.Context, method string, params any) (json.RawMessage, int64, error) {
	a.calls++
	body, err := json.Marshal(map[string]any{"jsonrpc": "2.0", "id": a.calls, "method": method, "params": params})
	if err != nil {
		return nil, 0, err
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, a.base+"/mcp", bytes.NewReader(body))
	if err != nil {
		return nil, 0, err
	}
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set("Accept", "application/json, text/event-stream")
	if a.session != "" {
		req.Header.Set("Mcp-Session-Id", a.session)
		req.Header.Set("Mcp-Protocol-Version", "2025-11-25")
	}
	res, err := a.http.Do(req)
	if err != nil {
		return nil, 0, err
	}
	defer res.Body.Close()
	text, err := io.ReadAll(res.Body)
	if err != nil {
		return nil, 0, err
	}
	if id := res.Header.Get("Mcp-Session-Id"); id != "" {
		a.session = id
	}
	var message struct {
		Result json.RawMessage `json:"result"`
		Error  *struct {
			Message string `json:"message"`
		} `json:"error"`
	}
	if err := json.Unmarshal(text, &message); err != nil {
		return nil, 0, fmt.Errorf("%s: %d: %.200s", method, res.StatusCode, text)
	}
	if message.Error != nil {
		return nil, 0, fmt.Errorf("%s: %s", method, message.Error.Message)
	}
	if message.Result == nil {
		return nil, 0, fmt.Errorf("%s: %d: %.200s", method, res.StatusCode, text)
	}
	return message.Result, int64(len(text)), nil
}

func (a *agent) call(ctx context.Context, tool string, input map[string]any) (answer, error) {
	result, size, err := a.rpc(ctx, "tools/call", map[string]any{"name": tool, "arguments": input})
	if err != nil {
		return answer{}, err
	}
	var r struct {
		IsError    bool `json:"isError"`
		Structured struct {
			Basis   []string `json:"basis"`
			Outcome struct {
				Issue []struct {
					Code        string `json:"code"`
					Diagnostics string `json:"diagnostics"`
				} `json:"issue"`
			} `json:"outcome"`
		} `json:"structuredContent"`
	}
	if err := json.Unmarshal(result, &r); err != nil {
		return answer{}, err
	}
	out := answer{refused: r.IsError, basis: r.Structured.Basis, bytes: size}
	if issues := r.Structured.Outcome.Issue; len(issues) > 0 {
		out.code, out.text = issues[0].Code, issues[0].Diagnostics
	}
	return out, nil
}

// open connects the agent and opens its live queries.
func (a *agent) open(ctx context.Context) error {
	a.names = names{}
	for name, recorded := range a.trace.IDs {
		a.names[recorded] = a.world.ids[name]
	}
	if _, _, err := a.rpc(ctx, "initialize", map[string]any{"protocolVersion": "2025-11-25", "capabilities": map[string]any{}, "clientInfo": map[string]any{"name": "refhir-bench-replay", "version": "1"}}); err != nil {
		return err
	}
	if len(a.trace.Live) == 0 {
		return nil
	}
	var err error
	if a.live, err = refhir.Dial(ctx, a.base, append(slices.Clone(a.dial), refhir.WithHTTPClient(a.http))...); err != nil {
		return err
	}
	for _, recorded := range a.trace.Live {
		kind, query, _ := strings.Cut(a.names.text(recorded), "?")
		values, err := url.ParseQuery(query)
		if err != nil {
			return err
		}
		args := map[string]any{}
		for name := range values {
			args[name] = values.Get(name)
		}
		watch, err := a.live.Watch(ctx, kind+"/search", args)
		if err != nil {
			return fmt.Errorf("live query %s?%s: %w", kind, query, err)
		}
		a.n.held.Add(1)
		go a.follow(ctx, watch, kind+"/search", args)
	}
	return nil
}

// follow counts the pushes of a live query. One that ends with a transient error is asked again,
// as docs/sync-protocol.md says.
func (a *agent) follow(ctx context.Context, watch *refhir.Watch, path string, args map[string]any) {
	defer a.n.held.Add(-1)
	for {
		_, err := watch.Next(ctx)
		if err == nil {
			a.n.pushes.Add(1)
			continue
		}
		var failed *refhir.QueryError
		if ctx.Err() != nil || !errors.As(err, &failed) || failed.Code != refhir.CodeTransient {
			return
		}
		a.n.lost.Add(1)
		if watch, err = a.live.Watch(ctx, path, args); err != nil {
			return
		}
	}
}

func (a *agent) close() {
	if a.live != nil {
		_ = a.live.Close()
	}
}

func (a *agent) record(op, class string, planned time.Time, ans answer, err error) {
	res := load.Result{Op: op, Class: class, Status: http.StatusOK, Bytes: ans.bytes}
	if err != nil {
		res.Status, res.Err = 0, err.Error()
	}
	a.rec.Add(res, time.Since(planned))
}

// play does what the recording did, with the pauses of the recording.
func (a *agent) play(ctx context.Context, start time.Time, speed float64) error {
	at := start
	var reads []event
	for _, e := range a.trace.Events {
		at = at.Add(time.Duration(float64(e.after) / speed))
		select {
		case <-time.After(time.Until(at)):
		case <-ctx.Done():
			return ctx.Err()
		}
		if e.other {
			// The other actor changes a shared world once.
			if a.world.changed.CompareAndSwap(false, true) {
				_, err := transaction(ctx, a.rest, a.world.fill(string(a.trace.task.changes[a.trace.change])))
				a.record("other actor", "write", at, answer{}, err)
				if err != nil {
					return fmt.Errorf("the other actor: %w", err)
				}
			}
			at = time.Now()
			continue
		}
		if err := a.do(ctx, e, at, reads); err != nil {
			return err
		}
		if !e.write {
			reads = append(reads, e)
		}
		// The model starts to think when it has the answer.
		at = time.Now()
	}
	a.n.finished.Add(1)
	return nil
}

func (a *agent) do(ctx context.Context, e event, planned time.Time, reads []event) error {
	for attempt := 1; ; attempt++ {
		ans, err := a.send(ctx, e, planned)
		if err != nil {
			a.n.runtime.Add(1)
			return err
		}
		if !e.write {
			if ans.refused != e.refused {
				a.n.otherErrors.Add(1)
			}
			return nil
		}
		conflict := ans.refused && ans.code == "conflict"
		if conflict && strings.Contains(ans.text, "retries exhausted") {
			a.n.exhausted.Add(1)
		}
		switch {
		case !ans.refused:
			a.n.writes.Add(1)
			if e.refused {
				a.n.notRefused.Add(1)
			}
			return nil
		case e.refused:
			a.n.refusedAgain.Add(1)
			return nil // the recording goes on with what the agent did about it
		case !conflict:
			a.n.otherErrors.Add(1)
			return nil
		}
		a.n.refusedNew.Add(1)
		if attempt == maxAttempts {
			a.n.gaveUp.Add(1)
			return nil
		}
		for _, read := range reads {
			if _, err := a.send(ctx, read, time.Now()); err != nil {
				return err
			}
		}
		a.n.retries.Add(1)
		planned = time.Now()
	}
}

func (a *agent) send(ctx context.Context, e event, planned time.Time) (answer, error) {
	input, err := a.names.translate(e.input)
	if err != nil {
		return answer{}, err
	}
	if !a.trace.Basis {
		delete(input, "basis")
	}
	ans, err := a.call(ctx, e.tool, input)
	op, class := e.tool, "read"
	if e.write {
		class = "write"
	}
	if ans.refused {
		op, class = op+" refused", "refused"
	}
	a.record(op, class, planned, ans, err)
	if err == nil && !ans.refused {
		a.names.learn(e.basis, ans.basis)
	}
	return ans, err
}
