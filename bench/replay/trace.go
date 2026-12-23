package main

import (
	"compress/gzip"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"time"
)

// Transcript is the part of a Suite C transcript (bench/agents/src/run.ts) that a replay needs.
type Transcript struct {
	Task      string `json:"task"`
	Arm       string `json:"arm"`
	Moment    string `json:"moment"`
	Relevance string `json:"relevance"`
	Model     struct {
		ID string `json:"id"`
	} `json:"model"`
	IDs   map[string]string `json:"ids"`
	Live  []string          `json:"live"`
	Steps []struct {
		Calls []struct {
			Name    string         `json:"name"`
			Input   map[string]any `json:"input"`
			Write   bool           `json:"write"`
			At      float64        `json:"at"`
			Ms      float64        `json:"ms"`
			Refused bool           `json:"refused"`
			Code    string         `json:"code"`
		} `json:"calls"`
		Answers []struct {
			Basis []string `json:"basis"`
		} `json:"answers"`
	} `json:"steps"`
	Perturbation *struct {
		At float64 `json:"at"`
	} `json:"perturbation"`
}

// event is one thing a trace does: a tool call, or the write of the other actor.
type event struct {
	// after is how long the agent waited since its last event ended: the time the model took.
	after   time.Duration
	other   bool
	tool    string
	input   map[string]any
	write   bool
	refused bool
	code    string
	basis   []string // what the recorded answer held
}

// Trace is a transcript, ready to play.
type Trace struct {
	Name   string
	Model  string
	Basis  bool
	IDs    map[string]string
	Live   []string
	Events []event
	task   *task
	change string
}

// task is the data of a task, and the changes of its other actor.
type task struct {
	world   []byte
	names   []string // the name of each entry of the world, in order
	changes map[string][]byte
}

func readTask(folder string) (*task, error) {
	t := &task{changes: map[string][]byte{}}
	var err error
	if t.world, err = os.ReadFile(filepath.Join(folder, "world.json")); err != nil {
		return nil, err
	}
	var world struct {
		Entry []struct {
			FullURL string `json:"fullUrl"`
		} `json:"entry"`
	}
	if err := json.Unmarshal(t.world, &world); err != nil {
		return nil, fmt.Errorf("%s/world.json: %w", folder, err)
	}
	for _, e := range world.Entry {
		t.names = append(t.names, strings.TrimPrefix(e.FullURL, "urn:bench:"))
	}
	text, err := os.ReadFile(filepath.Join(folder, "perturbation.json"))
	if err != nil {
		return nil, err
	}
	var parts map[string]json.RawMessage
	if err := json.Unmarshal(text, &parts); err != nil {
		return nil, fmt.Errorf("%s/perturbation.json: %w", folder, err)
	}
	for _, relevance := range []string{"irrelevant", "relevant", "blocking"} {
		var change struct {
			Bundle json.RawMessage `json:"bundle"`
		}
		if parts[relevance] != nil {
			if err := json.Unmarshal(parts[relevance], &change); err != nil {
				return nil, fmt.Errorf("%s/perturbation.json: %w", folder, err)
			}
			t.changes[relevance] = change.Bundle
		}
	}
	return t, nil
}

// readTraces reads every transcript that the patterns name. A folder stands for the files in it.
func readTraces(patterns []string, tasksFolder string) ([]*Trace, error) {
	var files []string
	for _, pattern := range patterns {
		if info, err := os.Stat(pattern); err == nil && info.IsDir() {
			pattern = filepath.Join(pattern, "*.json.gz")
		}
		found, err := filepath.Glob(pattern)
		if err != nil {
			return nil, err
		}
		files = append(files, found...)
	}
	if len(files) == 0 {
		return nil, fmt.Errorf("no transcripts: name the transcripts folder of a Suite C run with --traces")
	}
	slices.Sort(files)
	tasks := map[string]*task{}
	var out []*Trace
	for _, file := range files {
		t, err := readTranscript(file)
		if err != nil {
			return nil, fmt.Errorf("%s: %w", file, err)
		}
		if tasks[t.Task] == nil {
			if tasks[t.Task], err = readTask(filepath.Join(tasksFolder, t.Task)); err != nil {
				return nil, err
			}
		}
		trace := newTrace(strings.TrimSuffix(filepath.Base(file), ".json.gz"), t)
		trace.task = tasks[t.Task]
		out = append(out, trace)
	}
	return out, nil
}

