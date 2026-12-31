// Package run is the results schema: one run.json for each run. bench/README.md documents it.
package run

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"runtime"
	"slices"
	"strings"
	"time"
)

// SchemaVersion is the version of run.json. Raise it when a field changes its meaning or goes away.
const SchemaVersion = 1

// MinRepeats is how many times each cell runs before its result can be published.
const MinRepeats = 5

// MinAgentRuns is the same for a cell of Suite C.
const MinAgentRuns = 10

// Run is one run.json.
type Run struct {
	SchemaVersion int       `json:"schema_version"`
	ID            string    `json:"id"`
	Suite         string    `json:"suite"` // rest | sync | agents | replay
	StartedAt     time.Time `json:"started_at"`
	EndedAt       time.Time `json:"ended_at"`
	// Local is true when the parts of the run shared a machine. Its numbers are never published.
	Local    bool           `json:"local"`
	Harness  Harness        `json:"harness"`
	Server   Server         `json:"server"`
	Database Database       `json:"database"`
	Dataset  *Dataset       `json:"dataset,omitempty"`
	Machines []Machine      `json:"machines"`
	Settings map[string]any `json:"settings"`
	Cells    []*Cell        `json:"cells"`
	// Tier, Setup and Arm are set by the sub-suites of Suite D (bench/SUITE-D.md).
	Tier  string `json:"tier,omitempty"`
	Setup string `json:"setup,omitempty"`
	Arm   *Arm   `json:"arm,omitempty"`
	// Unfinished is true until the harness has run every cell. StopReason says why a run stopped
	// before its end.
	Unfinished bool   `json:"unfinished,omitempty"`
	StopReason string `json:"stop_reason,omitempty"`
	// Problems are the shared rules this run broke. A run with any is not published.
	Problems []string `json:"problems"`
}

// The status of an arm.
const (
	ArmRan    = "ran"
	ArmNotRun = "not run"
)

// Arm is the configuration a run of Suite D compared, and the options it turned on.
type Arm struct {
	Name    string      `json:"name"`
	Options []ArmOption `json:"options"`
	Status  string      `json:"status"`
	// Reason says why an arm did not run, such as an option the server does not have.
	Reason string `json:"reason,omitempty"`
}

// ArmOption is one option an arm turned on.
type ArmOption struct {
	Name    string `json:"name"`
	Config  string `json:"config,omitempty"`
	Version string `json:"version"`
}

// NotRun reports whether the run is an arm that did not run.
func (r *Run) NotRun() bool { return r.Arm != nil && r.Arm.Status == ArmNotRun }

// Harness is the code that made the run.
type Harness struct {
	Commit string `json:"commit"`
	// Dirty is true when bench/ or clients/ had uncommitted changes.
	Dirty bool   `json:"dirty"`
	Go    string `json:"go,omitempty"`
	Node  string `json:"node,omitempty"`
}

// Server is the ReFHIR under test.
type Server struct {
	Version  string            `json:"version"`
	Commit   string            `json:"commit"`
	Backend  string            `json:"backend"` // sqlite | postgres | postgres-replicas
	Variant  string            `json:"variant,omitempty"`
	Flags    []string          `json:"flags"`
	Env      map[string]string `json:"env,omitempty"`
	Config   string            `json:"config"`
	Replicas int               `json:"replicas"`
}

// Database is how durable and how large the database is.
type Database struct {
	Kind        string            `json:"kind"`
	Version     string            `json:"version,omitempty"`
	Postgres    map[string]string `json:"postgres_settings,omitempty"`
	JournalMode string            `json:"sqlite_journal_mode,omitempty"`
	Synchronous string            `json:"sqlite_synchronous,omitempty"`
	BytesBefore int64             `json:"bytes_before"`
	BytesAfter  int64             `json:"bytes_after"`
}

// Dataset names the data the run used.
type Dataset struct {
	Scale          string         `json:"scale"`
	Synthea        string         `json:"synthea"`
	Seed           int64          `json:"seed"`
	ManifestSHA256 string         `json:"manifest_sha256"`
	Resources      map[string]int `json:"resources"`
	TotalBytes     int64          `json:"total_bytes"`
}

