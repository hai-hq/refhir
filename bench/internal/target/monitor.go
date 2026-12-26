package target

import (
	"bufio"
	"context"
	"encoding/json"
	"net/http"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/hai-hq/refhir/bench/internal/run"
	"github.com/jackc/pgx/v5"
)

// SampleEvery is how often the monitors are read inside a window.
const SampleEvery = 5 * time.Second

// Monitor reads the server, its processes, the machines and the database while a cell runs.
type Monitor struct {
	t       *Target
	mu      sync.Mutex
	samples []run.Sample
	stop    chan struct{}
	done    chan struct{}
}

// Watch takes a sample now, then one every five seconds until Stop.
func (t *Target) Watch(ctx context.Context) *Monitor {
	m := &Monitor{t: t, stop: make(chan struct{}), done: make(chan struct{})}
	var conn *pgx.Conn
	if t.PostgresURL != "" {
		conn, _ = pgx.Connect(ctx, t.PostgresURL)
	}
	m.take(ctx, conn)
	go func() {
		defer close(m.done)
		tick := time.NewTicker(SampleEvery)
		defer tick.Stop()
		for {
			select {
			case <-tick.C:
				m.take(ctx, conn)
			case <-m.stop:
				m.take(ctx, conn)
				if conn != nil {
					conn.Close(context.WithoutCancel(ctx))
				}
				return
			}
		}
	}()
	return m
}

// Stop takes the last sample and returns them all.
func (m *Monitor) Stop() []run.Sample {
	close(m.stop)
	<-m.done
	return m.samples
}

func (m *Monitor) take(ctx context.Context, conn *pgx.Conn) {
	s := run.Sample{At: time.Now().UTC(), Health: map[string]json.RawMessage{}}
	for i, base := range append([]string{m.t.Primary}, m.t.Replicas...) {
		role := "server"
		if i > 0 {
			role = "replica" + strconv.Itoa(i)
		}
		if health := m.t.health(ctx, base); health != nil {
			s.Health[role] = health
		}
	}
	s.Processes = m.t.Processes(ctx)
	if disks := m.t.Disks(ctx); len(disks) > 0 {
		s.Disks = disks
	}
	for role, address := range m.t.NodeExporters {
		if series := nodeSeries(ctx, address); len(series) > 0 {
			if s.Nodes == nil {
				s.Nodes = map[string]map[string]float64{}
			}
			s.Nodes[role] = series
		}
	}
	if conn != nil {
		s.Postgres = postgresStats(ctx, conn)
	}
	m.samples = append(m.samples, s)
}

func (t *Target) health(ctx context.Context, base string) json.RawMessage {
	ctx, cancel := context.WithTimeout(ctx, 5*time.Second)
	defer cancel()
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, base+"/healthz?verbose=1", nil)
	if err != nil {
		return nil
	}
	if token, err := t.Token(ctx); err == nil && token != "" {
		req.Header.Set("Authorization", "Bearer "+token)
	}
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		return nil
	}
	defer resp.Body.Close()
	var body json.RawMessage
	if json.NewDecoder(resp.Body).Decode(&body) != nil {
		return nil
	}
	return body
}

// The node exporter series that are kept: CPU time by mode, memory, disk and network totals. The
// rest of what it serves is hundreds of series that no report reads.
var keptSeries = map[string]string{
	"node_cpu_seconds_total":            "mode",
	"node_memory_MemAvailable_bytes":    "",
	"node_memory_MemTotal_bytes":        "",
	"node_disk_read_bytes_total":        "",
	"node_disk_written_bytes_total":     "",
	"node_disk_io_time_seconds_total":   "",
	"node_network_receive_bytes_total":  "",
	"node_network_transmit_bytes_total": "",
	"node_load1":                        "",
}

func nodeSeries(ctx context.Context, address string) map[string]float64 {
	ctx, cancel := context.WithTimeout(ctx, 5*time.Second)
	defer cancel()
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, address+"/metrics", nil)
	if err != nil {
		return nil
	}
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		return nil
	}
	defer resp.Body.Close()
	out := map[string]float64{}
	lines := bufio.NewScanner(resp.Body)
	lines.Buffer(nil, 1<<20)
	for lines.Scan() {
		addSeries(out, lines.Text())
	}
	return out
}

// addSeries adds one line of the exposition format to the sum of its series.
func addSeries(out map[string]float64, line string) {
	space := strings.LastIndexByte(line, ' ')
	if space < 0 || strings.HasPrefix(line, "#") {
		return
	}
	name, labels, _ := strings.Cut(line[:space], "{")
	label, kept := keptSeries[name]
	if !kept || strings.Contains(labels, `device="lo"`) {
		return
	}
	value, err := strconv.ParseFloat(line[space+1:], 64)
	if err != nil {
		return
	}
	if label != "" {
		if _, rest, ok := strings.Cut(labels, label+`="`); ok {
			mode, _, _ := strings.Cut(rest, `"`)
			name += "." + mode
		}
	}
	out[name] += value
}

// Usage is what the processes used between the first and the last sample.
func Usage(samples []run.Sample) map[string]float64 {
	out := map[string]float64{}
	if len(samples) < 2 {
		return out
	}
	first, last := samples[0], samples[len(samples)-1]
	seconds := last.At.Sub(first.At).Seconds()
	for role, processes := range last.Processes {
		for name, end := range processes {
			begin, ok := first.Processes[role][name]
			if !ok || seconds <= 0 {
				continue
			}
			key := role
			if role != "database" && !strings.HasPrefix(role, "replica") {
				key = "server"
			}
			out[key+"_cpu_seconds"] += end.CPUSeconds - begin.CPUSeconds
			out[key+"_cpu_cores"] += (end.CPUSeconds - begin.CPUSeconds) / seconds
		}
	}
	for _, s := range samples {
		for role, sizes := range s.Disks {
			for name, size := range sizes {
				key := role + "_disk_" + name + "_max_bytes"
				out[key] = max(out[key], float64(size))
			}
		}
		for role, processes := range s.Processes {
			var rss float64
			for _, p := range processes {
				rss += float64(p.RSSBytes)
			}
			if rss > out[role+"_rss_max_bytes"] {
				out[role+"_rss_max_bytes"] = rss
			}
		}
	}
	return out
}
