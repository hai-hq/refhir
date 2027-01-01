// Package target is the ReFHIR a run measures: one the harness starts on this machine (--local),
// or one that bench/infra started on machines of its own, described by a targets file.
package target

import (
	"context"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"net/http"
	"os"
	"os/exec"
	"slices"
	"strings"
	"time"

	"github.com/hai-hq/refhir/bench/internal/host"
	"github.com/hai-hq/refhir/bench/internal/run"
	refhir "github.com/hai-hq/refhir/clients/go"
)

// The three backends every REST workload runs on.
const (
	SQLite           = "sqlite"
	Postgres         = "postgres"
	PostgresReplicas = "postgres-replicas"
)

// Target is a running ReFHIR and the machines it runs on.
type Target struct {
	Backend string `json:"backend"`
	// Primary takes writes. Reads go to each of Replicas in turn, or to Primary when there are none.
	Primary  string   `json:"primary"`
	Replicas []string `json:"replicas"`
	// PostgresURL is only for the statistics and the settings. It is never written to a result.
	PostgresURL string `json:"postgres_url,omitempty"`
	// Hosts maps a role to the address of the hostd on that machine.
	Hosts map[string]string `json:"hosts"`
	// NodeExporters maps a role to the address of its node exporter.
	NodeExporters map[string]string `json:"node_exporters"`
	// Variant names the configuration, when it is not the default one.
	Variant string `json:"variant,omitempty"`
	// DCRToken is set when SMART is on: the harness registers a client with it.
	DCRToken string `json:"dcr_token,omitempty"`
	// Imported is what `refhir import` loaded before the server started, when Options.Import was set.
	Imported *Imported `json:"-"`
	// Setup names the machines of a Suite D setup, such as medium-two (bench/infra/aws.sh).
	Setup string `json:"setup,omitempty"`
	// Tenants are the tenants the server serves from one Postgres database (--all-tenants), and
	// AdminToken creates them.
	Tenants    []string `json:"tenants,omitempty"`
	AdminToken string   `json:"admin_token,omitempty"`
	// ClusterSecret is the secret of the commit stream, when an arm turns it on.
	ClusterSecret string `json:"cluster_secret,omitempty"`
	// IgnoredSections are the config sections the server said it does not read.
	IgnoredSections []string `json:"ignored_sections,omitempty"`
	// Cleartext lets clients/go use http:// and ws:// to a host that is not loopback. bench/infra
	// sets it: its machines talk over a private network without TLS.
	Cleartext bool `json:"cleartext,omitempty"`

	local   *localServer
	token   *tokenSource
	restart string
}

// Local reports whether the harness started the server on this machine.
func (t *Target) Local() bool { return t.local != nil }

// Reads is where reads go.
func (t *Target) Reads() []string {
	if len(t.Replicas) > 0 {
		return t.Replicas
	}
	return []string{t.Primary}
}

// LiveOptions are the options of a clients/go connection to this target.
func (t *Target) LiveOptions() []refhir.Option {
	if t.Cleartext {
		return []refhir.Option{refhir.WithInsecureTransport()}
	}
	return nil
}

// Options are the command line flags every Go suite shares.
type Options struct {
	Local         bool
	Targets       string
	Bin           string
	Bundle        string
	Backend       string
	PostgresImage string
	PostgresURL   string
	Prepared      string
	Results       string
	// Reset is a command that puts the remote server in the state the next cells need. It gets
	// BENCH_STATE (empty or prepared), BENCH_VARIANT and BENCH_CONFIG, and rewrites the targets file.
	Reset string
	// Import lists folders that `refhir import` loads before a local server starts (bench/data).
	Import []string
	// Restart is a command that stops the remote primary and starts it again on the same database.
	// It gets BENCH_RESTART (soft or hard).
	Restart string
	// Tenants makes a local server serve these tenants from one Postgres database.
	Tenants []string
	Repeats int
	Warmup  time.Duration
	Window  time.Duration
}