// Machine is one host of the run.
type Machine struct {
	Role         string  `json:"role"` // server | replica | database | load
	Hostname     string  `json:"hostname"`
	Type         string  `json:"type"`
	Region       string  `json:"region"`
	Zone         string  `json:"zone"`
	Cores        int     `json:"cores"`
	MemoryBytes  int64   `json:"memory_bytes"`
	Disk         string  `json:"disk"`
	OS           string  `json:"os"`
	Kernel       string  `json:"kernel"`
	PricePerHour float64 `json:"price_per_hour,omitempty"`
	// PriceSource is api (the AWS Price List API) or table (bench/infra/prices.tsv). PriceDate is
	// the day of the lookup, or the day the table row was checked.
	PriceSource string `json:"price_source,omitempty"`
	PriceDate   string `json:"price_date,omitempty"`
	// ClockStart and ClockEnd are the offsets from the time source, in seconds, or null if unknown.
	ClockStart *float64 `json:"clock_offset_start_s"`
	ClockEnd   *float64 `json:"clock_offset_end_s"`
}

// Cell is one workload at one setting, measured once. Repeats of a cell share Name and Params.
type Cell struct {
	Name     string         `json:"name"`
	Workload string         `json:"workload"`
	Params   map[string]any `json:"params,omitempty"`
	Repeat   int            `json:"repeat"`
	WarmupS  float64        `json:"warmup_s"`
	WindowS  float64        `json:"window_s"`
	// Ops holds what was measured for each kind of request.
	Ops map[string]*Op `json:"ops,omitempty"`
	// Metrics holds single numbers, each named with its unit.
	Metrics map[string]float64 `json:"metrics,omitempty"`
	Samples []Sample           `json:"samples,omitempty"`
	Files   []string           `json:"files,omitempty"`
	Notes   []string           `json:"notes,omitempty"`
	// Problem says why the cell is not a result, such as a server that stopped during it.
	Problem string `json:"problem,omitempty"`
}

// Op is the result of one kind of request in the measured window.
type Op struct {
	Class string `json:"class"`
	// Planned requests were due in the window. Each one ends in Count, or is unfinished.
	Planned int64 `json:"planned"`
	Count   int64 `json:"count"`
	// InWindow is how many correct answers came back before the window closed. It is the number for
	// throughput: answers that came later show only that the server was behind.
	InWindow   int64 `json:"in_window"`
	Unfinished int64 `json:"unfinished"`
	// Errors counts every request that gave no correct answer: refused, failed, unfinished or wrong.
	Errors int64 `json:"errors"`
	// Wrong is the part of Errors whose response was a success with the wrong content.
	Wrong int64 `json:"wrong"`
	// Shed is the part of Errors the server refused on purpose with 503, to retry later.
	Shed         int64            `json:"shed"`
	Status       map[string]int64 `json:"status"`
	BytesIn      int64            `json:"bytes_in"`
	Latency      *Histogram       `json:"latency"`
	ErrorSamples []string         `json:"error_samples,omitempty"`
}

// Sample is one reading of the monitors.
type Sample struct {
	At     time.Time                  `json:"at"`
	Health map[string]json.RawMessage `json:"health,omitempty"`
	// Processes is keyed by role, then by process name.
	Processes map[string]map[string]Process `json:"processes,omitempty"`
	// Nodes holds the node exporter series the harness keeps, keyed by role.
	Nodes    map[string]map[string]float64 `json:"nodes,omitempty"`
	Postgres map[string]float64            `json:"postgres,omitempty"`
	// Disks holds the size of the folders each machine reports, such as the search index, keyed by
	// role and then by name.
	Disks map[string]map[string]int64 `json:"disks,omitempty"`
}

// Process is what one process has used.
type Process struct {
	PID        int     `json:"pid"`
	CPUSeconds float64 `json:"cpu_seconds"`
	RSSBytes   int64   `json:"rss_bytes"`
}

// New starts a run and makes its folder: <results>/<date>-<suite>-<tag>-<short commit>, with a
// number after it when that folder is taken. The tag names the setup or the backend, so that runs of
// one day on other machines get other names. It may be empty.
func New(results, suite, tag string) (*Run, string, error) {
	h := harness()
	now := time.Now().UTC()
	short := h.Commit
	if len(short) > 7 {
		short = short[:7]
	}
	parts := []string{now.Format("2006-01-02"), suite}
	if tag = cleanTag(tag); tag != "" {
		parts = append(parts, tag)
	}
	base := strings.Join(append(parts, short), "-")
	for n := 1; ; n++ {
		id := base
		if n > 1 {
			id = fmt.Sprintf("%s-%d", base, n)
		}
		dir := filepath.Join(results, id)
		if err := os.MkdirAll(results, 0o755); err != nil {
			return nil, "", err
		}
		err := os.Mkdir(dir, 0o755)
		if os.IsExist(err) {
			continue
		}
		if err != nil {
			return nil, "", err
		}
		return &Run{
			SchemaVersion: SchemaVersion, ID: id, Suite: suite, StartedAt: now, Harness: h,
			Settings: map[string]any{}, Problems: []string{}, Unfinished: true,
		}, dir, nil
	}
}

