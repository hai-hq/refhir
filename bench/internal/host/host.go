// Package host reads what a run records about a machine: its hardware, its clock, and what the
// server and database processes on it have used. bench/infra/hostd serves the same over HTTP for
// a machine the harness does not run on.
package host

import (
	"io/fs"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"runtime"
	"strconv"
	"strings"

	"github.com/hai-hq/refhir/bench/internal/run"
)

// Facts is what hostd answers at /facts.
type Facts struct {
	Machine run.Machine `json:"machine"`
	// Server is set on a machine that runs ReFHIR.
	Server *ServerFacts `json:"server,omitempty"`
	// SQLite is set when hostd was given a SQLite file.
	SQLite *SQLiteFacts `json:"sqlite,omitempty"`
}

// ServerFacts is how the ReFHIR process was started.
type ServerFacts struct {
	Version string   `json:"version"`
	Commit  string   `json:"commit"`
	Flags   []string `json:"flags"`
	Config  string   `json:"config"`
}

// SQLiteFacts describes a database file.
type SQLiteFacts struct {
	JournalMode string `json:"journal_mode"`
	Synchronous string `json:"synchronous"`
	Bytes       int64  `json:"bytes"`
}

// Machine describes this machine. Its cloud type, region, zone and price are not visible from
// inside in the same way everywhere, so they come from BENCH_MACHINE_TYPE, BENCH_REGION,
// BENCH_ZONE, BENCH_PRICE_PER_HOUR, BENCH_PRICE_SOURCE and BENCH_PRICE_DATE, which the setup
// script writes.
func Machine(role string) run.Machine {
	name, _ := os.Hostname()
	price, _ := strconv.ParseFloat(os.Getenv("BENCH_PRICE_PER_HOUR"), 64)
	m := run.Machine{
		Role: role, Hostname: name, Cores: runtime.NumCPU(), OS: runtime.GOOS,
		Kernel: output("uname", "-sr"), Type: os.Getenv("BENCH_MACHINE_TYPE"),
		Region: os.Getenv("BENCH_REGION"), Zone: os.Getenv("BENCH_ZONE"), PricePerHour: price,
		PriceSource: os.Getenv("BENCH_PRICE_SOURCE"), PriceDate: os.Getenv("BENCH_PRICE_DATE"),
	}
	if runtime.GOOS == "darwin" {
		m.MemoryBytes, _ = strconv.ParseInt(output("sysctl", "-n", "hw.memsize"), 10, 64)
		m.OS = "macOS " + output("sw_vers", "-productVersion")
		if m.Type == "" {
			m.Type = output("sysctl", "-n", "hw.model")
		}
		return m
	}
	for line := range strings.Lines(read("/proc/meminfo")) {
		if rest, ok := strings.CutPrefix(line, "MemTotal:"); ok {
			kb, _ := strconv.ParseInt(strings.Fields(rest)[0], 10, 64)
			m.MemoryBytes = kb * 1024
		}
	}
	for line := range strings.Lines(read("/etc/os-release")) {
		if name, ok := strings.CutPrefix(line, "PRETTY_NAME="); ok {
			m.OS = strings.Trim(strings.TrimSpace(name), `"`)
		}
	}
	m.Disk = strings.Join(strings.Split(output("lsblk", "-dno", "NAME,MODEL,SIZE,ROTA"), "\n"), "; ")
	return m
}

// ClockOffset is how far this clock is from its time source, in seconds, from chrony. It is nil
// when chrony does not run here or has no source yet.
func ClockOffset() *float64 {
	// Reference ID, name, stratum, reference time, system time offset, ...
	fields := strings.Split(output("chronyc", "-c", "tracking"), ",")
	if len(fields) < 5 || fields[2] == "0" {
		return nil
	}
	offset, err := strconv.ParseFloat(fields[4], 64)
	if err != nil {
		return nil
	}
	return &offset
}