// Flags adds the shared flags to fs.
func Flags(fs *flag.FlagSet) *Options {
	o := &Options{}
	fs.BoolVar(&o.Local, "local", false, "start ReFHIR on this machine; the results are marked local and are never published")
	fs.StringVar(&o.Targets, "targets", "", "file that describes the machines under test (see bench/infra)")
	fs.StringVar(&o.Reset, "reset", "", "with --targets: a command that restarts the server with another state or variant (bench/infra/reset.sh)")
	fs.StringVar(&o.Restart, "restart", "", "with --targets: a command that restarts the primary on the same database (bench/infra/restart.sh)")
	fs.Func("tenants", "with --local: serve these tenants from one Postgres database, such as t1,t2,t3", func(s string) error {
		o.Tenants = strings.FieldsFunc(s, func(r rune) bool { return r == ',' })
		return nil
	})
	fs.StringVar(&o.Bin, "refhir-bin", "../target/release/refhir", "with --local: the ReFHIR binary")
	fs.StringVar(&o.Bundle, "package-bundle", "", "with --local: the file made by `refhir package-bundle`; without one the R4 fixture is installed")
	fs.StringVar(&o.Backend, "backend", SQLite, "with --local: sqlite, postgres or postgres-replicas")
	fs.StringVar(&o.PostgresImage, "postgres-image", "postgres:17-alpine", "with --local: the image for a Postgres backend")
	fs.StringVar(&o.PostgresURL, "postgres-url", "", "with --local: an empty Postgres database to use instead of starting a container")
	fs.StringVar(&o.Prepared, "prepared", "", "with --local: a prepared database from bench/data (.sqlite, or .dump for Postgres)")
	fs.StringVar(&o.Results, "results", "results", "folder for the run's folder")
	fs.IntVar(&o.Repeats, "repeats", run.MinRepeats, "times to run each cell")
	fs.DurationVar(&o.Warmup, "warmup", 10*time.Second, "time each cell runs before it is measured")
	fs.DurationVar(&o.Window, "window", 60*time.Second, "time each cell is measured")
	return o
}

// Open starts or connects to the server the options name.
func Open(ctx context.Context, o *Options, variant Variant) (*Target, error) {
	switch {
	case o.Local && o.Targets != "":
		return nil, fmt.Errorf("--local and --targets exclude each other")
	case o.Local:
		return startLocal(ctx, o, variant)
	case o.Targets == "":
		return nil, fmt.Errorf("give --targets, or --local for a development run")
	}
	if o.Reset != "" {
		if err := reset(ctx, o, variant); err != nil {
			return nil, err
		}
	}
	data, err := os.ReadFile(o.Targets)
	if err != nil {
		return nil, err
	}
	t := &Target{}
	if err := json.Unmarshal(data, t); err != nil {
		return nil, fmt.Errorf("%s: %w", o.Targets, err)
	}
	if t.Variant != variant.Name {
		return nil, fmt.Errorf("%s describes the variant %q, and this cell needs %q: give --reset", o.Targets, t.Variant, variant.Name)
	}
	if env := os.Getenv("BENCH_POSTGRES_URL"); env != "" {
		t.PostgresURL = env
	}
	t.restart = o.Restart
	for _, base := range append([]string{t.Primary}, t.Replicas...) {
		if err := WaitReady(ctx, base, time.Minute); err != nil {
			return nil, err
		}
	}
	if err := t.signIn(ctx); err != nil {
		return nil, err
	}
	return t, t.EnsureTenants(ctx)
}

func reset(ctx context.Context, o *Options, variant Variant) error {
	state := "prepared"
	if variant.Empty {
		state = "empty"
	}
	smart := "0"
	if variant.SMART {
		smart = "1"
	}
	var env []string
	for key, value := range variant.Env {
		env = append(env, key+"="+value)
	}
	slices.Sort(env)
	var stderr strings.Builder
	cmd := exec.CommandContext(ctx, "sh", "-c", o.Reset)
	cmd.Stdout, cmd.Stderr = os.Stdout, io.MultiWriter(os.Stderr, &stderr)
	cmd.Env = append(os.Environ(), "BENCH_STATE="+state, "BENCH_VARIANT="+variant.Name, "BENCH_CONFIG="+BaseConfig+"\n"+variant.Config, "BENCH_SMART="+smart, "BENCH_TARGETS="+o.Targets,
		"BENCH_SERVER_ENV="+strings.Join(env, "\n"), "BENCH_SECRETS="+strings.Join(variant.Secrets, ","), "BENCH_TENANT_NAMES="+strings.Join(o.Tenants, ","))
	err := cmd.Run()
	var exit *exec.ExitError
	if errors.As(err, &exit) && exit.ExitCode() == refusedExit {
		return &RefusedError{Log: stderr.String()}
	}
	if err != nil {
		return fmt.Errorf("--reset: %w", err)
	}
	return nil
}

// PackagesOf names the FHIR packages a server starts with: the checksum of the bundle, or the
// fixture. A database prepared with other packages would install them again when it starts.
func PackagesOf(o *Options) (string, error) {
	if o.Bundle == "" {
		return "r4-fixture", nil
	}
	return run.FileSHA256(o.Bundle)
}

// ReadyAfter is how long the local server took from its start to /readyz.
func (t *Target) ReadyAfter() time.Duration { return t.local.readyAfter }

// Close stops what Open started.
func (t *Target) Close() {
	if t.local != nil {
		t.local.stop()
	}
}