// Tag is the part of a run's name that tells its machines apart: the setup, then the backend when
// the setup does not end with it.
func Tag(setup, backend string) string {
	switch {
	case setup == "":
		return backend
	case backend == "" || setup == backend || strings.HasSuffix(setup, "-"+backend):
		return setup
	}
	return setup + "-" + backend
}

func cleanTag(tag string) string {
	tag = strings.Map(func(r rune) rune {
		switch {
		case r >= 'a' && r <= 'z', r >= '0' && r <= '9', r == '-':
			return r
		case r >= 'A' && r <= 'Z':
			return r - 'A' + 'a'
		}
		return '-'
	}, tag)
	return strings.Trim(tag, "-")
}

// Save checks the shared rules and writes run.json as a finished run.
func (r *Run) Save(dir string) error {
	r.Unfinished, r.StopReason = false, ""
	return r.write(dir)
}

// Checkpoint writes run.json as an unfinished run, after each cell, so that a run that stops keeps
// the cells it finished.
func (r *Run) Checkpoint(dir string) error {
	r.Unfinished = true
	return r.write(dir)
}

// Stop writes run.json as a run that stopped before its end, for the reason given.
func (r *Run) Stop(dir, reason string) error {
	r.StopReason = reason
	return r.Checkpoint(dir)
}

// write writes run.json through a temporary file, so that a reader never sees part of it.
func (r *Run) write(dir string) error {
	r.EndedAt = time.Now().UTC()
	r.Problems = append([]string{}, r.Check()...)
	data, err := json.MarshalIndent(r, "", " ")
	if err != nil {
		return err
	}
	tmp := filepath.Join(dir, "run.json.tmp")
	if err := os.WriteFile(tmp, append(data, '\n'), 0o644); err != nil {
		return err
	}
	return os.Rename(tmp, filepath.Join(dir, "run.json"))
}

// Measured is the cells that are results: every cell without a problem.
func (r *Run) Measured() []*Cell {
	return slices.DeleteFunc(slices.Clone(r.Cells), func(c *Cell) bool { return c.Problem != "" })
}

// Load reads <dir>/run.json.
func Load(dir string) (*Run, error) {
	data, err := os.ReadFile(filepath.Join(dir, "run.json"))
	if err != nil {
		return nil, err
	}
	var r Run
	if err := json.Unmarshal(data, &r); err != nil {
		return nil, fmt.Errorf("%s: %w", dir, err)
	}
	if r.SchemaVersion != SchemaVersion {
		return nil, fmt.Errorf("%s: schema version %d, and this harness reads version %d", dir, r.SchemaVersion, SchemaVersion)
	}
	return &r, nil
}