func readTranscript(file string) (*Transcript, error) {
	f, err := os.Open(file)
	if err != nil {
		return nil, err
	}
	defer f.Close()
	unzipped, err := gzip.NewReader(f)
	if err != nil {
		return nil, err
	}
	var t Transcript
	return &t, json.NewDecoder(unzipped).Decode(&t)
}

func newTrace(name string, t *Transcript) *Trace {
	out := &Trace{Name: name, Model: t.Model.ID, Basis: strings.Contains(t.Arm, "basis"), IDs: t.IDs, Live: t.Live, change: t.Relevance}
	last := 0.0
	wait := func(at float64) time.Duration { return time.Duration(max(0, at-last) * float64(time.Millisecond)) }
	pending := t.Perturbation
	fire := func() {
		out.Events = append(out.Events, event{after: wait(pending.At), other: true})
		last, pending = max(last, pending.At), nil
	}
	for _, step := range t.Steps {
		for i, call := range step.Calls {
			if pending != nil && pending.At <= call.At {
				fire()
			}
			e := event{after: wait(call.At), tool: call.Name, input: call.Input, write: call.Write, refused: call.Refused, code: call.Code}
			if i < len(step.Answers) {
				e.basis = step.Answers[i].Basis
			}
			out.Events = append(out.Events, e)
			last = call.At + call.Ms
		}
	}
	if pending != nil {
		fire()
	}
	return out
}

// names is what the ids and versions of a recording are in this database.
type names map[string]string

func splitToken(token string) (reference, id string) {
	reference, _, _ = strings.Cut(token, "@")
	_, id, _ = strings.Cut(reference, "/")
	return reference, id
}

// learn matches what a recorded answer held with what this one holds. A record whose id is known
// is matched by it. The others are matched in order among those of one type: the order of a result
// can depend on the ids, and those differ here.
func (n names) learn(recorded, now []string) {
	at := map[string]string{} // reference → token, of what is here
	for _, token := range now {
		reference, _ := splitToken(token)
		at[reference] = token
	}
	taken := map[string]bool{}
	var unknown []string
	for _, token := range recorded {
		reference, id := splitToken(token)
		kind, _, _ := strings.Cut(reference, "/")
		if n[id] == "" {
			unknown = append(unknown, token)
			continue
		}
		here := kind + "/" + n[id]
		taken[here] = true
		if at[here] != "" {
			n[token] = at[here]
		}
	}
	for _, token := range unknown {
		reference, id := splitToken(token)
		kind, _, _ := strings.Cut(reference, "/")
		for _, candidate := range now {
			here, newID := splitToken(candidate)
			if taken[here] || !strings.HasPrefix(here, kind+"/") {
				continue
			}
			taken[here] = true
			n[token], n[id] = candidate, newID
			break
		}
	}
}

// translate rewrites a recorded value. A resource that repeats its old meta.versionId gets the
// version it has here.
func (n names) translate(input map[string]any) (map[string]any, error) {
	if resource, ok := input["resource"].(map[string]any); ok {
		if meta, ok := resource["meta"].(map[string]any); ok && meta["versionId"] != nil {
			if now := n[fmt.Sprintf("%v/%v@%v", resource["resourceType"], resource["id"], meta["versionId"])]; now != "" {
				_, version, _ := strings.Cut(now, "@")
				meta, resource = copied(meta), copied(resource)
				meta["versionId"] = version
				resource["meta"] = meta
				input = copied(input)
				input["resource"] = resource
			}
		}
	}
	text, err := json.Marshal(input)
	if err != nil {
		return nil, err
	}
	var out map[string]any
	return out, json.Unmarshal([]byte(n.text(string(text))), &out)
}

func copied(m map[string]any) map[string]any {
	out := make(map[string]any, len(m))
	for k, v := range m {
		out[k] = v
	}
	return out
}

func (n names) text(s string) string {
	from := make([]string, 0, len(n))
	for old := range n {
		from = append(from, old)
	}
	// The longest first, so that a token goes before the id inside it.
	slices.SortFunc(from, func(a, b string) int { return len(b) - len(a) })
	pairs := make([]string, 0, 2*len(from))
	for _, old := range from {
		pairs = append(pairs, old, n[old])
	}
	return strings.NewReplacer(pairs...).Replace(s)
}
