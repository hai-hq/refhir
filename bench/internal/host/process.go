package host

import (
	"os"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"

	"github.com/hai-hq/refhir/bench/internal/run"
)

// clockTicks is the unit of the times in /proc/<pid>/stat. It is 100 on every Linux Go runs on.
const clockTicks = 100

// Usage is what the process pid has used so far. It reports false when there is no such process.
func Usage(pid int) (run.Process, bool) {
	if runtime.GOOS == "linux" {
		s, ok := procStat(pid)
		return run.Process{PID: pid, CPUSeconds: s.own, RSSBytes: s.rss}, ok
	}
	fields := strings.Fields(output("ps", "-o", "time=,rss=", "-p", strconv.Itoa(pid)))
	if len(fields) != 2 {
		return run.Process{}, false
	}
	kb, _ := strconv.ParseInt(fields[1], 10, 64)
	return run.Process{PID: pid, CPUSeconds: psTime(fields[0]), RSSBytes: kb * 1024}, true
}

// psTime reads [[dd-]hh:]mm:ss[.cc].
func psTime(s string) float64 {
	days, rest, ok := strings.Cut(s, "-")
	total := 0.0
	if ok {
		d, _ := strconv.ParseFloat(days, 64)
		total = d * 24
	} else {
		rest = s
	}
	var clock float64
	for i, part := range strings.Split(rest, ":") {
		v, _ := strconv.ParseFloat(part, 64)
		if i == 0 {
			clock = v
		} else {
			clock = clock*60 + v
		}
	}
	return total*3600 + clock
}

type stat struct {
	name          string
	ppid          int
	own, children float64
	rss           int64
}

func procStat(pid int) (stat, bool) {
	return parseStat(read(filepath.Join("/proc", strconv.Itoa(pid), "stat")))
}

// parseStat reads a line of /proc/PID/stat. A process that has ended and waits for its parent is
// not a running one, so it is left out.
func parseStat(text string) (stat, bool) {
	open, end := strings.IndexByte(text, '('), strings.LastIndexByte(text, ')')
	if open < 0 || end < open {
		return stat{}, false
	}
	f := strings.Fields(text[end+1:])
	if len(f) < 22 || f[0] == "Z" {
		return stat{}, false
	}
	num := func(i int) float64 { v, _ := strconv.ParseFloat(f[i], 64); return v }
	return stat{
		name: text[open+1 : end], ppid: int(num(1)),
		own: (num(11) + num(12)) / clockTicks, children: (num(13) + num(14)) / clockTicks,
		rss: int64(num(21)) * int64(os.Getpagesize()),
	}, true
}

// ByName is what every process called name has used (Linux only), as one process whose PID is the
// first. For Postgres that is the server and its backends, with the CPU of backends that have
// ended. The memory is the sum of their resident sets, which counts shared buffers once for each.
func ByName(name string) (run.Process, bool) {
	entries, err := os.ReadDir("/proc")
	if err != nil {
		return run.Process{}, false
	}
	found := map[int]stat{}
	for _, entry := range entries {
		pid, err := strconv.Atoi(entry.Name())
		if err != nil {
			continue
		}
		if s, ok := procStat(pid); ok && s.name == name {
			found[pid] = s
		}
	}
	var total run.Process
	for pid, s := range found {
		if total.PID == 0 || pid < total.PID {
			total.PID = pid
		}
		total.CPUSeconds += s.own
		total.RSSBytes += s.rss
		if _, child := found[s.ppid]; !child {
			total.CPUSeconds += s.children
		}
	}
	return total, len(found) > 0
}