// Check lists the shared rules the run broke: the reasons its numbers cannot be published.
func (r *Run) Check() []string {
	var out []string
	add := func(format string, args ...any) { out = append(out, fmt.Sprintf(format, args...)) }
	if r.Suite == "agents" {
		return r.checkAgents()
	}
	if models, ok := r.Settings["models"]; ok && strings.Contains(fmt.Sprint(models), "rules") {
		add("the transcripts are not of a model")
	}
	if r.NotRun() {
		// It measured nothing: the report lists it with its reason.
		return out
	}
	if r.Unfinished {
		if r.StopReason != "" {
			add("the run stopped before its end: %s", r.StopReason)
		} else {
			add("the run is not finished")
		}
	}
	for _, c := range r.Cells {
		if c.Problem != "" {
			add("cell %s #%d is not a result: %s", c.Name, c.Repeat, c.Problem)
		}
	}
	if r.Local {
		add("the run is local: the server, the database and the load generator shared a machine")
	}
	if r.Harness.Dirty {
		add("the harness had uncommitted changes")
	}
	if r.Harness.Commit == "" {
		add("the harness commit is unknown")
	}
	if r.Server.Commit == "" {
		add("the ReFHIR commit is unknown")
	}
	switch r.Database.Kind {
	case "postgres":
		for _, name := range []string{"fsync", "synchronous_commit", "full_page_writes"} {
			if got := r.Database.Postgres[name]; got != "on" {
				add("Postgres ran with %s=%q, and results need on", name, got)
			}
		}
	case "sqlite":
		if s := r.Database.Synchronous; s != "FULL" && s != "EXTRA" {
			add("SQLite ran with synchronous=%q, and results need FULL", s)
		}
	default:
		add("the database is %q, which is not durable", r.Database.Kind)
	}
	hosts := map[string]string{}
	roles := map[string]bool{}
	for _, m := range r.Machines {
		roles[m.Role] = true
		if m.ClockStart == nil || m.ClockEnd == nil {
			add("the clock offset of the %s machine is unknown", m.Role)
		}
		if m.Type == "" {
			add("the machine type of the %s machine is unknown", m.Role)
		}
		if r.Suite == "rest" && m.Role != "load" && m.PricePerHour <= 0 {
			add("the hourly price of the %s machine is unknown, so the run has no cost", m.Role)
		}
		if other, shared := hosts[m.Hostname]; shared && !r.Local {
			add("the %s and the %s ran on one machine (%s)", other, m.Role, m.Hostname)
		}
		hosts[m.Hostname] = m.Role
	}
	needed := []string{"server", "load"}
	if !slices.ContainsFunc(r.Cells, func(c *Cell) bool { return c.Workload != "coldstart" }) {
		needed = needed[:1] // a start has no load
	}
	if r.Database.Kind == "postgres" {
		needed = append(needed, "database")
	}
	for _, role := range needed {
		if !roles[role] {
			add("no %s machine is recorded", role)
		}
	}
	repeats := map[string]int{}
	var order []string
	for _, c := range r.Cells {
		if repeats[c.Name] == 0 {
			order = append(order, c.Name)
		}
		repeats[c.Name]++
	}
	for _, name := range order {
		if n := repeats[name]; n < MinRepeats {
			add("cell %s ran %d times, and results need at least %d", name, n, MinRepeats)
		}
	}
	if len(r.Cells) == 0 {
		add("the run has no cells")
	}
	return out
}

// checkAgents has the rules of Suite C. Its results come from what a model does, not from how fast a
// machine is, so it has none about machines.
func (r *Run) checkAgents() []string {
	var out []string
	if r.Harness.Dirty || r.Harness.Commit == "" {
		out = append(out, "the harness had uncommitted changes, or its commit is unknown")
	}
	if r.Server.Commit == "" {
		out = append(out, "the ReFHIR commit is unknown")
	}
	if p := r.Settings["provider"]; p == nil || p == "none" || p == "recorded" {
		out = append(out, "the agent was not a model")
	}
	runs := map[string]int{}
	for _, c := range r.Cells {
		if c.Metrics["error"] != 1 {
			runs[c.Name]++
		} else {
			runs[c.Name] += 0
		}
	}
	few := 0
	for _, n := range runs {
		if n < MinAgentRuns {
			few++
		}
	}
	if few > 0 || len(runs) == 0 {
		out = append(out, fmt.Sprintf("%d of %d cells have fewer than %d runs that ended without an error", few, len(runs), MinAgentRuns))
	}
	return out
}

func harness() Harness {
	h := Harness{Go: runtime.Version()}
	h.Commit = git("rev-parse", "HEAD")
	root := git("rev-parse", "--show-toplevel")
	if root != "" {
		h.Dirty = git("-C", root, "status", "--porcelain", "--", "bench", "clients") != ""
	}
	// A load machine may hold only the binaries. The deploy script says what they were built from.
	if h.Commit == "" {
		h.Commit = os.Getenv("BENCH_HARNESS_COMMIT")
		h.Dirty = os.Getenv("BENCH_HARNESS_DIRTY") == "1"
	}
	return h
}

// FileSHA256 is the SHA-256 of a file, in hex.
func FileSHA256(path string) (string, error) {
	f, err := os.Open(path)
	if err != nil {
		return "", err
	}
	defer f.Close()
	sum := sha256.New()
	if _, err := io.Copy(sum, f); err != nil {
		return "", err
	}
	return hex.EncodeToString(sum.Sum(nil)), nil
}

// Key is a stable text form of a cell's parameters, such as "rate=100,threads=8".
func Key(params map[string]any, names ...string) string {
	parts := make([]string, 0, len(names))
	for _, name := range names {
		if value, ok := params[name]; ok {
			parts = append(parts, fmt.Sprintf("%s=%v", name, value))
		}
	}
	return strings.Join(parts, ",")
}
