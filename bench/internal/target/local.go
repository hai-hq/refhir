package target

import (
	"bytes"
	"context"
	"crypto/rand"
	"encoding/hex"
	"fmt"
	"io"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"strconv"
	"strings"
	"syscall"
	"time"

	"github.com/hai-hq/refhir/bench/internal/host"
	"github.com/hai-hq/refhir/bench/internal/run"
)

// Variant is a configuration of the server that differs from the default.
type Variant struct {
	Name string
	// Config is TOML added to the benchmark's config file.
	Config string
	// SMART turns SMART on, with a client the harness registers.
	SMART bool
	// Empty starts from an empty database even when a prepared one was given.
	Empty bool
}

// Default is the configuration every suite runs unless it says otherwise.
var Default = Variant{}

// FeatureVariants are the configurations of the feature cost workload.
var FeatureVariants = []Variant{
	Default,
	{Name: "audit-off", Config: "[audit]\nenabled = false\n"},
	{Name: "metering-off", Config: "[metering]\nenabled = false\n"},
	{Name: "audit-and-metering-off", Config: "[audit]\nenabled = false\n\n[metering]\nenabled = false\n"},
	{Name: "smart-on", SMART: true},
}

// BaseConfig is the config file of every benchmark server, before a variant's lines. A remote server
// gets the same text through --reset. The largest Synthea Bundle is past the default
// request limit, and Suite B's hook receiver is on a private address. A write that names what it rests
// on is checked in any case; bench/replay also plays agents that do not name it.
const BaseConfig = `[server]
max_request_bytes = 268435456

[features]
subscription_private_endpoints = true

[mcp]
writes = true
write_types = ["Appointment", "Communication", "Composition", "DocumentReference", "MedicationRequest", "Observation", "ServiceRequest", "Slot", "Task"]
approval = false
require_basis = false
`

type localServer struct {
	dir       string
	sqlite    string
	config    string
	flags     []string
	procs     []*exec.Cmd
	names     []string // the role of each process
	container string
	bin       string
	fixture   string
	// readyAfter is how long the primary took from its start to /readyz.
	readyAfter time.Duration
}

func startLocal(ctx context.Context, o *Options, variant Variant) (*Target, error) {
	bin, err := filepath.Abs(o.Bin)
	if err != nil {
		return nil, err
	}
	if _, err := os.Stat(bin); err != nil {
		return nil, fmt.Errorf("no ReFHIR binary (build it with `cargo build --release -p refhir`): %w", err)
	}
	dir, err := os.MkdirTemp("", "refhir-bench-")
	if err != nil {
		return nil, err
	}
	l := &localServer{dir: dir, bin: bin}
	t := &Target{Backend: o.Backend, Variant: variant.Name, local: l}
	ok := false
	defer func() {
		if !ok {
			l.stop()
		}
	}()

	config := BaseConfig
	if variant.Config != "" {
		config += "\n" + variant.Config
	}
	if o.Bundle != "" {
		bundle, err := filepath.Abs(o.Bundle)
		if err != nil {
			return nil, err
		}
		config += fmt.Sprintf("\n[conformance]\npackage_bundle = %q\n", bundle)
	} else {
		l.fixture, err = r4Fixture()
		if err != nil {
			return nil, err
		}
	}
	l.config = filepath.Join(dir, "refhir.toml")
	if err := os.WriteFile(l.config, []byte(config), 0o600); err != nil {
		return nil, err
	}
	prepared := o.Prepared
	if variant.Empty {
		prepared = ""
	}
	if prepared != "" {
		packages, err := PackagesOf(o)
		if err != nil {
			return nil, err
		}
		made, err := os.ReadFile(prepared + ".packages")
		if err != nil {
			return nil, fmt.Errorf("%s does not say which packages it was prepared with: %w", prepared, err)
		}
		if string(made) != packages {
			return nil, fmt.Errorf("%s was prepared with the packages %s, and this server has %s: give the same --package-bundle", prepared, made, packages)
		}
	}

	var database []string
	switch o.Backend {
	case SQLite:
		l.sqlite = filepath.Join(dir, "refhir.sqlite")
		if prepared != "" {
			if err := copyFile(prepared, l.sqlite); err != nil {
				return nil, err
			}
		}
		database = []string{"--sqlite", l.sqlite}
	case Postgres, PostgresReplicas:
		t.PostgresURL = o.PostgresURL
		if t.PostgresURL == "" {
			if t.PostgresURL, err = l.startPostgres(ctx, o.PostgresImage, prepared); err != nil {
				return nil, err
			}
		} else if prepared != "" {
			return nil, fmt.Errorf("--prepared restores into the container the harness starts: restore the dump into --postgres-url yourself")
		}
		database = []string{"--postgres", t.PostgresURL}
	default:
		return nil, fmt.Errorf("no backend %q", o.Backend)
	}
	if len(o.Import) > 0 {
		if t.Imported, err = l.runImport(ctx, database, o.Import); err != nil {
			return nil, err
		}
	}
	flags := database
	if variant.SMART {
		t.DCRToken = randomHex()
		flags = append(flags, "--smart", "--smart-demo-login", "--smart-dcr-token", t.DCRToken, "--smart-confidential-secret", randomHex())
	}
	if t.Primary, err = l.start(ctx, "server", flags); err != nil {
		return nil, err
	}
	if o.Backend == PostgresReplicas {
		for n := 1; n <= 2; n++ {
			base, err := l.start(ctx, fmt.Sprintf("replica%d", n), append(append([]string{}, database...), "--role", "replica", "--primary-url", t.Primary))
			if err != nil {
				return nil, err
			}
			t.Replicas = append(t.Replicas, base)
		}
	}
	if err := t.signIn(ctx); err != nil {
		return nil, err
	}
	ok = true
	return t, nil
}