// SQLite describes a database file. The journal mode is kept in the file. synchronous is a setting
// of each connection and cannot be read from outside: ReFHIR sets none, so it is SQLite's own
// default, and TestRefhirSetsNoSynchronous fails if that stops being so.
func SQLite(path string) *SQLiteFacts {
	f := &SQLiteFacts{JournalMode: "delete", Synchronous: "FULL", Bytes: FileBytes(path)}
	header := make([]byte, 20)
	if file, err := os.Open(path); err == nil {
		defer file.Close()
		if n, _ := file.Read(header); n == len(header) && header[18] == 2 {
			f.JournalMode = "wal"
		}
	}
	return f
}

// DirBytes is the size of the files under dir, or 0 when there is none.
func DirBytes(dir string) int64 {
	var total int64
	_ = filepath.WalkDir(dir, func(_ string, d fs.DirEntry, err error) error {
		if err != nil {
			return nil
		}
		if info, err := d.Info(); err == nil && d.Type().IsRegular() {
			total += info.Size()
		}
		return nil
	})
	return total
}

// FileBytes is the size of a SQLite database with its write-ahead log.
func FileBytes(path string) int64 {
	var total int64
	for _, suffix := range []string{"", "-wal"} {
		if info, err := os.Stat(path + suffix); err == nil {
			total += info.Size()
		}
	}
	return total
}

var (
	urlPassword = regexp.MustCompile(`(://[^:/@\s"]+):[^@\s"]+@`)
	kvPassword  = regexp.MustCompile(`(?i)(password\s*=\s*)[^\s"']+`)
	secretKey   = regexp.MustCompile(`(?im)^(\s*[\w.]*(?:secret|token|password|api_key)[\w.]*\s*=\s*).+$`)
	secretFlag  = regexp.MustCompile(`(?i)^--[\w-]*(secret|token|password)[\w-]*`)
)

// Redact removes passwords and tokens from a config file or an address.
func Redact(text string) string {
	text = secretKey.ReplaceAllString(text, `${1}"REDACTED"`)
	text = urlPassword.ReplaceAllString(text, "${1}:REDACTED@")
	return kvPassword.ReplaceAllString(text, "${1}REDACTED")
}

// RedactFlags is Redact for a command line.
func RedactFlags(args []string) []string {
	out := make([]string, len(args))
	hide := false
	for i, arg := range args {
		switch {
		case hide:
			out[i], hide = "REDACTED", false
			continue
		case secretFlag.MatchString(arg):
			name, _, joined := strings.Cut(arg, "=")
			if joined {
				out[i] = name + "=REDACTED"
			} else {
				out[i], hide = arg, true
			}
			continue
		}
		out[i] = Redact(arg)
	}
	return out
}

// Server reads how the process pid was started (Linux only).
func Server(pid int) *ServerFacts {
	raw := strings.TrimRight(read(filepath.Join("/proc", strconv.Itoa(pid), "cmdline")), "\x00")
	if raw == "" {
		return nil
	}
	args := strings.Split(raw, "\x00")[1:]
	facts := &ServerFacts{Version: Version(filepath.Join("/proc", strconv.Itoa(pid), "exe")), Commit: os.Getenv("BENCH_REFHIR_COMMIT"), Flags: RedactFlags(args)}
	for i, arg := range args {
		if arg == "--config" && i+1 < len(args) {
			facts.Config = Redact(read(args[i+1]))
		}
	}
	return facts
}

// Version is what a ReFHIR binary calls itself, such as "0.1.2".
func Version(bin string) string { return strings.TrimPrefix(output(bin, "--version"), "refhir ") }

func output(name string, args ...string) string {
	out, err := exec.Command(name, args...).Output()
	if err != nil {
		return ""
	}
	return strings.TrimSpace(string(out))
}

func read(path string) string {
	data, err := os.ReadFile(path)
	if err != nil {
		return ""
	}
	return string(data)
}