// WaitReady waits until base answers /readyz with 200.
func WaitReady(ctx context.Context, base string, limit time.Duration) error {
	ctx, cancel := context.WithTimeout(ctx, limit)
	defer cancel()
	last := "no answer"
	for {
		req, err := http.NewRequestWithContext(ctx, http.MethodGet, base+"/readyz", nil)
		if err != nil {
			return err
		}
		resp, err := http.DefaultClient.Do(req)
		if err == nil {
			body, _ := io.ReadAll(io.LimitReader(resp.Body, 512))
			resp.Body.Close()
			if resp.StatusCode == http.StatusOK {
				return nil
			}
			last = string(body)
		}
		select {
		case <-ctx.Done():
			return fmt.Errorf("%s was not ready after %s: %s", base, limit, last)
		case <-time.After(20 * time.Millisecond):
		}
	}
}

func getJSON(ctx context.Context, url string, into any) error {
	ctx, cancel := context.WithTimeout(ctx, 5*time.Second)
	defer cancel()
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, url, nil)
	if err != nil {
		return err
	}
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		return err
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return fmt.Errorf("%s: HTTP %d", url, resp.StatusCode)
	}
	return json.NewDecoder(resp.Body).Decode(into)
}

// Describe fills in what the run records about the server, the database and the machines. Call it
// when the run starts, and Finish when it ends.
func (t *Target) Describe(ctx context.Context, r *run.Run) error {
	r.Local = r.Local || t.Local()
	r.Server.Backend, r.Server.Variant, r.Server.Replicas = t.Backend, t.Variant, len(t.Replicas)
	r.Machines = nil
	if t.local != nil {
		t.local.describe(r)
	} else {
		roles := []string{"server", "database", "load"}
		for role := range t.Hosts {
			if strings.HasPrefix(role, "replica") {
				roles = append(roles, role)
			}
		}
		for _, role := range roles {
			address, ok := t.Hosts[role]
			if !ok {
				continue
			}
			var facts host.Facts
			if err := getJSON(ctx, address+"/facts", &facts); err != nil {
				return fmt.Errorf("the hostd of the %s machine: %w", role, err)
			}
			facts.Machine.Role = role
			r.Machines = append(r.Machines, facts.Machine)
			if role == "server" && facts.Server != nil {
				r.Server.Version, r.Server.Commit = facts.Server.Version, facts.Server.Commit
				r.Server.Flags, r.Server.Config = facts.Server.Flags, facts.Server.Config
			}
			if role == "server" && facts.SQLite != nil {
				r.Database.JournalMode, r.Database.Synchronous = facts.SQLite.JournalMode, facts.SQLite.Synchronous
			}
		}
	}
	r.Database.Kind = "sqlite"
	if t.Backend != SQLite {
		r.Database.Kind = "postgres"
		settings, version, err := postgresSettings(ctx, t.PostgresURL)
		if err != nil {
			return fmt.Errorf("the Postgres settings: %w", err)
		}
		r.Database.Postgres, r.Database.Version = settings, version
	}
	size, err := t.DatabaseBytes(ctx)
	r.Database.BytesBefore = size
	return err
}

// Finish records what is read when the run ends: the clocks again, and the size of the database.
func (t *Target) Finish(ctx context.Context, r *run.Run) error {
	for i := range r.Machines {
		m := &r.Machines[i]
		if t.local != nil {
			m.ClockEnd = host.ClockOffset()
			continue
		}
		var facts host.Facts
		if err := getJSON(ctx, t.Hosts[m.Role]+"/facts", &facts); err != nil {
			return err
		}
		m.ClockEnd = facts.Machine.ClockStart
	}
	size, err := t.DatabaseBytes(ctx)
	r.Database.BytesAfter = size
	return err
}

// DatabaseBytes is the size of the database now.
func (t *Target) DatabaseBytes(ctx context.Context) (int64, error) {
	if t.Backend != SQLite {
		return postgresBytes(ctx, t.PostgresURL)
	}
	if t.local != nil {
		return host.FileBytes(t.local.sqlite), nil
	}
	var facts host.Facts
	if err := getJSON(ctx, t.Hosts["server"]+"/facts", &facts); err != nil || facts.SQLite == nil {
		return 0, err
	}
	return facts.SQLite.Bytes, nil
}

// Processes is what the server and database processes have used so far, by role and name.
func (t *Target) Processes(ctx context.Context) map[string]map[string]run.Process {
	if t.local != nil {
		return t.local.processes()
	}
	out := map[string]map[string]run.Process{}
	for role, address := range t.Hosts {
		var got map[string]run.Process
		if getJSON(ctx, address+"/processes", &got) == nil && len(got) > 0 {
			out[role] = got
		}
	}
	return out
}