// start runs one ReFHIR process and waits until it is ready.
func (l *localServer) start(ctx context.Context, name string, flags []string) (string, error) {
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		return "", err
	}
	address := listener.Addr().String()
	listener.Close()
	args := append([]string{"--config", l.config, "--bind", address, "--export-dir", filepath.Join(l.dir, "export")}, flags...)
	if l.fixture != "" && !strings.HasPrefix(name, "replica") {
		args = append(args, "--package", l.fixture)
	}
	log, err := os.Create(filepath.Join(l.dir, name+".log"))
	if err != nil {
		return "", err
	}
	defer log.Close()
	cmd := exec.Command(l.bin, args...)
	cmd.Dir, cmd.Stdout, cmd.Stderr = l.dir, log, log
	cmd.Env = os.Environ()
	if l.fixture != "" {
		cmd.Env = append(cmd.Env, "REFHIR_SKIP_DEFAULT_PACKAGES=1")
	}
	started := time.Now()
	if err := cmd.Start(); err != nil {
		return "", err
	}
	l.procs, l.names = append(l.procs, cmd), append(l.names, name)
	if name == "server" {
		l.flags = host.RedactFlags(args)
	}
	base := "http://" + address
	if err := WaitReady(ctx, base, 3*time.Minute); err != nil {
		return "", fmt.Errorf("%w\n%s", err, tail(log.Name()))
	}
	if name == "server" {
		l.readyAfter = time.Since(started)
	}
	return base, nil
}

// Imported is what `refhir import` did.
type Imported struct {
	Resources int64
	Seconds   float64
}

var importedLine = regexp.MustCompile(`imported (\d+) resources`)

// runImport loads dirs into the database with `refhir import`, before the server starts. Its
// progress goes to stderr and to import.log.
func (l *localServer) runImport(ctx context.Context, database, dirs []string) (*Imported, error) {
	args := append([]string{"import", "--config", l.config}, database...)
	if l.fixture != "" {
		args = append(args, "--package", l.fixture)
	}
	args = append(args, dirs...)
	log, err := os.Create(filepath.Join(l.dir, "import.log"))
	if err != nil {
		return nil, err
	}
	defer log.Close()
	var out bytes.Buffer
	cmd := exec.CommandContext(ctx, l.bin, args...)
	cmd.Dir, cmd.Stdout, cmd.Stderr = l.dir, io.MultiWriter(&out, os.Stdout), io.MultiWriter(log, os.Stderr)
	cmd.Env = os.Environ()
	if l.fixture != "" {
		cmd.Env = append(cmd.Env, "REFHIR_SKIP_DEFAULT_PACKAGES=1")
	}
	started := time.Now()
	if err := cmd.Run(); err != nil {
		return nil, fmt.Errorf("refhir import: %w", err)
	}
	found := importedLine.FindStringSubmatch(out.String())
	if found == nil {
		return nil, fmt.Errorf("refhir import did not say how many resources it loaded: %q", out.String())
	}
	resources, err := strconv.ParseInt(found[1], 10, 64)
	if err != nil {
		return nil, err
	}
	return &Imported{Resources: resources, Seconds: time.Since(started).Seconds()}, nil
}

// startPostgres runs Postgres in a container with the settings a published run needs.
func (l *localServer) startPostgres(ctx context.Context, image, dump string) (string, error) {
	password := randomHex()
	l.container = "refhir-bench-" + randomHex()[:12]
	args := []string{"run", "-d", "--name", l.container, "-p", "127.0.0.1::5432", "-e", "POSTGRES_PASSWORD=" + password, "-e", "POSTGRES_DB=refhir"}
	if dump != "" {
		abs, err := filepath.Abs(dump)
		if err != nil {
			return "", err
		}
		args = append(args, "-v", abs+":/refhir.dump:ro")
	}
	args = append(args, image, "-c", "fsync=on", "-c", "synchronous_commit=on", "-c", "max_connections=200",
		"-c", "shared_buffers=1GB", "-c", "shared_preload_libraries=pg_stat_statements")
	if out, err := exec.CommandContext(ctx, "docker", args...).CombinedOutput(); err != nil {
		return "", fmt.Errorf("docker run: %w: %s", err, out)
	}
	port, err := exec.CommandContext(ctx, "docker", "port", l.container, "5432/tcp").Output()
	if err != nil {
		return "", fmt.Errorf("docker port: %w", err)
	}
	address := strings.TrimSpace(strings.SplitN(string(port), "\n", 2)[0])
	url := fmt.Sprintf("postgres://postgres:%s@%s/refhir", password, address)
	if err := waitPostgres(ctx, url); err != nil {
		return "", err
	}
	if dump != "" {
		if out, err := exec.CommandContext(ctx, "docker", "exec", l.container, "pg_restore", "-U", "postgres", "-d", "refhir", "-j", "4", "/refhir.dump").CombinedOutput(); err != nil {
			return "", fmt.Errorf("pg_restore: %w: %s", err, out)
		}
	}
	return url, nil
}

func (l *localServer) stop() {
	for i := len(l.procs) - 1; i >= 0; i-- {
		cmd := l.procs[i]
		_ = cmd.Process.Signal(syscall.SIGTERM)
		done := make(chan struct{})
		go func() { _ = cmd.Wait(); close(done) }()
		select {
		case <-done:
		case <-time.After(20 * time.Second):
			_ = cmd.Process.Kill()
			<-done
		}
	}
	l.procs = nil
	if l.container != "" {
		_ = exec.Command("docker", "rm", "-f", "-v", l.container).Run()
	}
	_ = os.RemoveAll(l.dir)
}

func (l *localServer) describe(r *run.Run) {
	r.Server.Version, r.Server.Commit, r.Server.Flags = host.Version(l.bin), run.SourceCommit(), l.flags
	if config, err := os.ReadFile(l.config); err == nil {
		r.Server.Config = host.Redact(string(config))
	}
	if l.sqlite != "" {
		facts := host.SQLite(l.sqlite)
		r.Database.JournalMode, r.Database.Synchronous = facts.JournalMode, facts.Synchronous
	}
	roles := []string{"server", "load"}
	if l.sqlite == "" {
		roles = append(roles, "database")
	}
	for _, role := range roles {
		m := host.Machine(role)
		m.ClockStart = host.ClockOffset()
		r.Machines = append(r.Machines, m)
	}
}

func (l *localServer) processes() map[string]map[string]run.Process {
	out := map[string]map[string]run.Process{}
	for i, cmd := range l.procs {
		if p, ok := host.Usage(cmd.Process.Pid); ok {
			out[l.names[i]] = map[string]run.Process{"refhir": p}
		}
	}
	return out
}

// Snapshot stops the local server and saves its database: a SQLite file, or a pg_dump archive.
func (t *Target) Snapshot(ctx context.Context, path string) error {
	l := t.local
	if l == nil {
		return fmt.Errorf("only a local server can be saved")
	}
	if l.container != "" {
		out, err := os.Create(path)
		if err != nil {
			return err
		}
		defer out.Close()
		cmd := exec.CommandContext(ctx, "docker", "exec", l.container, "pg_dump", "-U", "postgres", "-d", "refhir", "-Fc", "-Z", "1")
		cmd.Stdout, cmd.Stderr = out, os.Stderr
		return cmd.Run()
	}
	for _, cmd := range l.procs {
		_ = cmd.Process.Signal(syscall.SIGTERM)
		_ = cmd.Wait()
	}
	l.procs = nil
	// The last connection writes the log back when it closes. A copy without it would lose writes.
	if info, err := os.Stat(l.sqlite + "-wal"); err == nil && info.Size() > 0 {
		return fmt.Errorf("%s-wal still holds %d bytes: the server did not stop cleanly", l.sqlite, info.Size())
	}
	return copyFile(l.sqlite, path)
}

// r4Fixture is the R4 package in the source tree, which installs in a few seconds.
func r4Fixture() (string, error) {
	dir, err := os.Getwd()
	if err != nil {
		return "", err
	}
	for {
		candidate := filepath.Join(dir, "crates", "fhir", "fixtures", "r4")
		if _, err := os.Stat(candidate); err == nil {
			return candidate, nil
		}
		parent := filepath.Dir(dir)
		if parent == dir {
			return "", fmt.Errorf("the R4 fixture is not in a folder above this one: give --package-bundle")
		}
		dir = parent
	}
}

func copyFile(from, to string) error {
	in, err := os.Open(from)
	if err != nil {
		return err
	}
	defer in.Close()
	out, err := os.Create(to)
	if err != nil {
		return err
	}
	if _, err := io.Copy(out, in); err != nil {
		out.Close()
		return err
	}
	return out.Close()
}

func randomHex() string {
	raw := make([]byte, 24)
	_, _ = rand.Read(raw)
	return hex.EncodeToString(raw)
}

func tail(path string) string {
	data, _ := os.ReadFile(path)
	if len(data) > 2000 {
		data = data[len(data)-2000:]
	}
	return string(data)
}

// PID is the process of the local primary, or 0.
func (t *Target) PID() int {
	if t.local == nil || len(t.local.procs) == 0 {
		return 0
	}
	return t.local.procs[0].Process.Pid
}
